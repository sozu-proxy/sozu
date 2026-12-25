//! What a `sozu` command sends to the main process, and what it says to the
//! operator beside the answer.
//!
//! Each test runs the real `sozu` binary (`CARGO_BIN_EXE_sozu`) against a peer
//! that holds the command socket in place of a main process, keeps the request
//! and answers that all went well. No proxy, no port: not `#[ignore]`d.

use std::{
    collections::BTreeMap,
    fs,
    os::unix::net::UnixListener,
    path::Path,
    process::{Command, Output},
    thread,
    time::{Duration, Instant},
};

use mio::net::UnixStream;
use sozu_command_lib::{
    channel::Channel,
    proto::command::{
        CertificateAndKey, CertificatesWithFingerprints, HttpsListenerConfig, ListenersList,
        Request, Response, ResponseStatus, SocketAddress, TlsVersion, request::RequestType,
        response_content::ContentType,
    },
};

/// Run one `sozu` command from `directory` and return the request it sent with
/// its output.
fn sozu(directory: &Path, arguments: &[&str]) -> (RequestType, Output) {
    let done = Response::new(ResponseStatus::Ok, "done".into(), None);
    sozu_answered(directory, arguments, done)
}

/// [`sozu`], with the answer of the main process.
fn sozu_answered(directory: &Path, arguments: &[&str], answer: Response) -> (RequestType, Output) {
    let sockets = tempfile::tempdir().expect("tempdir");
    let socket = sockets.path().join("command.sock");
    let config = sockets.path().join("config.toml");
    fs::write(&config, format!("command_socket = {socket:?}\n")).expect("write the configuration");
    let listener = UnixListener::bind(&socket).expect("hold the command socket");
    listener.set_nonblocking(true).expect("nonblocking accept");

    let main_process = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "the command did not connect");
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("accept the command: {error}"),
            }
        };
        let mut channel: Channel<Response, Request> =
            Channel::new(UnixStream::from_std(stream), 16_384, 163_840);
        channel.blocking().expect("a blocking channel");
        let request = channel
            .read_message_blocking_timeout(Some(Duration::from_secs(10)))
            .expect("the request of the command");
        channel.write_message(&answer).expect("answer the command");
        request.request_type.expect("a request of a known type")
    });
    let output = Command::new(env!("CARGO_BIN_EXE_sozu"))
        .current_dir(directory)
        .args(["--config", config.to_str().expect("utf-8 path")])
        .args(["--timeout", "10000"])
        .args(arguments)
        .output()
        .expect("run sozu");
    let said = [output.stdout.as_slice(), &output.stderr].concat();
    let said = String::from_utf8_lossy(&said);
    let request = main_process
        .join()
        .unwrap_or_else(|_| panic!("{arguments:?} sends no request: {said}"));
    assert!(
        output.status.success(),
        "{arguments:?} fails although it was answered: {said}"
    );
    (request, output)
}

/// The TLS versions of a certificate are sent, since a worker counts them when
/// it compares two certificates, and no handshake reads them: the command says
/// so on its standard error. It says nothing when none is given.
///
/// TO SEE THIS RED: remove the calls to `warn_of_certificate_versions`
/// (`crates/bin/src/ctl/request_builder.rs`). Measured: an empty standard
/// error.
#[test]
fn the_tls_versions_of_a_certificate_are_said_to_have_no_effect() {
    let assets = Path::new(env!("CARGO_MANIFEST_DIR")).join("../lib/assets");
    for command in [
        &[
            "certificate",
            "add",
            "--certificate",
            "certificate.pem",
            "--certificate-chain",
            "certificate_chain.pem",
            "--key",
            "key.pem",
        ][..],
        &[
            "certificate",
            "replace",
            "--new-certificate",
            "certificate.pem",
            "--new-certificate-chain",
            "certificate_chain.pem",
            "--new-key",
            "key.pem",
            "--old-certificate",
            "local-certificate.pem",
        ],
    ] {
        for versions in [&["--tls-versions", "TLS_V13"][..], &[]] {
            let arguments = [command, &["--address", "127.0.0.1:8443"], versions].concat();

            let (request, output) = sozu(&assets, &arguments);

            let certificate = match request {
                RequestType::AddCertificate(add) => add.certificate,
                RequestType::ReplaceCertificate(replace) => replace.new_certificate,
                other => panic!("{arguments:?} sent {other:?}"),
            };
            let stderr = String::from_utf8_lossy(&output.stderr);
            if versions.is_empty() {
                assert!(certificate.versions.is_empty());
                assert_eq!(stderr, "", "{arguments:?}");
            } else {
                assert_eq!(certificate.versions, [TlsVersion::TlsV13 as i32]);
                assert!(
                    stderr.contains("warning: --tls-versions has no effect on a certificate"),
                    "{arguments:?} says that the versions do nothing, got: {stderr}"
                );
            }
        }
    }
}

