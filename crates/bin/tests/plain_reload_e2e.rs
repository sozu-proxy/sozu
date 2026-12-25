//! `sozu reload` without `--file`, which is what `systemctl reload` runs.
//!
//! The main process reads the file it was started with again. Up to 2.3.8 it
//! applied the configuration it had in memory, and answered that all went well:
//! a change to the file, or to a certificate revocation list that it names, was
//! ignored until a restart. A file that no longer loads fails the command, with
//! an exit status that systemd sees, and the proxy keeps what it runs.
//!
//! Spawns the real `sozu` binary (`CARGO_BIN_EXE_sozu`) with one worker and no
//! listener, and drives it over its command socket.
//!
//! `#[ignore]`d so a contributor's `cargo test` stays fast; CI runs it from its
//! process-level e2e step (`.github/workflows/ci.yml`). Run it by hand with:
//!
//! ```bash
//! cargo test -p sozu --test plain_reload_e2e -- --ignored
//! ```

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

/// Stops the main process when the test leaves, whichever way it leaves. Its
/// worker follows when the channel between them closes.
struct Proxy {
    main: Child,
    config: PathBuf,
}

impl Proxy {
    fn start(config: &Path) -> Self {
        let main = Command::new(env!("CARGO_BIN_EXE_sozu"))
            .args(["start", "-c", config.to_str().expect("utf-8 path")])
            .stdout(Stdio::null())
            .spawn()
            .expect("start sozu");
        let proxy = Proxy {
            main,
            config: config.to_owned(),
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        while !proxy.run(&["status"]).status.success() {
            assert!(Instant::now() < deadline, "the proxy does not answer");
            thread::sleep(Duration::from_millis(50));
        }
        proxy
    }

    fn run(&self, arguments: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_sozu"))
            .args(["-c", self.config.to_str().expect("utf-8 path")])
            .args(arguments)
            .output()
            .expect("run sozu")
    }

    fn serves(&self, cluster: &str) -> bool {
        let output = self.run(&["cluster", "list"]);
        assert!(output.status.success(), "{}", said(&output));
        said(&output).contains(cluster)
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.main.kill();
        let _ = self.main.wait();
    }
}

fn said(output: &Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    format!("{stdout}{}", String::from_utf8_lossy(&output.stderr))
}

/// The commands read the command socket in a file of their own, so that they
/// still reach the proxy when its file is broken.
///
/// TO SEE THIS RED: in `load_static_config`
/// (`crates/bin/src/command/requests.rs`), apply `server.config` for the empty
/// path. Measured: `the reload read the file again`.
#[test]
#[ignore = "process-level: spawns a real master over a unix socket; run from the dedicated CI step or with --ignored (see module docs)"]
fn a_plain_reload_applies_the_file_or_fails_and_keeps_what_runs() {
    let directory = tempfile::tempdir().expect("tempdir");
    let file = directory.path().join("config.toml");
    let settings = format!(
        "command_socket = {:?}\nworker_count = 1\nworker_automatic_restart = false\n\
         ctl_command_timeout = 20000\nlog_level = \"error\"\n",
        directory.path().join("sozu.sock")
    );
    fs::write(&file, &settings).expect("write the configuration");
    let commands = directory.path().join("commands.toml");
    fs::write(&commands, &settings).expect("write the settings of the commands");
    let mut proxy = Proxy::start(&file);
    proxy.config = commands;
    assert!(!proxy.serves("added-later"));

    let cluster = "[clusters.added-later]\nprotocol = \"http\"\nfrontends = []\nbackends = []\n";
    fs::write(&file, format!("{settings}{cluster}")).expect("add a cluster");
    let reload = proxy.run(&["reload"]);
    assert!(reload.status.success(), "{}", said(&reload));
    assert!(
        proxy.serves("added-later"),
        "the reload read the file again"
    );

    fs::write(&file, "[clusters").expect("break the configuration");
    let reload = proxy.run(&["reload"]);
    assert!(!reload.status.success(), "a broken file fails the command");
    assert!(
        said(&reload).contains(file.to_str().expect("utf-8 path")),
        "the command names the file, got: {}",
        said(&reload)
    );
    assert!(proxy.serves("added-later"), "the proxy keeps what it runs");
}
