//! Talking to the daemon, starting it when needed.

use std::fs::OpenOptions;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, bail};
use rget_core::ipc::{Client, PROTOCOL, Request, Response};
use rget_core::paths;

/// Logs bigger than this are started afresh when the daemon starts.
const MAX_LOG: u64 = 1024 * 1024;

/// Connects to the daemon. With `autostart`, starts it first if it is not running.
pub async fn connect(autostart: bool) -> anyhow::Result<Client> {
    let socket = paths::socket_path();
    let (client, pong) = match greet(&socket).await {
        Some(c) => c,
        None if autostart => {
            spawn_daemon()?;
            wait_for_daemon().await?
        }
        None => bail!("the rget daemon is not running"),
    };
    match pong {
        Response::Pong { protocol, .. } if protocol != PROTOCOL => bail!(
            "the running rget daemon is incompatible with this rget (protocol {protocol}, need {PROTOCOL}); \
             stop it with `rget shutdown` and try again"
        ),
        Response::Pong { version, .. } if version != env!("CARGO_PKG_VERSION") => eprintln!(
            "rget: note: the running daemon is version {version}, this is {}; `rget shutdown` restarts it on next use",
            env!("CARGO_PKG_VERSION")
        ),
        _ => {}
    }
    Ok(client)
}

/// Connects and checks that the daemon answers. One that is just stopping does not count:
/// it may still accept connections, but no requests.
pub async fn greet(socket: &Path) -> Option<(Client, Response)> {
    let mut client = Client::connect(socket).await.ok()?;
    match client.call(&Request::Ping).await {
        Ok(pong @ Response::Pong { .. }) => Some((client, pong)),
        _ => None,
    }
}

/// Sends a request; daemon-side errors become `Err`.
pub async fn call(client: &mut Client, req: &Request) -> anyhow::Result<Response> {
    match client
        .call(req)
        .await
        .context("lost connection to the rget daemon")?
    {
        Response::Error { message } => bail!(message),
        r => Ok(r),
    }
}

fn spawn_daemon() -> anyhow::Result<()> {
    let exe = crate::instance::program().context("cannot find the rget executable")?;
    paths::ensure_private_dir(&paths::data_dir())?;
    let log_path = paths::log_path();
    let too_big = std::fs::metadata(&log_path).is_ok_and(|m| m.len() > MAX_LOG);
    let log = OpenOptions::new()
        .create(true)
        .append(!too_big)
        .write(true)
        .truncate(too_big)
        .mode(0o600)
        .open(&log_path)
        .with_context(|| format!("cannot open {}", log_path.display()))?;
    Command::new(exe)
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log)
        // Own process group: Ctrl-C in this terminal must not stop the daemon.
        .process_group(0)
        // Not the folder rget was called from: that would keep e.g. a USB drive in use.
        .current_dir("/")
        .spawn()
        .context("cannot start the rget daemon")?;
    Ok(())
}

/// Waits longer than a new daemon waits for a stopping one (`daemon::LOCK_WAIT`).
async fn wait_for_daemon() -> anyhow::Result<(Client, Response)> {
    let socket = paths::socket_path();
    for _ in 0..160 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if let Some(c) = greet(&socket).await {
            return Ok(c);
        }
    }
    bail!(
        "the rget daemon did not start; see {}",
        paths::log_path().display()
    )
}
