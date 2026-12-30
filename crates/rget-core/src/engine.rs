//! The download engine: one download, resumable, over one or more connections.
//!
//! Structure:
//! - [`download`] runs the outer loop: [`open`] finds or creates local state (probing the
//!   server when needed), then [`transfer`] moves the bytes, then [`finish`] verifies and
//!   renames. Restarts (remote file changed) go round the loop again.
//! - [`transfer`] is a coordinator. It spawns workers, saves progress about once a second,
//!   and handles worker failures with backoff.
//! - Each worker owns one segment at a time. A worker that runs out of work splits the
//!   largest remaining segment in half and takes the second half, so a slow connection
//!   near the end does not hold up the whole download.

use std::fs::{File, OpenOptions, TryLockError};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use reqwest::header::{self, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, StatusCode, Url};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::checksum::{self, Checksum};
use crate::control::{Control, Segment};
use crate::error::Error;
use crate::filename;

/// Received data is buffered and written in blocks of this size.
const WRITE_BLOCK: usize = 512 * 1024;
/// Longest `Retry-After` we are willing to honour.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(600);
/// How often the coordinator publishes progress.
const TICK: Duration = Duration::from_millis(100);
/// A connection that delivered at least this much before it broke was working: it reconnects
/// at once instead of waiting. One cut sooner counts as a failure and waits (backoff), so a
/// server that drops every connection straight away is not hammered.
const RECONNECT_AFTER: u64 = 64 * 1024;
/// How long to wait for a partial file that is in use. A download that was just stopped may
/// need a moment to let go; one that is still running keeps it for longer than this.
const LOCK_WAIT: Duration = Duration::from_millis(500);

/// What to download and how.
#[derive(Debug, Clone)]
pub struct Request {
    pub url: String,
    /// Destination folder (created if missing).
    pub dir: PathBuf,
    /// Filename to use. `None`: take it from the server (Content-Disposition) or the URL.
    pub file_name: Option<String>,
    pub referer: Option<String>,
    pub user_agent: Option<String>,
    /// Raw `Cookie` header value, e.g. `a=1; b=2`.
    pub cookie: Option<String>,
    /// Extra request headers.
    pub headers: Vec<(String, String)>,
    /// Expected checksum, verified when the download completes.
    pub checksum: Option<Checksum>,
    /// Maximum parallel connections for this file.
    pub connections: u32,
    /// A segment is only split if both halves would be at least this big.
    pub min_segment: u64,
    pub retry: RetryPolicy,
    /// Restart a connection if no data arrives for this long.
    pub stall_timeout: Duration,
    /// How often progress is made durable (data fsync + control file).
    pub save_interval: Duration,
}

