//! Where rget keeps its files (XDG base directories).
//!
//! `RGET_DATA_DIR` and `RGET_RUNTIME_DIR` override the defaults (used by tests,
//! and handy for running a second, separate instance).

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

fn env_dir(var: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// Persistent data: the download list (`~/.local/share/rget`).
pub fn data_dir() -> PathBuf {
    env_dir("RGET_DATA_DIR")
        .or_else(|| env_dir("XDG_DATA_HOME").map(|d| d.join("rget")))
        .unwrap_or_else(|| home().join(".local/share/rget"))
}

/// Per-session files: the socket and the lock (`$XDG_RUNTIME_DIR/rget`).
pub fn runtime_dir() -> PathBuf {
    env_dir("RGET_RUNTIME_DIR")
        .or_else(|| env_dir("XDG_RUNTIME_DIR").map(|d| d.join("rget")))
        .unwrap_or_else(|| {
            let uid = std::fs::metadata("/proc/self")
                .map(|m| m.uid())
                .unwrap_or(0);
            // Not set by e.g. cron, but the running service is there.
            let session = PathBuf::from(format!("/run/user/{uid}"));
            if std::fs::metadata(&session).is_ok_and(|m| m.uid() == uid) {
                session.join("rget")
            } else {
                PathBuf::from(format!("/tmp/rget-{uid}"))
            }
        })
}

pub fn socket_path() -> PathBuf {
    runtime_dir().join("rget.sock")
}

pub fn lock_path() -> PathBuf {
    runtime_dir().join("rget.lock")
}

/// Held while the list is in use. Next to the list: two services with different runtime
/// folders must not both write it.
pub fn list_lock_path() -> PathBuf {
    data_dir().join("downloads.lock")
}

pub fn list_path() -> PathBuf {
    data_dir().join("downloads.json")
}

pub fn log_path() -> PathBuf {
    data_dir().join("daemon.log")
}

/// The user's download folder: `XDG_DOWNLOAD_DIR` from user-dirs.dirs, else `~/Downloads`, else `~`.
pub fn default_download_dir() -> PathBuf {
    let home = home();
    let config = env_dir("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
    if let Ok(text) = std::fs::read_to_string(config.join("user-dirs.dirs"))
        && let Some(dir) = parse_user_dirs(&text, &home)
    {
        return dir;
    }
    let dl = home.join("Downloads");
    if dl.is_dir() { dl } else { home }
}

fn parse_user_dirs(text: &str, home: &Path) -> Option<PathBuf> {
    let line = text
        .lines()
        .find(|l| l.trim_start().starts_with("XDG_DOWNLOAD_DIR="))?;
    let value = line.split_once('=')?.1.trim().trim_matches('"');
    let path = match value.strip_prefix("$HOME") {
        Some(rest) => home.join(rest.trim_start_matches('/')),
        None => PathBuf::from(value),
    };
    (path.is_absolute() && path != home).then_some(path)
}

/// Creates `dir` if needed, readable only by its owner.
pub fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let meta = std::fs::metadata(dir)?;
    let me = std::fs::metadata("/proc/self")
        .map(|m| m.uid())
        .unwrap_or(meta.uid());
    if meta.uid() != me {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("{} belongs to another user", dir.display()),
        ));
    }
    if meta.permissions().mode() & 0o077 != 0 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_dirs() {
        let home = Path::new("/home/me");
        let t =
            "# comment\nXDG_DESKTOP_DIR=\"$HOME/Desktop\"\nXDG_DOWNLOAD_DIR=\"$HOME/Downloads\"\n";
        assert_eq!(
            parse_user_dirs(t, home),
            Some(PathBuf::from("/home/me/Downloads"))
        );
        assert_eq!(
            parse_user_dirs("XDG_DOWNLOAD_DIR=\"/data/dl\"", home),
            Some(PathBuf::from("/data/dl"))
        );
        assert_eq!(parse_user_dirs("XDG_DOWNLOAD_DIR=\"$HOME/\"", home), None);
        assert_eq!(parse_user_dirs("", home), None);
    }
}
