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
    let launched = std::env::current_exe().and_then(|exe| {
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
