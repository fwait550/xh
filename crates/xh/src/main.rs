mod auth;
mod client;
mod clipboard;
mod compaction;
mod provider;
mod remote;
mod server;
mod session;
mod store;
#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod support;
mod theme;
mod tools;
mod transport;
mod ui;
mod web;

#[cfg(windows)]
pub(crate) use xh_protocol::winfs;
pub(crate) use xh_protocol::{detail, metrics, protocol, raster};

use anyhow::{Context, Result, bail, ensure};
use clap::{CommandFactory, Parser, Subcommand};
use protocol::{
    DEFAULT_TITLE, NewSession, Reply, Request, Status, ToolMode, Workspace, safe_text,
    validate_prompt,
};
use std::{
    io::{self, BufRead, IsTerminal, Write},
    process::ExitCode,
};
use transport::{Profile, rpc};
use uuid::Uuid;
use xh_protocol::auth::{AuthFlowPhase, AuthFlowView, AuthOp, AuthReply};

#[derive(Parser)]
#[command(
    name = "xh",
    version,
    about = "X Harness — shared terminal sessions",
    after_help = "Run xh in a terminal to begin a new session. Configure a provider in ~/.xh/settings.json to send messages. You can browse history without a model.\nSet XH_HOME to an absolute private directory to isolate another profile."
)]
struct Cli {
    /// Print JSON. Watch commands emit one JSON object per line.
    #[arg(long, global = true)]
    json: bool,
    /// Override settings.json for a new session (default read). Use /mode in chat. Full enables shell and configured MCP servers. Tools run with your account's permissions, including outside the project.
    #[arg(long, global = true, value_enum, alias = "tools")]
    mode: Option<ToolMode>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Create a session. A terminal attaches unless --json or --detach is used.
    New {
        #[arg(long, default_value = DEFAULT_TITLE)]
        title: String,
        #[arg(long)]
        detach: bool,
    },
    /// Browse this folder’s sessions (Tab for all projects), or attach by ID.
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
    /// Submit a prompt and wait for the answer.
    Ask {
        prompt: String,
        /// Add work to a session. Omit to create a session.
        #[arg(short, long)]
        session: Option<String>,
        /// Reuse the same ID and prompt to retrieve an earlier submission safely.
        #[arg(long, requires = "session")]
        request_id: Option<String>,
        /// Limit the number of model requests this turn may make.
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        max_requests: Option<u32>,
        /// Print one line of turn statistics to stderr (not with --detach).
        #[arg(long, conflicts_with = "detach")]
        stats: bool,
        /// Return the turn ID immediately after durable acceptance.
        #[arg(long)]
        detach: bool,
    },
    /// Cancel a specific turn or the currently running turn.
    Cancel {
        session: String,
        #[arg(long)]
        turn: Option<String>,
    },
    /// Read a page of turns, in chronological order.
    History {
        session: String,
        /// Get the page preceding this turn ID.
        #[arg(long)]
        before: Option<String>,
        /// Print statistics for each turn that has them.
        #[arg(long)]
        stats: bool,
    },
    /// List local and project skills without calling a model.
    Skills,
    /// List named subagent profiles in this directory and the user profile.
    Agents,
    /// List configured model providers.
    Providers,
    /// Sign in to a model subscription or save a provider API key.
    Login {
        /// Provider ID or alias (e.g. anthropic, codex, copilot, kimi, grok, openrouter, meta, gateway, google).
        provider: Option<String>,
        /// Sign-in method (e.g. browser, device, copy_code, enterprise, api_key).
        #[arg(long)]
        method: Option<String>,
        /// Read an API key from stdin or prompt instead of OAuth.
        #[arg(long, conflicts_with = "method")]
        api_key: bool,
        /// Enterprise domain (for GitHub Copilot Enterprise).
        #[arg(long)]
        domain: Option<String>,
        /// Do not automatically open a local browser window.
        #[arg(long)]
        no_browser: bool,
    },
    /// Sign out of a provider and remove its saved credentials.
    Logout {
        /// Provider ID or alias (omit in an interactive terminal to choose).
        provider: Option<String>,
    },
    /// Show remote quota and usage limits for signed-in accounts.
    Usage {
        /// Optional provider ID or alias (omit to show all signed-in quota accounts).
        provider: Option<String>,
    },
    /// List models, or explicitly refresh a provider's model catalog.
    Models(provider::manage::ModelsArgs),
    /// Check local configuration without making a model request.
    Doctor {
        #[command(subcommand)]
        action: DoctorCommand,
    },
    /// Inspect the configured MCP servers and their tools.
    Mcp {
        #[command(subcommand)]
        action: McpCommand,
    },
    /// Manage the local session service. It normally starts automatically.
    Server {
        #[command(subcommand)]
        action: ServerCommand,
    },
    /// Manage the local web interface.
    Web {
        #[command(subcommand)]
        action: Option<web::Action>,
    },
    /// Connect to a remote xh server.
    Remote(remote::Args),
    #[command(name = "__serve", hide = true)]
    Serve,
}

#[derive(Subcommand)]
enum DoctorCommand {
    /// Validate the selected models, endpoints and authentication settings.
    Models,
}