impl Request {
    pub fn new(url: impl Into<String>, dir: impl Into<PathBuf>) -> Self {
        Request {
            url: url.into(),
            dir: dir.into(),
            file_name: None,
            referer: None,
            user_agent: None,
            cookie: None,
            headers: Vec::new(),
            checksum: None,
            connections: 4,
            min_segment: 2 * 1024 * 1024,
            retry: RetryPolicy::default(),
            stall_timeout: Duration::from_secs(60),
            save_interval: Duration::from_secs(1),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    /// Consecutive failures allowed. The count resets whenever data arrives.
    pub max_retries: u32,
    /// First delay; doubles after each failure up to `max_delay`.
    pub base_delay: Duration,
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        RetryPolicy {
            max_retries: 10,
            base_delay: Duration::from_secs(2),
            max_delay: Duration::from_secs(60),
        }
    }
}

impl RetryPolicy {
    fn delay(&self, failures: u32) -> Duration {
        let factor = 1u32
            .checked_shl(failures.saturating_sub(1))
            .unwrap_or(u32::MAX);
        self.base_delay.saturating_mul(factor).min(self.max_delay)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Connecting,
    Downloading,
    /// Waiting before the next retry.
    Retrying,
    /// Hashing / finalizing the file.
    Verifying,
    Done,
}

/// Live state of a download, published through a `watch` channel.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Progress {
    pub phase: Phase,
    pub file_name: Option<String>,
    pub downloaded: u64,
    pub total: Option<u64>,
    /// Open connections right now.
    pub connections: u32,
    /// Retries so far (including ones after which the download carried on).
    pub retries: u32,
    /// Most recent retryable error.
    pub last_error: Option<String>,
    /// Bytes received by this run: without what earlier ones left on disk. Updated whenever
    /// a transfer ends, not while it runs.
    pub received: u64,
    /// When the last byte was in: checking and renaming the file come after that.
    pub received_at: Option<Instant>,
}

#[derive(Debug, Clone)]
pub struct Finished {
    pub path: PathBuf,
    pub size: u64,
    /// The checksum the file was verified against, if one was given. Without one the file
    /// is not read again after downloading.
    pub verified: Option<Checksum>,
}

/// A client with sensible defaults for downloading.
pub fn client() -> Result<Client, Error> {
    Client::builder()
        // Over HTTP/2 all requests to a server share one TCP connection, so "several
        // connections" would be a single one, with a single connection's speed.
        .http1_only()
        .connect_timeout(Duration::from_secs(30))
        .tcp_keepalive(Duration::from_secs(30))
        .user_agent(concat!("rget/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(Error::from_reqwest)
}

/// Downloads `req.url` into `req.dir`, resuming earlier progress when possible.
///
/// On `Err(Error::Cancelled)` (or any other error) the progress made so far is saved,
/// and calling `download` again with the same request resumes it.
pub async fn download(
    client: &Client,
    req: &Request,
    progress: &watch::Sender<Progress>,
    cancel: &CancellationToken,
) -> Result<Finished, Error> {
    let url = Url::parse(&req.url).map_err(|e| Error::Invalid(format!("{}: {e}", req.url)))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(Error::Invalid(format!(
            "unsupported scheme {:?}",
            url.scheme()
        )));
    }
    std::fs::create_dir_all(&req.dir)?;

    let mut state = match &req.file_name {
        Some(name) => Active::find(&req.dir, &filename::sanitize(name), &req.url).await?,
        None => None,
    };
    if let Some(s) = &state {
        publish(progress, s);
    }

    let mut failures = 0u32;
    // The furthest any attempt got. Only getting further counts as progress: a server that
    // cannot resume and always breaks off at the same place must not be retried forever.
    let mut best = 0u64;
    let mut stability = Stability::default();
    loop {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        progress.send_modify(|p| p.phase = Phase::Connecting);

        let err = match open(client, req, &url, &mut state, progress, cancel).await {
            Ok(Opened::Complete) => break,
            Ok(Opened::Again) => continue,
            Ok(Opened::Ready(first)) => {
                let s = state.as_mut().expect("open() leaves state behind");
                match transfer(
                    client,
                    req,
                    &url,
                    s,
                    first,
                    &mut stability,
                    progress,
                    cancel,
                )
                .await
                {
                    Ok(()) => break,
                    Err(End::Fail(e)) => return Err(e),
                    Err(End::Restart(e)) => e,
                }
            }
            Err(e) => e,
        };
        if !err.is_retryable() {
            return Err(err);
        }
        let reached = state.as_ref().map_or(0, |s| s.ctrl.downloaded());
        if reached > best {
            best = reached;
            failures = 0;
        }
        failures += 1;
        if failures > req.retry.max_retries {
            return Err(err);
        }
        let delay = err
            .retry_after()
            .map_or_else(|| req.retry.delay(failures), |d| d.min(MAX_RETRY_AFTER));
        tracing::debug!(error = %err, ?delay, failures, "retrying");
        progress.send_modify(|p| {
            p.phase = Phase::Retrying;
            p.connections = 0;
            p.retries += 1;
            p.last_error = Some(err.to_string());
        });
        tokio::select! {
            _ = cancel.cancelled() => return Err(Error::Cancelled),
            _ = tokio::time::sleep(delay) => {}
        }
    }

    finish(state.expect("completed download has state"), req, progress).await
}

// ------------------------------------------------------------------ local state

/// Whether the server gives the same answer (validator) every time.
#[derive(Default)]
struct Stability {
    /// How often the remote file seemed to change.
    changes: u32,
    /// It answers differently each time, e.g. several machines behind one name with their own
    /// ETags. Pieces from different answers cannot be combined: use one connection.
    single: bool,
}

/// A download that has a `.part` file and a control file on disk. The `.part` file is locked
/// while this exists, so no other download (or rget process) can write to it.
struct Active {
    dir: PathBuf,
    name: String,
    file: Arc<File>,
    ctrl: Control,
}

/// Locks a partial file. False if another download is using it.
fn try_lock(file: &File) -> bool {
    match file.try_lock() {
        Ok(()) => true,
        Err(TryLockError::WouldBlock) => false,
        Err(TryLockError::Error(e)) => {
            // Some network filesystems have no locks; downloading must still work there.
            tracing::debug!("cannot lock the partial file: {e}");
            true
        }
    }
}

/// Is `file` still what `path` names? (It may have been renamed or deleted since.)
fn is_same_file(file: &File, path: &Path) -> bool {
    match (file.metadata(), std::fs::metadata(path)) {
        (Ok(a), Ok(b)) => (a.dev(), a.ino()) == (b.dev(), b.ino()),
        _ => false,
    }
}

/// Reserves the disk space, so that a full disk shows at the start and not hours later.
fn allocate(file: &File, size: u64) -> std::io::Result<()> {
    use rustix::fs::{FallocateFlags, fallocate};
    use rustix::io::Errno;
    if size == 0 {
        return Ok(());
    }
    match fallocate(file, FallocateFlags::empty(), 0, size) {
        Ok(()) => Ok(()),
        // Not every filesystem can do this.
        Err(Errno::OPNOTSUPP | Errno::NOSYS | Errno::INVAL) => file.set_len(size),
        Err(e) => Err(e.into()),
    }
}

/// What [`delete_partial`] did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PartialFiles {
    Deleted,
    /// There were none.
    Missing,
    /// Left alone, and why.
    Kept(&'static str),
}

/// Deletes the partial data saved under `name`, unless it belongs to another URL or is in use.
pub(crate) fn delete_partial(dir: &Path, name: &str, url: &str) -> std::io::Result<PartialFiles> {
    let part = filename::part_path(dir, name);
    let ctrl_path = filename::control_path(dir, name);
    match Control::load(&ctrl_path)? {
        Some(c) if c.url != url => {
            return Ok(PartialFiles::Kept("it belongs to another download"));
        }
        Some(_) => {}
        // An unreadable control file: nobody can resume this data, so it can go.
        None if ctrl_path.exists() => {}
        // Other programs use the name `.part` too.
        None if part.exists() => {
            return Ok(PartialFiles::Kept(
                "its control file is missing, so it may not be ours",
            ));
        }
        None => return Ok(PartialFiles::Missing),
    }
    // Open for writing: NFS refuses to lock a file that is only open for reading.
    match OpenOptions::new().read(true).write(true).open(&part) {
        Ok(file) => {
            if !try_lock(&file) || !is_same_file(&file, &part) {
                return Ok(PartialFiles::Kept("it is in use"));
            }
            std::fs::remove_file(&part)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    std::fs::remove_file(&ctrl_path)?;
    Ok(PartialFiles::Deleted)
}

impl Active {
    /// Looks for earlier progress for `url` saved under `name` or one of its `name (N)` variants.
    /// Skips progress that another download is working on.
    async fn find(dir: &Path, name: &str, url: &str) -> Result<Option<Active>, Error> {
        for candidate in filename::candidates(name) {
            let part = filename::part_path(dir, &candidate);
            let ctrl_path = filename::control_path(dir, &candidate);
            if !part.exists() && !ctrl_path.exists() {
                if filename::is_taken(&dir.join(&candidate)) {
                    continue; // another file has this name, so ours got the next one
                }
                return Ok(None); // end of the taken names
            }
            if Control::load(&ctrl_path)?.is_none_or(|c| c.url != url) || !part.exists() {
                continue;
            }
            let file = OpenOptions::new().read(true).write(true).open(&part)?;
            let deadline = Instant::now() + LOCK_WAIT;
            let mut locked = try_lock(&file);
            while !locked && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(20)).await;
                locked = try_lock(&file);
            }
            // While we waited, its owner may have finished (renaming it) or moved on.
            if !locked || !is_same_file(&file, &part) {
                continue;
            }
            let Some(mut ctrl) = Control::load(&ctrl_path)?.filter(|c| c.url == url) else {
                continue;
            };
            let len = file.metadata()?.len();
            let claimed_end = ctrl
                .segments
                .iter()
                .map(|s| s.start + s.done)
                .max()
                .unwrap_or(0);
            if len < claimed_end {
                // The data file is shorter than the control file claims: trust neither.
                let (total, etag, lm, resumable) = (
                    ctrl.total,
                    ctrl.etag.clone(),
                    ctrl.last_modified.clone(),
                    ctrl.resumable,
                );
                ctrl.reset(total, etag, lm, resumable);
            }
            return Ok(Some(Active {
                dir: dir.to_path_buf(),
                name: candidate,
                file: Arc::new(file),
                ctrl,
            }));
        }
        unreachable!("candidates are endless")
    }

    fn create(dir: &Path, name: String, ctrl: Control) -> Result<Active, Error> {
        let part = filename::part_path(dir, &name);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&part)?;
        // Lock before the control file exists: without one, nobody else touches the data.
        try_lock(&file);
        let prepared = allocate(&file, ctrl.total.unwrap_or(0))
            .and_then(|()| ctrl.save(&filename::control_path(dir, &name)));
        if let Err(e) = prepared {
            let _ = std::fs::remove_file(&part);
            return Err(e.into());
        }
        Ok(Active {
            dir: dir.to_path_buf(),
            name,
            file: Arc::new(file),
            ctrl,
        })
    }

    fn is_complete(&self) -> bool {
        self.ctrl.total.is_some_and(|t| self.ctrl.downloaded() == t)
    }

    fn control_path(&self) -> PathBuf {
        filename::control_path(&self.dir, &self.name)
    }

    async fn persist(&self) -> Result<(), Error> {
        persist(self.file.clone(), self.ctrl.clone(), self.control_path()).await
    }

    /// Throws away all progress, e.g. because the remote file changed.
    async fn reset(
        &mut self,
        total: Option<u64>,
        etag: Option<String>,
        lm: Option<String>,
        resumable: bool,
    ) -> Result<(), Error> {
        tracing::debug!(name = %self.name, "restarting from zero");
        self.ctrl
            .reset(total, etag, lm, resumable && total.is_some());
        self.file.set_len(0)?;
        allocate(&self.file, total.unwrap_or(0))?;
        self.persist().await
    }
}

/// Makes progress durable: data first, then the control file (snapshot taken *before* the sync).
async fn persist(file: Arc<File>, ctrl: Control, path: PathBuf) -> Result<(), Error> {
    tokio::task::spawn_blocking(move || {
        file.sync_data()?;
        ctrl.save(&path)
    })
    .await
    .expect("persist task panicked")?;
    Ok(())
}

fn publish(progress: &watch::Sender<Progress>, s: &Active) {
    progress.send_modify(|p| {
        p.file_name = Some(s.name.clone());
        p.downloaded = s.ctrl.downloaded();
        p.total = s.ctrl.total;
    });
}

// ------------------------------------------------------------------ open / probe

enum Opened {
    /// All bytes are on disk already.
    Complete,
    /// Found earlier progress under the server's filename: go round again to resume it.
    Again,
    /// Ready to transfer. `Some(response)`: the first response, streaming from byte 0.
    Ready(Option<reqwest::Response>),
}

/// Prepares local state. Resumable state needs no request; otherwise asks the server from byte 0.
async fn open(
    client: &Client,
    req: &Request,
    url: &Url,
    state: &mut Option<Active>,
    progress: &watch::Sender<Progress>,
    cancel: &CancellationToken,
) -> Result<Opened, Error> {
    if let Some(s) = state.as_mut() {
        if s.is_complete() {
            let wanted = req.checksum.as_ref().map(|c| c.to_string());
            if wanted.is_none() || s.ctrl.failed_checksum != wanted {
                return Ok(Opened::Complete);
            }
            // This very data failed this very check before: get it again.
            s.ctrl.resumable = false;
        }
        if s.ctrl.resumable && s.ctrl.total.is_some() {
            return Ok(Opened::Ready(None));
        }
        if s.ctrl.downloaded() > 0 {
            // Partial data we cannot continue: start over.
            let (total, etag, lm) = (
                s.ctrl.total,
                s.ctrl.etag.clone(),
                s.ctrl.last_modified.clone(),
            );
            s.reset(total, etag, lm, false).await?;
            publish(progress, s);
        }
    }

    let get = || {
        client
            .get(url.clone())
            .header(header::ACCEPT_ENCODING, "identity")
    };
    let ranged = get()
        .header(header::RANGE, "bytes=0-")
        .headers(request_headers(req)?);
    let mut resp = send(ranged, req.stall_timeout, cancel).await?;
    if resp.status() == StatusCode::RANGE_NOT_SATISFIABLE {
        // An empty file has no byte 0 to start from. Ask without a range.
        let plain = get().headers(request_headers(req)?);
        resp = send(plain, req.stall_timeout, cancel).await?;
    }
    let headers = resp.headers();
    let (etag, last_modified) = (
        header_string(headers, header::ETAG),
        header_string(headers, header::LAST_MODIFIED),
    );

    let (total, resumable) = match resp.status() {
        StatusCode::PARTIAL_CONTENT => {
            let (start, total) = parse_content_range(headers).ok_or_else(|| {
                Error::BadResponse("206 response without a valid Content-Range".into())
            })?;
            if start != 0 {
                return Err(Error::BadResponse(format!(
                    "asked for bytes from 0, server sent from {start}"
                )));
            }
            (total, true)
        }
        // 200 to a range request: the server ignores ranges, unless it says otherwise.
        StatusCode::OK => (resp.content_length(), accepts_ranges(headers)),
        s => return Err(status_error(s, headers)),
    };

    match state.as_mut() {
        Some(s) => s.reset(total, etag, last_modified, resumable).await?,
        None => {
            if start_new(
                req,
                url,
                &resp,
                state,
                total,
                etag,
                last_modified,
                resumable,
            )
            .await?
            {
                return Ok(Opened::Again);
            }
        }
    }
    let s = state.as_ref().expect("state exists");
    publish(progress, s);
    if s.is_complete() {
        return Ok(Opened::Complete); // an empty file: nothing to transfer
    }
    Ok(Opened::Ready(Some(resp)))
}

/// Creates local state for the first response of a new download.
/// Returns true if earlier progress for this download was found instead (resume it).
#[allow(clippy::too_many_arguments)]
async fn start_new(
    req: &Request,
    url: &Url,
    resp: &reqwest::Response,
    state: &mut Option<Active>,
    total: Option<u64>,
    etag: Option<String>,
    last_modified: Option<String>,
    resumable: bool,
) -> Result<bool, Error> {
    let name = req
        .file_name
        .as_deref()
        .map(filename::sanitize)
        .or_else(|| {
            resp.headers()
                .get(header::CONTENT_DISPOSITION)
                .map(|v| filename::decode_header(v.as_bytes()))
                .and_then(|v| filename::from_content_disposition(&v))
        })
        .or_else(|| filename::from_url(resp.url()))
        .or_else(|| filename::from_url(url))
        .unwrap_or_else(|| "index.html".to_string());

    // An earlier run may have started this download before the name was known to it.
    if req.file_name.is_none()
        && let Some(mut existing) = Active::find(&req.dir, &name, &req.url).await?
    {
        let resume = existing.ctrl.resumable
            && existing.ctrl.total.is_some()
            && existing.ctrl.downloaded() > 0;
        if !resume {
            existing
                .reset(total, etag, last_modified, resumable)
                .await?;
        }
        *state = Some(existing);
        return Ok(resume);
    }

    let name = filename::unique_name(&req.dir, &name);
    let ctrl = Control::new(
        &req.url,
        total,
        etag,
        last_modified,
        resumable && total.is_some(),
    );
    *state = Some(Active::create(&req.dir, name, ctrl)?);
    Ok(false)
}

// ------------------------------------------------------------------ transfer (coordinator)

/// How a transfer that did not complete ended.
enum End {
    /// Give up and report this error.
    Fail(Error),
    /// Local progress was discarded (e.g. the remote file changed); open again.
    Restart(Error),
}

/// Segment table shared by the coordinator and its workers.
struct Shared {
    ctrl: Control,
    /// Per segment: absolute position up to which a worker has taken bytes
    /// (written or still in its buffer). Splits happen only beyond this point.
    claimed: Vec<u64>,
    owned: Vec<bool>,
    received: u64,
    min_segment: u64,
    /// The new connection still waiting for its first response. Until that is accepted, or
    /// the coordinator has dealt with the failure, no further connection is opened. So we
    /// ramp up gradually and find a server's limit without a burst of refused requests.
    pending: Option<tokio::task::Id>,
    /// Immediate reconnects made by workers since the coordinator last looked, and the
    /// error behind the latest one (for the progress report).
    reconnects: u32,
    reconnect_error: Option<String>,
}

impl Shared {
    fn new(ctrl: Control, min_segment: u64) -> Self {
        let claimed = ctrl.segments.iter().map(|s| s.start + s.done).collect();
        let owned = vec![false; ctrl.segments.len()];
        Shared {
            ctrl,
            claimed,
            owned,
            received: 0,
            min_segment: min_segment.max(1),
            pending: None,
            reconnects: 0,
            reconnect_error: None,
        }
    }

