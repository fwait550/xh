mod protocol;
mod server;
mod session;
mod store;
mod transport;

use anyhow::{Context, Result, bail};
use clap::{CommandFactory, Parser, Subcommand};
use protocol::{Reply, Request, safe_text};
use std::{
    io::{self, Write},
    process::ExitCode,
};
use transport::{Profile, rpc};

#[derive(Parser)]
#[command(
    name = "xh",
    version,
    about = "X Harness — local session service",
    after_help = "Set XH_HOME to an absolute private directory to isolate another profile."
)]
struct Cli {
    /// Print JSON.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Manage the local session service. It normally starts automatically.
    Server {
        #[command(subcommand)]
        action: ServerCommand,
    },
    #[command(name = "__serve", hide = true)]
    Serve,
}

#[derive(Subcommand)]
enum ServerCommand {
    /// Start the service, or show its status if already running.
    Start {
        /// Stay attached to this terminal and disable automatic idle shutdown.
        #[arg(long)]
        foreground: bool,
    },
    /// Inspect the service without starting it.
    Status,
    /// Stop the service when there is no unfinished work.
    Stop,
}

fn closed_stdout(error: &anyhow::Error) -> bool {
    // Only direct stdout writes return a bare I/O error. Socket failures
    // carry transport context and can mean a submission was never accepted.
    let outer: &dyn std::error::Error = error.as_ref();
    outer
        .downcast_ref::<io::Error>()
        .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe)
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let json = cli.json;
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) if closed_stdout(&err) => ExitCode::SUCCESS,
        Err(err) => {
            if json {
                eprintln!(
                    "{}",
                    serde_json::json!({"type":"error", "message":format!("{err:#}")})
                );
            } else {
                eprintln!("xh: {}", safe_text(&format!("{err:#}")));
            }
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    if cli.command.is_none() {
        Cli::command().print_help()?;
        return Ok(());
    }
    if matches!(cli.command, Some(Command::Serve)) {
        rustix::process::setsid().context("cannot detach service from terminal")?;
    }
    let profile = Profile::resolve()?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    runtime.block_on(execute(cli, profile))
}

async fn execute(cli: Cli, profile: Profile) -> Result<()> {
    let json = cli.json;
    let command = cli.command.context("missing command")?;
    let reply = match command {
        Command::Serve => return server::serve(profile, true).await,
        Command::Server { action } => match action {
            ServerCommand::Start { foreground: true } => {
                return server::serve(profile, false).await;
            }
            ServerCommand::Start { foreground: false } => {
                rpc(&profile, Request::Status, true).await?
            }
            ServerCommand::Status => rpc(&profile, Request::Status, false).await?,
            ServerCommand::Stop => rpc(&profile, Request::Stop, false).await?,
        },
    };
    print_reply(&reply, json)
}

fn print_reply(reply: &Reply, json: bool) -> Result<()> {
    let mut out = io::stdout().lock();
    if json {
        writeln!(out, "{}", serde_json::to_string(reply)?)?;
    } else {
        match reply {
            Reply::Server {
                pid: Some(pid),
                connected,
                busy,
                ..
            } => writeln!(
                out,
                "running · pid {pid} · {connected} connected · {busy} busy"
            )?,
            Reply::Server { .. } => writeln!(out, "stopped")?,
            _ => bail!("unexpected response"),
        }
    }
    Ok(())
}
