//! What several process-level tests share.

use std::{io, path::Path, process::Command};

/// Copy `source` to `destination` as a file that can be executed at once.
///
/// The copy is made by a child process. If this process held a descriptor open for writing
/// on `destination`, a child that another test thread forks meanwhile would inherit it and
/// keep it until its own `exec`, and the kernel refuses to execute a file that a process has
/// open for writing (`ETXTBSY`, "Text file busy"). For the same reason, write the text of a
/// script to one file and install it as another.
pub fn install_executable(source: &Path, destination: &Path) -> io::Result<()> {
    let output = Command::new("install")
        .args(["-m", "0755", "--"])
        .args([source, destination])
        .output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "install: {}",
            String::from_utf8_lossy(&output.stderr)
        )))
    }
}
