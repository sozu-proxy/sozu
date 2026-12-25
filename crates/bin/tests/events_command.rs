//! `sozu events` writes the events on its standard output.
//!
//! They went through the logger of the command, so `log_level = "warn"` or
//! `"error"` in the configuration of the proxy removed them all, and so did
//! `--json`, which sets no logger up. The command ran on and printed nothing,
//! which reads like a proxy to which nothing happens.
//!
//! Each test runs the real `sozu` binary (`CARGO_BIN_EXE_sozu`) and plays the
//! main process on the command socket: no proxy, no port, a fraction of a
//! second.

use std::{
    os::unix::net::UnixListener,
    process::{Child, Command, Output, Stdio},
};

use sozu_command_lib::{
    channel::Channel,
    proto::command::{
        Event, EventKind, Request, Response, ResponseStatus, SocketAddress, request::RequestType,
        response_content::ContentType,
    },
};

/// The command socket of a main process that announces two events to the first
/// client that subscribes, then ends the subscription.
struct FakeMain {
    listener: UnixListener,
    config: String,
    _directory: tempfile::TempDir,
}

impl FakeMain {
    fn new() -> Self {
        let directory = tempfile::tempdir().expect("a directory");
        let socket = directory.path().join("sozu.sock");
        let config = directory.path().join("config.toml");
        std::fs::write(
            &config,
            format!(
                "log_level = \"error\"\ncommand_socket = \"{}\"\nworker_count = 1\n",
                socket.display()
            ),
        )
        .expect("write the configuration");
        Self {
            listener: UnixListener::bind(&socket).expect("bind the command socket"),
            config: config.to_str().expect("utf-8 path").to_owned(),
            _directory: directory,
        }
    }

    fn spawn_events(&self, options: &[&str], stdout: Stdio) -> Child {
        Command::new(env!("CARGO_BIN_EXE_sozu"))
            .args(["--config", &self.config])
            .args(options)
            .arg("events")
            // It takes the place of the `log_level` of the configuration.
            .env_remove("RUST_LOG")
            .stdout(stdout)
            .stderr(Stdio::piped())
            .spawn()
            .expect("run sozu events")
    }

    fn announce(&self) {
        let (stream, _) = self.listener.accept().expect("a client");
        let mut client =
            Channel::<Response, Request>::new(mio::net::UnixStream::from_std(stream), 4096, 65536);
        client.blocking().expect("a blocking channel");
        let request = client.read_message().expect("a request");
        assert!(
            matches!(request.request_type, Some(RequestType::SubscribeEvents(_))),
            "{request:?}"
        );
        let messages = [
            (
                ResponseStatus::Processing,
                "main",
                Some(Event {
                    kind: EventKind::ClusterAdded as i32,
                    cluster_id: Some("api".to_owned()),
                    ..Default::default()
                }),
            ),
            (
                ResponseStatus::Processing,
                "0",
                Some(Event {
                    kind: EventKind::BackendDown as i32,
                    cluster_id: Some("api".to_owned()),
                    backend_id: Some("api-0".to_owned()),
                    address: Some(SocketAddress::new_v4(127, 0, 0, 1, 8080)),
                    ..Default::default()
                }),
            ),
            (ResponseStatus::Ok, "end", None),
        ];
        for (status, message, event) in messages {
            let sent = client.write_message(&Response {
                status: status as i32,
                message: message.to_owned(),
                content: event.map(|event| ContentType::Event(event).into()),
            });
            if sent.is_err() {
                // The command left, and its test reads why.
                return;
            }
        }
    }

    fn events(&self, options: &[&str]) -> Output {
        let command = self.spawn_events(options, Stdio::piped());
        self.announce();
        command.wait_with_output().expect("wait for sozu events")
    }
}

#[test]
fn events_are_printed_whatever_the_log_level() {
    let output = FakeMain::new().events(&[]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{output:?}");
    for line in [
        " main, cluster added, backend=, cluster=api, address=",
        " 0, backend down, backend=api-0, cluster=api, address=127.0.0.1:8080",
    ] {
        assert_eq!(
            stdout.lines().filter(|l| l.ends_with(line)).count(),
            1,
            "{line:?} in {stdout}"
        );
    }
}

#[test]
fn each_event_is_one_json_object_on_its_line() {
    let output = FakeMain::new().events(&["--json"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{output:?}");
    // The last line is the end of the subscription, `{}`.
    let events: Vec<serde_json::Value> = stdout
        .lines()
        .filter(|line| *line != "{}")
        .map(|line| serde_json::from_str(line).unwrap_or_else(|error| panic!("{error}: {line}")))
        .collect();
    let field = |name: &str| -> Vec<Option<&str>> {
        events.iter().map(|event| event[name].as_str()).collect()
    };
    assert_eq!(field("source"), [Some("main"), Some("0")], "{stdout}");
    assert_eq!(field("kind"), [Some("CLUSTER_ADDED"), Some("BACKEND_DOWN")]);
    assert_eq!(field("cluster_id"), [Some("api"), Some("api")]);
    assert_eq!(field("backend_id"), [None, Some("api-0")]);
    assert_eq!(field("address"), [None, Some("127.0.0.1:8080")]);
}

/// As with `sozu events | head -n 1`: the command ends with an error, and not
/// with the panic of `println!`.
#[test]
fn a_reader_that_left_ends_the_command() {
    let main = FakeMain::new();
    let (reader, writer) = std::io::pipe().expect("a pipe");
    let command = main.spawn_events(&["--json"], writer.into());
    drop(reader);
    main.announce();
    let output = command.wait_with_output().expect("wait for sozu events");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{output:?}");
    assert!(!stderr.contains("panicked"), "{stderr}");
}
