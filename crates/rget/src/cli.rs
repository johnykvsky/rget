//! Commands that talk to the daemon: add, ls, info, pause, resume, rm, clean, config, watch, shutdown.

use std::collections::HashSet;
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, bail};
use clap::Args;
use rget_core::Checksum;
use rget_core::ipc::{Request, Response, Selection};
use rget_core::model::{Download, Id, NewDownload, Options, Settings, State};
use rget_core::urls;

use crate::client::{call, connect};
use crate::fmt::{hms, human};

/// Prints to standard output. Unlike `print!`, a reader that stops early (`rget ls | head`)
/// is an error and not a crash; `main` ends quietly then.
pub fn out(text: &str) -> std::io::Result<()> {
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(text.as_bytes())?;
    stdout.flush()
}

macro_rules! outln {
    ($($arg:tt)*) => { out(&format!("{}\n", format_args!($($arg)*)))? };
}

/// Request options shared by `add` and `get`.
#[derive(Args, Clone, Default)]
pub struct RequestOpts {
    /// Parallel connections for this file, 1-16 (default: the `connections` setting).
    #[arg(short = 'c', long, value_parser = clap::value_parser!(u32).range(1..=16))]
    pub connections: Option<u32>,
    /// Verify the finished file, e.g. sha256=HEX (also sha1, md5).
    #[arg(long)]
    pub checksum: Option<Checksum>,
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
}

impl RequestOpts {
    pub fn parsed_headers(&self) -> anyhow::Result<Vec<(String, String)>> {
        self.headers
            .iter()
            .map(|h| match h.split_once(':') {
                Some((k, v)) if !k.trim().is_empty() => {
                    Ok((k.trim().to_string(), v.trim().to_string()))
                }
                _ => bail!("bad header {h:?}, expected \"Name: value\""),
            })
            .collect()
    }

    fn to_options(&self) -> anyhow::Result<Options> {
        Ok(Options {
            referer: self.referer.clone(),
            user_agent: self.user_agent.clone(),
            cookie: self.cookie.clone(),
            headers: self.parsed_headers()?,
            checksum: self.checksum.clone(),
            connections: self.connections,
        })
    }
}

#[derive(Args)]
pub struct AddArgs {
    /// URLs to download.
    #[arg(value_name = "URL", required_unless_present_any = ["input", "clipboard"])]
    urls: Vec<String>,
    /// Also add every URL found in FILE (`-` reads standard input). Lines starting with # are skipped.
    #[arg(short = 'i', long = "input", value_name = "FILE")]
    input: Option<PathBuf>,
    /// Also add every URL found in the clipboard.
    #[arg(long)]
    clipboard: bool,
    /// With -i/--clipboard: keep only URLs containing TEXT (case-insensitive), e.g. --filter .iso
    #[arg(long, value_name = "TEXT")]
    filter: Option<String>,
    /// With -i/--clipboard: add everything found without asking.
    #[arg(short = 'y', long)]
    yes: bool,
    /// Destination folder (default: the `download-dir` setting).
    #[arg(short = 'd', long)]
    dir: Option<PathBuf>,
    /// Filename (only with a single URL).
    #[arg(short = 'o', long)]
    output: Option<String>,
    /// Add paused instead of starting when a slot is free.
    #[arg(long)]
    paused: bool,
    /// Add even if the URL is already in the list.
    #[arg(long)]
    force: bool,
    #[command(flatten)]
    opts: RequestOpts,
}

