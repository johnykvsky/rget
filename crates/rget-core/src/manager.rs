//! The download manager: owns the list and runs the queue.
//!
//! It is an actor: one task owns all state and handles one message at a time (client
//! requests, finished downloads, timer ticks), so there are no locks to get wrong.
//! [`Handle`] is the cheap, cloneable way to talk to it.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::engine::{self, Finished, PartialFiles, Progress, Request as EngineRequest};
use crate::error::Error;
use crate::ipc::{PROTOCOL, Request, Response, Selection, Skipped};
use crate::model::{Download, Id, Speed, State, now_unix};
use crate::store::Store;
use crate::{Phase, filename};

/// How often live progress is refreshed.
const TICK: Duration = Duration::from_millis(500);
/// How often progress counters are written to the list file.
const FLUSH_EVERY: Duration = Duration::from_secs(5);
/// How long shutdown waits for running downloads to save their state.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);

/// Engine knobs that are not user settings (tests make them faster).
#[derive(Debug, Clone)]
pub struct Tuning {
    pub retry_base: Duration,
    pub retry_max: Duration,
    pub min_segment: u64,
    pub stall_timeout: Duration,
    pub save_interval: Duration,
}

impl Default for Tuning {
    fn default() -> Self {
        let r = EngineRequest::new("", "");
        Tuning {
            retry_base: r.retry.base_delay,
            retry_max: r.retry.max_delay,
            min_segment: r.min_segment,
            stall_timeout: r.stall_timeout,
            save_interval: r.save_interval,
        }
    }
}

/// Something the user may want to be told about (desktop notifications).
/// Only sent while the `notifications` setting is on.
#[derive(Debug, Clone)]
pub enum Event {
    Finished {
        id: Id,
        name: String,
        path: std::path::PathBuf,
        size: u64,
    },
    Failed {
        id: Id,
        name: String,
        dir: std::path::PathBuf,
        error: String,
    },
}

enum Msg {
    Request(Request, oneshot::Sender<Response>),
    Finished {
        id: Id,
        result: Result<Finished, Error>,
    },
}

#[derive(Clone)]
pub struct Handle {
    tx: mpsc::Sender<Msg>,
}

impl Handle {
    pub async fn call(&self, req: Request) -> Response {
        let (reply, rx) = oneshot::channel();
        if self.tx.send(Msg::Request(req, reply)).await.is_err() {
            return Response::Error {
                message: "the daemon is shutting down".into(),
            };
        }
        rx.await.unwrap_or(Response::Error {
            message: "the daemon is shutting down".into(),
        })
    }
}

/// Starts the manager. The returned task ends after a `Shutdown` request.
pub fn start(
    mut store: Store,
    tuning: Tuning,
    events: Option<mpsc::UnboundedSender<Event>>,
) -> Result<(Handle, JoinHandle<()>), Error> {
    let interrupted = store.pause_interrupted()?;
    if interrupted > 0 {
        tracing::warn!("{interrupted} download(s) were cut off by a crash; they are paused");
    }
    let (tx, rx) = mpsc::channel(256);
    let actor = Actor {
        store,
        tuning,
        client: engine::client()?,
        running: HashMap::new(),
        tx: tx.clone(),
        shutdown: None,
        last_flush: Instant::now(),
        save_failed: false,
        events,
    };
    let task = tokio::spawn(actor.run(rx));
    Ok((Handle { tx }, task))
}

struct Actor {
    store: Store,
    tuning: Tuning,
    client: reqwest::Client,
    running: HashMap<Id, Running>,
    /// For download tasks to report back.
    tx: mpsc::Sender<Msg>,
    /// Set while shutting down: who to answer, and the deadline.
    shutdown: Option<(oneshot::Sender<Response>, Instant)>,
    last_flush: Instant,
    /// The last attempt to save the list failed (logged once, not every few seconds).
    save_failed: bool,
    events: Option<mpsc::UnboundedSender<Event>>,
}

