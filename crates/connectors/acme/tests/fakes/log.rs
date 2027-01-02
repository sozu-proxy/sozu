//! What the connector and every crate under it write to the log, at every level.

use std::{
    io,
    sync::{LazyLock, Mutex, Once},
};

use tracing_subscriber::{filter::LevelFilter, fmt};

static LINES: LazyLock<Mutex<Vec<u8>>> = LazyLock::new(Mutex::default);

struct Writer;

impl io::Write for Writer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        LINES.lock().expect("the lines").write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Capture the log of the process. A crate that writes with `log` is captured too.
pub fn capture() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        fmt()
            .with_max_level(LevelFilter::TRACE)
            .with_ansi(false)
            .with_writer(|| Writer)
            .init();
    });
}

pub fn text() -> String {
    String::from_utf8_lossy(&LINES.lock().expect("the lines")).into_owned()
}

/// The lines that contain each of `words`.
pub fn lines_with(words: &[&str]) -> Vec<String> {
    text()
        .lines()
        .filter(|line| words.iter().all(|word| line.contains(word)))
        .map(str::to_owned)
        .collect()
}