/// `sozu listener https add` without `--tls-versions` asks for a listener that
/// accepts TLS 1.2 and TLS 1.3, not for one without any version, which the
/// workers refuse.
///
/// TO SEE THIS RED: in `ListenerBuilder::to_tls`
/// (`crates/command/src/config.rs`), take an empty list as it is. Measured:
/// `left: []`.
#[test]
fn a_listener_added_without_tls_versions_accepts_the_default_ones() {
    let directory = tempfile::tempdir().expect("tempdir");
    let add = ["listener", "https", "add", "-a", "127.0.0.1:8443"];

    let (request, _) = sozu(directory.path(), &add);

    let RequestType::AddHttpsListener(listener) = request else {
        panic!("the command adds an HTTPS listener, got {request:?}");
    };
    assert_eq!(
        listener.versions,
        [TlsVersion::TlsV12 as i32, TlsVersion::TlsV13 as i32]
    );
}

/// The main process opens the file a command names, from its own working
/// directory: each of the three commands that name one sends an absolute path,
/// which starts from the directory the command is typed in.
///
/// TO SEE THIS RED: in `CommandManager::load_state` and
/// `CommandManager::reload_configuration`
/// (`crates/bin/src/ctl/request_builder.rs`), send the path as it is typed.
/// Measured: `left: "state.json"`.
#[test]
fn a_relative_path_starts_from_the_directory_of_the_command() {
    let directory = tempfile::tempdir().expect("tempdir");
    let typed_in = directory.path().canonicalize().expect("canonical path");
    let sent = |arguments: &[&str]| match sozu(&typed_in, arguments).0 {
        RequestType::SaveState(path)
        | RequestType::LoadState(path)
        | RequestType::ReloadConfiguration(path) => path,
        other => panic!("{arguments:?} sent {other:?}"),
    };
    let here = |name: &str| typed_in.join(name).display().to_string();

    for command in [&["state", "load"][..], &["state", "save"], &["reload"]] {
        let sent = |file: &str| sent(&[command, &["--file", file]].concat());
        assert_eq!(sent("state.json"), here("state.json"), "{command:?}");
        assert_eq!(sent("../state.json"), here("../state.json"), "{command:?}");
        assert_eq!(sent("/srv/state.json"), "/srv/state.json", "{command:?}");
    }
    assert_eq!(sent(&["reload"]), "", "no path: the configuration in use");
}

/// What a command prints ends up in files, in tickets and in the logs of what
/// ran it: no list prints a private key, although the main process sends it to
/// root and to the user Sōzu runs as.
///
/// TO SEE THIS RED: print `content_type` as it came in
/// `ResponseContent::display` (`crates/command/src/proto/display.rs`).
#[test]
fn no_list_prints_a_private_key() {
    let key = "-----BEGIN PRIVATE KEY-----";
    let listener = HttpsListenerConfig {
        address: SocketAddress::new_v4(127, 0, 0, 1, 8443),
        key: Some(key.to_owned()),
        ..Default::default()
    };
    let certificate = CertificateAndKey {
        certificate: include_str!("../../lib/assets/certificate.pem").to_owned(),
        key: key.to_owned(),
        ..Default::default()
    };
    let listeners = ContentType::ListenersList(ListenersList {
        https_listeners: BTreeMap::from([("127.0.0.1:8443".to_owned(), listener)]),
        ..Default::default()
    });
    let certificates = ContentType::CertificatesWithFingerprints(CertificatesWithFingerprints {
        certs: BTreeMap::from([("fingerprint".to_owned(), certificate)]),
        ..Default::default()
    });
    let directory = tempfile::tempdir().expect("tempdir");

    for (arguments, content, says_that_it_has_one) in [
        (&["listener", "list"][..], &listeners, true),
        (&["--json", "listener", "list"], &listeners, true),
        // The text is a table of names and dates.
        (&["certificate", "list"], &certificates, false),
        (&["--json", "certificate", "list"], &certificates, true),
    ] {
        let answer = Response::new(
            ResponseStatus::Ok,
            "done".into(),
            Some(content.to_owned().into()),
        );

        let (_, output) = sozu_answered(directory.path(), arguments, answer);

        let printed = String::from_utf8_lossy(&output.stdout);
        assert!(!printed.contains("PRIVATE KEY"), "{arguments:?}: {printed}");
        assert_eq!(
            printed.contains("[redacted]"),
            says_that_it_has_one,
            "{arguments:?}: {printed}"
        );
    }
}