    fn remaining(&self, i: usize) -> u64 {
        let seg = &self.ctrl.segments[i];
        seg.end.map_or(u64::MAX, |end| end - self.claimed[i])
    }

    /// Bytes received, including those still in worker buffers (for display).
    fn received_bytes(&self) -> u64 {
        self.ctrl
            .segments
            .iter()
            .zip(&self.claimed)
            .map(|(s, &c)| c - s.start)
            .sum()
    }

    fn is_complete(&self) -> bool {
        self.ctrl
            .segments
            .iter()
            .all(|s| s.end.is_some_and(|end| s.start + s.done == end))
    }

    /// Gives a worker a segment: an unowned one with work left, or the second half of
    /// the biggest one in progress (if `split` and it is big enough).
    fn pick(&mut self, split: bool) -> Option<usize> {
        if let Some(i) = (0..self.owned.len()).find(|&i| !self.owned[i] && self.remaining(i) > 0) {
            self.owned[i] = true;
            return Some(i);
        }
        if !split {
            return None;
        }
        let (i, rem) = (0..self.owned.len())
            .filter(|&i| self.owned[i])
            .map(|i| (i, self.remaining(i)))
            .max_by_key(|&(_, r)| r)?;
        if rem == u64::MAX || rem < 2 * self.min_segment {
            return None;
        }
        let mid = self.claimed[i] + rem / 2;
        tracing::debug!(segment = i, at = mid, remaining = rem, "split");
        let end = self.ctrl.segments[i].end.replace(mid);
        self.ctrl.segments.push(Segment {
            start: mid,
            end,
            done: 0,
        });
        self.claimed.push(mid);
        self.owned.push(true);
        Some(self.owned.len() - 1)
    }