struct Running {
    cancel: CancellationToken,
    progress: watch::Receiver<Progress>,
    started: Instant,
    speed: Speed,
    bps: u64,
    /// Why it is being stopped, if it is.
    stop: Option<Stop>,
}

#[derive(Debug, Clone, Copy)]
enum Stop {
    Pause,
    /// Resumed while still stopping for a pause: back to the queue once stopped.
    Requeue,
    Remove {
        delete_files: bool,
    },
    Shutdown,
}

impl Actor {
    async fn run(mut self, mut rx: mpsc::Receiver<Msg>) {
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                msg = rx.recv() => match msg {
                    Some(Msg::Request(req, reply)) => match req {
                        Request::Shutdown => self.begin_shutdown(reply),
                        req => {
                            let resp = self.handle(req).unwrap_or_else(|e| Response::Error { message: e.to_string() });
                            let _ = reply.send(resp);
                        }
                    },
                    Some(Msg::Finished { id, result }) => self.finished(id, result),
                    None => break,
                },
                _ = tick.tick() => self.tick(),
            }

            if let Some((_, deadline)) = &self.shutdown {
                if self.running.is_empty() || Instant::now() >= *deadline {
                    if !self.running.is_empty() {
                        tracing::warn!("{} download(s) did not stop in time", self.running.len());
                    }
                    let _ = self.store.flush();
                    let (reply, _) = self.shutdown.take().expect("shutdown in progress");
                    let _ = reply.send(Response::Ok);
                    break;
                }
            } else {
                self.schedule();
            }
        }
    }

    fn handle(&mut self, req: Request) -> Result<Response, Error> {
        Ok(match req {
            Request::Ping => Response::Pong {
                version: env!("CARGO_PKG_VERSION").into(),
                protocol: PROTOCOL,
            },
            Request::Add {
                items,
                force,
                paused,
            } => self.add(items, force, paused)?,
            Request::List => Response::List {
                downloads: self
                    .store
                    .list()
                    .into_iter()
                    .filter(|d| !self.is_being_removed(d.id))
                    .map(|d| self.live(d))
                    .collect(),
            },
            Request::Get { id } => {
                match self.store.get(id).filter(|d| !self.is_being_removed(d.id)) {
                    Some(d) => Response::Download {
                        download: Box::new(self.live(d)),
                    },
                    None => return Err(no_such(id)),
                }
            }
            Request::Pause { ids } => {
                let mut n = 0;
                for mut d in self.select(&ids)? {
                    match d.state {
                        State::Running => n += usize::from(self.stop(d.id, Stop::Pause)),
                        State::Queued => {
                            d.state = State::Paused;
                            self.store.update(&d);
                            n += 1;
                        }
                        _ => {}
                    }
                }
                self.store.flush()?;
                Response::Count { count: n }
            }
            Request::Resume { ids } => {
                let mut n = 0;
                for mut d in self.select(&ids)? {
                    if let Some(r) = self.running.get_mut(&d.id) {
                        // Shown as paused, but its task has not stopped yet.
                        if matches!(r.stop, Some(Stop::Pause)) {
                            r.stop = Some(Stop::Requeue);
                            n += 1;
                        }
                    } else if matches!(d.state, State::Paused | State::Failed) {
                        d.state = State::Queued;
                        d.error = None;
                        self.store.update(&d);
                        n += 1;
                    }
                }
                self.store.flush()?;
                Response::Count { count: n }
            }
            Request::Remove { ids, delete_files } => {
                let selected = self.select(&ids)?;
                let (running, idle): (Vec<_>, Vec<_>) = selected
                    .iter()
                    .partition(|d| self.running.contains_key(&d.id));
                self.store
                    .delete(&idle.iter().map(|d| d.id).collect::<Vec<_>>())?;
                for d in running {
                    // Files are deleted once the download task has let go of them.
                    self.stop(d.id, Stop::Remove { delete_files });
                }
                if delete_files {
                    for d in idle {
                        self.remove_files(d);
                    }
                }
                Response::Count {
                    count: selected.len(),
                }
            }
            Request::Clean => Response::Count {
                count: self.store.delete_state(State::Done)?,
            },
            Request::GetConfig => Response::Config {
                settings: self.store.settings().clone(),
            },
            Request::SetConfig { key, value } => {
                let mut s = self.store.settings().clone();
                s.set(&key, &value).map_err(Error::Invalid)?;
                self.store.save_settings(&s)?;
                Response::Config { settings: s }
            }
            Request::Shutdown => unreachable!("handled in run()"),
        })
    }

    fn add(
        &mut self,
        items: Vec<crate::model::NewDownload>,
        force: bool,
        paused: bool,
    ) -> Result<Response, Error> {
        let mut accepted = Vec::new();
        let mut urls = HashSet::new();
        let mut skipped = Vec::new();
        let default_dir = self.store.settings().download_dir.clone();
        for mut item in items {
            item.url = item.url.trim().to_string();
            let skip = |reason: String| Skipped {
                url: item.url.clone(),
                reason,
            };
            match reqwest::Url::parse(&item.url) {
                Ok(u) if matches!(u.scheme(), "http" | "https") => {}
                Ok(u) => {
                    skipped.push(skip(format!("unsupported scheme {:?}", u.scheme())));
                    continue;
                }
                Err(e) => {
                    skipped.push(skip(format!("invalid URL: {e}")));
                    continue;
                }
            }
            if !force && let Some(existing) = self.store.find_url(&item.url) {
                skipped.push(skip(format!("already in the list as #{existing}")));
                continue;
            }
            if !force && urls.contains(&item.url) {
                skipped.push(skip("given more than once".into()));
                continue;
            }
            let dir = item.dir.clone().unwrap_or_else(|| default_dir.clone());
            if !dir.is_absolute() {
                skipped.push(skip(format!(
                    "folder must be an absolute path: {}",
                    dir.display()
                )));
                continue;
            }
            item.file_name = item.file_name.as_deref().map(filename::sanitize);
            urls.insert(item.url.clone());
            accepted.push((item, dir));
        }
        let state = if paused { State::Paused } else { State::Queued };
        let ids = self.store.insert_all(&accepted, state)?;
        Ok(Response::Added { ids, skipped })
    }

    /// Resolves a selection to downloads, failing if an id does not exist.
    fn select(&self, sel: &Selection) -> Result<Vec<Download>, Error> {
        match sel {
            Selection::All => Ok(self
                .store
                .list()
                .into_iter()
                .filter(|d| !self.is_being_removed(d.id))
                .collect()),
            Selection::Ids(ids) => ids
                .iter()
                .map(|&id| {
                    self.store
                        .get(id)
                        .filter(|_| !self.is_being_removed(id))
                        .ok_or_else(|| no_such(id))
                })
                .collect(),
        }
    }

    fn is_being_removed(&self, id: Id) -> bool {
        self.running
            .get(&id)
            .is_some_and(|r| matches!(r.stop, Some(Stop::Remove { .. })))
    }

    /// Asks a running download to stop. Returns false if it was already stopping.
    fn stop(&mut self, id: Id, why: Stop) -> bool {
        let Some(r) = self.running.get_mut(&id) else {
            return false;
        };
        let first = matches!(r.stop, None | Some(Stop::Requeue));
        // A removal overrides a pause in progress.
        if first || matches!(why, Stop::Remove { .. } | Stop::Shutdown) {
            r.stop = Some(why);
        }
        r.cancel.cancel();
        first
    }

    /// Adds live data (speed, connections, notes) to a stored download.
    fn live(&self, mut d: Download) -> Download {
        if let Some(r) = self.running.get(&d.id) {
            let p = r.progress.borrow();
            d.downloaded = p.downloaded;
            d.total = p.total.or(d.total);
            if p.file_name.is_some() {
                d.file_name = p.file_name.clone();
            }
            d.connections = p.connections;
            d.retries = p.retries;
            d.speed = r.bps;
            d.note = match p.phase {
                Phase::Connecting => Some("connecting".into()),
                Phase::Retrying => p.last_error.as_ref().map(|e| format!("retrying: {e}")),
                Phase::Verifying => Some("verifying".into()),
                Phase::Downloading | Phase::Done => None,
            };
            match r.stop {
                Some(Stop::Pause) => d.state = State::Paused,
                Some(Stop::Requeue) => d.state = State::Queued,
                Some(Stop::Shutdown) => d.note = Some("stopping".into()),
                _ => {}
            }
        }
        d
    }

    /// Starts queued downloads while there are free slots.
    fn schedule(&mut self) {
        let max = self.store.settings().max_active as usize;
        let free = max.saturating_sub(self.running.len());
        if free == 0 {
            return;
        }
        let queued = self.store.queued(free);
        if queued.is_empty() {
            return; // nothing to save either: progress is saved by tick()
        }
        for d in queued {
            self.launch(d);
        }
        self.save();
    }

    fn launch(&mut self, mut d: Download) {
        let settings = self.store.settings();
        let mut req = EngineRequest::new(d.url.clone(), d.dir.clone());
        req.file_name = d.file_name.clone();
        req.referer = d.options.referer.clone();
        req.user_agent = d.options.user_agent.clone();
        req.cookie = d.options.cookie.clone();
        req.headers = d.options.headers.clone();
        req.checksum = d.options.checksum.clone();
        req.connections = d
            .options
            .connections
            .unwrap_or(settings.connections)
            .clamp(1, 16);
        req.retry.max_retries = settings.retries;
        req.retry.base_delay = self.tuning.retry_base;
        req.retry.max_delay = self.tuning.retry_max;
        req.min_segment = self.tuning.min_segment;
        req.stall_timeout = self.tuning.stall_timeout;
        req.save_interval = self.tuning.save_interval;

        d.state = State::Running;
        d.error = None;
        self.store.update(&d);

        let (progress_tx, progress_rx) = watch::channel(Progress::default());
        let cancel = CancellationToken::new();
        let (client, tx, token, id) = (self.client.clone(), self.tx.clone(), cancel.clone(), d.id);
        tracing::info!(id, url = %d.url, "starting");
        tokio::spawn(async move {
            // A task of its own: even a bug that makes it panic must be reported, or the
            // download would stay "running" forever.
            let task =
                tokio::spawn(
                    async move { engine::download(&client, &req, &progress_tx, &token).await },
                );
            let result = task.await.unwrap_or_else(|e| {
                tracing::error!(id, "download task crashed: {e}");
                Err(std::io::Error::other("internal error, see the log").into())
            });
            let _ = tx.send(Msg::Finished { id, result }).await;
        });
        self.running.insert(
            d.id,
            Running {
                cancel,
                progress: progress_rx,
                started: Instant::now(),
                speed: Speed::default(),
                bps: 0,
                stop: None,
            },
        );
    }

    fn finished(&mut self, id: Id, result: Result<Finished, Error>) {
        let Some(run) = self.running.remove(&id) else {
            return;
        };
        let Some(mut d) = self.store.get(id) else {
            return;
        };
        {
            let p = run.progress.borrow();
            if p.file_name.is_some() {
                d.file_name = p.file_name.clone();
            }
            d.downloaded = p.downloaded;
            d.total = p.total.or(d.total);
            let took = p
                .received_at
                .unwrap_or_else(Instant::now)
                .saturating_duration_since(run.started);
            d.received += p.received;
            d.active_ms += took.as_millis() as u64;
        }

        if let Some(Stop::Remove { delete_files }) = run.stop {
            match self.store.delete(&[id]) {
                Ok(()) => {
                    if delete_files {
                        // It may have completed just as it was removed.
                        if let Ok(fin) = &result {
                            let _ = std::fs::remove_file(&fin.path);
                        }
                        self.remove_files(&d);
                    }
                    return;
                }
                // It stays in the list, with its files: record below how it ended.
                Err(e) => tracing::error!(id, "could not remove from the list: {e}"),
            }
        }

        match result {
            Ok(fin) => {
                tracing::info!(id, path = %fin.path.display(), "finished");
                d.state = State::Done;
                d.file_name = fin
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned());
                d.downloaded = fin.size;
                d.total = Some(fin.size);
                // Kept for lists from older versions; new downloads are hashed only to verify.
                d.sha256 = None;
                d.error = None;
                d.finished_at = Some(now_unix());
            }
            Err(Error::Cancelled) => {
                d.state = match run.stop {
                    // (A removal gets here only if the list could not be saved.)
                    Some(Stop::Pause | Stop::Remove { .. }) => State::Paused,
                    // Daemon stopping: back to the queue, so it continues next time.
                    _ => State::Queued,
                };
            }
            Err(e) => {
                tracing::warn!(id, "failed: {e}");
                d.state = State::Failed;
                d.error = Some(e.to_string());
            }
        }
        self.store.update(&d);
        self.save();
        self.notify(&d);
    }

    /// Reports finished and failed downloads to the event listener (desktop notifications).
    fn notify(&self, d: &Download) {
        let Some(events) = self
            .events
            .as_ref()
            .filter(|_| self.store.settings().notifications)
        else {
            return;
        };
        let name = d.display_name();
        let event = match d.state {
            State::Done => Event::Finished {
                id: d.id,
                name,
                path: d.path().unwrap_or_else(|| d.dir.clone()),
                size: d.downloaded,
            },
            State::Failed => Event::Failed {
                id: d.id,
                name,
                dir: d.dir.clone(),
                error: d.error.clone().unwrap_or_default(),
            },
            _ => return,
        };
        let _ = events.send(event);
    }

    /// Writes pending changes. If that fails they stay pending and [`Actor::tick`] tries
    /// again; downloads go on meanwhile.
    fn save(&mut self) {
        match self.store.flush() {
            Ok(()) => self.save_failed = false,
            Err(e) => {
                if !self.save_failed {
                    tracing::error!("could not save the list (will keep trying): {e}");
                }
                self.save_failed = true;
            }
        }
    }

    /// Deletes the files of a download that is no longer in the list: the finished file, or
    /// its partial data. Files that belong to another download are left alone.
    fn remove_files(&self, d: &Download) {
        let Some(name) = &d.file_name else { return };
        let done = d.state == State::Done;
        let shared = self.store.list().iter().any(|o| {
            (o.dir == d.dir && o.file_name == d.file_name)
                && (o.state == State::Done) == done
                && (done || o.url == d.url)
        });
        let path = d.dir.join(name);
        if shared {
            tracing::info!("kept {}: another download uses it", path.display());
            return;
        }
        let result = if done {
            std::fs::remove_file(&path).map(|()| PartialFiles::Deleted)
        } else {
            engine::delete_partial(&d.dir, name, &d.url)
        };
        match result {
            Ok(PartialFiles::Deleted) => tracing::info!("deleted the files of {}", path.display()),
            Ok(PartialFiles::Missing) => {}
            Ok(PartialFiles::Kept(why)) => {
                tracing::warn!("kept the partial data of {}: {why}", path.display());
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!("could not delete {}: {e}", path.display()),
        }
    }

    fn tick(&mut self) {
        for (&id, r) in self.running.iter_mut() {
            let p = r.progress.borrow().clone();
            r.bps = r.speed.update(p.downloaded) as u64;
            self.store
                .update_progress(id, p.file_name.as_deref(), p.downloaded, p.total);
        }
        if self.last_flush.elapsed() >= FLUSH_EVERY {
            self.save();
            self.last_flush = Instant::now();
        }
    }

    fn begin_shutdown(&mut self, reply: oneshot::Sender<Response>) {
        tracing::info!("shutting down");
        let ids: Vec<Id> = self.running.keys().copied().collect();
        for id in ids {
            self.stop(id, Stop::Shutdown);
        }
        self.shutdown = Some((reply, Instant::now() + SHUTDOWN_GRACE));
    }
}

fn no_such(id: Id) -> Error {
    Error::Invalid(format!("no download #{id}"))
}
