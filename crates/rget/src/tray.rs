//! The tray icon, shown by the background service while it runs (setting `tray`).
//! Click: open the window. Menu: show, start all, pause all, quit.

use std::time::Duration;

use ksni::TrayMethods;
use rget_core::ipc::{Request, Response, Selection};
use rget_core::manager::Handle;
use rget_core::model::{Download, State};
use tokio::sync::mpsc;

use crate::fmt::human;
use crate::instance;

/// How often the tooltip is refreshed and the setting checked.
const TICK: Duration = Duration::from_secs(2);
/// After a failure to show the icon (no tray on this desktop), try again this much later.
const RETRY: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy)]
enum Cmd {
    Show,
    StartAll,
    PauseAll,
    Quit,
}

struct Tray {
    summary: String,
    tx: mpsc::UnboundedSender<Cmd>,
}

impl ksni::Tray for Tray {
    const MENU_ON_ACTIVATE: bool = false;

    fn id(&self) -> String {
        "rget".into()
    }

    fn title(&self) -> String {
        "rget".into()
    }

    fn category(&self) -> ksni::Category {
        ksni::Category::ApplicationStatus
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        [16, 22, 24, 32, 48, 64]
            .into_iter()
            .map(|n| ksni::Icon {
                width: n as i32,
                height: n as i32,
                data: crate::icon::argb(n),
            })
            .collect()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: "rget".into(),
            description: self.summary.clone(),
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        let _ = self.tx.send(Cmd::Show);
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::{MenuItem, StandardItem};
        let item = |label: &str, icon: &str, cmd: Cmd| -> MenuItem<Self> {
            StandardItem {
                label: label.into(),
                icon_name: icon.into(),
                activate: Box::new(move |t: &mut Self| {
                    let _ = t.tx.send(cmd);
                }),
                ..Default::default()
            }
            .into()
        };
        vec![
            StandardItem {
                label: self.summary.clone(),
                enabled: false,
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            item("Show rget", "window-new", Cmd::Show),
            MenuItem::Separator,
            item("Start all", "media-playback-start", Cmd::StartAll),
            item("Pause all", "media-playback-pause", Cmd::PauseAll),
            MenuItem::Separator,
            item("Quit (stop downloads)", "application-exit", Cmd::Quit),
        ]
    }

    fn watcher_online(&self) {
        set_flag(true);
    }

    fn watcher_offline(&self, _reason: ksni::OfflineReason) -> bool {
        set_flag(false);
        true // keep waiting: the panel may come back (e.g. after a restart)
    }
}

/// Runs the tray for the life of the daemon.
pub fn spawn(handle: Handle) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let h = handle.clone();
    tokio::spawn(async move {
        while let Some(cmd) = rx.recv().await {
            match cmd {
                Cmd::Show => drop(tokio::task::spawn_blocking(instance::show_or_launch)),
                Cmd::StartAll => drop(
                    h.call(Request::Resume {
                        ids: Selection::All,
                    })
                    .await,
                ),
                Cmd::PauseAll => drop(
                    h.call(Request::Pause {
                        ids: Selection::All,
                    })
                    .await,
                ),
                Cmd::Quit => {
                    // Close the window first, or it would start the service again.
                    let _ = tokio::task::spawn_blocking(|| instance::send("quit")).await;
                    h.call(Request::Shutdown).await;
                }
            }
        }
    });
    tokio::spawn(run(handle, tx));
}

async fn run(handle: Handle, tx: mpsc::UnboundedSender<Cmd>) {
    let mut tray: Option<ksni::Handle<Tray>> = None;
    let mut retry_at = tokio::time::Instant::now();
    let mut warned = false;
    loop {
        let wanted = matches!(handle.call(Request::GetConfig).await, Response::Config { settings } if settings.tray);
        let downloads = match handle.call(Request::List).await {
            Response::List { downloads } => downloads,
            _ => Vec::new(),
        };
        let summary = summary(&downloads);
        match (&tray, wanted) {
            (Some(t), true) if t.is_closed() => tray = None,
            (Some(t), true) => {
                t.update(|tr| {
                    if tr.summary != summary {
                        tr.summary = summary;
                    }
                })
                .await;
            }
            (Some(t), false) => {
                t.shutdown().await;
                tray = None;
                set_flag(false);
            }
            (None, true) if tokio::time::Instant::now() >= retry_at => {
                match (Tray {
                    summary,
                    tx: tx.clone(),
                })
                .spawn()
                .await
                {
                    Ok(t) => {
                        tracing::info!("tray icon shown");
                        set_flag(true);
                        tray = Some(t);
                        warned = false;
                    }
                    Err(e) => {
                        if !warned {
                            tracing::warn!("no tray icon: {e}");
                            warned = true;
                        }
                        retry_at = tokio::time::Instant::now() + RETRY;
                    }
                }
            }
            _ => {}
        }
        tokio::time::sleep(TICK).await;
    }
}

fn set_flag(on: bool) {
    let path = instance::tray_flag_path();
    let _ = if on {
        std::fs::write(path, b"")
    } else {
        std::fs::remove_file(path)
    };
}

/// Removes the "tray is shown" flag (daemon exit).
pub fn clear_flag() {
    set_flag(false);
}

fn summary(downloads: &[Download]) -> String {
    let running: Vec<&Download> = downloads
        .iter()
        .filter(|d| d.state == State::Running)
        .collect();
    let queued = downloads
        .iter()
        .filter(|d| d.state == State::Queued)
        .count();
    let failed = downloads
        .iter()
        .filter(|d| d.state == State::Failed)
        .count();
    let mut parts = Vec::new();
    if running.is_empty() {
        parts.push("Idle".to_string());
    } else {
        let speed: u64 = running.iter().map(|d| d.speed).sum();
        let (done, total) = running
            .iter()
            .filter_map(|d| d.total.map(|t| (d.downloaded, t)))
            .fold((0, 0), |(a, b), (d, t)| (a + d, b + t));
        let pct = (done * 100)
            .checked_div(total)
            .map(|p| format!(", {p}%"))
            .unwrap_or_default();
        parts.push(format!(
            "{} downloading, {}/s{pct}",
            running.len(),
            human(speed)
        ));
    }
    if queued > 0 {
        parts.push(format!("{queued} queued"));
    }
    if failed > 0 {
        parts.push(format!("{failed} failed"));
    }
    parts.join(" · ")
}
