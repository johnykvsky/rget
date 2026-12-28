//! `rget daemon`: the background service that owns the downloads.

use std::fs::OpenOptions;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use rget_core::ipc::{self, Request};
use rget_core::manager::{self, Tuning};
use rget_core::paths;
use rget_core::store::Store;
use tokio::net::UnixListener;
use tokio::signal::unix::{SignalKind, signal};
use tokio_util::sync::CancellationToken;

/// How long to wait for a daemon that is stopping. It answers `rget shutdown` before it
/// ends, and may then take 2 seconds more to send its last answers.
const LOCK_WAIT: Duration = Duration::from_secs(4);

pub async fn run() -> anyhow::Result<()> {
    let runtime = paths::runtime_dir();
    paths::ensure_private_dir(&runtime)
        .with_context(|| format!("cannot use {}", runtime.display()))?;

    // One daemon per user. The lock is released by the kernel when the process ends,
    // however it ends, so a crash never leaves a stale lock behind.
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(paths::lock_path())?;
    let socket = paths::socket_path();
    wait_for_lock(&lock, &socket).await?;

    let _ = std::fs::remove_file(&socket); // left over from a crash; we hold the lock
    let listener = UnixListener::bind(&socket)
        .with_context(|| format!("cannot listen on {}", socket.display()))?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;

    let list_lock = lock_list()?;
    let list = paths::list_path();
    let store = Store::open(&list).with_context(|| format!("cannot load {}", list.display()))?;
    let (events_tx, events_rx) = tokio::sync::mpsc::unbounded_channel();
    crate::notify::spawn(events_rx);
    let (handle, manager) = manager::start(store, Tuning::default(), Some(events_tx))?;
    crate::tray::spawn(handle.clone());
    let stop = CancellationToken::new();
    let server = tokio::spawn(ipc::serve(listener, handle.clone(), stop.clone()));

    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    tokio::spawn(async move {
        tokio::select! {
            _ = term.recv() => {}
            _ = int.recv() => {}
        }
        handle.call(Request::Shutdown).await;
    });

    tracing::info!(pid = std::process::id(), socket = %socket.display(), list = %list.display(), "rget daemon started");
    manager.await.context("download manager crashed")?;
    stop.cancel();
    let _ = server.await;
    let _ = std::fs::remove_file(&socket);
    crate::tray::clear_flag();
    tracing::info!("rget daemon stopped");
    drop((list_lock, lock));
    Ok(())
}

/// Takes the lock. Waits while its owner is stopping, but not for one that still answers.
async fn wait_for_lock(lock: &std::fs::File, socket: &Path) -> anyhow::Result<()> {
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) => {}
            Err(std::fs::TryLockError::Error(e)) => return Err(e).context("cannot lock"),
        }
        let greeting = tokio::time::timeout(Duration::from_secs(1), crate::client::greet(socket));
        let running = matches!(greeting.await, Ok(Some(_)));
        if running || Instant::now() >= deadline {
            bail!("another rget daemon is already running");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Keeps other services away from the list while the returned file is open.
fn lock_list() -> anyhow::Result<std::fs::File> {
    paths::ensure_private_dir(&paths::data_dir())?;
    let path = paths::list_lock_path();
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => bail!(
            "another rget daemon is already running with the same download list \
             (it uses a different XDG_RUNTIME_DIR)"
        ),
        // Some network filesystems have no locks.
        Err(std::fs::TryLockError::Error(e)) => {
            tracing::warn!("cannot lock {}: {e}", path.display());
        }
    }
    Ok(file)
}