#[derive(Subcommand)]
enum McpCommand {
    /// List configured server names without connecting.
    List,
    /// Start configured servers and discover their tools.
    Tools,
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
    let interactive = !cli.json && io::stdin().is_terminal() && io::stdout().is_terminal();
    if cli.command.is_none() && !interactive {
        Cli::command().print_help()?;
        return Ok(());
    }
    #[cfg(unix)]
    if matches!(cli.command, Some(Command::Serve)) {
        rustix::process::setsid().context("cannot detach service from terminal")?;
    }
    let profile = Profile::resolve()?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    runtime.block_on(execute(cli, profile, interactive))
}

fn new_id() -> String {
    Uuid::new_v4().simple().to_string()
}

fn new_session(profile: &Profile, title: String, mode: Option<ToolMode>) -> Result<NewSession> {
    let (route, default_mode) = provider::session_settings(&profile.dir)?;
    let workspace = Workspace::current(mode.unwrap_or(default_mode))?;
    let directory = if workspace.is_none() {
        std::env::current_dir()
            .ok()
            .filter(|dir| dir.to_str().is_some())
    } else {
        None
    };
    Ok(NewSession {
        session: new_id(),
        title,
        route,
        workspace,
        directory,
        choice: None,
    })
}

async fn execute(cli: Cli, profile: Profile, interactive: bool) -> Result<()> {
    let json = cli.json;
    let command = cli.command.unwrap_or_else(|| Command::New {
        title: DEFAULT_TITLE.into(),
        detach: false,
    });
    ensure!(
        cli.mode.is_none()
            || matches!(
                &command,
                Command::New { .. } | Command::Ask { session: None, .. }
            ),
        "--mode only applies when creating a session. Use /mode in chat to change the current session"
    );
    // A pre-upgrade server may accept the same request with different tool
    // semantics. Check before creating a draft or handing over any user input.
    if matches!(
        &command,
        Command::New { .. } | Command::Ask { .. } | Command::Login { .. } | Command::Logout { .. }
    ) || (interactive && matches!(&command, Command::Attach { .. } | Command::Resume { .. }))
    {
        let Reply::Server {
            running, protocol, ..
        } = rpc(&profile, Request::Status, false).await?
        else {
            bail!(protocol::RESTART_SERVER);
        };
        ensure!(
            !running || protocol == Some(protocol::SERVICE_PROTOCOL),
            protocol::RESTART_SERVER
        );
    }
    let history_stats = matches!(&command, Command::History { stats: true, .. });
    let reply = match command {
        Command::Login {
            provider,
            method,
            api_key,
            domain,
            no_browser,
        } => {
            return run_login(
                &profile,
                provider,
                if api_key {
                    Some("api_key".into())
                } else {
                    method
                },
                domain,
                no_browser,
                interactive,
                json,
            )
            .await;
        }
        Command::Logout { provider } => {
            return run_logout(&profile, provider, interactive, json).await;
        }
        Command::Usage { provider } => {
            profile.prepare(false)?;
            let mgr = auth::AuthManager::new(profile.dir.clone());
            let report = mgr.usage(provider.as_deref()).await?;
            let mut out = io::stdout().lock();
            if json {
                writeln!(out, "{}", serde_json::to_string(&report)?)?;
            } else {
                write!(out, "{}", auth::usage::format_cli_report(&report))?;
            }
            return Ok(());
        }
        Command::Providers | Command::Models(_) | Command::Doctor { .. } => {
            use provider::manage::{Action, run};
            profile.prepare(false)?;
            let action = match command {
                Command::Models(args) => Action::Models(args),
                Command::Providers => Action::Providers,
                _ => Action::Doctor,
            };
            return run(&profile.dir, action, json).await;
        }
        Command::Mcp { action } => {
            profile.prepare(false)?;
            let servers = provider::mcp_servers(&profile.dir)?;
            let names: Vec<String> = match action {
                McpCommand::List => servers.into_keys().collect(),
                McpCommand::Tools => {
                    let mut definitions = Vec::new();
                    let _pool = tools::mcp::Pool::connect(
                        &servers,
                        &std::env::current_dir()?,
                        &mut definitions,
                        |_| true,
                    )
                    .await?;
                    definitions.into_iter().map(|tool| tool.name).collect()
                }
            };
            let mut out = io::stdout().lock();
            if json {
                writeln!(out, "{}", serde_json::to_string(&names)?)?;
            } else {
                for name in names {
                    writeln!(out, "{}", safe_text(&name))?;
                }
            }
            return Ok(());
        }
        Command::Skills | Command::Agents => {
            profile.prepare(false)?;
            let workspace =
                Workspace::current(ToolMode::Read)?.context("choose a project directory")?;
            let catalog = tools::Catalog::load(&workspace, &profile.dir)?;
            let entries = if matches!(command, Command::Skills) {
                catalog.skills
            } else {
                catalog.agents
            };
            let mut out = io::stdout().lock();
            if json {
                writeln!(out, "{}", serde_json::to_string(&entries)?)?;
            } else if entries.is_empty() {
                writeln!(out, "No definitions found.")?;
            } else {
                for (name, doc) in entries {
                    writeln!(out, "{name}  {}", safe_text(&doc.description))?;
                }
            }
            return Ok(());
        }
        Command::Serve => return server::serve(profile, true).await,
        Command::Web { action } => {
            return web::run(&profile, action.unwrap_or(web::Action::Status), json).await;
        }
        Command::Remote(args) => return remote::run(&profile, args, json).await,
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
        Command::New { title, detach } => {
            let start = new_session(&profile, title, cli.mode)?;
            if interactive && !detach {
                return client::interactive(&profile, client::Entry::New(Box::new(start))).await;
            }
            Reply::Created {
                session: client::create(&profile, start).await?,
            }
        }
        Command::Sessions => rpc(&profile, Request::List, true).await?,
        Command::History {
            session, before, ..
        } => {
            rpc(
                &profile,
                Request::History {
                    session,
                    agent: None,
                    before,
                },
                true,
            )
            .await?
        }
        Command::Attach { session, after } => {
            return client::attach(&profile, session, after, interactive, json).await;
        }
        Command::Resume {
            session: Some(session),
        } => {
            return client::attach(&profile, session, None, interactive, json).await;
        }
        Command::Resume { session: None } if interactive => {
            return client::interactive(&profile, client::Entry::Browse).await;
        }
        Command::Resume { session: None } => rpc(&profile, Request::List, true).await?,
        Command::Ask {
            session,
            prompt,
            request_id,
            max_requests,
            stats,
            detach,
        } => {
            validate_prompt(&prompt)?;
            let session = match session {
                Some(id) => id,
                None => {
                    let title: String = prompt
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                        .chars()
                        .filter(|c| !c.is_control())
                        .take(60)
                        .collect();
                    let start = new_session(
                        &profile,
                        if title.is_empty() {
                            DEFAULT_TITLE.into()
                        } else {
                            title
                        },
                        cli.mode,
                    )?;
                    start.route.as_ref().context(provider::CONFIGURE_MODEL)?;
                    client::create(&profile, start).await?
                }
            };
            let id = request_id.unwrap_or_else(new_id);
            let turn = client::submit(&profile, &session, &id, prompt, max_requests).await?;
            let turn = if detach || turn.status.is_finished() {
                turn
            } else {
                client::wait_for_turn(&profile, &session, &id).await?
            };
            let failed = turn.status != Status::Completed && !detach;
            let summary = || format!("session {session} · turn {} · {}", turn.id, turn.outcome());
            let failure = failed.then(summary);
            if !json && !detach {
                writeln!(io::stdout().lock(), "{}", safe_text(&turn.output))?;
                if !failed {
                    eprintln!("{}", summary());
                }
                if stats && let Some(stats) = &turn.stats {
                    eprintln!("{}", safe_text(&stats.to_string()));
                }
            } else {
                print_reply(&Reply::Turn { session, turn }, json, false)?;
            }
            if let Some(reason) = failure {
                bail!("{reason}");
            }
            return Ok(());
        }
        Command::Cancel { session, turn } => {
            let id = match turn {
                Some(id) => id,
                None => {
                    let Reply::History { turns, .. } = rpc(
                        &profile,
                        Request::History {
                            session: session.clone(),
                            agent: None,
                            before: None,
                        },
                        true,
                    )
                    .await?
                    else {
                        bail!("expected session history")
                    };
                    turns
                        .into_iter()
                        .find(|t| t.status == Status::Running)
                        .context("no running turn")?
                        .id
                }
            };
            rpc(&profile, Request::Cancel { session, id }, true).await?
        }
    };
    print_reply(&reply, json, history_stats)
}

