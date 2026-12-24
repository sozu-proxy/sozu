//! `sozu connector pulsar` without a `[sentry]` section: its lines go to the
//! logger of Sōzu, which follows `log_target` and `log_level`. They went to the
//! standard output, and a file given as `log_target` stayed empty.

mod host_logger;

use std::fs;

use host_logger::{install, lines_with};
use log::Level;
use sozu_pulsar_connector::{Error, run, svc::logging::Output};

#[test]
fn the_connector_logs_to_the_logger_of_the_process() {
    install();
    let directory = tempfile::tempdir().expect("a directory");
    let config = directory.path().join("connector.toml");
    let no_sozu = directory.path().join("sozu.toml");
    fs::write(&config, connector_config(&no_sozu.display().to_string())).expect("to write");

    let outcome = run(Some(config), Output::Host);

    assert!(
        matches!(outcome, Err(Error::SozuConfiguration(_))),
        "there is no configuration of Sōzu to load, got {outcome:?}"
    );
    let lines = lines_with("Load Sōzu configuration");
    assert_eq!(lines.len(), 1, "one line, once: {lines:?}");
    assert_eq!(lines[0].level, Level::Info);
    assert_eq!(lines[0].target, "sozu_pulsar_connector");
    assert!(
        lines[0].text.contains(&no_sozu.display().to_string()),
        "the fields are part of the line: {lines:?}"
    );
}

fn connector_config(sozu: &str) -> String {
    format!(
        r#"
            listening-address = "127.0.0.1:0"

            [pulsar]
            url = "pulsar://127.0.0.1:1"
            token = "token"
            topic = "persistent://public/default/sozu"

            [pulsar.retry]
            timeout = 1000
            keep-alive = 1000
            min-backoff-duration = 1
            max-backoff-duration = 1
            max-retries = 1

            [sozu]
            configuration = "{sozu}"
            deduplicate = true

            [sozu.batch]
            max-requests = 1
            max-size = 1
            max-wait-time = 1
        "#
    )
}
