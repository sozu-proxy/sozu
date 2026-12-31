//! `example.config.toml`, with files of the test in the place of those of the system.

use std::path::Path;

/// The example without its section `[sentry]`: the connector writes in `state` alone, and
/// `sozu` is the configuration of Sōzu.
pub fn configuration(state: &Path, sozu: &Path) -> String {
    let (example, _) = include_str!("../../example.config.toml")
        .split_once("# Optional. Fill in the `dsn`")
        .expect("the section of Sentry is the last one");
    let mut configuration = example.to_owned();
    for (former, new) in [
        (
            "state-directory = \"/var/lib/sozu-acme\"",
            format!("state-directory = \"{}\"", state.display()),
        ),
        (
            "configuration = \"path/to/sozu/config.toml\"",
            format!("configuration = \"{}\"", sozu.display()),
        ),
        (
            "accept-terms-of-service = false",
            "accept-terms-of-service = true".to_owned(),
        ),
    ] {
        assert_eq!(example.matches(former).count(), 1, "`{former}`");
        configuration = configuration.replace(former, &new);
    }
    configuration
}