    fn release(&mut self, i: usize) {
        self.owned[i] = false;
        let seg = &self.ctrl.segments[i];
        self.claimed[i] = seg.start + seg.done;
    }
}

/// Runs workers until every segment is complete.
#[allow(clippy::too_many_arguments)]
async fn transfer(
    client: &Client,
    req: &Request,
    url: &Url,
    s: &mut Active,
    first: Option<reqwest::Response>,
    stability: &mut Stability,
    progress: &watch::Sender<Progress>,
    cancel: &CancellationToken,
) -> Result<(), End> {
    let resumable = s.ctrl.resumable && s.ctrl.total.is_some();
    // Started from a response we got just now, not from progress made some time ago.
    let fresh = first.is_some();
    let mut target = if resumable && !stability.single {
        req.connections.max(1) as usize
    } else {
        1
    };
    let shared = Arc::new(Mutex::new(Shared::new(s.ctrl.clone(), req.min_segment)));
    let ctx = Arc::new(Ctx {
        client: client.clone(),
        req: req.clone(),
        url: url.clone(),
        file: s.file.clone(),
        shared: shared.clone(),
        resumable,
        validator: s
            .ctrl
            .etag
            .clone()
            .filter(|e| !e.starts_with("W/"))
            .or_else(|| s.ctrl.last_modified.clone()),
        etag: s.ctrl.etag.clone(),
        last_modified: s.ctrl.last_modified.clone(),
    });
    let control_path = s.control_path();
    let workers_cancel = cancel.child_token();
    let mut workers = JoinSet::new();

    if let Some(resp) = first {
        // The probe response streams segment 0 from byte 0.
        let seg = lock(&shared)
            .pick(false)
            .expect("fresh download has a segment");
        workers.spawn(worker(
            ctx.clone(),
            seg,
            Some(resp),
            false,
            workers_cancel.clone(),
        ));
    }

    let mut failures = 0u32;
    let mut received_at_failure = 0u64;
    // The server answered 403 to a connection while others were working: its connection limit.
    let mut limited = false;
    // Bytes received when a connection was last refused with no other one working.
    let mut refused_alone_at = None;
    let mut retry_at = Instant::now();
    let mut last_save = Instant::now();
    let mut tick = tokio::time::interval(TICK);

    let outcome: Result<(), WorkerError> = loop {
        // Open one more connection, unless another new one is still waiting for its response.
        if resumable && Instant::now() >= retry_at && workers.len() < target {
            let mut sh = lock(&shared);
            if sh.pending.is_none()
                && let Some(seg) = sh.pick(true)
            {
                let task =
                    workers.spawn(worker(ctx.clone(), seg, None, true, workers_cancel.clone()));
                sh.pending = Some(task.id());
            }
        }
        if workers.is_empty() {
            if lock(&shared).is_complete() {
                break Ok(());
            }
            if !resumable {
                // The single stream ended without finishing: only a fresh start can help.
                break Err(WorkerError::Retry(Error::BadResponse(
                    "transfer ended early".into(),
                )));
            }
        }
        report_reconnects(&shared, progress);
        let downloaded = lock(&shared).received_bytes();
        let conns = workers.len() as u32;
        progress.send_if_modified(|p| {
            let phase = if conns > 0 {
                Phase::Downloading
            } else {
                Phase::Retrying
            };
            let changed = (p.downloaded, p.connections, p.phase) != (downloaded, conns, phase);
            (p.downloaded, p.connections, p.phase) = (downloaded, conns, phase);
            changed
        });

        tokio::select! {
            Some(joined) = workers.join_next_with_id(), if !workers.is_empty() => {
                let (id, ended) = joined.expect("download worker panicked");
                lock(&shared).pending.take_if(|p| *p == id);
                match ended {
                    Ok(()) | Err(WorkerError::Cancelled) => {}
                    Err(err @ (WorkerError::Retry(_) | WorkerError::Refused(_))) if resumable => {
                        let refused = matches!(err, WorkerError::Refused(_));
                        let (WorkerError::Retry(e) | WorkerError::Refused(e)) = err else { unreachable!() };
                        let received = lock(&shared).received;
                        let is_final = match e {
                            // Maybe how the server says "too many connections".
                            Error::Http(403) if !workers.is_empty() => {
                                limited = true;
                                false
                            }
                            // It may not have noticed yet that the others are gone: try once
                            // more. Refused again without any data between: no access (any more).
                            Error::Http(403) if limited => {
                                refused_alone_at.replace(received) == Some(received)
                            }
                            Error::Http(_) => true,
                            _ => false,
                        };
                        if is_final {
                            break Err(WorkerError::Fatal(e));
                        }
                        if received > received_at_failure {
                            failures = 0;
                        }
                        received_at_failure = received;
                        // Several connections often fail together: count that as one failure.
                        if Instant::now() >= retry_at {
                            failures += 1;
                        }
                        if refused && !workers.is_empty() {
                            // Refused while others work: the server limits connections.
                            // Settle at the number that works.
                            target = target.min(workers.len());
                        }
                        tracing::debug!(error = %e, failures, target, "connection failed");
                        progress.send_modify(|p| {
                            p.retries += 1;
                            p.last_error = Some(e.to_string());
                        });
                        if failures > req.retry.max_retries {
                            break Err(WorkerError::Fatal(e));
                        }
                        let delay = e.retry_after().map_or_else(|| req.retry.delay(failures.max(1)), |d| d.min(MAX_RETRY_AFTER));
                        retry_at = retry_at.max(Instant::now() + delay);
                    }
                    Err(e) => break Err(e),
                }
            }
            _ = tick.tick() => {}
            _ = cancel.cancelled() => break Err(WorkerError::Cancelled),
        }

        if last_save.elapsed() >= req.save_interval {
            let snapshot = lock(&shared).ctrl.clone();
            if let Err(e) = persist(s.file.clone(), snapshot, control_path.clone()).await {
                break Err(WorkerError::Fatal(e));
            }
            last_save = Instant::now();
        }
    };

    // Stop the workers (they flush their buffers), then save the final state.
    workers_cancel.cancel();
    while workers.join_next().await.is_some() {}
    s.ctrl = lock(&shared).ctrl.clone();
    let received = lock(&shared).received;
    progress.send_modify(|p| p.received += received);
    report_reconnects(&shared, progress);
    s.persist().await.map_err(End::Fail)?;
    publish(progress, s);
    progress.send_modify(|p| p.connections = 0);

    match outcome {
        Ok(()) => Ok(()),
        Err(WorkerError::Cancelled) => Err(End::Fail(Error::Cancelled)),
        Err(WorkerError::Fatal(e)) => Err(End::Fail(e)),
        Err(WorkerError::Retry(e) | WorkerError::Refused(e)) => Err(End::Restart(e)),
        Err(WorkerError::Changed(c)) => {
            // Different from the answer we got a moment ago, or different again: more likely
            // a server that is never the same twice than a file that keeps changing.
            stability.changes += 1;
            stability.single |= fresh || stability.changes > 1;
            tracing::info!(name = %s.name, single = stability.single, "remote file changed or lost range support; restarting");
            // Not resumable: start over with whatever the server answers then.
            let resumable = c.resumable && !stability.single;
            s.reset(c.total, c.etag, c.last_modified, resumable)
                .await
                .map_err(End::Fail)?;
            publish(progress, s);
            Err(End::Restart(Error::BadResponse(
                "remote file changed; restarting".into(),
            )))
        }
    }
}

/// Counts the workers' immediate reconnects as retries in the progress report.
fn report_reconnects(shared: &Mutex<Shared>, progress: &watch::Sender<Progress>) {
    let (n, error) = {
        let mut sh = lock(shared);
        (
            std::mem::take(&mut sh.reconnects),
            sh.reconnect_error.take(),
        )
    };
    if n > 0 {
        progress.send_modify(|p| {
            p.retries += n;
            p.last_error = error;
        });
    }
}

fn lock(shared: &Mutex<Shared>) -> std::sync::MutexGuard<'_, Shared> {
    shared.lock().expect("segment table lock poisoned")
}

