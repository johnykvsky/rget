//! The desktop window. It is a client of the background service like the CLI: closing it
//! leaves downloads running.

mod app;
mod backend;
mod dialogs;
mod logic;
mod system_theme;

/// Opens the window; returns when it is closed. If one is already open, brings it to the front.
pub fn run() -> anyhow::Result<()> {
    use anyhow::Context;
    use std::os::unix::fs::PermissionsExt;

    let runtime = rget_core::paths::runtime_dir();
    rget_core::paths::ensure_private_dir(&runtime)
        .with_context(|| format!("cannot use {}", runtime.display()))?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(crate::instance::lock_path())?;
    // Another window holds the lock: ask it to come forward. It may still be starting,
    // so give it a moment to answer.
    for attempt in 0.. {
        match lock.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) if crate::instance::send("show") => {
                return Ok(());
            }
            Err(std::fs::TryLockError::WouldBlock) if attempt < 20 => {
                std::thread::sleep(std::time::Duration::from_millis(250))
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                anyhow::bail!("another rget window is starting but does not answer")
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(e).context("cannot lock"),
        }
    }
    let socket = crate::instance::socket_path();
    let _ = std::fs::remove_file(&socket); // left over; we hold the lock
    let listener = std::os::unix::net::UnixListener::bind(&socket)
        .with_context(|| format!("cannot listen on {}", socket.display()))?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("rget")
            .with_app_id("rget")
            .with_inner_size([900.0, 560.0])
            .with_min_inner_size([560.0, 320.0])
            .with_drag_and_drop(true)
            .with_icon(egui::IconData {
                rgba: crate::icon::rgba(64),
                width: 64,
                height: 64,
            }),
        persistence_path: Some(rget_core::paths::data_dir().join("gui.ron")),
        // Added by the app when it is needed.
        system_font_fallback: false,
        ..Default::default()
    };
    let result = eframe::run_native(
        "rget",
        options,
        Box::new(|cc| Ok(Box::new(app::App::new(cc, listener)))),
    )
    .map_err(|e| anyhow::anyhow!("could not open the window: {e}"));
    let _ = std::fs::remove_file(&socket);
    drop(lock);
    result
}
