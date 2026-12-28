//! What the `sozu-pulsar-connector` program prints of a file that it cannot read:
//! `main` returns the error, which goes to the standard error and so to the
//! journal of systemd.

use std::{fs, process::Command};

const SECRET: &str = "FAKE-S3CRET";

#[test]
fn the_program_names_a_file_it_cannot_read_and_does_not_quote_it() {
    let directory = tempfile::tempdir().expect("a directory");
    let own = directory.path().join("connector.toml");
    let sozu = directory.path().join("sozu.toml");
    let example = fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/example.config.toml"))
        .expect("the example")
        .replace("dsn = \"https://...\"", "dsn = \"\"")
        .replace("path/to/sozu/config.toml", &sozu.display().to_string());
    fs::write(&sozu, format!("key = \"{SECRET}\" oops\n")).expect("to write");

    for (content, file) in [
        (
            format!("[pulsar]\ntoken = \"{SECRET}\" oops\n"),
            "connector.toml",
        ),
        (example, "sozu.toml"),
    ] {
        fs::write(&own, content).expect("to write");

        let output = Command::new(env!("CARGO_BIN_EXE_sozu-pulsar-connector"))
            .arg("--config")
            .arg(&own)
            .output()
            .expect("to run the connector");

        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "a bad file, got {output:?}");
        assert!(stderr.contains(file), "got {stderr}");
        assert!(!stderr.contains(SECRET), "got {stderr}");
        assert!(!String::from_utf8_lossy(&output.stdout).contains(SECRET));
    }
}
