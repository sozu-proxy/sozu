//! A `sozu` command does not create the state file of the proxy.
//!
//! `saved_state` is the file the proxy loads at its start. Up to 2.3.8 every
//! command created it when it was missing, before it even connected: `sozu
//! status` typed by root left a file owned by root, mode `0600`, that a proxy
//! under another account could not read. It also followed a symbolic link found
//! at the path, and created the file it points to with root's rights.
//!
//! Each test runs the real `sozu` binary (`CARGO_BIN_EXE_sozu`) from a
//! directory other than that of its configuration, whose command socket does
//! not exist. No proxy, no port, a fraction of a second: not `#[ignore]`d.

use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

/// Run `sozu` from `working_directory`, on a configuration in `directory` with
/// a relative `saved_state`.
fn sozu(directory: &Path, working_directory: &Path, arguments: &[&str]) -> Output {
    let config = directory.join("config.toml");
    fs::write(
        &config,
        "command_socket = \"./sozu.sock\"\nsaved_state = \"./state.json\"\n",
    )
    .expect("write the configuration");
    Command::new(env!("CARGO_BIN_EXE_sozu"))
        .current_dir(working_directory)
        .args(["--config", config.to_str().expect("utf-8 path")])
        .args(arguments)
        .output()
        .expect("run sozu")
}

/// `sozu status` fails for want of a proxy, and `sozu config check` finds the
/// configuration valid. Neither leaves a state file, beside the configuration
/// or in the working directory.
///
/// TO SEE THIS RED: create the file in every load of the configuration, as
/// releases up to 2.3.8. Measured: `["status"] gets past the configuration
/// file`, with `could not get saved state path from config file input`, since
/// they created a relative path in the working directory.
#[test]
fn a_command_creates_no_state_file() {
    for (arguments, answer) in [
        (&["status"][..], "could not create channel to Sōzu"),
        (&["config", "check"], "Configuration file is valid"),
    ] {
        let directory = tempfile::tempdir().expect("tempdir");
        let elsewhere = tempfile::tempdir().expect("tempdir");

        let output = sozu(directory.path(), elsewhere.path(), arguments);

        let answers = [&output.stdout, &output.stderr].map(|out| String::from_utf8_lossy(out));
        assert!(
            answers.concat().contains(answer),
            "{arguments:?} gets past the configuration file, got: {answers:?}"
        );
        for state_file in [directory.path(), elsewhere.path()].map(|dir| dir.join("state.json")) {
            assert!(
                !state_file.exists(),
                "{arguments:?} created {}",
                state_file.display()
            );
        }
    }
}