fn print_reply(reply: &Reply, json: bool, stats: bool) -> Result<()> {
    let mut out = io::stdout().lock();
    if json {
        writeln!(out, "{}", serde_json::to_string(reply)?)?;
    } else {
        match reply {
            Reply::Server {
                pid: Some(pid),
                connected,
                busy,
                model,
                protocol,
                ..
            } => {
                writeln!(
                    out,
                    "running · pid {pid} · {connected} connected · {busy} busy · {}",
                    safe_text(model.as_deref().unwrap_or(provider::NO_MODEL))
                )?;
                if *protocol != Some(protocol::SERVICE_PROTOCOL) {
                    writeln!(out, "{}", protocol::RESTART_SERVER)?;
                }
            }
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
            Reply::Turn { session, turn } => writeln!(
                out,
                "session {session} · turn {} · {}",
                turn.id,
                turn.outcome()
            )?,
            Reply::History { turns, .. } => {
                for t in turns {
                    for step in t.visible_tools() {
                        writeln!(out, "[{step}]")?;
                    }
                    writeln!(
                        out,
                        "{} [{}]\n> {}\n{}",
                        t.id,
                        t.outcome(),
                        safe_text(&t.prompt),
                        safe_text(&t.transcript())
                    )?;
                    if stats && let Some(stats) = &t.stats {
                        writeln!(out, "{}", safe_text(&stats.to_string()))?;
                    }
                }
            }
            Reply::Auth { data } => match data {
                AuthReply::LoggedOut {
                    provider,
                    removed,
                    revoked,
                    ..
                } => {
                    if *removed && *revoked {
                        writeln!(
                            out,
                            "Signed out of {} (token revoked).",
                            safe_text(provider)
                        )?;
                    } else if *removed {
                        writeln!(out, "Signed out of {}.", safe_text(provider))?;
                    } else {
                        writeln!(out, "No saved login for {}.", safe_text(provider))?;
                    }
                }
                AuthReply::Flow { flow } => match flow.phase {
                    AuthFlowPhase::Completed => {
                        if let Some(acc) = flow.account.as_deref().filter(|a| !a.is_empty()) {
                            writeln!(
                                out,
                                "Signed in to {} ({}).",
                                safe_text(&flow.provider_name),
                                safe_text(acc)
                            )?;
                        } else {
                            writeln!(out, "Signed in to {}.", safe_text(&flow.provider_name))?;
                        }
                    }
                    AuthFlowPhase::Failed => {
                        writeln!(
                            out,
                            "Sign-in failed: {}",
                            safe_text(flow.error.as_deref().unwrap_or("unknown error"))
                        )?;
                    }
                    _ => writeln!(
                        out,
                        "Auth flow {} ({:?})",
                        safe_text(&flow.flow_id),
                        flow.phase
                    )?,
                },
                AuthReply::Status { providers, .. } => {
                    for p in providers {
                        let state = if p.signed_in {
                            "connected"
                        } else {
                            "not signed in"
                        };
                        writeln!(
                            out,
                            "{:<16} {:<14} {}",
                            safe_text(&p.id),
                            state,
                            safe_text(&p.name)
                        )?;
                    }
                }
                AuthReply::Cancelled { .. } => writeln!(out, "Sign-in cancelled.")?,
            },
            _ => bail!("unexpected response"),
        }
    }
    Ok(())
}