// ------------------------------------------------------------------ workers

enum WorkerError {
    /// Temporary problem with this connection after it delivered data (e.g. a drop mid-stream).
    Retry(Error),
    /// Temporary problem before any data arrived (503, 429, refused...): the server may be
    /// limiting connections. Also other statuses (403...), which some servers use for that.
    Refused(Error),
    /// The download cannot continue.
    Fatal(Error),
    /// Our local data no longer matches the remote file; start over.
    Changed(Changed),
    Cancelled,
}

impl From<Error> for WorkerError {
    fn from(e: Error) -> Self {
        match e {
            Error::Cancelled => WorkerError::Cancelled,
            e if e.is_retryable() => WorkerError::Retry(e),
            e => WorkerError::Fatal(e),
        }
    }
}

struct Changed {
    total: Option<u64>,
    etag: Option<String>,
    last_modified: Option<String>,
    resumable: bool,
}

/// Everything a worker needs, shared by all workers of one transfer.
struct Ctx {
    client: Client,
    req: Request,
    url: Url,
    file: Arc<File>,
    shared: Arc<Mutex<Shared>>,
    resumable: bool,
    /// `If-Range` value: strong ETag, else Last-Modified.
    validator: Option<String>,
    /// What the server said about the file our data belongs to.
    etag: Option<String>,
    last_modified: Option<String>,
}