pub async fn add(mut args: AddArgs) -> anyhow::Result<()> {
    let from_stdin = args.input.as_deref() == Some(std::path::Path::new("-"));
    let mut found = Vec::new();
    if let Some(path) = &args.input {
        let text = if from_stdin {
            std::io::read_to_string(std::io::stdin()).context("cannot read standard input")?
        } else {
            std::fs::read_to_string(path)
                .with_context(|| format!("cannot read {}", path.display()))?
        };
        found.extend(urls::extract(&text));
    }
    if args.clipboard {
        found.extend(urls::extract(&read_clipboard()?));
    }
    let mut seen: HashSet<String> = args.urls.iter().cloned().collect();
    found.retain(|u| seen.insert(u.clone()));
    if let Some(f) = &args.filter {
        found = urls::filter(found, f);
    }
    if found.is_empty() && args.urls.is_empty() {
        bail!("no URLs found");
    }
    let interactive = !args.yes && !from_stdin && found.len() > 1 && std::io::stdin().is_terminal();
    if interactive {
        found = pick(found)?;
        if found.is_empty() && args.urls.is_empty() {
            outln!("nothing selected");
            return Ok(());
        }
    }
    args.urls.extend(found);

    if args.output.is_some() && args.urls.len() > 1 {
        bail!("--output can only be used with a single URL");
    }
    let dir = match &args.dir {
        Some(d) => {
            Some(std::path::absolute(d).with_context(|| format!("bad folder {}", d.display()))?)
        }
        None => None,
    };
    if let Some(d) = dir.as_ref().filter(|d| d.to_str().is_none()) {
        bail!("the folder name is not valid UTF-8: {}", d.display());
    }
    let options = args.opts.to_options()?;
    let items = args
        .urls
        .iter()
        .map(|u| NewDownload {
            url: u.clone(),
            dir: dir.clone(),
            file_name: args.output.clone(),
            options: options.clone(),
        })
        .collect();
    let mut c = connect(true).await?;
    let Response::Added { ids, skipped } = call(
        &mut c,
        &Request::Add {
            items,
            force: args.force,
            paused: args.paused,
        },
    )
    .await?
    else {
        bail!("unexpected answer from the daemon");
    };
    for id in &ids {
        if let Response::Download { download: d } = call(&mut c, &Request::Get { id: *id }).await? {
            outln!("added #{id}  {}", d.url);
        }
    }
    for s in &skipped {
        eprintln!("skipped {}: {}", s.url, s.reason);
    }
    if ids.is_empty() {
        bail!("nothing added");
    }
    Ok(())
}

fn read_clipboard() -> anyhow::Result<String> {
    let mut clipboard = arboard::Clipboard::new().context("cannot open the clipboard")?;
    clipboard.get_text().context("the clipboard holds no text")
}

/// Shows the URLs and asks which to add.
fn pick(urls: Vec<String>) -> anyhow::Result<Vec<String>> {
    for (i, u) in urls.iter().enumerate() {
        eprintln!("{:>4}  {u}", i + 1);
    }
    loop {
        eprint!(
            "Add {} URLs? [Enter] all, n = none, or pick like 1-3,7: ",
            urls.len()
        );
        std::io::stderr().flush()?;
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line)? == 0 {
            return Ok(Vec::new()); // end of input
        }
        match line.trim().to_ascii_lowercase().as_str() {
            "" | "y" | "yes" | "a" | "all" => return Ok(urls),
            "n" | "no" | "none" | "q" => return Ok(Vec::new()),
            sel => match parse_selection(sel, urls.len()) {
                Ok(picked) => return Ok(picked.into_iter().map(|i| urls[i].clone()).collect()),
                Err(e) => eprintln!("{e}"),
            },
        }
    }
}

/// Parses "1-3, 7 9" into zero-based indexes (sorted, unique) for a list of `n` items.
fn parse_selection(s: &str, n: usize) -> Result<Vec<usize>, String> {
    let mut picked = std::collections::BTreeSet::new();
    for part in s.split([',', ' ']).map(str::trim).filter(|p| !p.is_empty()) {
        let num = |x: &str| -> Result<usize, String> {
            match x.trim().parse::<usize>() {
                Ok(v) if (1..=n).contains(&v) => Ok(v),
                _ => Err(format!("{x:?} is not a number from 1 to {n}")),
            }
        };
        let (lo, hi) = match part.split_once('-') {
            Some((a, b)) => (num(a)?, num(b)?),
            None => (num(part)?, num(part)?),
        };
        if lo > hi {
            return Err(format!("{part:?}: the range is backwards"));
        }
        picked.extend(lo - 1..hi);
    }
    if picked.is_empty() {
        return Err("nothing picked".into());
    }
    Ok(picked.into_iter().collect())
}