async fn auth_rpc(profile: &Profile, action: AuthOp) -> Result<AuthReply> {
    match rpc(profile, Request::Auth { action }, true).await? {
        Reply::Auth { data } => Ok(data),
        _ => bail!("unexpected auth response"),
    }
}

async fn auth_flow_rpc(profile: &Profile, action: AuthOp) -> Result<Box<AuthFlowView>> {
    match auth_rpc(profile, action).await? {
        AuthReply::Flow { flow } => Ok(flow),
        _ => bail!("expected auth flow response"),
    }
}

async fn cancel_auth_flow(profile: &Profile, flow_id: &str) {
    let _ = rpc(
        profile,
        Request::Auth {
            action: AuthOp::Cancel {
                flow_id: flow_id.to_owned(),
            },
        },
        false,
    )
    .await;
}

fn spawn_stdin_lines() -> tokio::sync::mpsc::Receiver<String> {
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    std::thread::spawn(move || {
        let stdin = io::stdin();
        let mut lock = stdin.lock();
        let mut line = String::new();
        loop {
            line.clear();
            match lock.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if tx.blocking_send(line.clone()).is_err() {
                        break;
                    }
                }
            }
        }
    });
    rx
}

async fn read_line_cancellable(prompt: Option<&str>) -> Result<Option<String>> {
    if let Some(prompt) = prompt {
        let mut err = io::stderr().lock();
        write!(err, "{prompt}")?;
        err.flush()?;
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let res = io::stdin().lock().read_line(&mut line).map(|n| (n, line));
        let _ = tx.send(res);
    });
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {
            eprintln!();
            Ok(None)
        }
        res = rx => match res {
            Ok(Ok((0, _))) => Ok(None),
            Ok(Ok((_, line))) => Ok(Some(line.trim_end_matches(['\r', '\n']).to_owned())),
            Ok(Err(e)) => Err(e.into()),
            Err(_) => Ok(None),
        }
    }
}

struct CliRawModeGuard;

impl Drop for CliRawModeGuard {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

async fn read_secret_interactive(prompt: &str) -> Result<Option<String>> {
    let prompt = prompt.to_owned();
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let result = (|| -> Result<Option<String>> {
            let mut err = io::stderr();
            write!(err, "{prompt}")?;
            err.flush()?;
            crossterm::terminal::enable_raw_mode().context("enable raw mode for secret input")?;
            let _guard = CliRawModeGuard;
            let mut secret = String::new();
            loop {
                match crossterm::event::read()? {
                    crossterm::event::Event::Key(key)
                        if key.kind != crossterm::event::KeyEventKind::Release =>
                    {
                        match key.code {
                            crossterm::event::KeyCode::Enter => {
                                write!(err, "\r\n")?;
                                err.flush()?;
                                return Ok(Some(secret));
                            }
                            crossterm::event::KeyCode::Esc => {
                                write!(err, "\r\n")?;
                                err.flush()?;
                                return Ok(None);
                            }
                            crossterm::event::KeyCode::Char('c')
                                if key.modifiers == crossterm::event::KeyModifiers::CONTROL =>
                            {
                                write!(err, "\r\n")?;
                                err.flush()?;
                                return Ok(None);
                            }
                            crossterm::event::KeyCode::Char('u')
                                if key.modifiers == crossterm::event::KeyModifiers::CONTROL =>
                            {
                                for _ in 0..secret.chars().count() {
                                    write!(err, "\x08 \x08")?;
                                }
                                secret.clear();
                                err.flush()?;
                            }
                            crossterm::event::KeyCode::Backspace => {
                                if secret.pop().is_some() {
                                    write!(err, "\x08 \x08")?;
                                    err.flush()?;
                                }
                            }
                            crossterm::event::KeyCode::Char(c)
                                if !c.is_control()
                                    && (key.modifiers.is_empty()
                                        || key.modifiers
                                            == crossterm::event::KeyModifiers::SHIFT) =>
                            {
                                secret.push(c);
                                write!(err, "*")?;
                                err.flush()?;
                            }
                            _ => {}
                        }
                    }
                    crossterm::event::Event::Paste(text) => {
                        for c in text.chars().filter(|c| !c.is_control()) {
                            secret.push(c);
                            write!(err, "*")?;
                        }
                        err.flush()?;
                    }
                    _ => {}
                }
            }
        })();
        let _ = tx.send(result);
    });
    rx.await.context("secret prompt cancelled")?
}

