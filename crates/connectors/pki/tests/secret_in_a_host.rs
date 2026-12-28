//! The log of Sōzu does not get the text of a configuration that cannot be read: it
//! can hold a credential.

mod host_logger;

use std::fs;

use host_logger::{install, lines_with};
use sozu_pki_connector::{run, svc::logging::Output};

const SECRET: &str = "FAKE-S3CRET";

#[test]
fn the_error_of_the_connector_does_not_hold_the_text_of_the_file() {
    install();
    let directory = tempfile::tempdir().expect("a directory");
    let config = directory.path().join("connector.toml");
    let sozu = directory.path().join("sozu.toml");
    fs::write(&sozu, format!("key = \"{SECRET}\" oops\n")).expect("to write");
    fs::write(
        &config,
        format!(
            r#"
                listening-address = "127.0.0.1:0"
                interval = 1000

                [sozu]
                listener = "127.0.0.1:8443"
                configuration = "{}"
                pki = "{}"
            "#,
            sozu.display(),
            directory.path().display()
        ),
    )
    .expect("to write");

    run(Some(config), Output::Host).expect_err("no configuration of Sōzu to read");

    let lines = lines_with("Could not execute sozu-pki-connector properly");
    assert_eq!(lines.len(), 1, "one line, once: {lines:?}");
    assert!(
        lines[0].text.contains(&sozu.display().to_string()),
        "the line names the file: {lines:?}"
    );
    let leaks = lines_with(SECRET);
    assert!(leaks.is_empty(), "got {leaks:?}");
}
