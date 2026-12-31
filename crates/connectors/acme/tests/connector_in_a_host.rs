//! `sozu connector acme` without a `[sentry]` section: its lines go to the logger of
//! Sōzu, which follows `log_target` and `log_level`. They hold nothing of the text of a
//! configuration that cannot be read, which can be a credential.

mod host_logger;

use std::fs;

use host_logger::{install, lines_with};
use log::Level;
use sozu_acme_connector::{
    Error, run,
    svc::{loader, logging::Output},
};

const SECRET: &str = "FAKE-S3CRET";

#[test]
fn the_connector_logs_to_the_logger_of_the_process() {
    install();
    let directory = tempfile::tempdir().expect("a directory");
    let config = directory.path().join("connector.toml");
    let sozu = directory.path().join("sozu.toml");
    fs::write(&sozu, format!("key = \"{SECRET}\" oops\n")).expect("to write");
    let example = include_str!("../example.config.toml")
        .split_once("# Optional. Fill in the `dsn`")
        .expect("the section of Sentry is the last one")
        .0
        .replace("service = false", "service = true")
        .replace("path/to/sozu/config.toml", &sozu.display().to_string());
    fs::write(&config, example).expect("to write");

    let outcome = run(Some(config), Output::Host);

    assert!(
        matches!(
            outcome,
            Err(Error::Loader(loader::Error::SozuConfiguration(_)))
        ),
        "the configuration of Sōzu cannot be read, got {outcome:?}"
    );
    for (text, level, target) in [
        (
            "Load Sōzu configuration",
            Level::Info,
            "sozu_acme_connector::svc::loader",
        ),
        (
            "Could not execute sozu-acme-connector properly",
            Level::Error,
            "sozu_acme_connector",
        ),
    ] {
        let lines = lines_with(text);
        assert_eq!(lines.len(), 1, "one line, once: {lines:?}");
        assert_eq!((lines[0].level, lines[0].target.as_str()), (level, target));
        assert!(
            lines[0].text.contains(&sozu.display().to_string()),
            "the fields are part of the line, and one names the file: {lines:?}"
        );
    }
    assert!(!format!("{outcome:?}").contains(SECRET), "got {outcome:?}");
    let leaks = lines_with(SECRET);
    assert!(leaks.is_empty(), "got {leaks:?}");
}
