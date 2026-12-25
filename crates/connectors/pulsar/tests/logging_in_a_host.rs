//! `sozu connector pulsar` with a `[sentry]` section: Sōzu's logger is there
//! first, and Sentry has to be added beside it.

mod host_logger;

use host_logger::{Line, install, lines_with};
use log::Level;
use sozu_pulsar_connector::svc::logging::{Output, SentryContext, start};

#[test]
fn events_reach_the_logger_that_the_process_already_has() {
    install();

    // Nothing listens on this port: what is sent to Sentry is lost.
    let sentry = SentryContext::new("http://key@127.0.0.1:1/1", "test");
    let _guard = start(Output::Host, Some(sentry)).expect("to log in a process that has a logger");

    tracing::info!(topic = "changes", count = 3, "Subscribed");
    tracing::error!(target: "elsewhere", "Lost \"changes\"");
    tracing::debug!("Too much");

    assert_eq!(
        lines_with(""),
        [
            Line {
                level: Level::Info,
                target: "logging_in_a_host".to_owned(),
                text: "Subscribed topic=\"changes\" count=3".to_owned(),
                flushed: true,
            },
            Line {
                level: Level::Error,
                target: "elsewhere".to_owned(),
                text: "Lost \"changes\"".to_owned(),
                flushed: true,
            },
        ],
        "each event once, none below the level of the logger, and not the DSN, \
         which the first line held"
    );
}
