//! Data shared by the daemon, the CLI and the GUI.

use std::path::PathBuf;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::checksum::Checksum;

pub type Id = i64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// Waiting for a free slot.
    Queued,
    Running,
    Paused,
    Done,
    Failed,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Queued => "queued",
            State::Running => "running",
            State::Paused => "paused",
            State::Done => "done",
            State::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Option<State> {
        Some(match s {
            "queued" => State::Queued,
            "running" => State::Running,
            "paused" => State::Paused,
            "done" => State::Done,
            "failed" => State::Failed,
            _ => return None,
        })
    }
}

/// Per-download request options.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Options {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub referer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cookie: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<(String, String)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checksum: Option<Checksum>,
    /// Connections for this download; `None` = the global setting.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connections: Option<u32>,
}

/// What a client asks to add.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewDownload {
    pub url: String,
    /// Absolute destination folder; `None` = the default download folder.
    pub dir: Option<PathBuf>,
    /// Filename; `None` = from the server.
    pub file_name: Option<String>,
    #[serde(default)]
    pub options: Options,
}

impl NewDownload {
    pub fn new(url: impl Into<String>) -> Self {
        NewDownload {
            url: url.into(),
            dir: None,
            file_name: None,
            options: Options::default(),
        }
    }
}

/// A download in the list: stored fields plus live ones filled in by the daemon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Download {
    pub id: Id,
    pub url: String,
    pub dir: PathBuf,
    /// Local filename, once known.
    pub file_name: Option<String>,
    pub options: Options,
    pub state: State,
    pub downloaded: u64,
    pub total: Option<u64>,
    /// Why it failed (state `Failed`).
    pub error: Option<String>,
    /// SHA-256 of the finished file. Only set by older versions, which hashed every download;
    /// files are now hashed only to verify a given checksum.
    pub sha256: Option<String>,
    /// Unix seconds.
    pub added_at: i64,
    pub finished_at: Option<i64>,
    /// Bytes received and the milliseconds that took, over all runs: time spent paused or
    /// queued does not count. 0 for downloads from versions that did not measure it.
    #[serde(default)]
    pub received: u64,
    #[serde(default)]
    pub active_ms: u64,

    // Live, not stored.
    /// Bytes per second.
    #[serde(default)]
    pub speed: u64,
    #[serde(default)]
    pub connections: u32,
    #[serde(default)]
    pub retries: u32,
    /// Short status note while running, e.g. the error being retried.
    #[serde(default)]
    pub note: Option<String>,
}

impl Download {
    /// The name to show: the local filename, or something readable from the URL.
    pub fn display_name(&self) -> String {
        if let Some(n) = &self.file_name {
            return n.clone();
        }
        reqwest::Url::parse(&self.url)
            .ok()
            .and_then(|u| crate::filename::from_url(&u))
            .unwrap_or_else(|| self.url.clone())
    }

    pub fn path(&self) -> Option<PathBuf> {
        self.file_name.as_ref().map(|n| self.dir.join(n))
    }

    /// Average speed of a finished download in bytes per second, if it was measured.
    pub fn average_speed(&self) -> Option<u64> {
        if self.state != State::Done || self.received == 0 || self.active_ms == 0 {
            return None;
        }
        Some((u128::from(self.received) * 1000 / u128::from(self.active_ms)) as u64)
    }

    /// Seconds left at the current speed.
    pub fn eta(&self) -> Option<u64> {
        let total = self.total?;
        (self.state == State::Running && self.speed > 0)
            .then(|| total.saturating_sub(self.downloaded) / self.speed)
    }
}

/// Global settings, stored by the daemon.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Where downloads go unless a folder is given.
    pub download_dir: PathBuf,
    /// How many downloads run at the same time.
    pub max_active: u32,
    /// Default connections per download.
    pub connections: u32,
    /// Consecutive failed attempts before a download fails.
    pub retries: u32,
    /// Desktop notifications when downloads finish or fail.
    pub notifications: bool,
    /// An icon in the system tray while the background service runs.
    pub tray: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            download_dir: crate::paths::default_download_dir(),
            max_active: 3,
            connections: 4,
            retries: 10,
            notifications: true,
            tray: true,
        }
    }
}

