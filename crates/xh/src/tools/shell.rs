#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::Environment;
#[cfg(windows)]
use windows::Login;
#[cfg(unix)]
mod environment;
#[cfg(unix)]
mod snapshot;
#[cfg(unix)]
mod startup;

use super::{Tool, function, process::Group};
use crate::{protocol::Workspace, store::feed::Run};
use anyhow::{Context, Result, ensure};
#[cfg(unix)]
pub(crate) use environment::Environment;
#[cfg(unix)]
use environment::Login;
use serde::Deserialize;
use serde_json::{Value, json};
#[cfg(unix)]
use snapshot::Snapshot;
use std::{path::PathBuf, process::Stdio, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::timeout,
};

#[cfg(unix)]
use {
    std::path::Path,
    tokio::sync::{Mutex, OnceCell},
};

const LIMIT: usize = 16 * 1024;
const MAX_MS: u64 = 600_000;

pub(super) fn definition() -> Tool {
    #[cfg(windows)]
    let environment = "Windows uses PowerShell by default. The user can configure cmd.exe.";
    #[cfg(unix)]
    let environment = "Runs as the current user. The user profile restores login settings.";
    function(
        "shell",
        &format!(
            "Run builds, tests, Git or system commands in a fresh shell in the session directory. Use dedicated file tools for supported file operations. {environment} Returns exit code and bounded stdout and stderr. No interactive input. Background processes stop when the command ends."
        ),
        json!({
            "command":{"type":"string"},
            "brief":{"type":"boolean","description":"Keep head and tail of successful output (~2 KiB per stream). Failures retain normal output."},
            "timeout_ms":{"type":"integer","minimum":1,"maximum":MAX_MS},
            "profile":{"type":"string","enum":["user","clean"],"default":"user","description":"clean skips shell startup files."},
            "reload":{"type":"boolean","description":"Refresh the user profile after changing shell configuration or installing tools"}
        }),
        &["command"],
    )
}

async fn capture(
    mut pipe: impl AsyncRead + Unpin,
    view: Option<Arc<Run>>,
) -> std::io::Result<String> {
    let mut bytes = Vec::new();
    let mut buf = [0; 8192];
    let mut total = 0;
    loop {
        let count = pipe.read(&mut buf).await?;
        if count == 0 {
            break;
        }
        if let Some(view) = &view {
            view.tool_output();
        }
        total += count;
        bytes.extend_from_slice(&buf[..count]);
        if bytes.len() > LIMIT {
            // Preserve the final test summary or error even on very long runs.
            bytes.drain(LIMIT / 2..bytes.len() - LIMIT / 2);
        }
    }
    if total <= LIMIT {
        return Ok(String::from_utf8_lossy(&bytes).into_owned());
    }
    let (head, tail) = bytes.split_at(LIMIT / 2);
    Ok(format!(
        "{}\n[truncated: {} bytes omitted]\n{}",
        String::from_utf8_lossy(head),
        total - LIMIT,
        String::from_utf8_lossy(tail)
    ))
}

fn shorten_success(text: &mut String) {
    if text.len() > 2048 {
        let head = text.floor_char_boundary(512);
        let tail = text.ceil_char_boundary(text.len() - 1472);
        text.replace_range(head..tail, "\n[xh brief: middle omitted]\n");
    }
}

#[cfg(unix)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Bash,
    Zsh,
    Sh,
}

#[derive(Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Profile {
    #[default]
    User,
    Clean,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    command: String,
    #[serde(default)]
    brief: bool,
    timeout_ms: Option<u64>,
    #[serde(default)]
    profile: Profile,
    #[serde(default)]
    reload: bool,
}

pub(crate) struct Shell {
    root: PathBuf,
    client: Arc<Environment>,
    configured: Option<PathBuf>,
    #[cfg(unix)]
    login: OnceCell<Login>,
    #[cfg(unix)]
    cached: Mutex<Option<Arc<Snapshot>>>,
}

