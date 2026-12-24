//! The `log` logger of a program that runs the connector or the exporter, as
//! `sozu` does with its own. There is one for each process, hence one test for
//! each file that uses it.

use std::sync::Mutex;

use log::{Level, LevelFilter, Log, Metadata, Record};

/// A line, and whether the logger was told to write it out since.
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub level: Level,
    pub target: String,
    pub text: String,
    pub flushed: bool,
}

struct HostLogger(Mutex<Vec<Line>>);

static LOGGER: HostLogger = HostLogger(Mutex::new(Vec::new()));

impl Log for HostLogger {
    /// As the one of Sōzu, which looks at the level of a line in `log`.
    fn enabled(&self, _: &Metadata) -> bool {
        true
    }

    fn log(&self, record: &Record) {
        self.0.lock().expect("the lines").push(Line {
            level: record.level(),
            target: record.target().to_owned(),
            text: record.args().to_string(),
            flushed: false,
        });
    }

    fn flush(&self) {
        for line in self.0.lock().expect("the lines").iter_mut() {
            line.flushed = true;
        }
    }
}

/// Install the logger, at the level Sōzu gives to its own.
pub fn install() {
    log::set_logger(&LOGGER).expect("no other logger in this process");
    log::set_max_level(LevelFilter::Info);
}

/// The lines that contain `text`.
pub fn lines_with(text: &str) -> Vec<Line> {
    let lines = LOGGER.0.lock().expect("the lines");
    lines
        .iter()
        .filter(|line| line.text.contains(text))
        .cloned()
        .collect()
}