/// Downloads segment `seg` (using `first` if given), then keeps taking more work until none is left.
/// `pending`: this is the new connection in `Shared::pending`, until its first good response.
async fn worker(
    ctx: Arc<Ctx>,
    mut seg: usize,
    mut first: Option<reqwest::Response>,
    mut pending: bool,
    cancel: CancellationToken,
) -> Result<(), WorkerError> {
    loop {
        let start = lock(&ctx.shared).claimed[seg];
        let mut result = match first.take() {
            Some(resp) => ctx.stream(seg, resp, &cancel).await,
            None => match ctx
                .request(seg, &cancel, std::mem::take(&mut pending))
                .await
            {
                Ok(resp) => ctx.stream(seg, resp, &cancel).await,
                Err(WorkerError::Retry(e) | WorkerError::Fatal(e @ Error::Http(_))) => {
                    Err(WorkerError::Refused(e))
                }
                Err(e) => Err(e),
            },
        };
        let mut sh = lock(&ctx.shared);
        // A connection that was delivering data broke: ask for the rest of this segment again
        // straight away. Waiting is for a server in trouble, not for one dropped connection.
        if let Err(WorkerError::Retry(e)) = &result
            && ctx.resumable
            && sh.claimed[seg] - start >= RECONNECT_AFTER
        {
            tracing::debug!(error = %e, segment = seg, "connection dropped; reconnecting");
            sh.reconnects += 1;
            sh.reconnect_error = Some(e.to_string());
            if sh.remaining(seg) > 0 {
                continue;
            }
            // Nothing left of this segment (another worker took the rest): move on.
            result = Ok(());
        }
        sh.release(seg);
        result?;
        match sh.pick(ctx.resumable) {
            Some(next) => seg = next,
            None => return Ok(()),
        }
    }
}

impl Ctx {
    /// Do these response headers describe the file version our data belongs to?
    fn is_same_version(&self, headers: &HeaderMap) -> bool {
        fn strong(etag: &str) -> &str {
            etag.trim_start_matches("W/")
        }
        let etag = header_string(headers, header::ETAG);
        let modified = header_string(headers, header::LAST_MODIFIED);
        match (&self.etag, &etag, &self.last_modified, &modified) {
            (Some(a), Some(b), _, _) => strong(a) == strong(b),
            (_, _, Some(a), Some(b)) => a == b,
            _ => true, // nothing to compare
        }
    }

    /// Asks for the rest of segment `seg`.
    async fn request(
        &self,
        seg: usize,
        cancel: &CancellationToken,
        pending: bool,
    ) -> Result<reqwest::Response, WorkerError> {
        let (pos, end, total) = {
            let sh = lock(&self.shared);
            let s = sh.ctrl.segments[seg];
            (
                s.start + s.done,
                s.end.expect("resumable segments have an end"),
                sh.ctrl.total,
            )
        };
        let mut rb = self
            .client
            .get(self.url.clone())
            .header(header::ACCEPT_ENCODING, "identity")
            .header(header::RANGE, format!("bytes={pos}-{}", end - 1));
        if let Some(v) = &self.validator {
            rb = rb.header(header::IF_RANGE, v);
        }
        rb = rb.headers(request_headers(&self.req)?);
        let resp = send(rb, self.req.stall_timeout, cancel).await?;
        tracing::debug!(
            segment = seg,
            from = pos,
            to = end,
            status = resp.status().as_u16(),
            "range response"
        );

        let headers = resp.headers();
        let changed = |total: Option<u64>, resumable: bool| {
            WorkerError::Changed(Changed {
                total,
                etag: header_string(headers, header::ETAG),
                last_modified: header_string(headers, header::LAST_MODIFIED),
                resumable,
            })
        };
        match resp.status() {
            StatusCode::PARTIAL_CONTENT => match parse_content_range(headers) {
                // Some servers ignore If-Range and send a piece of the new file.
                Some((_, t)) if !self.is_same_version(headers) => Err(changed(t, true)),
                Some((start, t)) if start == pos && t == total => {
                    if pending {
                        lock(&self.shared).pending = None;
                    }
                    Ok(resp)
                }
                Some((_, t)) if t != total => Err(changed(t, true)),
                _ => Err(WorkerError::Retry(Error::BadResponse(format!(
                    "unexpected Content-Range for bytes from {pos}"
                )))),
            },
            // With If-Range: the file changed. Without a validator: the server ignores ranges.
            StatusCode::OK => Err(changed(
                resp.content_length(),
                self.validator.is_some() && accepts_ranges(headers),
            )),
            StatusCode::RANGE_NOT_SATISFIABLE => Err(changed(None, true)),
            s => Err(status_error(s, headers).into()),
        }
    }

    /// Streams a response body into segment `seg` until the segment is complete.
    async fn stream(
        &self,
        seg: usize,
        resp: reqwest::Response,
        cancel: &CancellationToken,
    ) -> Result<(), WorkerError> {
        let mut body = resp.bytes_stream();
        let mut buf = Vec::with_capacity(WRITE_BLOCK);
        let mut buf_pos = lock(&self.shared).claimed[seg];
        loop {
            let next = tokio::select! {
                _ = cancel.cancelled() => {
                    self.flush(seg, &mut buf, &mut buf_pos).await?;
                    return Err(WorkerError::Cancelled);
                }
                r = tokio::time::timeout(self.req.stall_timeout, body.next()) => r,
            };
            let chunk = match next {
                Err(_) => {
                    self.flush(seg, &mut buf, &mut buf_pos).await?;
                    return Err(WorkerError::Retry(Error::Stalled(self.req.stall_timeout)));
                }
                Ok(None) => break,
                Ok(Some(Err(e))) => {
                    self.flush(seg, &mut buf, &mut buf_pos).await?;
                    return Err(Error::from_reqwest(e).into());
                }
                Ok(Some(Ok(chunk))) => chunk,
            };
            // Take only what still belongs to this segment (another worker may have split it).
            let (take, at_end) = {
                let mut sh = lock(&self.shared);
                let room = sh.remaining(seg);
                let take = (chunk.len() as u64).min(room) as usize;
                sh.claimed[seg] += take as u64;
                (take, take as u64 == room)
            };
            buf.extend_from_slice(&chunk[..take]);
            if buf.len() >= WRITE_BLOCK || at_end {
                self.flush(seg, &mut buf, &mut buf_pos).await?;
            }
            if at_end {
                return Ok(());
            }
        }
        self.flush(seg, &mut buf, &mut buf_pos).await?;

        let mut sh = lock(&self.shared);
        let s = sh.ctrl.segments[seg];
        match s.end {
            Some(end) if s.start + s.done < end => Err(WorkerError::Retry(Error::BadResponse(
                format!("connection closed at byte {} of {end}", s.start + s.done),
            ))),
            Some(_) => Ok(()),
            None => {
                // Unknown size: a cleanly finished body is the whole file.
                let len = s.start + s.done;
                sh.ctrl.segments[seg].end = Some(len);
                sh.ctrl.total = Some(len);
                Ok(())
            }
        }
    }

