//! The download list and settings, kept in one JSON file.
//!
//! Only the daemon writes it. Every change is saved atomically (temp file → fsync →
//! rename → fsync folder), so a crash or power loss leaves either the old or the new
//! list, never a broken one. Progress counters are saved lazily (see [`Store::flush`]):
//! they are only for display; the `.part.rget` files are the source of truth for resuming.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::model::{Download, Id, NewDownload, Options, Settings, State, now_unix};

const FORMAT_VERSION: u32 = 1;

pub type Result<T> = std::io::Result<T>;

pub struct Store {
    /// `None`: in memory only (tests).
    path: Option<PathBuf>,
    data: Data,
    dirty: bool,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Data {
    version: u32,
    next_id: Id,
    #[serde(default)]
    settings: Settings,
    #[serde(default)]
    downloads: Vec<Record>,
}

/// The stored part of a [`Download`].
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    id: Id,
    url: String,
    dir: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file_name: Option<String>,
    #[serde(default)]
    options: Options,
    state: State,
    #[serde(default)]
    downloaded: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
    added_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    finished_at: Option<i64>,
    #[serde(default)]
    received: u64,
    #[serde(default)]
    active_ms: u64,
}

impl From<&Record> for Download {
    fn from(r: &Record) -> Download {
        Download {
            id: r.id,
            url: r.url.clone(),
            dir: r.dir.clone(),
            file_name: r.file_name.clone(),
            options: r.options.clone(),
            state: r.state,
            downloaded: r.downloaded,
            total: r.total,
            error: r.error.clone(),
            sha256: r.sha256.clone(),
            added_at: r.added_at,
            finished_at: r.finished_at,
            received: r.received,
            active_ms: r.active_ms,
            speed: 0,
            connections: 0,
            retries: 0,
            note: None,
        }
    }
}

impl From<&Download> for Record {
    fn from(d: &Download) -> Record {
        Record {
            id: d.id,
            url: d.url.clone(),
            dir: d.dir.clone(),
            file_name: d.file_name.clone(),
            options: d.options.clone(),
            state: d.state,
            downloaded: d.downloaded,
            total: d.total,
            error: d.error.clone(),
            sha256: d.sha256.clone(),
            added_at: d.added_at,
            finished_at: d.finished_at,
            received: d.received,
            active_ms: d.active_ms,
        }
    }
}