impl Settings {
    pub const KEYS: [&str; 6] = [
        "download-dir",
        "max-active",
        "connections",
        "retries",
        "notifications",
        "tray",
    ];

    pub fn get(&self, key: &str) -> Option<String> {
        Some(match key {
            "download-dir" => self.download_dir.display().to_string(),
            "max-active" => self.max_active.to_string(),
            "connections" => self.connections.to_string(),
            "retries" => self.retries.to_string(),
            "notifications" => on_off(self.notifications),
            "tray" => on_off(self.tray),
            _ => return None,
        })
    }

    pub fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
        let num = |lo: u32, hi: u32| -> Result<u32, String> {
            value
                .trim()
                .parse::<u32>()
                .ok()
                .filter(|n| (lo..=hi).contains(n))
                .ok_or_else(|| format!("{key} must be a number from {lo} to {hi}"))
        };
        match key {
            "download-dir" => {
                let p = PathBuf::from(value.trim());
                if !p.is_absolute() {
                    return Err("download-dir must be an absolute path".into());
                }
                self.download_dir = p;
            }
            "max-active" => self.max_active = num(1, 20)?,
            "connections" => self.connections = num(1, 16)?,
            "retries" => self.retries = num(0, 1000)?,
            "notifications" => self.notifications = parse_on_off(key, value)?,
            "tray" => self.tray = parse_on_off(key, value)?,
            _ => {
                return Err(format!(
                    "unknown setting {key:?} (known: {})",
                    Settings::KEYS.join(", ")
                ));
            }
        }
        Ok(())
    }
}

fn on_off(b: bool) -> String {
    (if b { "on" } else { "off" }).to_string()
}

fn parse_on_off(key: &str, value: &str) -> Result<bool, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "on" | "yes" | "true" | "1" => Ok(true),
        "off" | "no" | "false" | "0" => Ok(false),
        _ => Err(format!("{key} must be on or off")),
    }
}

/// Smoothed transfer speed from periodic byte counts.
#[derive(Debug, Default)]
pub struct Speed {
    last: Option<(Instant, u64)>,
    bps: f64,
}

impl Speed {
    /// Feeds the current byte count; returns bytes per second.
    pub fn update(&mut self, bytes: u64) -> f64 {
        let now = Instant::now();
        match self.last {
            Some((t, b)) => {
                let dt = now.duration_since(t).as_secs_f64();
                if dt >= 0.2 {
                    let inst = bytes.saturating_sub(b) as f64 / dt;
                    self.bps = if self.bps == 0.0 {
                        inst
                    } else {
                        0.7 * self.bps + 0.3 * inst
                    };
                    self.last = Some((now, bytes));
                }
            }
            None => self.last = Some((now, bytes)),
        }
        self.bps
    }
}

pub fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_keys() {
        let mut s = Settings::default();
        s.set("max-active", "5").unwrap();
        assert_eq!(s.get("max-active").unwrap(), "5");
        assert!(s.set("max-active", "0").is_err());
        assert!(s.set("connections", "17").is_err());
        assert!(s.set("download-dir", "relative/dir").is_err());
        s.set("download-dir", "/data/dl").unwrap();
        assert_eq!(s.download_dir, PathBuf::from("/data/dl"));
        assert!(s.set("nope", "1").is_err());
        s.set("notifications", "off").unwrap();
        assert_eq!(s.get("notifications").unwrap(), "off");
        assert!(s.set("notifications", "maybe").is_err());
        for k in Settings::KEYS {
            assert!(s.get(k).is_some());
        }
    }

    #[test]
    fn state_roundtrip() {
        for s in [
            State::Queued,
            State::Running,
            State::Paused,
            State::Done,
            State::Failed,
        ] {
            assert_eq!(State::parse(s.as_str()), Some(s));
        }
    }
}
