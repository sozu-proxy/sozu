//! What to do with the threads that the tests start, once they have ended.

use std::thread;

/// Look at what the join of `name`'s thread returned, and panic with the message
/// of the thread if it panicked: the panic of a thread fails the test that
/// started it only if the test passes it on, and many ignore the answer.
///
/// A panic during another one aborts the process, and every test with it. A
/// caller that already unwinds therefore gets `false`, and the message is
/// printed.
#[track_caller]
pub fn ended_cleanly(name: &str, joined: thread::Result<()>) -> bool {
    let Err(payload) = joined else {
        return true;
    };
    let cause = payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied())
        .unwrap_or("no message");
    if thread::panicking() {
        println!("the thread of {name} panicked: {cause}");
        return false;
    }
    panic!("the thread of {name} panicked: {cause}");
}
