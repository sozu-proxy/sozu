//! `sozu connector pki` without a `[sentry]` section: its lines go to the
//! logger of Sōzu, which follows `log_target` and `log_level`.

mod host_logger;

use std::fs;

use host_logger::{install, lines_with};
use log::Level;
use sozu_pki_connector::{
    Error, run,
    svc::{certificates::watcher, logging::Output},
};

#[test]
fn the_connector_logs_to_the_logger_of_the_process() {
    install();
    let directory = tempfile::tempdir().expect("a directory");
    let config = directory.path().join("connector.toml");
    let no_sozu = directory.path().join("sozu.toml");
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
            no_sozu.display(),
            directory.path().display()
        ),
    )
    .expect("to write");

    let outcome = run(Some(config), Output::Host);

    assert!(
        matches!(
            outcome,
            Err(Error::Watcher(watcher::Error::SozuConfiguration(_)))
        ),
        "there is no configuration of Sōzu to load, got {outcome:?}"
    );
    let lines = lines_with("Load Sōzu configuration");
    assert_eq!(lines.len(), 1, "one line, once: {lines:?}");
    assert_eq!(lines[0].level, Level::Info);
    assert_eq!(
        lines[0].target,
        "sozu_pki_connector::svc::certificates::watcher"
    );
    assert!(
        lines[0].text.contains(&no_sozu.display().to_string()),
        "the fields are part of the line: {lines:?}"
    );
}