impl Store {
    /// Loads the list from `path` (an empty list if the file does not exist yet).
    pub fn open(path: &Path) -> Result<Store> {
        if let Some(dir) = path.parent() {
            crate::paths::ensure_private_dir(dir)?;
        }
        let data = match std::fs::read(path) {
            Ok(bytes) => match serde_json::from_slice::<Data>(&bytes) {
                Ok(d) if d.version > FORMAT_VERSION => {
                    return Err(std::io::Error::other(format!(
                        "{} was written by a newer rget (format {}); refusing to touch it",
                        path.display(),
                        d.version
                    )));
                }
                Ok(d) => d,
                Err(e) => {
                    // Never silently wipe the user's list: keep the broken file aside.
                    let aside = path.with_extension(format!("json.corrupt-{}", now_unix()));
                    tracing::error!(
                        "{} is unreadable ({e}); moved it to {}",
                        path.display(),
                        aside.display()
                    );
                    std::fs::rename(path, &aside)?;
                    Data::default()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Data::default(),
            Err(e) => return Err(e),
        };
        Ok(Store {
            path: Some(path.to_path_buf()),
            data,
            dirty: false,
        })
    }

    pub fn in_memory() -> Store {
        Store {
            path: None,
            data: Data::default(),
            dirty: false,
        }
    }

    /// Makes a change and saves it. If it cannot be saved, it is undone.
    fn commit<T>(&mut self, change: impl FnOnce(&mut Data) -> T) -> Result<T> {
        let (before, was_dirty) = (self.data.clone(), self.dirty);
        let out = change(&mut self.data);
        if let Err(e) = self.save() {
            (self.data, self.dirty) = (before, was_dirty);
            return Err(e);
        }
        Ok(out)
    }

    pub fn insert(&mut self, new: &NewDownload, dir: &Path, state: State) -> Result<Id> {
        let ids = self.insert_all(&[(new.clone(), dir.to_path_buf())], state)?;
        Ok(ids[0])
    }

    /// Adds downloads (each with its folder) and saves once: all of them are added, or none.
    pub fn insert_all(&mut self, new: &[(NewDownload, PathBuf)], state: State) -> Result<Vec<Id>> {
        if new.is_empty() {
            return Ok(Vec::new());
        }
        self.commit(|data| {
            let last = data.downloads.iter().map(|r| r.id).max().unwrap_or(0);
            data.next_id = data.next_id.max(last);
            let mut ids = Vec::with_capacity(new.len());
            for (new, dir) in new {
                data.next_id += 1;
                ids.push(data.next_id);
                data.downloads.push(Record {
                    id: data.next_id,
                    url: new.url.clone(),
                    dir: dir.clone(),
                    file_name: new.file_name.clone(),
                    options: new.options.clone(),
                    state,
                    downloaded: 0,
                    total: None,
                    error: None,
                    sha256: None,
                    added_at: now_unix(),
                    finished_at: None,
                    received: 0,
                    active_ms: 0,
                });
            }
            ids
        })
    }

    pub fn get(&self, id: Id) -> Option<Download> {
        self.record(id).map(Download::from)
    }

    /// All downloads, oldest first (that is also the queue order).
    pub fn list(&self) -> Vec<Download> {
        self.data.downloads.iter().map(Download::from).collect()
    }

    /// The next `limit` queued downloads, in queue order.
    pub fn queued(&self, limit: usize) -> Vec<Download> {
        self.data
            .downloads
            .iter()
            .filter(|r| r.state == State::Queued)
            .take(limit)
            .map(Download::from)
            .collect()
    }

    pub fn find_url(&self, url: &str) -> Option<Id> {
        self.data
            .downloads
            .iter()
            .find(|r| r.url == url)
            .map(|r| r.id)
    }

    /// Replaces every stored field of `d` in memory; call [`Store::flush`] to write it.
    /// The list must always say what is really happening, even while the disk is full.
    pub fn update(&mut self, d: &Download) {
        if let Some(r) = self.data.downloads.iter_mut().find(|r| r.id == d.id) {
            *r = Record::from(d);
            self.dirty = true;
        }
    }

    /// Records progress in memory; written by the next save or [`Store::flush`].
    pub fn update_progress(
        &mut self,
        id: Id,
        file_name: Option<&str>,
        downloaded: u64,
        total: Option<u64>,
    ) {
        if let Some(r) = self.data.downloads.iter_mut().find(|r| r.id == id) {
            if let Some(n) = file_name {
                r.file_name = Some(n.to_string());
            }
            r.downloaded = downloaded;
            r.total = total;
            self.dirty = true;
        }
    }

    pub fn delete(&mut self, ids: &[Id]) -> Result<()> {
        if !self.data.downloads.iter().any(|r| ids.contains(&r.id)) {
            return Ok(());
        }
        self.commit(|data| data.downloads.retain(|r| !ids.contains(&r.id)))
    }

    /// Removes all downloads in `state`; returns how many.
    pub fn delete_state(&mut self, state: State) -> Result<usize> {
        let n = self
            .data
            .downloads
            .iter()
            .filter(|r| r.state == state)
            .count();
        if n > 0 {
            self.commit(|data| data.downloads.retain(|r| r.state != state))?;
        }
        Ok(n)
    }

    /// Downloads still marked running when the service starts were cut off by a crash or a
    /// kill (a normal shutdown queues them again). They come back paused, so nothing starts
    /// downloading by surprise; their progress is kept and Resume continues them.
    pub fn pause_interrupted(&mut self) -> Result<usize> {
        let mut n = 0;
        for r in self
            .data
            .downloads
            .iter_mut()
            .filter(|r| r.state == State::Running)
        {
            r.state = State::Paused;
            n += 1;
        }
        if n > 0 {
            self.save()?;
        }
        Ok(n)
    }

    pub fn settings(&self) -> &Settings {
        &self.data.settings
    }

    pub fn save_settings(&mut self, s: &Settings) -> Result<()> {
        self.commit(|data| data.settings = s.clone())
    }

    /// Writes pending changes, if any. After an error they stay pending.
    pub fn flush(&mut self) -> Result<()> {
        if self.dirty { self.save() } else { Ok(()) }
    }

    fn record(&self, id: Id) -> Option<&Record> {
        self.data.downloads.iter().find(|r| r.id == id)
    }

    fn save(&mut self) -> Result<()> {
        self.data.version = FORMAT_VERSION;
        if let Some(path) = &self.path {
            write_atomic(
                path,
                &serde_json::to_vec_pretty(&self.data).expect("store serializes"),
            )?;
        }
        self.dirty = false;
        Ok(())
    }
}

/// Replaces `path` with `bytes` so that readers and crashes only ever see a complete file.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = path.with_extension("json.tmp");
    {
        // Owner-only: the list can contain cookies.
        let mut f = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    if let Some(dir) = path.parent() {
        File::open(dir)?.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crud() {
        let mut s = Store::in_memory();
        let mut new = NewDownload::new("http://x/a.iso");
        new.options.cookie = Some("k=v".into());
        let a = s.insert(&new, Path::new("/dl"), State::Queued).unwrap();
        let b = s
            .insert(
                &NewDownload::new("http://x/b.iso"),
                Path::new("/dl"),
                State::Paused,
            )
            .unwrap();
        assert!(b > a);

        let mut d = s.get(a).unwrap();
        assert_eq!(d.options.cookie.as_deref(), Some("k=v"));
        assert_eq!(d.state, State::Queued);
        assert_eq!(s.queued(10).len(), 1);
        assert_eq!(s.find_url("http://x/b.iso"), Some(b));
        assert_eq!(s.find_url("http://x/c.iso"), None);

        d.state = State::Running;
        s.update(&d);
        s.flush().unwrap();
        s.update_progress(a, Some("a.iso"), 10, Some(100));
        s.update_progress(a, None, 20, Some(100));
        let d = s.get(a).unwrap();
        assert_eq!(
            (d.file_name.as_deref(), d.downloaded, d.total),
            (Some("a.iso"), 20, Some(100))
        );

        assert_eq!(s.pause_interrupted().unwrap(), 1);
        assert_eq!(s.get(a).unwrap().state, State::Paused);

        s.delete(&[a]).unwrap();
        assert!(s.get(a).is_none());
        assert_eq!(s.list().len(), 1);
        // Ids are never reused.
        let c = s
            .insert(
                &NewDownload::new("http://x/c.iso"),
                Path::new("/dl"),
                State::Queued,
            )
            .unwrap();
        assert!(c > b);
    }

    #[test]
    fn persists_atomically_and_privately() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data/downloads.json");
        {
            let mut s = Store::open(&path).unwrap();
            let id = s
                .insert(
                    &NewDownload::new("http://x/a"),
                    Path::new("/dl"),
                    State::Queued,
                )
                .unwrap();
            let mut set = s.settings().clone();
            set.max_active = 7;
            s.save_settings(&set).unwrap();
            s.update_progress(id, Some("a"), 5, Some(9));
            s.flush().unwrap();
        }
        let s = Store::open(&path).unwrap();
        assert_eq!(s.settings().max_active, 7);
        assert_eq!(s.list()[0].downloaded, 5);
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!path.with_extension("json.tmp").exists());
    }

    #[test]
    fn unsaved_changes_are_undone_or_kept_pending() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("downloads.json");
        let mut s = Store::open(&path).unwrap();
        let new = NewDownload::new("http://x/a");
        let id = s.insert(&new, Path::new("/dl"), State::Queued).unwrap();

        // A folder in place of the temporary file: saving fails.
        let block = path.with_extension("json.tmp");
        std::fs::create_dir(&block).unwrap();
        assert!(s.insert(&new, Path::new("/dl"), State::Queued).is_err());
        assert_eq!(s.list().len(), 1, "a failed add leaves nothing behind");
        assert!(s.delete(&[id]).is_err());
        assert_eq!(s.list().len(), 1);
        let mut d = s.get(id).unwrap();
        d.state = State::Done;
        s.update(&d);
        assert!(s.flush().is_err());
        assert_eq!(s.get(id).unwrap().state, State::Done);

        std::fs::remove_dir(&block).unwrap();
        s.flush().unwrap();
        assert_eq!(Store::open(&path).unwrap().list()[0].state, State::Done);
    }