#[cfg(unix)]
impl Login {
    fn command(&self, env: &Environment, root: &Path) -> Command {
        let mut cmd = Command::new(&self.path);
        // Build from the unfiltered client environment, never from __serve.
        cmd.current_dir(root)
            .env_clear()
            .envs(&env.0)
            .env("PWD", root);
        if env
            .path("HOME")
            .is_none_or(|path| path.as_os_str().is_empty())
        {
            cmd.env("HOME", &self.home);
        }
        if env.path("SHELL").is_none() {
            cmd.env("SHELL", &self.path);
        }
        cmd
    }
}

impl Shell {
    fn new(root: PathBuf, client: Environment, configured: Option<PathBuf>) -> Self {
        Self {
            root,
            client: Arc::new(client),
            configured,
            #[cfg(unix)]
            login: OnceCell::new(),
            #[cfg(unix)]
            cached: Mutex::default(),
        }
    }

    pub(super) async fn execute(
        &self,
        ws: &Workspace,
        args: Value,
        view: Option<Arc<Run>>,
    ) -> Result<String> {
        ensure!(self.root == ws.root, "shell workspace changed");
        let args: Args = serde_json::from_value(args)
            .context("expected command and optional brief, timeout_ms, profile or reload")?;
        let ms = args.timeout_ms.unwrap_or(120_000);
        ensure!(
            (1..=MAX_MS).contains(&ms)
                && !args.command.trim().is_empty()
                && !args.command.contains('\0'),
            "invalid command or timeout"
        );
        crate::provider::ensure_not_compacted_placeholder("command", &args.command)?;
        ensure!(
            !(args.reload && args.profile == Profile::Clean),
            "reload requires the user profile"
        );
        timeout(Duration::from_millis(ms), self.run(ws, &args, view))
            .await
            .with_context(|| format!("command timed out after {ms} ms"))?
            .map_err(|error| {
                let output = error.to_string();
                match super::advice::formatting_hint(&args.command, &output) {
                    Some(tip) => anyhow::anyhow!("{output}\n[xh] {tip}"),
                    None => error,
                }
            })
    }

    /// Prepare a fresh binding without touching a shared snapshot or live commands.
    pub(crate) async fn prepare_reload(
        workspace: Option<&Workspace>,
        client: Environment,
        configured: Option<PathBuf>,
    ) -> Result<(Option<Arc<Self>>, Arc<Environment>)> {
        let Some(ws) = workspace.filter(|ws| ws.mode == crate::protocol::ToolMode::Full) else {
            if configured.is_some() {
                Login::resolve(&client, configured.as_deref())?;
            }
            return Ok((None, Arc::new(client)));
        };
        ws.verify()?;
        let shell = Arc::new(Self::new(ws.root.clone(), client, configured));
        #[cfg(unix)]
        let env = shell
            .user_snapshot(ws, false)
            .await?
            .map_or_else(|| shell.client.clone(), |snapshot| snapshot.env.clone());
        #[cfg(windows)]
        let env = {
            Login::resolve(&shell.client, shell.configured.as_deref())?;
            shell.client.clone()
        };
        Ok((Some(shell), env))
    }

    #[cfg(unix)]
    async fn login(&self) -> Result<&Login> {
        self.login
            .get_or_try_init(|| async {
                let client = self.client.clone();
                let configured = self.configured.clone();
                tokio::task::spawn_blocking(move || Login::resolve(&client, configured.as_deref()))
                    .await?
            })
            .await
    }

    #[cfg(unix)]
    async fn user_snapshot(&self, ws: &Workspace, reload: bool) -> Result<Option<Arc<Snapshot>>> {
        let login = self.login().await?;
        if login.kind == Kind::Sh {
            return Ok(None);
        }
        if login.kind == Kind::Zsh {
            ensure!(
                self.client.path("ZDOTDIR").is_none_or(Path::is_absolute),
                "ZDOTDIR must be absolute to avoid loading startup files from the project"
            );
        }
        self.snapshot(login, ws, reload).await.map(Some)
    }

