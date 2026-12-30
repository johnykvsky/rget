//! GUI logic that needs no window: filtering, selection, small helpers. Unit-tested.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use rget_core::ipc::Skipped;
use rget_core::model::{Download, Id, State};

/// Bigger files dropped on the window are not lists of links.
const MAX_TEXT: u64 = 8 * 1024 * 1024;

/// The status list on the left.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum Filter {
    #[default]
    All,
    Active,
    Queued,
    Paused,
    Done,
    Failed,
}

impl Filter {
    pub const ALL: [Filter; 6] = [
        Filter::All,
        Filter::Active,
        Filter::Queued,
        Filter::Paused,
        Filter::Done,
        Filter::Failed,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Filter::All => "All",
            Filter::Active => "Active",
            Filter::Queued => "Queued",
            Filter::Paused => "Paused",
            Filter::Done => "Finished",
            Filter::Failed => "Failed",
        }
    }

    pub fn matches(self, d: &Download) -> bool {
        match self {
            Filter::All => true,
            Filter::Active => d.state == State::Running,
            Filter::Queued => d.state == State::Queued,
            Filter::Paused => d.state == State::Paused,
            Filter::Done => d.state == State::Done,
            Filter::Failed => d.state == State::Failed,
        }
    }

    pub fn count(self, downloads: &[Download]) -> usize {
        downloads.iter().filter(|d| self.matches(d)).count()
    }
}

/// Multi-selection with click, Ctrl+click, Shift+click and the arrow keys, like a file manager.
#[derive(Debug, Default)]
pub struct Selection {
    ids: BTreeSet<Id>,
    /// Where a Shift range starts.
    anchor: Option<Id>,
    /// The row used last: the arrow keys go on from here.
    cursor: Option<Id>,
}

impl Selection {
    /// `visible`: the ids in display order (for Shift ranges).
    pub fn click(&mut self, id: Id, ctrl: bool, shift: bool, visible: &[Id]) {
        self.cursor = Some(id);
        if shift && let Some(anchor) = self.anchor {
            let pos = |x: Id| visible.iter().position(|&v| v == x);
            if let (Some(a), Some(b)) = (pos(anchor), pos(id)) {
                if !ctrl {
                    self.ids.clear();
                }
                self.ids.extend(&visible[a.min(b)..=a.max(b)]);
                return;
            }
        }
        if ctrl {
            if !self.ids.remove(&id) {
                self.ids.insert(id);
            }
        } else {
            self.ids.clear();
            self.ids.insert(id);
        }
        self.anchor = Some(id);
    }

    /// Right-click: keep a multi-selection that includes the row, else select just it.
    pub fn right_click(&mut self, id: Id) {
        if !self.ids.contains(&id) {
            self.ids.clear();
            self.ids.insert(id);
            self.anchor = Some(id);
            self.cursor = Some(id);
        }
    }

    /// Up or Down: selects the next row, or with Shift the range up to it.
    /// Returns its position in `visible`, to scroll there.
    pub fn step(&mut self, down: bool, shift: bool, visible: &[Id]) -> Option<usize> {
        let last = visible.len().checked_sub(1)?;
        let pos = |x: Id| visible.iter().position(|&v| v == x);
        let to = match self.cursor.and_then(pos) {
            Some(p) if down => (p + 1).min(last),
            Some(p) => p.saturating_sub(1),
            None if down => 0,
            None => last,
        };
        let from = self.anchor.and_then(pos).filter(|_| shift).unwrap_or(to);
        self.ids.clear();
        self.ids.extend(&visible[from.min(to)..=from.max(to)]);
        self.anchor = Some(visible[from]);
        self.cursor = Some(visible[to]);
        Some(to)
    }

    pub fn select_all(&mut self, visible: &[Id]) {
        self.ids = visible.iter().copied().collect();
    }

    pub fn clear(&mut self) {
        *self = Selection::default();
    }

    /// Forgets ids that are no longer shown (removed, or filtered out).
    pub fn retain_visible(&mut self, visible: &[Id]) {
        self.ids.retain(|id| visible.contains(id));
        if self.anchor.is_some_and(|a| !visible.contains(&a)) {
            self.anchor = None;
        }
        if self.cursor.is_some_and(|c| !visible.contains(&c)) {
            self.cursor = None;
        }
    }