    /// Writes the buffer at `buf_pos`, then records it as done.
    async fn flush(
        &self,
        seg: usize,
        buf: &mut Vec<u8>,
        buf_pos: &mut u64,
    ) -> Result<(), WorkerError> {
        if buf.is_empty() {
            return Ok(());
        }
        let data = std::mem::take(buf);
        let (file, pos) = (self.file.clone(), *buf_pos);
        let data =
            tokio::task::spawn_blocking(move || file.write_all_at(&data, pos).map(|()| data))
                .await
                .expect("write task panicked")
                .map_err(|e| WorkerError::Fatal(e.into()))?;
        let n = data.len() as u64;
        {
            let mut sh = lock(&self.shared);
            sh.ctrl.segments[seg].done += n;
            sh.received += n;
        }
        *buf_pos += n;
        *buf = data;
        buf.clear();
        Ok(())
    }
}

// ------------------------------------------------------------------ finish

/// Renames, unless something is called `to` already: then it returns false.
fn rename_new(from: &Path, to: &Path) -> std::io::Result<bool> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    use rustix::io::Errno;
    match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
        Ok(()) => Ok(true),
        Err(Errno::EXIST) => Ok(false),
        // Not every filesystem can do this in one step.
        Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => {
            if filename::is_taken(to) {
                return Ok(false);
            }
            std::fs::rename(from, to).map(|()| true)
        }
        Err(e) => Err(e.into()),
    }
}

async fn finish(
    mut s: Active,
    req: &Request,
    progress: &watch::Sender<Progress>,
) -> Result<Finished, Error> {
    progress.send_modify(|p| {
        p.phase = Phase::Verifying;
        p.received_at = Some(Instant::now());
    });
    let size = s.ctrl.downloaded();
    let part = filename::part_path(&s.dir, &s.name);
    let file = s.file.clone();
    let algo = req.checksum.as_ref().map(|c| c.algo);
    let actual = tokio::task::spawn_blocking(move || {
        file.set_len(size)?;
        file.sync_all()?;
        algo.map(|a| checksum::hash_file(&file, a)).transpose()
    })
    .await
    .expect("hash task panicked")?;

    if let Some(expected) = &req.checksum {
        let actual = actual.unwrap_or_default();
        if actual != expected.hex {
            s.ctrl.failed_checksum = Some(expected.to_string());
            s.persist().await?;
            return Err(Error::ChecksumMismatch {
                expected: expected.to_string(),
                actual: format!("{}={actual}", expected.algo),
            });
        }
    }

    if let Some(mtime) = s
        .ctrl
        .last_modified
        .as_deref()
        .and_then(|v| httpdate::parse_http_date(v).ok())
        && let Err(e) = s.file.set_modified(mtime)
    {
        tracing::debug!("could not set file time: {e}");
    }

    // Someone may have created a file with our name meanwhile: never overwrite it.
    let mut final_name = s.name.clone();
    while !rename_new(&part, &s.dir.join(&final_name))? {
        final_name = filename::unique_name(&s.dir, &s.name);
    }
    let path = s.dir.join(&final_name);
    match std::fs::remove_file(s.control_path()) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    File::open(&s.dir)?.sync_all()?;

    progress.send_modify(|p| {
        p.phase = Phase::Done;
        p.file_name = Some(final_name);
        p.downloaded = size;
        p.total = Some(size);
    });
    Ok(Finished {
        path,
        size,
        verified: req.checksum.clone(),
    })
}

// ------------------------------------------------------------------ HTTP helpers

/// Sends a request, giving up on cancellation or if no response arrives in time.
async fn send(
    rb: reqwest::RequestBuilder,
    timeout: Duration,
    cancel: &CancellationToken,
) -> Result<reqwest::Response, Error> {
    tokio::select! {
        _ = cancel.cancelled() => Err(Error::Cancelled),
        r = tokio::time::timeout(timeout, rb.send()) => match r {
            Err(_) => Err(Error::Stalled(timeout)),
            Ok(r) => r.map_err(Error::from_reqwest),
        },
    }
}

/// Maps a status we cannot use to an error: temporary ones are retryable.
fn status_error(status: StatusCode, headers: &HeaderMap) -> Error {
    if status == StatusCode::REQUEST_TIMEOUT
        || status == StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
    {
        Error::Server {
            status: status.as_u16(),
            retry_after: parse_retry_after(headers),
        }
    } else if status == StatusCode::RANGE_NOT_SATISFIABLE {
        Error::BadResponse("server rejected the byte range (416)".into())
    } else {
        Error::Http(status.as_u16())
    }
}

fn accepts_ranges(headers: &HeaderMap) -> bool {
    header_string(headers, header::ACCEPT_RANGES).is_some_and(|v| v.eq_ignore_ascii_case("bytes"))
}

fn request_headers(req: &Request) -> Result<HeaderMap, Error> {
    let mut map = HeaderMap::new();
    let mut put = |name: HeaderName, value: &str| -> Result<(), Error> {
        let v = HeaderValue::from_str(value)
            .map_err(|_| Error::Invalid(format!("bad value for header {name}")))?;
        map.insert(name, v);
        Ok(())
    };
    if let Some(v) = &req.referer {
        put(header::REFERER, v)?;
    }
    if let Some(v) = &req.user_agent {
        put(header::USER_AGENT, v)?;
    }
    if let Some(v) = &req.cookie {
        put(header::COOKIE, v)?;
    }
    for (k, v) in &req.headers {
        let name = HeaderName::from_bytes(k.trim().as_bytes())
            .map_err(|_| Error::Invalid(format!("bad header name {k:?}")))?;
        put(name, v.trim())?;
    }
    Ok(map)
}

