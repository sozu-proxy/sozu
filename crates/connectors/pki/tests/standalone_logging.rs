//! The `sozu-pki-connector` program has no logger but its own, and writes to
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
                    interval = 1000

                    [sozu]
                    listener = "127.0.0.1:8443"
                    configuration = "{}"
                    pki = "{}"

                    {sentry}
                "#,
                no_sozu.display(),
                directory.path().display()
            ),
        )
        .expect("to write");

        for (verbosity, expected) in [("-v", 0), ("-vv", 1)] {
            let output = Command::new(env!("CARGO_BIN_EXE_sozu-pki-connector"))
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