    pub fn contains(&self, id: Id) -> bool {
        self.ids.contains(&id)
    }

    pub fn ids(&self) -> Vec<Id> {
        self.ids.iter().copied().collect()
    }

    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    /// The one selected id, if exactly one is selected.
    pub fn single(&self) -> Option<Id> {
        (self.ids.len() == 1).then(|| *self.ids.first().expect("one id"))
    }
}

/// `~/x` → `$HOME/x`; relative paths are not accepted.
pub fn expand_folder(s: &str) -> Result<PathBuf, String> {
    let s = s.trim();
    let path = match s.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            let home = std::env::var_os("HOME").ok_or("HOME is not set")?;
            PathBuf::from(home).join(rest.trim_start_matches('/'))
        }
        _ => PathBuf::from(s),
    };
    if s.is_empty() {
        return Err("choose a folder".into());
    }
    if !path.is_absolute() {
        return Err("the folder must be a full path, like /home/you/Downloads".into());
    }
    Ok(path)
}

/// Reads a text file dropped on the window, refusing big ones and things that are not files.
pub fn read_dropped(path: &Path) -> Result<String, String> {
    let fail = |e: std::io::Error| format!("Could not read {}: {e}", path.display());
    let meta = std::fs::metadata(path).map_err(fail)?;
    if !meta.is_file() {
        return Err(format!("{} is not a file", path.display()));
    }
    if meta.len() > MAX_TEXT {
        return Err(format!("{} is too big for a list of links", path.display()));
    }
    let bytes = std::fs::read(path).map_err(fail)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// One line for the status bar about an add.
pub fn added_message(added: usize, skipped: &[Skipped]) -> String {
    let mut parts = Vec::new();
    match added {
        0 => {}
        1 => parts.push("Added 1 download".to_string()),
        n => parts.push(format!("Added {n} downloads")),
    }
    match skipped {
        [] => {}
        [s] => parts.push(format!("Skipped {}: {}", s.url, s.reason)),
        [s, ..] => parts.push(format!(
            "Skipped {}, e.g. {}: {}",
            skipped.len(),
            s.url,
            s.reason
        )),
    }
    parts.join(" · ")
}

/// Parses "Name: value" lines (blank lines ignored).
pub fn parse_headers(text: &str) -> Result<Vec<(String, String)>, String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(|l| match l.split_once(':') {
            Some((k, v)) if !k.trim().is_empty() => {
                Ok((k.trim().to_string(), v.trim().to_string()))
            }
            _ => Err(format!("bad header {l:?}: use Name: value")),
        })
        .collect()
}

