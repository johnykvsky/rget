//! Desktop notifications (freedesktop D-Bus), shown by the daemon.
//!
//! Downloads that finish within a second of each other share one notification, so adding a
//! batch of small files does not flood the screen. Clicking a notification opens the folder.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use rget_core::manager::Event;
use tokio::sync::mpsc::UnboundedReceiver;

use crate::fmt::human;

/// Events arriving within this window are shown together.
const GATHER: Duration = Duration::from_secs(1);
/// At most this many names are listed in a combined notification.
const MAX_NAMES: usize = 5;

#[zbus::proxy(
    interface = "org.freedesktop.Notifications",
    default_service = "org.freedesktop.Notifications",
    default_path = "/org/freedesktop/Notifications"
)]
trait Notifications {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app_name: &str,
        replaces_id: u32,
        app_icon: &str,
        summary: &str,
        body: &str,
        actions: &[&str],
        hints: HashMap<&str, zbus::zvariant::Value<'_>>,
        expire_timeout: i32,
    ) -> zbus::Result<u32>;

    #[zbus(signal)]
    fn action_invoked(&self, id: u32, action_key: String) -> zbus::Result<()>;

    #[zbus(signal)]
    fn notification_closed(&self, id: u32, reason: u32) -> zbus::Result<()>;
}

/// Shows notifications for events until the channel closes. Without a desktop session
/// (no D-Bus, no notification service) it logs once and quietly drops the events.
pub fn spawn(rx: UnboundedReceiver<Event>) {
    tokio::spawn(async move {
        if let Err(e) = run(rx).await {
            tracing::warn!("desktop notifications are not available: {e}");
        }
    });
}

async fn run(mut rx: UnboundedReceiver<Event>) -> zbus::Result<()> {
    let conn = zbus::Connection::session().await?;
    let proxy = NotificationsProxy::new(&conn).await?;
    // Which folder each shown notification opens when clicked.
    let folders: Arc<Mutex<HashMap<u32, PathBuf>>> = Arc::default();
    listen_for_clicks(&proxy, folders.clone()).await?;

    while let Some(first) = rx.recv().await {
        let mut events = vec![first];
        let deadline = tokio::time::Instant::now() + GATHER;
        while let Ok(Some(e)) = tokio::time::timeout_at(deadline, rx.recv()).await {
            events.push(e);
        }
        let n = Notification::from_events(&events);
        let actions: &[&str] = if n.folder.is_some() {
            &["default", "Open folder"]
        } else {
            &[]
        };
        let hints = HashMap::from([
            ("category", zbus::zvariant::Value::from(n.category)),
            ("desktop-entry", zbus::zvariant::Value::from("rget")),
            ("urgency", zbus::zvariant::Value::from(1u8)),
        ]);
        match proxy
            .notify("rget", 0, n.icon, &n.summary, &n.body, actions, hints, -1)
            .await
        {
            Ok(id) => {
                if let Some(folder) = n.folder {
                    folders.lock().expect("folders lock").insert(id, folder);
                }
            }
            Err(e) => tracing::warn!("could not show a notification: {e}"),
        }
    }
    Ok(())
}

async fn listen_for_clicks(
    proxy: &NotificationsProxy<'_>,
    folders: Arc<Mutex<HashMap<u32, PathBuf>>>,
) -> zbus::Result<()> {
    let mut clicks = proxy.receive_action_invoked().await?;
    let mut closes = proxy.receive_notification_closed().await?;
    tokio::spawn(async move {
        loop {
            tokio::select! {
                Some(click) = clicks.next() => {
                    let Ok(args) = click.args() else { continue };
                    let folder = folders.lock().expect("folders lock").get(&args.id).cloned();
                    if let Some(folder) = folder {
                        open_folder(&folder);
                    }
                }
                Some(closed) = closes.next() => {
                    if let Ok(args) = closed.args() {
                        folders.lock().expect("folders lock").remove(&args.id);
                    }
                }
                else => break,
            }
        }
    });
    Ok(())
}

fn open_folder(folder: &Path) {
    match tokio::process::Command::new("xdg-open").arg(folder).spawn() {
        // Reap the child when it exits.
        Ok(mut child) => drop(tokio::spawn(async move { child.wait().await })),
        Err(e) => tracing::warn!("could not open {}: {e}", folder.display()),
    }
}