async fn prompt_cli_auth_kind(header: &str) -> Result<ui::auth::AuthKind> {
    eprintln!("{header}");
    eprintln!("  1. Sign in with an account");
    eprintln!("  2. Sign in with an API key");
    loop {
        let Some(answer) = read_line_cancellable(Some("Select method (1-2): ")).await? else {
            bail!("Sign-in cancelled");
        };
        match answer.trim().to_ascii_lowercase().as_str() {
            "1" | "account" | "oauth" | "subscription" => return Ok(ui::auth::AuthKind::Account),
            "2" | "api" | "api_key" | "api-key" | "apikey" => {
                return Ok(ui::auth::AuthKind::ApiKey);
            }
            _ => eprintln!("Enter 1 for account sign-in or 2 for API key."),
        }
    }
}

async fn run_login(
    profile: &Profile,
    provider: Option<String>,
    mut method: Option<String>,
    domain: Option<String>,
    no_browser: bool,
    interactive: bool,
    json: bool,
) -> Result<()> {
    let kind_arg = provider.as_deref().and_then(ui::auth::parse_auth_kind);
    let provider = match provider {
        Some(p) if kind_arg.is_none() => {
            if interactive && method.is_none() {
                let AuthReply::Status { providers, .. } = auth_rpc(profile, AuthOp::Status).await?
                else {
                    bail!("unexpected auth status response");
                };
                if let Some(found) = providers.iter().find(|cand| {
                    cand.id.eq_ignore_ascii_case(&p)
                        || cand.aliases.iter().any(|a| a.eq_ignore_ascii_case(&p))
                }) {
                    let has_account =
                        ui::auth::provider_supports_kind(found, ui::auth::AuthKind::Account);
                    let has_api =
                        ui::auth::provider_supports_kind(found, ui::auth::AuthKind::ApiKey);
                    let chosen_kind = if has_account && has_api {
                        prompt_cli_auth_kind(&format!(
                            "Select authentication method for {}:",
                            safe_text(&found.name)
                        ))
                        .await?
                    } else if has_api {
                        ui::auth::AuthKind::ApiKey
                    } else {
                        ui::auth::AuthKind::Account
                    };
                    method = Some(match chosen_kind {
                        ui::auth::AuthKind::Account => "account".into(),
                        ui::auth::AuthKind::ApiKey => "api_key".into(),
                    });
                }
            }
            p
        }
        _ => {
            ensure!(
                interactive,
                "xh login requires a provider argument in non-interactive mode"
            );
            let AuthReply::Status {
                active_provider,
                providers,
                ..
            } = auth_rpc(profile, AuthOp::Status).await?
            else {
                bail!("unexpected auth status response");
            };
            let chosen_kind = if let Some(k) = kind_arg {
                k
            } else if method.as_deref() == Some("api_key") {
                ui::auth::AuthKind::ApiKey
            } else {
                prompt_cli_auth_kind("Select authentication method:").await?
            };
            let filtered: Vec<_> = providers
                .into_iter()
                .filter(|p| ui::auth::provider_supports_kind(p, chosen_kind))
                .collect();
            ensure!(!filtered.is_empty(), "no providers available");
            eprintln!(
                "{}",
                match chosen_kind {
                    ui::auth::AuthKind::Account => "Select provider (Account):",
                    ui::auth::AuthKind::ApiKey => "Select provider (API key):",
                }
            );
            let id_width = filtered
                .iter()
                .map(|p| p.id.len())
                .max()
                .unwrap_or(15)
                .clamp(15, 32);
            for (i, p) in filtered.iter().enumerate() {
                let mut tags = Vec::new();
                if active_provider.as_deref() == Some(p.id.as_str()) {
                    tags.push("active".to_owned());
                }
                tags.push(ui::auth::provider_kind_status_text(p, chosen_kind));
                eprintln!(
                    "  {:>2}. {:<width$} {} [{}]",
                    i + 1,
                    safe_text(&p.id),
                    safe_text(&p.name),
                    tags.join(", "),
                    width = id_width
                );
            }
            if method.is_none() {
                method = Some(match chosen_kind {
                    ui::auth::AuthKind::Account => "account".into(),
                    ui::auth::AuthKind::ApiKey => "api_key".into(),
                });
            }
            loop {
                let Some(answer) = read_line_cancellable(Some(&format!(
                    "Select provider (1-{} or name): ",
                    filtered.len()
                )))
                .await?
                else {
                    bail!("Sign-in cancelled");
                };
                let trimmed = answer.trim();
                if let Ok(idx) = trimmed.parse::<usize>()
                    && (1..=filtered.len()).contains(&idx)
                {
                    break filtered[idx - 1].id.clone();
                }
                if let Some(found) = filtered.iter().find(|p| {
                    p.id.eq_ignore_ascii_case(trimmed)
                        || p.aliases.iter().any(|a| a.eq_ignore_ascii_case(trimmed))
                }) {
                    break found.id.clone();
                }
                eprintln!(
                    "Enter a number from 1 to {} or a provider name.",
                    filtered.len()
                );
            }
        }
    };

    let mut flow = auth_flow_rpc(
        profile,
        AuthOp::Start {
            provider,
            method,
            domain,
        },
    )
    .await?;

    loop {
        match flow.phase {
            AuthFlowPhase::ChooseMethod => {
                let available: Vec<_> = flow.methods.iter().filter(|m| m.available).collect();
                if available.is_empty() {
                    cancel_auth_flow(profile, &flow.flow_id).await;
                    bail!(
                        "no available sign-in methods for {}",
                        safe_text(&flow.provider_name)
                    );
                }
                let chosen = if available.len() == 1 {
                    available[0].id.clone()
                } else if !interactive {
                    let ids: Vec<_> = available.iter().map(|m| m.id.as_str()).collect();
                    cancel_auth_flow(profile, &flow.flow_id).await;
                    bail!(
                        "provider '{}' has multiple sign-in methods ({}); pass --method <id> or --api-key",
                        safe_text(&flow.provider),
                        ids.join(", ")
                    );
                } else {
                    eprintln!("Sign in to {}:", safe_text(&flow.provider_name));
                    for (i, m) in flow.methods.iter().enumerate() {
                        if m.available {
                            eprintln!(
                                "  {}. {} — {}",
                                i + 1,
                                safe_text(&m.label),
                                safe_text(&m.description)
                            );
                        } else {
                            let reason = m.unavailable_reason.as_deref().unwrap_or("unavailable");
                            eprintln!(
                                "  {}. {} (unavailable: {})",
                                i + 1,
                                safe_text(&m.label),
                                safe_text(reason)
                            );
                        }
                    }
                    loop {
                        let Some(answer) = read_line_cancellable(Some(&format!(
                            "Select method (1-{}): ",
                            flow.methods.len()
                        )))
                        .await?
                        else {
                            cancel_auth_flow(profile, &flow.flow_id).await;
                            bail!("Sign-in cancelled");
                        };
                        let trimmed = answer.trim();
                        let picked = if let Ok(idx) = trimmed.parse::<usize>() {
                            idx.checked_sub(1).and_then(|i| flow.methods.get(i))
                        } else {
                            flow.methods
                                .iter()
                                .find(|m| m.id.eq_ignore_ascii_case(trimmed))
                        };
                        match picked {
                            Some(m) if m.available => break m.id.clone(),
                            Some(m) => {
                                eprintln!(
                                    "{}",
                                    safe_text(
                                        m.unavailable_reason
                                            .as_deref()
                                            .unwrap_or("That method is unavailable.")
                                    )
                                );
                            }
                            None => eprintln!("Enter a number from 1 to {}.", flow.methods.len()),
                        }
                    }
                };
                flow = auth_flow_rpc(
                    profile,
                    AuthOp::Input {
                        flow_id: flow.flow_id.clone(),
                        input: chosen,
                    },
                )
                .await?;
            }
            AuthFlowPhase::PromptText => {
                let value = if interactive {
                    if let Some(inst) = flow.instructions.as_deref() {
                        eprintln!("{}", safe_text(inst));
                    }
                    let label = flow.prompt_label.as_deref().unwrap_or("Value");
                    let prompt = match flow.prompt_placeholder.as_deref() {
                        Some(ph) if !ph.is_empty() => {
                            format!("{} ({}): ", safe_text(label), safe_text(ph))
                        }
                        _ => format!("{}: ", safe_text(label)),
                    };
                    let Some(line) = read_line_cancellable(Some(&prompt)).await? else {
                        cancel_auth_flow(profile, &flow.flow_id).await;
                        bail!("Sign-in cancelled");
                    };
                    line.trim().to_owned()
                } else {
                    let mut line = String::new();
                    let _ = io::stdin().lock().read_line(&mut line)?;
                    line.trim().to_owned()
                };
                flow = auth_flow_rpc(
                    profile,
                    AuthOp::Input {
                        flow_id: flow.flow_id.clone(),
                        input: value,
                    },
                )
                .await?;
            }
            AuthFlowPhase::PromptSecret => {
                let value = if interactive {
                    if let Some(inst) = flow.instructions.as_deref() {
                        eprintln!("{}", safe_text(inst));
                    }
                    let label = flow.prompt_label.as_deref().unwrap_or("API key");
                    let prompt = format!("{}: ", safe_text(label));
                    let Some(secret) = read_secret_interactive(&prompt).await? else {
                        cancel_auth_flow(profile, &flow.flow_id).await;
                        bail!("Sign-in cancelled");
                    };
                    secret.trim().to_owned()
                } else {
                    let mut line = String::new();
                    io::stdin().lock().read_line(&mut line)?;
                    let trimmed = line.trim().to_owned();
                    if trimmed.is_empty() {
                        cancel_auth_flow(profile, &flow.flow_id).await;
                        bail!("API key input on stdin was empty");
                    }
                    trimmed
                };
                flow = auth_flow_rpc(
                    profile,
                    AuthOp::Input {
                        flow_id: flow.flow_id.clone(),
                        input: value,
                    },
                )
                .await?;
            }
            AuthFlowPhase::Browser => {
                if let Some(url) = flow.auth_url.as_deref() {
                    eprintln!("Open this URL to sign in:\n  {}", safe_text(url));
                    if !no_browser && !ui::auth::browser_disabled_by_env() {
                        let _ = ui::auth::open_browser_url(url);
                    }
                }
                if let Some(inst) = flow.instructions.as_deref() {
                    eprintln!("{}", safe_text(inst));
                }
                if flow.method == "copy_code" {
                    let prompt = format!(
                        "{}: ",
                        safe_text(flow.prompt_label.as_deref().unwrap_or("Authorization code"))
                    );
                    let Some(code) = read_line_cancellable(Some(&prompt)).await? else {
                        cancel_auth_flow(profile, &flow.flow_id).await;
                        bail!("Sign-in cancelled");
                    };
                    flow = auth_flow_rpc(
                        profile,
                        AuthOp::Input {
                            flow_id: flow.flow_id.clone(),
                            input: code.trim().to_owned(),
                        },
                    )
                    .await?;
                } else {
                    let mut stdin_rx = Some(spawn_stdin_lines());
                    loop {
                        tokio::select! {
                            _ = tokio::signal::ctrl_c() => {
                                cancel_auth_flow(profile, &flow.flow_id).await;
                                bail!("Sign-in cancelled");
                            }
                            maybe_line = async { stdin_rx.as_mut().unwrap().recv().await }, if stdin_rx.is_some() => {
                                match maybe_line {
                                    Some(line) => {
                                        let trimmed = line.trim().to_owned();
                                        if !trimmed.is_empty() {
                                            flow = auth_flow_rpc(
                                                profile,
                                                AuthOp::Input {
                                                    flow_id: flow.flow_id.clone(),
                                                    input: trimmed,
                                                },
                                            ).await?;
                                            break;
                                        }
                                    }
                                    None => {
                                        stdin_rx = None;
                                    }
                                }
                            }
                            _ = tokio::time::sleep(std::time::Duration::from_millis(800)) => {
                                flow = auth_flow_rpc(
                                    profile,
                                    AuthOp::Poll {
                                        flow_id: flow.flow_id.clone(),
                                    },
                                ).await?;
                                if flow.phase != AuthFlowPhase::Browser {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            AuthFlowPhase::DeviceCode => {
                if let Some(url) = flow.auth_url.as_deref() {
                    eprintln!("Open: {}", safe_text(url));
                    if !no_browser && !ui::auth::browser_disabled_by_env() {
                        let _ = ui::auth::open_browser_url(url);
                    }
                }
                if let Some(code) = flow.user_code.as_deref() {
                    eprintln!("Code: {}", safe_text(code));
                }
                if let Some(inst) = flow.instructions.as_deref() {
                    eprintln!("{}", safe_text(inst));
                }
                eprintln!("Waiting for verification…");
                loop {
                    tokio::select! {
                        _ = tokio::signal::ctrl_c() => {
                            cancel_auth_flow(profile, &flow.flow_id).await;
                            bail!("Sign-in cancelled");
                        }
                        _ = tokio::time::sleep(std::time::Duration::from_millis(800)) => {
                            flow = auth_flow_rpc(
                                profile,
                                AuthOp::Poll {
                                    flow_id: flow.flow_id.clone(),
                                },
                            ).await?;
                            if flow.phase != AuthFlowPhase::DeviceCode {
                                break;
                            }
                        }
                    }
                }
            }
            AuthFlowPhase::Exchanging => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {
                        cancel_auth_flow(profile, &flow.flow_id).await;
                        bail!("Sign-in cancelled");
                    }
                    _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {
                        flow = auth_flow_rpc(
                            profile,
                            AuthOp::Poll {
                                flow_id: flow.flow_id.clone(),
                            },
                        ).await?;
                    }
                }
            }
            AuthFlowPhase::Completed => {
                let reply = Reply::Auth {
                    data: AuthReply::Flow { flow },
                };
                return print_reply(&reply, json, false);
            }
            AuthFlowPhase::Failed => {
                bail!(
                    "{}",
                    flow.error.unwrap_or_else(|| "Sign-in failed".to_owned())
                );
            }
        }
    }
}

async fn run_logout(
    profile: &Profile,
    provider: Option<String>,
    interactive: bool,
    json: bool,
) -> Result<()> {
    let provider = match provider {
        Some(p) => p,
        None => {
            ensure!(
                interactive,
                "xh logout requires a provider argument in non-interactive mode"
            );
            let AuthReply::Status { providers, .. } = auth_rpc(profile, AuthOp::Status).await?
            else {
                bail!("unexpected auth status response");
            };
            let signed_in: Vec<_> = providers.into_iter().filter(|p| p.signed_in).collect();
            if signed_in.is_empty() {
                writeln!(io::stdout().lock(), "No saved subscription logins.")?;
                return Ok(());
            }
            eprintln!("Sign out of a provider:");
            let id_width = signed_in
                .iter()
                .map(|p| p.id.len())
                .max()
                .unwrap_or(15)
                .clamp(15, 32);
            for (i, p) in signed_in.iter().enumerate() {
                let acc = p
                    .account
                    .as_deref()
                    .filter(|a| !a.is_empty())
                    .map(|a| format!(" ({})", safe_text(a)))
                    .unwrap_or_default();
                eprintln!(
                    "  {:>2}. {:<width$} {}{acc}",
                    i + 1,
                    safe_text(&p.id),
                    safe_text(&p.name),
                    width = id_width
                );
            }
            loop {
                let Some(answer) = read_line_cancellable(Some(&format!(
                    "Select provider (1-{} or name): ",
                    signed_in.len()
                )))
                .await?
                else {
                    bail!("Sign-out cancelled");
                };
                let trimmed = answer.trim();
                if let Ok(idx) = trimmed.parse::<usize>()
                    && (1..=signed_in.len()).contains(&idx)
                {
                    break signed_in[idx - 1].id.clone();
                }
                if let Some(found) = signed_in.iter().find(|p| {
                    p.id.eq_ignore_ascii_case(trimmed)
                        || p.aliases.iter().any(|a| a.eq_ignore_ascii_case(trimmed))
                }) {
                    break found.id.clone();
                }
                eprintln!(
                    "Enter a number from 1 to {} or a provider name.",
                    signed_in.len()
                );
            }
        }
    };
    let reply = rpc(
        profile,
        Request::Auth {
            action: AuthOp::Logout { provider },
        },
        true,
    )
    .await?;
    print_reply(&reply, json, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ask_and_history_statistics_flags_validate_arguments() {
        let cli = Cli::try_parse_from(["xh", "ask", "hello", "--max-requests", "2"]).unwrap();
        let Some(Command::Ask {
            max_requests,
            stats,
            detach,
            ..
        }) = cli.command
        else {
            panic!("expected ask command");
        };
        assert_eq!(max_requests, Some(2));
        assert!(!stats && !detach);

        assert!(
            Cli::try_parse_from(["xh", "ask", "hello", "--max-requests", "0"]).is_err(),
            "zero max requests must be rejected"
        );
        assert!(
            Cli::try_parse_from(["xh", "ask", "hello", "--stats", "--detach"]).is_err(),
            "--stats and --detach conflict"
        );

        let cli = Cli::try_parse_from([
            "xh",
            "ask",
            "hello",
            "--session",
            "s",
            "--request-id",
            "r",
            "--max-requests",
            "3",
            "--stats",
        ])
        .unwrap();
        let Some(Command::Ask {
            max_requests,
            stats,
            ..
        }) = cli.command
        else {
            panic!("expected ask command");
        };
        assert_eq!(max_requests, Some(3));
        assert!(stats);

        let cli = Cli::try_parse_from(["xh", "history", "s", "--stats"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::History { stats: true, .. })
        ));
    }

    #[test]
    fn web_subcommands_parse_actions_and_view_pairing() {
        let parse = |args: &[&str]| {
            let mut argv = vec!["xh"];
            argv.extend_from_slice(args);
            Cli::try_parse_from(argv).unwrap().command
        };
        assert!(matches!(
            parse(&["web"]),
            Some(Command::Web { action: None })
        ));
        assert!(matches!(
            parse(&["web", "status"]),
            Some(Command::Web {
                action: Some(web::Action::Status)
            })
        ));
        assert!(matches!(
            parse(&["web", "start"]),
            Some(Command::Web {
                action: Some(web::Action::Start)
            })
        ));
        assert!(matches!(
            parse(&["web", "stop"]),
            Some(Command::Web {
                action: Some(web::Action::Stop)
            })
        ));
        assert!(matches!(
            parse(&["web", "devices"]),
            Some(Command::Web {
                action: Some(web::Action::Devices)
            })
        ));
        assert!(matches!(
            parse(&["web", "pair"]),
            Some(Command::Web {
                action: Some(web::Action::Pair { view: false })
            })
        ));
        assert!(matches!(
            parse(&["web", "pair", "--view"]),
            Some(Command::Web {
                action: Some(web::Action::Pair { view: true })
            })
        ));
        assert!(matches!(
            parse(&["web", "revoke", "dev-1"]),
            Some(Command::Web {
                action: Some(web::Action::Revoke { id })
            }) if id == "dev-1"
        ));
        assert!(Cli::try_parse_from(["xh", "web", "revoke"]).is_err());
        assert!(Cli::try_parse_from(["xh", "web", "unknown"]).is_err());
    }

    #[test]
    fn login_and_logout_subcommands_parse_flags_and_conflicts() {
        let cli = Cli::try_parse_from(["xh", "login"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Login {
                provider: None,
                method: None,
                api_key: false,
                domain: None,
                no_browser: false,
            })
        ));

        let cli = Cli::try_parse_from([
            "xh",
            "login",
            "github-copilot",
            "--method",
            "enterprise",
            "--domain",
            "company.ghe.com",
            "--no-browser",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Login {
                provider: Some(p),
                method: Some(m),
                api_key: false,
                domain: Some(d),
                no_browser: true,
            }) if p == "github-copilot" && m == "enterprise" && d == "company.ghe.com"
        ));

        let cli = Cli::try_parse_from(["xh", "--json", "login", "anthropic", "--api-key"]).unwrap();
        assert!(cli.json);
        assert!(matches!(
            cli.command,
            Some(Command::Login {
                provider: Some(p),
                method: None,
                api_key: true,
                domain: None,
                no_browser: false,
            }) if p == "anthropic"
        ));

        assert!(
            Cli::try_parse_from([
                "xh",
                "login",
                "anthropic",
                "--api-key",
                "--method",
                "browser"
            ])
            .is_err(),
            "--api-key and --method must conflict"
        );

        let cli = Cli::try_parse_from(["xh", "logout"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Logout { provider: None })
        ));

        let cli = Cli::try_parse_from(["xh", "--json", "logout", "codex"]).unwrap();
        assert!(cli.json);
        assert!(matches!(
            cli.command,
            Some(Command::Logout { provider: Some(p) }) if p == "codex"
        ));
    }
}
