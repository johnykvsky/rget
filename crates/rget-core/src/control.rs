//! The resume control file (`NAME.part.rget`) kept next to a partial download.
//!
//! Invariant: the control file never claims more bytes than are durably on disk.
//! The engine always syncs the data file before saving the control file, and saves the
//! control file atomically (temp file + fsync + rename).

use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};

pub const FORMAT_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Control {
    pub version: u32,
    /// The URL the user added (before redirects).
    pub url: String,
    /// Total size, if the server told us.
    pub total: Option<u64>,
    /// Validators used with `If-Range` to detect that the remote file changed.
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    /// False when the server does not support byte ranges: resuming means starting over.
    pub resumable: bool,
    /// Byte ranges of the file, one per connection that worked on it.
    pub segments: Vec<Segment>,
    /// The checksum (`ALGO=HEX`) that the complete data did not match, if that happened:
    /// trying again with the same checksum must download again, not verify the same data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_checksum: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Segment {
    pub start: u64,
    /// Exclusive end; `None` while the total size is unknown.
    pub end: Option<u64>,
    /// Bytes completed, counted from `start`.
    pub done: u64,
}

impl Control {
    pub fn new(
        url: &str,
        total: Option<u64>,
        etag: Option<String>,
        last_modified: Option<String>,
        resumable: bool,
    ) -> Self {
        Control {
            version: FORMAT_VERSION,
            url: url.to_string(),
            total,
            etag,
            last_modified,
            resumable,
            segments: vec![Segment {
                start: 0,
                end: total,
                done: 0,
            }],
            failed_checksum: None,
        }
    }

    pub fn downloaded(&self) -> u64 {
        self.segments.iter().map(|s| s.done).sum()
    }

    /// Forgets all progress (the remote file changed or cannot be resumed).
    pub fn reset(
        &mut self,
        total: Option<u64>,
        etag: Option<String>,
        last_modified: Option<String>,
        resumable: bool,
    ) {
        *self = Control::new(&self.url, total, etag, last_modified, resumable);
    }

    pub fn load(path: &Path) -> std::io::Result<Option<Control>> {
        let data = match std::fs::read(path) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        // A corrupt or foreign control file is treated as absent: we restart instead of guessing.
        Ok(serde_json::from_slice::<Control>(&data)
            .ok()
            .filter(|c| c.version == FORMAT_VERSION && c.is_consistent()))
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let tmp = path.with_extension("rget.tmp");
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(&serde_json::to_vec(self).expect("control serializes"))?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, path)
    }

    fn is_consistent(&self) -> bool {
        !self.segments.is_empty()
            && self.segments.iter().all(|s| match s.end {
                Some(end) => s.start <= end && s.done <= end - s.start,
                None => true,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f.part.rget");
        assert_eq!(Control::load(&p).unwrap(), None);
        let mut c = Control::new("http://x/f", Some(100), Some("\"e\"".into()), None, true);
        c.segments[0].done = 40;
        c.save(&p).unwrap();
        assert_eq!(Control::load(&p).unwrap(), Some(c.clone()));
        assert_eq!(c.downloaded(), 40);

        std::fs::write(&p, b"{not json").unwrap();
        assert_eq!(Control::load(&p).unwrap(), None);

        c.segments[0].done = 500; // more than the segment holds
        c.save(&p).unwrap();
        assert_eq!(Control::load(&p).unwrap(), None);
    }
}