    /// Lists written before the average speed was measured still load.
    #[test]
    fn old_list_has_no_average_speed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("downloads.json");
        std::fs::write(
            &path,
            r#"{"version":1,"next_id":1,"downloads":[{"id":1,"url":"http://x/a","dir":"/dl",
                "state":"done","downloaded":5000,"total":5000,"added_at":1,"finished_at":3}]}"#,
        )
        .unwrap();
        let mut s = Store::open(&path).unwrap();
        let mut d = s.get(1).unwrap();
        assert_eq!(d.average_speed(), None);

        (d.received, d.active_ms) = (5000, 2000);
        s.update(&d);
        s.flush().unwrap();
        let d = Store::open(&path).unwrap().get(1).unwrap();
        assert_eq!(d.average_speed(), Some(2500));
    }

    #[test]
    fn corrupt_file_is_kept_aside() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("downloads.json");
        std::fs::write(&path, b"{ not json").unwrap();
        let s = Store::open(&path).unwrap();
        assert!(s.list().is_empty());
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(
            names
                .iter()
                .any(|n| n.to_string_lossy().starts_with("downloads.json.corrupt-"))
        );
    }

    #[test]
    fn refuses_newer_format() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("downloads.json");
        std::fs::write(&path, br#"{"version": 99, "next_id": 0}"#).unwrap();
        assert!(Store::open(&path).is_err());
    }
}
