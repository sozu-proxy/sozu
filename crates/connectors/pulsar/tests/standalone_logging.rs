//! The `sozu-pulsar-connector` program has no logger but its own, and writes to
//! its standard output, with a `[sentry]` section and without.

use std::{fs, process::Command};

#[test]
fn the_program_logs_to_its_standard_output() {
    let directory = tempfile::tempdir().expect("a directory");
    let config = directory.path().join("connector.toml");
    let no_sozu = directory.path().join("sozu.toml");

    for sentry in ["", "[sentry]\ndsn = \"\"\nenvironment = \"test\"\n"] {
        fs::write(
            &config,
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
                    configuration = "{}"
                    deduplicate = true

                    [sozu.batch]
                    max-requests = 1
                    max-size = 1
                    max-wait-time = 1

                    {sentry}
                "#,
                no_sozu.display()
            ),
        )
        .expect("to write");

        for (verbosity, expected) in [("-v", 0), ("-vv", 1)] {
            let output = Command::new(env!("CARGO_BIN_EXE_sozu-pulsar-connector"))
                .arg("--config")
                .arg(&config)
                .arg(verbosity)
                .output()
                .expect("to run the connector");
            let stdout = String::from_utf8_lossy(&output.stdout);

            assert_eq!(
                stdout.matches("Load Sōzu configuration").count(),
                expected,
                "with {verbosity} and {sentry:?}, got {output:?}"
            );
            assert_eq!(
                output.status.code(),
                Some(1),
                "there is no configuration of Sōzu to load"
            );
        }
    }
}