    #[cfg(unix)]
    async fn run(&self, ws: &Workspace, args: &Args, view: Option<Arc<Run>>) -> Result<String> {
        ws.verify()?;
        let login = self.login().await?;
        let snapshot = if args.profile == Profile::User {
            self.user_snapshot(ws, args.reload).await?
        } else {
            None
        };
        let env = snapshot
            .as_ref()
            .map_or(self.client.as_ref(), |snapshot| &snapshot.env);
        let mut cmd = login.command(env, &ws.root);
        match login.kind {
            Kind::Bash => {
                cmd.args(["--noprofile", "--norc", "-O", "expand_aliases"]);
                // Bash reads BASH_ENV even with --norc. Suppress the second
                // startup while retaining the variable for the command.
                if env.path("BASH_ENV").is_some() {
                    cmd.arg("-p");
                }
            }
            Kind::Zsh => {
                cmd.arg("-f");
            }
            Kind::Sh => {}
        }
        cmd.arg("-c");
        if let Some(s) = &snapshot {
            // Only replay text goes through stdin. Parse the command after
            // aliases are defined and give the command a closed input stream.
            let quoted = args.command.replace('\'', "'\\''");
            cmd.arg(format!(r#"\builtin eval -- "$(< /dev/fd/0)" 2>/dev/null || {{ \builtin printf 'Cannot restore shell startup. Try profile clean.\n' >&2; \builtin exit 125; }}
\builtin eval -- '{quoted}' </dev/null"#));
            cmd.stdin(Stdio::piped());
            return run_command(cmd, &s.replay, view, args.brief).await;
        }
        cmd.arg(&args.command).stdin(Stdio::null());
        run_command(cmd, &[], view, args.brief).await
    }
}

async fn run_command(
    mut cmd: Command,
    replay: &[u8],
    view: Option<Arc<Run>>,
    brief: bool,
) -> Result<String> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut process = Group::spawn(cmd)?;
    let input = process.child.stdin.take();
    let stdout = process.child.stdout.take().context("missing stdout")?;
    let stderr = process.child.stderr.take().context("missing stderr")?;
    let write = async move {
        if let Some(mut pipe) = input {
            pipe.write_all(replay).await?;
        }
        Ok::<_, std::io::Error>(())
    };
    let stdout_view = view.clone();
    let (status, mut stdout, mut stderr, ()) = tokio::try_join!(
        process.wait(),
        capture(stdout, stdout_view),
        capture(stderr, view),
        write
    )?;
    let code = status
        .code()
        .map_or_else(|| status.to_string(), |code| format!("exit code: {code}"));
    if brief && status.success() {
        shorten_success(&mut stdout);
        shorten_success(&mut stderr);
    }
    let response = format!("{code}\nstdout:\n{stdout}\nstderr:\n{stderr}");
    ensure!(status.success(), "{response}");
    Ok(response)
}

/// Equal clients can share a read-only snapshot. Workspace identity is also
/// checked on every use because startup files can depend on the directory.
#[derive(Clone, Default)]
pub(crate) struct Shells {
    configured: Option<PathBuf>,
    sessions: Arc<std::sync::Mutex<std::collections::HashMap<String, Arc<Shell>>>>,
}

impl Shells {
    pub(crate) fn new(configured: Option<PathBuf>) -> Self {
        Self {
            configured,
            ..Self::default()
        }
    }

    pub(crate) fn bind(&self, session: &str, env: Option<(PathBuf, Environment)>) {
        let Some((root, env)) = env else { return };
        let mut sessions = self.sessions.lock().unwrap();
        // Concurrent first submissions may both have answered the handshake.
        if sessions.contains_key(session) {
            return;
        }
        let shell = sessions
            .values()
            .find(|shell| {
                shell.root == root && shell.configured == self.configured && *shell.client == env
            })
            .cloned()
            .unwrap_or_else(|| Arc::new(Shell::new(root, env, self.configured.clone())));
        sessions.insert(session.to_owned(), shell);
    }

    pub(crate) fn reload(
        &mut self,
        session: &str,
        configured: Option<PathBuf>,
        shell: Option<Arc<Shell>>,
    ) {
        self.configured = configured;
        let mut sessions = self.sessions.lock().unwrap();
        if let Some(shell) = shell {
            sessions.insert(session.to_owned(), shell);
        } else {
            sessions.remove(session);
        }
    }

    pub(crate) fn get(&self, session: &str) -> Option<Arc<Shell>> {
        self.sessions.lock().unwrap().get(session).cloned()
    }

    pub(crate) fn remove(&self, session: &str) {
        self.sessions.lock().unwrap().remove(session);
    }
}

#[cfg(all(test, unix))]
mod tests;
