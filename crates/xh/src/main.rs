mod client;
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
use uuid::Uuid;

#[derive(Parser)]
#[command(
    name = "xh",
    version,
    about = "X Harness — local session service",
    after_help = "Set XH_HOME to an absolute private directory to isolate another profile."
)]
struct Cli {
    /// Print JSON. Watch commands emit one JSON object per line.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Create a session and print its ID.
    New {
        #[arg(long, default_value = "New session")]
        title: String,
    },
    /// List saved sessions, or attach to a specific ID.
    Resume { session: Option<String> },
    /// Join a session. With --json, follow events without taking input.
    Attach {
        session: String,
        /// Replay changes after this sequence. An expired cursor gets a snapshot.
        #[arg(long, requires = "json")]
        after: Option<u64>,
    },
    /// List sessions, including live connections and queued work.
    Sessions,
    /// Read a page of turns, in chronological order.
    History {
        session: String,
        /// Get the page preceding this turn ID.
        #[arg(long)]
        before: Option<String>,
    },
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

fn new_id() -> String {
    Uuid::new_v4().simple().to_string()
}

async fn create(profile: &Profile, title: String) -> Result<String> {
    let request = Request::Create {
        session: new_id(),
        title,
    };
    let Reply::Created { session } = rpc(profile, request, true).await? else {
        bail!("expected session ID")
    };
    Ok(session)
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
        Command::New { title } => Reply::Created {
            session: create(&profile, title).await?,
        },
        Command::Sessions => rpc(&profile, Request::List, true).await?,
        Command::History { session, before } => {
            rpc(&profile, Request::History { session, before }, true).await?
        }
        Command::Attach { session, after } => {
            return client::attach(&profile, session, after, json).await;
        }
        Command::Resume {
            session: Some(session),
        } => {
            return client::attach(&profile, session, None, json).await;
        }
        Command::Resume { session: None } => rpc(&profile, Request::List, true).await?,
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
            Reply::Created { session } => writeln!(out, "{session}")?,
            Reply::Sessions { sessions } => {
                if sessions.is_empty() {
                    writeln!(out, "No sessions. Run 'xh new' to create one.")?;
                }
                for s in sessions {
                    let state = if s.running.is_some() {
                        "running"
                    } else if s.queued > 0 {
                        "queued"
                    } else {
                        "idle"
                    };
                    writeln!(
                        out,
                        "{}  {state:<7}  {} queued  {} connected  {}",
                        s.id,
                        s.queued,
                        s.connected,
                        safe_text(&s.title)
                    )?;
                }
            }
            Reply::History { turns, .. } => {
                for t in turns {
                    writeln!(
                        out,
                        "{} [{}]\n> {}\n{}",
                        t.id,
                        t.status,
                        safe_text(&t.prompt),
                        safe_text(&t.output)
                    )?;
                }
            }
            _ => bail!("unexpected response"),
        }
    }
    Ok(())
}
