mod autostart;
mod cli;
mod client;
mod daemon;
mod fmt;
mod get;
mod gui;
mod icon;
mod instance;
mod notify;
mod tray;
mod tray_icon;

use std::io::IsTerminal;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use rget_core::model::Id;

#[derive(Parser)]
#[command(name = "rget", version, about = "A simple, reliable download manager")]
struct Cli {
    /// Without a command, rget opens its window.
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Open the window (the same as running rget without a command).
    Gui,
    /// Add downloads to the queue (starts the background service if needed).
    Add(cli::AddArgs),
    /// List downloads.
    #[command(alias = "list")]
    Ls(cli::LsArgs),
    /// Show everything about one download.
    Info {
        id: Id,
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
    },
    /// Pause downloads.
    Pause(cli::Targets),
    /// Resume paused or failed downloads.
    Resume(cli::Targets),
    /// Remove downloads from the list (files are kept unless --delete-files).
    #[command(alias = "remove")]
    Rm(cli::RmArgs),
    /// Remove finished downloads from the list (files are kept).
    Clean,
    /// Show or change settings: `rget config`, `rget config KEY`, `rget config KEY VALUE`.
    Config {
        key: Option<String>,
        value: Option<String>,
    },
    /// Live view of the downloads.
    Watch,
    /// Download one URL in the foreground, without the background service.
    /// Ctrl-C pauses; run the same command again to resume.
    Get(get::GetArgs),
    /// Run the background service in the foreground (it normally starts by itself).
    Daemon,
    /// Stop the background service. Running downloads continue when it starts again.
    Shutdown,
    /// Print a shell completion script: `rget completions bash > ~/.local/share/bash-completion/completions/rget`.
    #[command(hide = true)]
    Completions { shell: clap_complete::Shell },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let command = match cli.command {
        Some(c) => c,
        None if has_display() => Command::Gui,
        None => {
            use clap::CommandFactory;
            let _ = Cli::command().print_help();
            return ExitCode::from(2);
        }
    };
    init_logging(matches!(command, Command::Daemon));
    if let Command::Completions { shell } = command {
        use clap::CommandFactory;
        let mut script = Vec::new();
        clap_complete::generate(shell, &mut Cli::command(), "rget", &mut script);
        return report(cli::out(&String::from_utf8_lossy(&script)).map_err(Into::into));
    }
    if let Command::Gui = command {
        // The window must own the main thread; it runs its own small runtime for the IPC.
        return report(gui::run());
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    runtime.block_on(run(command))
}

fn has_display() -> bool {
    std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some()
}

async fn run(command: Command) -> ExitCode {
    let result = match command {
        Command::Gui => unreachable!("handled in main"),
        Command::Get(args) => return get::get(args).await,
        Command::Add(a) => cli::add(a).await,
        Command::Ls(a) => cli::ls(a).await,
        Command::Info { id, json } => cli::info(id, json).await,
        Command::Pause(t) => cli::pause(t).await,
        Command::Resume(t) => cli::resume(t).await,
        Command::Rm(a) => cli::rm(a).await,
        Command::Clean => cli::clean().await,
        Command::Config { key, value } => cli::config(key, value).await,
        Command::Watch => cli::watch().await,
        Command::Daemon => daemon::run().await,
        Command::Shutdown => cli::shutdown().await,
        Command::Completions { .. } => unreachable!("handled in main"),
    };
    report(result)
}

fn report(result: anyhow::Result<()>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) if is_broken_pipe(&e) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("rget: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// Whoever read our output has seen enough, e.g. `rget ls | head`.
fn is_broken_pipe(e: &anyhow::Error) -> bool {
    e.downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.kind() == std::io::ErrorKind::BrokenPipe)
}

/// `RGET_LOG=debug` (or e.g. `rget_core=trace`) prints diagnostics to stderr.
/// The daemon logs at `info` by default.
fn init_logging(daemon: bool) {
    let filter = match tracing_subscriber::EnvFilter::try_from_env("RGET_LOG") {
        Ok(f) => f,
        Err(_) if daemon => tracing_subscriber::EnvFilter::new("info"),
        Err(_) => return,
    };
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(std::io::stderr().is_terminal())
        .with_writer(std::io::stderr)
        .init();
}