fn header_string(headers: &HeaderMap, name: HeaderName) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Parses `Content-Range: bytes START-END/TOTAL` (TOTAL may be `*`).
fn parse_content_range(headers: &HeaderMap) -> Option<(u64, Option<u64>)> {
    let v = header_string(headers, header::CONTENT_RANGE)?;
    let rest = v.strip_prefix("bytes")?.trim_start();
    let (range, total) = rest.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start: u64 = start.trim().parse().ok()?;
    let end: u64 = end.trim().parse().ok()?;
    let total = match total.trim() {
        "*" => None,
        t => Some(t.parse::<u64>().ok()?),
    };
    if end < start || total.is_some_and(|t| end >= t) {
        return None;
    }
    Some((start, total))
}

fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let v = header_string(headers, header::RETRY_AFTER)?;
    if let Ok(secs) = v.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    let when = httpdate::parse_http_date(&v).ok()?;
    Some(
        when.duration_since(std::time::SystemTime::now())
            .unwrap_or_default(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hm(name: HeaderName, v: &str) -> HeaderMap {
        let mut m = HeaderMap::new();
        m.insert(name, HeaderValue::from_str(v).unwrap());
        m
    }

    #[test]
    fn content_range() {
        assert_eq!(
            parse_content_range(&hm(header::CONTENT_RANGE, "bytes 100-199/1000")),
            Some((100, Some(1000)))
        );
        assert_eq!(
            parse_content_range(&hm(header::CONTENT_RANGE, "bytes 0-9/*")),
            Some((0, None))
        );
        assert_eq!(
            parse_content_range(&hm(header::CONTENT_RANGE, "bytes 10-5/100")),
            None
        );
        assert_eq!(
            parse_content_range(&hm(header::CONTENT_RANGE, "bytes 0-100/100")),
            None
        );
        assert_eq!(
            parse_content_range(&hm(header::CONTENT_RANGE, "bytes */100")),
            None
        );
    }

    #[test]
    fn retry_after() {
        assert_eq!(
            parse_retry_after(&hm(header::RETRY_AFTER, "7")),
            Some(Duration::from_secs(7))
        );
        assert_eq!(
            parse_retry_after(&hm(header::RETRY_AFTER, "Wed, 21 Oct 2015 07:28:00 GMT")),
            Some(Duration::ZERO)
        );
    }

    #[test]
    fn backoff() {
        let p = RetryPolicy {
            max_retries: 5,
            base_delay: Duration::from_secs(2),
            max_delay: Duration::from_secs(60),
        };
        assert_eq!(p.delay(1), Duration::from_secs(2));
        assert_eq!(p.delay(3), Duration::from_secs(8));
        assert_eq!(p.delay(10), Duration::from_secs(60));
        assert_eq!(p.delay(100), Duration::from_secs(60));
    }

    fn table(total: u64, min: u64) -> Shared {
        Shared::new(Control::new("u", Some(total), None, None, true), min)
    }

    #[test]
    fn pick_splits_biggest_remaining() {
        let mut sh = table(1000, 100);
        assert_eq!(sh.pick(true), Some(0)); // whole file
        assert_eq!(sh.pick(true), Some(1)); // second half
        assert_eq!(
            sh.ctrl.segments,
            [
                Segment {
                    start: 0,
                    end: Some(500),
                    done: 0
                },
                Segment {
                    start: 500,
                    end: Some(1000),
                    done: 0
                }
            ]
        );
        // Worker 0 claimed 300 bytes: the split point accounts for it.
        sh.claimed[0] = 300;
        assert_eq!(sh.pick(true), Some(2));
        assert_eq!(
            sh.ctrl.segments[1],
            Segment {
                start: 500,
                end: Some(750),
                done: 0
            }
        );
        assert_eq!(
            sh.ctrl.segments[2],
            Segment {
                start: 750,
                end: Some(1000),
                done: 0
            }
        );
        // Remaining pieces are 200, 250, 250: none can be split into two halves of >= 100... except 250 and 200.
        assert!(sh.pick(true).is_some());
        // Unowned work is preferred over splitting.
        sh.release(0);
        assert_eq!(sh.pick(true), Some(0));
        assert_eq!(
            sh.claimed[0], 0,
            "released segment restarts at its done position"
        );
    }

    #[test]
    fn pick_respects_min_segment_and_split_flag() {
        let mut sh = table(1000, 400);
        assert_eq!(sh.pick(false), Some(0));
        assert_eq!(sh.pick(false), None);
        assert_eq!(sh.pick(true), Some(1)); // 1000 >= 2 * 400
        assert_eq!(sh.pick(true), None); // 500 < 800
        sh.ctrl.segments[0].done = 500;
        sh.ctrl.segments[1].done = 500;
        assert!(sh.is_complete());
    }

    #[test]
    fn renaming_never_overwrites() {
        let tmp = tempfile::tempdir().unwrap();
        let (from, to) = (tmp.path().join("a"), tmp.path().join("b"));
        std::fs::write(&from, "new").unwrap();
        std::fs::write(&to, "old").unwrap();
        assert!(!rename_new(&from, &to).unwrap());
        assert_eq!(std::fs::read(&to).unwrap(), b"old");
        // A link to nowhere is something, too.
        std::fs::remove_file(&to).unwrap();
        std::os::unix::fs::symlink("nowhere", &to).unwrap();
        assert!(!rename_new(&from, &to).unwrap());
        assert_eq!(filename::unique_name(tmp.path(), "b"), "b (1)");
        assert!(rename_new(&from, &tmp.path().join("c")).unwrap());
        assert!(!from.exists());
    }

    #[test]
    fn deleting_partial_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (part, ctrl) = (
            filename::part_path(dir, "f"),
            filename::control_path(dir, "f"),
        );
        let delete = || delete_partial(dir, "f", "http://x/f").unwrap();
        let control = |url: &str| Control::new(url, Some(1), None, None, true).save(&ctrl);

        assert_eq!(delete(), PartialFiles::Missing);

        // Without a control file it could be e.g. a browser's.
        std::fs::write(&part, "a").unwrap();
        assert!(matches!(delete(), PartialFiles::Kept(_)));
        control("http://x/other").unwrap();
        assert!(matches!(delete(), PartialFiles::Kept(_)));

        control("http://x/f").unwrap();
        let user = File::open(&part).unwrap();
        user.try_lock().unwrap();
        assert!(matches!(delete(), PartialFiles::Kept(_)));
        assert!(part.exists() && ctrl.exists());
        drop(user);
        assert_eq!(delete(), PartialFiles::Deleted);
        assert!(!part.exists() && !ctrl.exists());

        // A broken control file: useless to everyone.
        std::fs::write(&part, "a").unwrap();
        std::fs::write(&ctrl, "{ not json").unwrap();
        assert_eq!(delete(), PartialFiles::Deleted);
        assert!(!part.exists() && !ctrl.exists());
    }
}
