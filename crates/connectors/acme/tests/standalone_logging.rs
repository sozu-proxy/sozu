//! The `sozu-acme-connector` program has no logger but its own, and writes to its
//! standard output, with a `[sentry]` section and without.

use std::{fs, process::Command};

#[test]
fn the_program_logs_to_its_standard_output() {
    let directory = tempfile::tempdir().expect("a directory");
    let config = directory.path().join("connector.toml");
    let no_sozu = directory.path().join("sozu.toml");
    let (example, _) = include_str!("../example.config.toml")
        .split_once("# Optional. Fill in the `dsn`")
        .expect("the section of Sentry is the last one");
    let example = example
        .replace("service = false", "service = true")
        .replace("path/to/sozu/config.toml", &no_sozu.display().to_string());

    for sentry in ["", "[sentry]\ndsn = \"\"\nenvironment = \"test\"\n"] {
        fs::write(&config, format!("{example}\n{sentry}")).expect("to write");

        for (verbosity, expected) in [("-v", 0), ("-vv", 1)] {
            let output = Command::new(env!("CARGO_BIN_EXE_sozu-acme-connector"))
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
