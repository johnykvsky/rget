//! `rget get`: one download in the foreground, without the daemon.

use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::Args;
use rget_core::model::Speed;
use rget_core::{Checksum, Error, Phase, Progress, Request};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::fmt::{hms, human};

#[derive(Args)]
pub struct GetArgs {
    pub url: String,
    /// Destination folder.
    #[arg(short = 'd', long, default_value = ".")]
    pub dir: PathBuf,
    /// Output filename (default: from the server or the URL).
    #[arg(short = 'o', long)]
    pub output: Option<String>,
    #[arg(long)]
    pub referer: Option<String>,
    #[arg(long)]
    pub user_agent: Option<String>,
    /// Cookie header value, e.g. "session=abc; lang=en".
    #[arg(long)]
    pub cookie: Option<String>,
    /// Extra header "Name: value" (repeatable).
    #[arg(short = 'H', long = "header", value_name = "HEADER")]
    pub headers: Vec<String>,
    /// Verify the finished file, e.g. sha256=HEX (also sha1, md5).
    #[arg(long)]
    pub checksum: Option<Checksum>,
    /// Parallel connections for this file (1-16).
    #[arg(short = 'c', long, default_value_t = 4, value_parser = clap::value_parser!(u32).range(1..=16))]
    pub connections: u32,
    /// Consecutive failed attempts before giving up.
    #[arg(long, default_value_t = 10)]
    pub retries: u32,
}

pub async fn get(args: GetArgs) -> ExitCode {
    let mut req = Request::new(args.url, args.dir);
    req.file_name = args.output;
    req.referer = args.referer;
    req.user_agent = args.user_agent;
    req.cookie = args.cookie;
    req.checksum = args.checksum;
    req.retry.max_retries = args.retries;
    req.connections = args.connections;
    for h in args.headers {
        match h.split_once(':') {
            Some((k, v)) => req.headers.push((k.to_string(), v.to_string())),
            None => {
                eprintln!("rget: bad header {h:?}, expected \"Name: value\"");
                return ExitCode::from(2);
            }
        }
    }

    let client = match rget_core::client() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("rget: {e}");
            return ExitCode::FAILURE;
        }
    };
    let (tx, rx) = watch::channel(Progress::default());
    let cancel = CancellationToken::new();
    {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                cancel.cancel();
            }
        });
    }
    let reporter = tokio::spawn(report(rx));
    let result = rget_core::download(&client, &req, &tx, &cancel).await;
    drop(tx);
    let _ = reporter.await;

    match result {
        Ok(fin) => {
            eprintln!("saved {} ({})", fin.path.display(), human(fin.size));
            if let Some(c) = fin.verified {
                eprintln!("checksum verified: {c}");
            }
            ExitCode::SUCCESS
        }
        Err(Error::Cancelled) => {
            eprintln!("paused; run the same command again to resume");
            ExitCode::from(130)
        }
        Err(e) => {
            eprintln!("rget: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Prints a progress line twice a second until the sender is dropped.
async fn report(mut rx: watch::Receiver<Progress>) {
    let tty = std::io::stderr().is_terminal();
    let mut speed = Speed::default();
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    let mut last_line = Instant::now();
    loop {
        tokio::select! {
            changed = rx.changed() => if changed.is_err() { break },
            _ = tick.tick() => {}
        }
        let p = rx.borrow().clone();
        let bps = speed.update(p.downloaded);
        let line = status_line(&p, bps);
        if tty {
            eprint!("\r\x1b[2K{line}");
        } else if last_line.elapsed() >= Duration::from_secs(5) {
            eprintln!("{line}");
            last_line = Instant::now();
        }
        let _ = std::io::stderr().flush();
    }
    if tty {
        eprintln!();
    }
}

fn status_line(p: &Progress, bps: f64) -> String {
    let name = p.file_name.as_deref().unwrap_or("…");
    let size = match p.total {
        Some(t) if t > 0 => format!(
            "{:5.1}%  {} / {}",
            p.downloaded as f64 * 100.0 / t as f64,
            human(p.downloaded),
            human(t)
        ),
        _ => human(p.downloaded),
    };
    let state = match p.phase {
        Phase::Connecting => "connecting".to_string(),
        Phase::Downloading => {
            let eta = p
                .total
                .filter(|_| bps > 1.0)
                .map(|t| format!("  ETA {}", hms(t.saturating_sub(p.downloaded) as f64 / bps)))
                .unwrap_or_default();
            format!("{}/s  {} conn{eta}", human(bps as u64), p.connections)
        }
        Phase::Retrying => format!(
            "retry #{}: {}",
            p.retries,
            p.last_error.as_deref().unwrap_or("")
        ),
        Phase::Verifying => "verifying".to_string(),
        Phase::Done => "done".to_string(),
    };
    format!("{name}  {size}  {state}")
}