#[derive(Args)]
pub struct LsArgs {
    /// Machine-readable output.
    #[arg(long)]
    json: bool,
    /// Only these states (repeatable): queued, running, paused, done, failed.
    #[arg(short = 's', long = "state", value_parser = parse_state)]
    states: Vec<State>,
}

fn parse_state(s: &str) -> Result<State, String> {
    State::parse(s)
        .ok_or_else(|| format!("unknown state {s:?}: use queued, running, paused, done or failed"))
}

pub async fn ls(args: LsArgs) -> anyhow::Result<()> {
    let mut downloads = list(&mut connect(true).await?).await?;
    if !args.states.is_empty() {
        downloads.retain(|d| args.states.contains(&d.state));
    }
    if args.json {
        outln!("{}", serde_json::to_string_pretty(&downloads)?);
    } else {
        out(&table(&downloads))?;
    }
    Ok(())
}

async fn list(c: &mut rget_core::ipc::Client) -> anyhow::Result<Vec<Download>> {
    match call(c, &Request::List).await? {
        Response::List { downloads } => Ok(downloads),
        _ => bail!("unexpected answer from the daemon"),
    }
}

fn table(downloads: &[Download]) -> String {
    if downloads.is_empty() {
        return "no downloads\n".into();
    }
    let mut out = format!(
        "{:>4}  {:<8} {:>6}  {:>21}  {:>11}  {:>7}  {}\n",
        "ID", "STATE", "DONE", "SIZE", "SPEED", "ETA", "NAME"
    );
    for d in downloads {
        let pct = match d.total {
            Some(t) if t > 0 => format!("{:.1}%", d.downloaded as f64 * 100.0 / t as f64),
            _ if d.state == State::Done => "100%".into(),
            _ => "".into(),
        };
        let size = match (d.state, d.total) {
            (State::Done, Some(t)) => human(t),
            (_, Some(t)) => format!("{} / {}", human(d.downloaded), human(t)),
            (_, None) if d.downloaded > 0 => human(d.downloaded),
            _ => "".into(),
        };
        let running = d.state == State::Running;
        let speed = if running && d.speed > 0 {
            format!("{}/s", human(d.speed))
        } else {
            d.average_speed()
                .map(|s| format!("{}/s", human(s)))
                .unwrap_or_default()
        };
        let eta = d.eta().map(|s| hms(s as f64)).unwrap_or_default();
        let mut name = d.display_name();
        if let Some(e) = d.error.as_ref().filter(|_| d.state == State::Failed) {
            name.push_str(&format!("  ({e})"));
        } else if let Some(n) = d.note.as_ref().filter(|_| running) {
            name.push_str(&format!("  ({n})"));
        }
        out.push_str(&format!(
            "{:>4}  {:<8} {:>6}  {:>21}  {:>11}  {:>7}  {}\n",
            d.id,
            d.state.as_str(),
            pct,
            size,
            speed,
            eta,
            name
        ));
    }
    out
}

