//! The tray icon, shown by the background service while it runs (setting `tray`).
//! Click: open the window. Menu: show, start all, pause all, quit.

use std::time::Duration;

use rget_core::ipc::{Request, Response, Selection};
use rget_core::manager::Handle;
use rget_core::model::{Download, State};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::fmt::human;
use crate::instance;
use crate::tray_icon::{Entry, Event, Look, Picture, TrayIcon};

/// How often the tooltip is refreshed and the setting checked.
const TICK: Duration = Duration::from_secs(2);
/// After a failure (no session bus), try again this much later.
const RETRY: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq)]
enum Cmd {
    Show,
    StartAll,
    PauseAll,
    Quit,
}

/// The menu entry that tells what is going on, like the tooltip.
const SUMMARY: &str = "summary";

fn look(summary: &str) -> Look {
    Look {
        id: "rget",
        title: "rget".into(),
        detail: summary.into(),
        pictures: [16, 22, 24, 32, 48, 64]
            .map(|size| Picture {
                size,
                argb: crate::icon::argb(size),
            })
            .into(),
        menu: vec![
            Entry::text(SUMMARY, summary),
            Entry::separator(),
            Entry::item("show", "Show rget").icon("window-new"),
            Entry::separator(),
            Entry::item("start", "Start all").icon("media-playback-start"),
            Entry::item("pause", "Pause all").icon("media-playback-pause"),
            Entry::separator(),
            Entry::item("quit", "Quit (stop downloads)").icon("application-exit"),
        ],
    }
}

fn command(event: Event) -> Option<Cmd> {
    match event {
        Event::Click | Event::Menu("show") => Some(Cmd::Show),
        Event::Menu("start") => Some(Cmd::StartAll),
        Event::Menu("pause") => Some(Cmd::PauseAll),
        Event::Menu("quit") => Some(Cmd::Quit),
        _ => None,
    }
}

struct Tray {
    icon: TrayIcon,
    /// Ends when the icon is dropped, or without a session bus.
    task: JoinHandle<zbus::Result<()>>,
}

impl Tray {
    fn start(summary: &str, tx: mpsc::UnboundedSender<Cmd>) -> Self {
        let (icon, run) = TrayIcon::new(look(summary), move |event| {
            if let Event::Online(shown) = event {
                tracing::info!("tray icon {}", if shown { "shown" } else { "not shown" });
                set_flag(shown);
            } else if let Some(cmd) = command(event) {
                let _ = tx.send(cmd);
            }
        });
        let task = tokio::spawn(run);
        Self { icon, task }
    }

    fn update(&self, summary: &str) {
        self.icon.set_detail(summary);
        self.icon.set_label(SUMMARY, summary);
    }

    /// Takes the icon away, if it is still there, and tells why it ended.
    async fn end(self) -> zbus::Result<()> {
        drop(self.icon);
        self.task.await.unwrap_or(Ok(()))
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
    let mut tray: Option<Tray> = None;
    let mut retry_at = tokio::time::Instant::now();
    let mut warned = false;
    loop {
        let wanted = matches!(handle.call(Request::GetConfig).await, Response::Config { settings } if settings.tray);
        let downloads = match handle.call(Request::List).await {
            Response::List { downloads } => downloads,
            _ => Vec::new(),
        };
        let summary = summary(&downloads);
        tray = match tray {
            Some(t) if !wanted || t.task.is_finished() => {
                if let Err(e) = t.end().await {
                    if !warned {
                        tracing::warn!("no tray icon: {e}");
                        warned = true;
                    }
                    retry_at = tokio::time::Instant::now() + RETRY;
                }
                None
            }
            Some(t) => {
                t.update(&summary);
                Some(t)
            }
            None if wanted && tokio::time::Instant::now() >= retry_at => {
                Some(Tray::start(&summary, tx.clone()))
            }
            None => None,
        };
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_icon_and_its_menu_send_commands() {
        let events = ["show", "start", "pause", "quit", SUMMARY].map(Event::Menu);
        assert_eq!(
            events.map(command),
            [
                Some(Cmd::Show),
                Some(Cmd::StartAll),
                Some(Cmd::PauseAll),
                Some(Cmd::Quit),
                None
            ]
        );
        assert_eq!(command(Event::Click), Some(Cmd::Show));
        assert_eq!(command(Event::MiddleClick), None);
    }
}