#[derive(Debug, PartialEq)]
struct Notification {
    summary: String,
    body: String,
    icon: &'static str,
    category: &'static str,
    /// Opened on click.
    folder: Option<PathBuf>,
}

impl Notification {
    fn from_events(events: &[Event]) -> Notification {
        if let [single] = events {
            return match single {
                Event::Finished {
                    name, path, size, ..
                } => Notification {
                    summary: "Download finished".into(),
                    body: format!("{} ({})", escape(name), human(*size)),
                    icon: "folder-download",
                    category: "transfer.complete",
                    folder: path.parent().map(Path::to_path_buf),
                },
                Event::Failed {
                    name, dir, error, ..
                } => Notification {
                    summary: "Download failed".into(),
                    body: format!("{}\n{}", escape(name), escape(error)),
                    icon: "dialog-error",
                    category: "transfer.error",
                    folder: Some(dir.clone()),
                },
            };
        }
        let finished = events
            .iter()
            .filter(|e| matches!(e, Event::Finished { .. }))
            .count();
        let failed = events.len() - finished;
        let summary = match (finished, failed) {
            (f, 0) => format!("{f} downloads finished"),
            (0, e) => format!("{e} downloads failed"),
            (f, e) => format!("{f} downloads finished, {e} failed"),
        };
        let mut lines: Vec<String> = events
            .iter()
            .take(MAX_NAMES)
            .map(|e| match e {
                Event::Finished { name, .. } => format!("✓ {}", escape(name)),
                Event::Failed { name, .. } => format!("✗ {}", escape(name)),
            })
            .collect();
        if events.len() > MAX_NAMES {
            lines.push(format!("and {} more", events.len() - MAX_NAMES));
        }
        // One folder for all of them? Then clicking opens it.
        let folders: Vec<PathBuf> = events
            .iter()
            .filter_map(|e| match e {
                Event::Finished { path, .. } => path.parent().map(Path::to_path_buf),
                Event::Failed { dir, .. } => Some(dir.clone()),
            })
            .collect();
        let folder = folders
            .first()
            .filter(|f| folders.iter().all(|g| g == *f))
            .cloned();
        Notification {
            summary,
            body: lines.join("\n"),
            icon: if failed > 0 {
                "dialog-warning"
            } else {
                "folder-download"
            },
            category: if failed > 0 {
                "transfer.error"
            } else {
                "transfer.complete"
            },
            folder,
        }
    }
}

/// Notification bodies may be interpreted as simple markup.
fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn done(name: &str, dir: &str) -> Event {
        Event::Finished {
            id: 1,
            name: name.into(),
            path: Path::new(dir).join(name),
            size: 2048,
        }
    }

    fn failed(name: &str, dir: &str) -> Event {
        Event::Failed {
            id: 2,
            name: name.into(),
            dir: dir.into(),
            error: "HTTP 404".into(),
        }
    }

    #[test]
    fn single() {
        let n = Notification::from_events(&[done("a<b>.iso", "/dl")]);
        assert_eq!(n.summary, "Download finished");
        assert_eq!(n.body, "a&lt;b&gt;.iso (2.0 KiB)");
        assert_eq!(n.folder.as_deref(), Some(Path::new("/dl")));
        let n = Notification::from_events(&[failed("x.bin", "/dl")]);
        assert_eq!(
            (n.summary.as_str(), n.icon),
            ("Download failed", "dialog-error")
        );
        assert!(n.body.contains("HTTP 404"));
    }

    #[test]
    fn grouped() {
        let events: Vec<Event> = (0..7)
            .map(|i| done(&format!("f{i}"), "/dl"))
            .chain([failed("bad", "/dl")])
            .collect();
        let n = Notification::from_events(&events);
        assert_eq!(n.summary, "7 downloads finished, 1 failed");
        assert_eq!(n.body.lines().count(), 6);
        assert!(n.body.ends_with("and 3 more"));
        assert_eq!(n.folder.as_deref(), Some(Path::new("/dl")));

        let n = Notification::from_events(&[done("a", "/one"), done("b", "/two")]);
        assert_eq!(n.summary, "2 downloads finished");
        assert_eq!(n.folder, None, "different folders: nothing to open");
    }
}