pub async fn info(id: Id, json: bool) -> anyhow::Result<()> {
    let mut c = connect(true).await?;
    let Response::Download { download: d } = call(&mut c, &Request::Get { id }).await? else {
        bail!("unexpected answer from the daemon");
    };
    if json {
        outln!("{}", serde_json::to_string_pretty(&d)?);
        return Ok(());
    }
    let mut rows: Vec<(&str, String)> = vec![
        ("id", d.id.to_string()),
        ("state", d.state.as_str().to_string()),
        ("url", d.url.clone()),
        ("folder", d.dir.display().to_string()),
        (
            "file",
            d.file_name
                .clone()
                .unwrap_or_else(|| "(not known yet)".into()),
        ),
    ];
    let progress = match d.total {
        Some(t) => format!("{} / {}", human(d.downloaded), human(t)),
        None => human(d.downloaded),
    };
    rows.push(("progress", progress));
    if d.state == State::Running {
        rows.push(("speed", format!("{}/s", human(d.speed))));
        rows.push(("connections", d.connections.to_string()));
        if let Some(eta) = d.eta() {
            rows.push(("eta", hms(eta as f64)));
        }
        if d.retries > 0 {
            rows.push(("retries", d.retries.to_string()));
        }
        if let Some(n) = &d.note {
            rows.push(("status", n.clone()));
        }
    }
    if let Some(e) = &d.error {
        rows.push(("error", e.clone()));
    }
    if let Some(c) = &d.options.checksum {
        let verified = if d.state == State::Done {
            " (verified)"
        } else {
            ""
        };
        rows.push(("checksum", format!("{c}{verified}")));
    }
    if let Some(s) = &d.sha256 {
        rows.push(("sha256", s.clone()));
    }
    if let Some(n) = d.options.connections {
        rows.push(("max connections", n.to_string()));
    }
    if let Some(r) = &d.options.referer {
        rows.push(("referer", r.clone()));
    }
    if let Some(u) = &d.options.user_agent {
        rows.push(("user agent", u.clone()));
    }
    if d.options.cookie.is_some() {
        rows.push(("cookie", "(set)".into()));
    }
    for (k, v) in &d.options.headers {
        let v = if is_secret_header(k) { "(set)" } else { v };
        rows.push(("header", format!("{k}: {v}")));
    }
    rows.push(("added", time(d.added_at)));
    if let Some(t) = d.finished_at {
        rows.push(("finished", time(t)));
    }
    if let Some(s) = d.average_speed() {
        rows.push(("average speed", format!("{}/s", human(s))));
    }
    for (k, v) in rows {
        outln!("{k:>15}  {v}");
    }
    Ok(())
}

/// Headers that log you in: not for the screen (`--json` has them).
fn is_secret_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    ["auth", "cookie", "token", "secret", "key", "password"]
        .iter()
        .any(|s| name.contains(s))
}

fn time(unix: i64) -> String {
    httpdate::fmt_http_date(std::time::UNIX_EPOCH + Duration::from_secs(unix.max(0) as u64))
}

#[derive(Args)]
pub struct Targets {
    /// Download ids (see `rget ls`).
    #[arg(value_name = "ID", required_unless_present = "all")]
    ids: Vec<Id>,
    /// All downloads.
    #[arg(short, long, conflicts_with = "ids")]
    all: bool,
}

impl Targets {
    fn selection(&self) -> Selection {
        if self.all {
            Selection::All
        } else {
            Selection::Ids(self.ids.clone())
        }
    }
}

pub async fn pause(t: Targets) -> anyhow::Result<()> {
    let n = count(Request::Pause { ids: t.selection() }).await?;
    outln!("paused {n}");
    Ok(())
}

pub async fn resume(t: Targets) -> anyhow::Result<()> {
    let n = count(Request::Resume { ids: t.selection() }).await?;
    outln!("resumed {n}");
    Ok(())
}

#[derive(Args)]
pub struct RmArgs {
    #[command(flatten)]
    targets: Targets,
    /// Also delete the downloaded file and any partial data.
    #[arg(long = "delete-files", alias = "delete-file")]
    delete_files: bool,
}

pub async fn rm(args: RmArgs) -> anyhow::Result<()> {
    let n = count(Request::Remove {
        ids: args.targets.selection(),
        delete_files: args.delete_files,
    })
    .await?;
    outln!(
        "removed {n}{}",
        if args.delete_files {
            " (with files)"
        } else {
            ""
        }
    );
    Ok(())
}

pub async fn clean() -> anyhow::Result<()> {
    let n = count(Request::Clean).await?;
    outln!("removed {n} finished download(s) from the list");
    Ok(())
}

