//! For tests that write a program and then run it (also included by the integration tests).

use std::path::Path;
use std::process::Command;

/// Make the file at `path` an executable that can be run at once.
///
/// A file this process wrote cannot be relied on: another test thread may have forked while the
/// write descriptor was open, and until that child execs, running the file fails with "Text file
/// busy". So a child process writes a fresh copy, which this process never holds open, and renames
/// it over the original. `tee` and not `cp`: the copy must have blocks of its own, because a test
/// may write the file again, and overwriting a cloned file can fail with an I/O error on some ZFS
/// versions.
pub fn make_executable(path: &Path) {
    let status = Command::new("sh")
        .args([
            "-c",
            r#"tee "$1.$$" <"$1" >/dev/null && chmod 755 "$1.$$" && mv -f "$1.$$" "$1""#,
            "sh",
        ])
        .arg(path)
        .status()
        .expect("sh");
    assert!(
        status.success(),
        "cannot make {} executable",
        path.display()
    );
}