/// The text shown in the window title: overall progress while something runs.
pub fn title(downloads: &[Download]) -> String {
    let running: Vec<&Download> = downloads
        .iter()
        .filter(|d| d.state == State::Running)
        .collect();
    if running.is_empty() {
        return "rget".into();
    }
    let speed: u64 = running.iter().map(|d| d.speed).sum();
    let (done, total) = running
        .iter()
        .filter_map(|d| d.total.map(|t| (d.downloaded, t)))
        .fold((0u64, 0u64), |(a, b), (d, t)| (a + d, b + t));
    let pct = (done * 100)
        .checked_div(total)
        .map(|p| format!("{p}% · "))
        .unwrap_or_default();
    format!("rget — {pct}{}/s", crate::fmt::human(speed))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dl(id: Id, state: State) -> Download {
        Download {
            id,
            url: format!("http://x/{id}"),
            dir: "/dl".into(),
            file_name: None,
            options: Default::default(),
            state,
            downloaded: 50,
            total: Some(100),
            error: None,
            sha256: None,
            added_at: 0,
            finished_at: None,
            received: 0,
            active_ms: 0,
            speed: 1024,
            connections: 0,
            retries: 0,
            note: None,
        }
    }

    #[test]
    fn filters() {
        let l = [
            dl(1, State::Running),
            dl(2, State::Done),
            dl(3, State::Done),
            dl(4, State::Failed),
        ];
        assert_eq!(Filter::All.count(&l), 4);
        assert_eq!(Filter::Active.count(&l), 1);
        assert_eq!(Filter::Done.count(&l), 2);
        assert_eq!(Filter::Queued.count(&l), 0);
    }

    #[test]
    fn selection_like_a_file_manager() {
        let visible = [10, 11, 12, 13, 14];
        let mut s = Selection::default();
        s.click(11, false, false, &visible);
        s.click(13, false, true, &visible); // shift: range
        assert_eq!(s.ids(), [11, 12, 13]);
        s.click(10, true, false, &visible); // ctrl: add
        assert_eq!(s.ids(), [10, 11, 12, 13]);
        s.click(12, true, false, &visible); // ctrl: toggle off
        assert_eq!(s.ids(), [10, 11, 13]);
        s.click(14, false, false, &visible); // plain: only this
        assert_eq!(s.single(), Some(14));
        s.right_click(14);
        assert_eq!(s.ids(), [14]);
        s.select_all(&visible);
        s.right_click(12); // inside the selection: keep it
        assert_eq!(s.ids().len(), 5);
        s.retain_visible(&[10, 12]);
        assert_eq!(s.ids(), [10, 12]);
    }

    #[test]
    fn selection_with_the_arrow_keys() {
        let visible = [14, 13, 12, 11, 10]; // not in the order of the ids
        let mut s = Selection::default();
        assert_eq!(s.step(true, false, &[]), None);
        assert_eq!(s.step(true, false, &visible), Some(0));
        s.click(12, false, false, &visible);
        assert_eq!(s.step(true, true, &visible), Some(3));
        assert_eq!(s.step(true, true, &visible), Some(4));
        assert_eq!(s.step(true, true, &visible), Some(4)); // the end
        assert_eq!(s.ids(), [10, 11, 12]);
        for _ in 0..3 {
            s.step(false, true, &visible); // back, and past the start of the range
        }
        assert_eq!(s.ids(), [12, 13]);
        assert_eq!(s.step(false, false, &visible), Some(0)); // no Shift: only this
        assert_eq!(s.ids(), [14]);
        s.click(12, false, true, &visible);
        s.step(true, true, &visible); // goes on from a Shift+click
        assert_eq!(s.ids(), [11, 12, 13, 14]);
        s.retain_visible(&[14, 13]);
        assert_eq!(s.step(false, false, &[14, 13]), Some(1)); // its row is gone
    }

    #[test]
    fn folders_and_headers() {
        assert!(expand_folder("~/Downloads").unwrap().ends_with("Downloads"));
        assert!(expand_folder("~").unwrap().is_absolute());
        assert_eq!(expand_folder("/data").unwrap(), PathBuf::from("/data"));
        assert!(expand_folder("relative").is_err());
        assert!(expand_folder("  ").is_err());
        assert_eq!(
            parse_headers("A: 1\n\n B :2 ").unwrap(),
            [("A".into(), "1".into()), ("B".into(), "2".into())]
        );
        assert!(parse_headers("nocolon").is_err());
    }

    #[test]
    fn dropped_files() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("links.txt");
        std::fs::write(&p, "http://x/a").unwrap();
        assert_eq!(read_dropped(&p).unwrap(), "http://x/a");
        assert!(read_dropped(dir.path()).is_err());
        let big = std::fs::File::create(&p).unwrap();
        big.set_len(MAX_TEXT + 1).unwrap();
        assert!(read_dropped(&p).unwrap_err().contains("too big"));
    }

    #[test]
    fn add_messages() {
        let skip = |u: &str| Skipped {
            url: u.into(),
            reason: "already in the list as #1".into(),
        };
        assert_eq!(added_message(1, &[]), "Added 1 download");
        assert_eq!(
            added_message(2, &[skip("http://x/a")]),
            "Added 2 downloads · Skipped http://x/a: already in the list as #1"
        );
        assert!(added_message(0, &[skip("a"), skip("b")]).starts_with("Skipped 2, e.g. a:"));
    }

    #[test]
    fn window_title() {
        assert_eq!(title(&[dl(1, State::Done)]), "rget");
        assert_eq!(
            title(&[dl(1, State::Running), dl(2, State::Running)]),
            "rget — 50% · 2.0 KiB/s"
        );
    }
}