async fn count(req: Request) -> anyhow::Result<usize> {
    match call(&mut connect(true).await?, &req).await? {
        Response::Count { count } => Ok(count),
        _ => bail!("unexpected answer from the daemon"),
    }
}

pub async fn config(key: Option<String>, value: Option<String>) -> anyhow::Result<()> {
    // Not a service setting: a file in your autostart folder.
    if key.as_deref() == Some("autostart") {
        if let Some(v) = value {
            let on = match v.trim().to_ascii_lowercase().as_str() {
                "on" | "yes" | "true" | "1" => true,
                "off" | "no" | "false" | "0" => false,
                _ => bail!("autostart must be on or off"),
            };
            crate::autostart::set(on)?;
        }
        outln!(
            "{}",
            if crate::autostart::is_enabled() {
                "on"
            } else {
                "off"
            }
        );
        return Ok(());
    }
    let mut c = connect(true).await?;
    let req = match (&key, value) {
        (Some(k), Some(v)) => Request::SetConfig {
            key: k.clone(),
            value: v,
        },
        _ => Request::GetConfig,
    };
    let Response::Config { settings } = call(&mut c, &req).await? else {
        bail!("unexpected answer from the daemon");
    };
    match key {
        Some(k) => match settings.get(&k) {
            Some(v) => outln!("{v}"),
            None => bail!(
                "unknown setting {k:?} (known: {}, autostart)",
                Settings::KEYS.join(", ")
            ),
        },
        None => {
            for k in Settings::KEYS {
                outln!("{k:>13}  {}", settings.get(k).unwrap_or_default());
            }
            let autostart = if crate::autostart::is_enabled() {
                "on"
            } else {
                "off"
            };
            outln!("{:>13}  {autostart}", "autostart");
        }
    }
    Ok(())
}

/// Live view of the list until Ctrl-C.
pub async fn watch() -> anyhow::Result<()> {
    let mut c = connect(true).await?;
    let tty = std::io::stdout().is_terminal();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break,
            _ = tick.tick() => {}
        }
        let downloads = list(&mut c).await?;
        let running = downloads
            .iter()
            .filter(|d| d.state == State::Running)
            .count();
        let queued = downloads
            .iter()
            .filter(|d| d.state == State::Queued)
            .count();
        let speed: u64 = downloads.iter().map(|d| d.speed).sum();
        let mut screen = String::new();
        if tty {
            screen.push_str("\x1b[H\x1b[2J"); // home + clear screen
        }
        screen.push_str(&table(&downloads));
        screen.push_str(&format!(
            "\n{running} running, {queued} queued, {}/s total   (Ctrl-C to quit)\n",
            human(speed)
        ));
        out(&screen)?;
    }
    Ok(())
}

pub async fn shutdown() -> anyhow::Result<()> {
    let socket = rget_core::paths::socket_path();
    let Ok(mut c) = rget_core::ipc::Client::connect(&socket).await else {
        outln!("the rget daemon is not running");
        return Ok(());
    };
    // No version check: shutting down an incompatible daemon must always work.
    call(&mut c, &Request::Shutdown).await?;
    outln!("the rget daemon stopped");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{is_secret_header, parse_selection};

    #[test]
    fn secret_headers() {
        for h in ["Authorization", "X-Api-Key", "Private-Token", "Cookie"] {
            assert!(is_secret_header(h), "{h}");
        }
        assert!(!is_secret_header("Accept-Language"));
    }

    #[test]
    fn selections() {
        assert_eq!(parse_selection("1-3,7", 9).unwrap(), [0, 1, 2, 6]);
        assert_eq!(parse_selection(" 2 2, 1 ", 3).unwrap(), [0, 1]);
        assert!(parse_selection("0", 3).is_err());
        assert!(parse_selection("4", 3).is_err());
        assert!(parse_selection("3-1", 3).is_err());
        assert!(parse_selection("x", 3).is_err());
        assert!(parse_selection(",", 3).is_err());
    }
}
