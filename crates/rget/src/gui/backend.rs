//! The GUI's link to the daemon: a background thread that sends requests and keeps a
//! fresh snapshot of the download list for the window to draw.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rget_core::ipc::{Request, Response};
use rget_core::model::{Download, Settings};
use tokio::sync::mpsc;

/// How often the list is refreshed.
const REFRESH: Duration = Duration::from_millis(500);

#[derive(Debug, Default, Clone)]
pub struct Snapshot {
    pub downloads: Vec<Download>,
    pub settings: Option<Settings>,
    pub connected: bool,
    /// Why we are not connected.
    pub problem: Option<String>,
}

pub struct Backend {
    tx: mpsc::UnboundedSender<Request>,
    snapshot: Arc<Mutex<Snapshot>>,
    /// Messages for the user (added / skipped / errors), taken by the window.
    messages: Arc<Mutex<Vec<String>>>,
    /// Set when the user stops the service: don't start it again by reconnecting.
    quitting: Arc<AtomicBool>,
    _runtime: tokio::runtime::Runtime,
}

impl Backend {
    /// `instance`: the socket that `rget` and the tray use to show or close this window.
    pub fn start(ctx: egui::Context, instance: std::os::unix::net::UnixListener) -> Backend {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("rget-backend")
            .enable_all()
            .build()
            .expect("tokio runtime");
        let (tx, rx) = mpsc::unbounded_channel();
        let snapshot = Arc::new(Mutex::new(Snapshot::default()));
        let messages = Arc::new(Mutex::new(Vec::new()));
        let quitting = Arc::new(AtomicBool::new(false));
        runtime.spawn(run(
            rx,
            snapshot.clone(),
            messages.clone(),
            quitting.clone(),
            ctx.clone(),
        ));
        {
            let _guard = runtime.enter();
            match tokio::net::UnixListener::from_std(instance) {
                Ok(l) => drop(runtime.spawn(listen(l, quitting.clone(), ctx))),
                Err(e) => tracing::warn!("cannot listen for other rget windows: {e}"),
            }
        }
        Backend {
            tx,
            snapshot,
            messages,
            quitting,
            _runtime: runtime,
        }
    }

    /// Without a service, for tests.
    #[cfg(test)]
    pub fn idle() -> Backend {
        Backend {
            tx: mpsc::unbounded_channel().0,
            snapshot: Arc::default(),
            messages: Arc::default(),
            quitting: Arc::default(),
            _runtime: tokio::runtime::Runtime::new().expect("tokio runtime"),
        }
    }

    pub fn send(&self, req: Request) {
        let _ = self.tx.send(req);
    }

    /// Stops the background service (and with it all downloads).
    pub fn quit(&self) {
        self.quitting.store(true, Ordering::SeqCst);
        self.send(Request::Shutdown);
    }

    pub fn snapshot(&self) -> Snapshot {
        self.snapshot.lock().expect("snapshot lock").clone()
    }

    pub fn take_messages(&self) -> Vec<String> {
        std::mem::take(&mut *self.messages.lock().expect("messages lock"))
    }
}

async fn run(
    mut rx: mpsc::UnboundedReceiver<Request>,
    snapshot: Arc<Mutex<Snapshot>>,
    messages: Arc<Mutex<Vec<String>>>,
    quitting: Arc<AtomicBool>,
    ctx: egui::Context,
) {
    let update = |f: &dyn Fn(&mut Snapshot) -> bool| {
        let changed = f(&mut snapshot.lock().expect("snapshot lock"));
        if changed {
            ctx.request_repaint();
        }
    };
    let say = |m: String| {
        messages.lock().expect("messages lock").push(m);
        ctx.request_repaint();
    };

    // A request that got no answer because the connection broke: sent once more after
    // reconnecting, so that e.g. an added download is not lost.
    let mut unanswered: Option<Request> = None;

    loop {
        if quitting.load(Ordering::SeqCst) {
            return;
        }
        let mut client = match crate::client::connect(true).await {
            Ok(c) => c,
            Err(e) => {
                let problem = format!("{e:#}");
                update(&|s| {
                    let changed = s.connected || s.problem.as_deref() != Some(problem.as_str());
                    s.connected = false;
                    s.problem = Some(problem.clone());
                    changed
                });
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };
        update(&|s| {
            s.connected = true;
            s.problem = None;
            true
        });
        if let Ok(Response::Config { settings }) = client.call(&Request::GetConfig).await {
            update(&|s| {
                s.settings = Some(settings.clone());
                true
            });
        }

        if let Some(req) = unanswered.take() {
            match client.call(&req).await {
                Ok(resp) => handle(resp, &req, &update, &say),
                Err(e) => {
                    say(format!("Error: the background service did not answer: {e}"));
                    continue;
                }
            }
        }

        let mut tick = tokio::time::interval(REFRESH);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                Some(req) = rx.recv() => {
                    match client.call(&req).await {
                        Ok(resp) => handle(resp, &req, &update, &say),
                        Err(_) => {
                            // Reconnect. Stopping the service breaks the connection by itself.
                            unanswered = Some(req).filter(|r| !matches!(r, Request::Shutdown));
                            break;
                        }
                    }
                    tick.reset_immediately();
                }
                _ = tick.tick() => {
                    match client.call(&Request::List).await {
                        Ok(Response::List { downloads }) => update(&|s| {
                            let changed = s.downloads != downloads;
                            if changed {
                                s.downloads = downloads.clone();
                            }
                            changed
                        }),
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
            }
        }
        update(&|s| {
            s.connected = false;
            s.problem = Some("lost connection to the background service; reconnecting…".into());
            true
        });
    }
}

/// Commands from `rget` started again, or from the tray: `show` and `quit`.
async fn listen(listener: tokio::net::UnixListener, quitting: Arc<AtomicBool>, ctx: egui::Context) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    while let Ok((stream, _)) = listener.accept().await {
        let (read, mut write) = stream.into_split();
        let mut line = String::new();
        let read = tokio::time::timeout(
            Duration::from_secs(2),
            BufReader::new(read).read_line(&mut line),
        )
        .await;
        if !matches!(read, Ok(Ok(n)) if n > 0) {
            continue;
        }
        match line.trim() {
            "show" => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
            "quit" => {
                quitting.store(true, Ordering::SeqCst);
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            _ => continue,
        }
        ctx.request_repaint();
        let _ = write.write_all(b"ok\n").await;
    }
}

/// Changes the snapshot; returns whether anything changed (to repaint).
type Update<'a> = &'a dyn Fn(&dyn Fn(&mut Snapshot) -> bool);

fn handle(resp: Response, req: &Request, update: Update<'_>, say: &dyn Fn(String)) {
    match resp {
        Response::Added { ids, skipped } => {
            say(super::logic::added_message(ids.len(), &skipped));
        }
        Response::Config { settings } => update(&|s| {
            s.settings = Some(settings.clone());
            true
        }),
        Response::Count { count } if matches!(req, Request::Clean) => say(format!(
            "Removed {count} finished download(s) from the list"
        )),
        Response::Error { message } => say(format!("Error: {message}")),
        _ => {}
    }
}
