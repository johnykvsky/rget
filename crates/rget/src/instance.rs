//! One window at a time. The open window listens on a socket; starting rget again, or the
//! tray's "Show", asks it to come to the front instead of opening another one.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use rget_core::paths;

pub fn socket_path() -> PathBuf {
    paths::runtime_dir().join("gui.sock")
}

pub fn lock_path() -> PathBuf {
    paths::runtime_dir().join("gui.lock")
}

/// Present while the tray icon is shown, so the window knows it may hide in the tray.
pub fn tray_flag_path() -> PathBuf {
    paths::runtime_dir().join("tray")
}

pub fn tray_available() -> bool {
    tray_flag_path().exists()
}

/// The rget program, to start it again or to have it started at login.
pub fn program() -> std::io::Result<PathBuf> {
    std::env::current_exe().map(without_deleted)
}

/// After an update, Linux calls the replaced program of a running process
/// "/path/rget (deleted)". The new one is at the same place.
fn without_deleted(path: PathBuf) -> PathBuf {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    match path.as_os_str().as_bytes().strip_suffix(b" (deleted)") {
        Some(real) if !path.exists() => PathBuf::from(OsStr::from_bytes(real)),
        _ => path,
    }
}

/// Sends `show` or `quit` to the open window. False if there is none.
pub fn send(cmd: &str) -> bool {
    let Ok(mut s) = UnixStream::connect(socket_path()) else {
        return false;
    };
    let _ = s.set_write_timeout(Some(Duration::from_secs(2)));
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    if writeln!(s, "{cmd}").is_err() {
        return false;
    }
    // Wait for the acknowledgement, so a quit has happened when this returns.
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).is_ok_and(|n| n > 0)
}

/// Brings the window to the front, opening it if needed.
pub fn show_or_launch() {
    if send("show") {
        return;
    }
    let launched = program().and_then(|exe| {
        use std::os::unix::process::CommandExt;
        std::process::Command::new(exe)
            .arg("gui")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(0)
            .spawn()
    });
    match launched {
        // Reap it when it exits.
        Ok(mut child) => drop(std::thread::spawn(move || child.wait())),
        Err(e) => tracing::warn!("cannot open the window: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replaced_program_is_found_again() {
        let dir = tempfile::tempdir().unwrap();
        let (new, old) = (dir.path().join("rget"), dir.path().join("rget (deleted)"));
        assert_eq!(without_deleted(old.clone()), new);
        assert_eq!(without_deleted(new.clone()), new);
        // Really called that.
        std::fs::write(&old, "").unwrap();
        assert_eq!(without_deleted(old.clone()), old);
    }
}
