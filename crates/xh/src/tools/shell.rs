#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::Environment;
#[cfg(unix)]
mod environment;
#[cfg(unix)]
mod sandbox;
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
#[cfg(unix)]
use sandbox::Sandbox;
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

const LIMIT: usize = 30 * 1024;
const MAX_MS: u64 = 600_000;

pub(super) fn definition(shell: Option<&Shell>) -> Tool {
    #[cfg(windows)]
    let environment = if shell.is_some_and(|shell| shell.sandbox) {
        "Shell sandbox requires Linux. Windows shell calls will fail until disabled."
    } else {
        "Windows uses PowerShell by default. The user can configure cmd.exe."
    };
    #[cfg(unix)]
    let environment = if shell.is_some_and(|shell| shell.sandbox) {
        "Linux sandbox enabled. Only the project is writable on the host. Network, host login settings, credentials and home directory are unavailable."
    } else {
        "Runs as the current user. The user profile restores login settings."
    };
    function(
        "shell",
        &format!(
            "Run builds, tests, Git or system commands in a fresh shell in the session directory. Use dedicated file tools for supported file operations. {environment} Returns exit code and bounded stdout and stderr. No interactive input. Background processes stop when the command ends."
        ),
        json!({
            "command":{"type":"string"},
            "timeout_ms":{"type":"integer","minimum":1,"maximum":MAX_MS},
            "profile":{"type":"string","enum":["user","clean"],"default":"user","description":"clean skips shell startup files. It cannot disable a configured sandbox."},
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
        bytes.extend_from_slice(&buf[..count.min(LIMIT - bytes.len())]);
    }
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if total > LIMIT {
        text.push_str(&format!("\n[truncated: {} bytes omitted]", total - LIMIT));
    }
    Ok(text)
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
    sandbox: bool,
    #[cfg(unix)]
    profile: PathBuf,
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
    fn new(
        root: PathBuf,
        client: Environment,
        configured: Option<PathBuf>,
        sandbox: bool,
        profile: PathBuf,
    ) -> Self {
        #[cfg(windows)]
        let _ = profile;
        Self {
            root,
            client: Arc::new(client),
            configured,
            sandbox,
            #[cfg(unix)]
            profile,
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
            .context("expected command and optional timeout_ms, profile or reload")?;
        let ms = args.timeout_ms.unwrap_or(120_000);
        ensure!(
            (1..=MAX_MS).contains(&ms)
                && !args.command.trim().is_empty()
                && !args.command.contains('\0'),
            "invalid command or timeout"
        );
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

    #[cfg(unix)]
    async fn run(&self, ws: &Workspace, args: &Args, view: Option<Arc<Run>>) -> Result<String> {
        ws.verify()?;
        let login = self
            .login
            .get_or_try_init(|| async {
                let client = self.client.clone();
                let configured = self.configured.clone();
                tokio::task::spawn_blocking(move || Login::resolve(&client, configured.as_deref()))
                    .await?
            })
            .await?;
        let sandbox = if self.sandbox {
            Some(Sandbox::prepare(
                &ws.root,
                Some(&login.home),
                &self.profile,
            )?)
        } else {
            None
        };
        let snapshot = if args.profile == Profile::User && login.kind != Kind::Sh {
            if !self.sandbox && login.kind == Kind::Zsh {
                ensure!(
                    self.client.path("ZDOTDIR").is_none_or(Path::is_absolute),
                    "ZDOTDIR must be absolute to avoid loading startup files from the project"
                );
            }
            Some(
                self.snapshot(login, ws, args.reload, sandbox.as_ref())
                    .await?,
            )
        } else {
            None
        };
        let sandbox_env = sandbox
            .as_ref()
            .map(|sandbox| sandbox.environment(snapshot.as_ref().map(|snapshot| &snapshot.env)));
        let env = match &sandbox_env {
            Some(env) => env,
            None => snapshot.as_ref().map_or(self.client.as_ref(), |s| &s.env),
        };
        let mut cmd = match &sandbox {
            Some(sandbox) => sandbox.command(login, env)?,
            None => login.command(env, &ws.root),
        };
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
            return run_command(cmd, &s.replay, view).await;
        }
        cmd.arg(&args.command).stdin(Stdio::null());
        run_command(cmd, &[], view).await
    }
}

async fn run_command(mut cmd: Command, replay: &[u8], view: Option<Arc<Run>>) -> Result<String> {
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
    let (status, stdout, stderr, ()) = tokio::try_join!(
        process.wait(),
        capture(stdout, stdout_view),
        capture(stderr, view),
        write
    )?;
    let code = status
        .code()
        .map_or_else(|| status.to_string(), |code| format!("exit code: {code}"));
    let response = format!("{code}\nstdout:\n{stdout}\nstderr:\n{stderr}");
    ensure!(status.success(), "{response}");
    Ok(response)
}

/// Equal clients can share a read-only snapshot. Workspace identity is also
/// checked on every use because startup files can depend on the directory.
#[derive(Clone, Default)]
pub(crate) struct Shells {
    configured: Option<PathBuf>,
    sandbox: bool,
    profile: PathBuf,
    sessions: Arc<std::sync::Mutex<std::collections::HashMap<String, Arc<Shell>>>>,
}

impl Shells {
    pub(crate) fn new(configured: Option<PathBuf>, sandbox: bool, profile: PathBuf) -> Self {
        Self {
            configured,
            sandbox,
            profile,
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
            .find(|shell| shell.root == root && *shell.client == env)
            .cloned()
            .unwrap_or_else(|| {
                Arc::new(Shell::new(
                    root,
                    env,
                    self.configured.clone(),
                    self.sandbox,
                    self.profile.clone(),
                ))
            });
        sessions.insert(session.to_owned(), shell);
    }

    pub(crate) fn get(&self, session: &str) -> Option<Arc<Shell>> {
        self.sessions.lock().unwrap().get(session).cloned()
    }

    pub(crate) fn remove(&self, session: &str) {
        self.sessions.lock().unwrap().remove(session);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    async fn execute(root: &Path, args: Value) -> Result<String> {
        let ws = Workspace::at(root.canonicalize()?, crate::protocol::ToolMode::Full)?;
        let client = Environment::decode(b"PATH=/usr/bin:/bin\0HOME=/nonexistent\0")?;
        Shell::new(
            ws.root.clone(),
            client,
            Some("/bin/sh".into()),
            false,
            ws.root.join("profile"),
        )
        .execute(&ws, args, None)
        .await
    }

    #[tokio::test]
    async fn feedback_includes_both_pipes_and_exit_code() -> Result<()> {
        let root = tempfile::tempdir()?;
        let failure = execute(
            root.path(),
            json!({"command":"printf abc; printf def >&2; exit 7"}),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            failure.contains("abc") && failure.contains("def") && failure.contains("exit code: 7")
        );
        let out = execute(
            root.path(),
            json!({"command":"pwd; env; head -c 160000 /dev/zero; head -c 160000 /dev/zero >&2"}),
        )
        .await?;
        assert!(out.contains(root.path().to_str().unwrap()));
        assert_eq!(out.matches("truncated").count(), 2);
        assert!(!out.contains("XH_SERVER_") && out.len() < 65536);
        Ok(())
    }
    #[tokio::test]
    async fn worker_shell_reports_pipe_activity_and_clears_timing() -> Result<()> {
        use crate::{
            protocol::{AgentPhase, ToolStatus, ToolStep},
            store::feed::Feed,
        };
        use tokio::sync::watch;
        let root = tempfile::tempdir()?;
        let ws = Workspace::at(root.path().canonicalize()?, crate::protocol::ToolMode::Full)?;
        let client = Environment::decode(b"PATH=/usr/bin:/bin\0HOME=/nonexistent\0")?;
        let shell = Shell::new(
            ws.root.clone(),
            client,
            Some("/bin/sh".into()),
            false,
            ws.root.join("profile"),
        );
        let (tx, _rx) = watch::channel(false);
        let feed = Feed::new(tx, None);
        let run = Arc::new(feed.start("key", &[], "worker task"));
        let running = ToolStep {
            agent: None,
            at: Default::default(),
            index: 0,
            name: "shell".into(),
            status: ToolStatus::Running,
        };
        run.tool(&running);
        let started = feed.progress().unwrap().tool_started_at_ms.unwrap();
        let output = shell
            .execute(
                &ws,
                json!({"command":"printf secret-output; printf secret-error >&2"}),
                Some(run.clone()),
            )
            .await?;
        assert!(output.contains("secret-output") && output.contains("secret-error"));
        let progress = feed.progress().unwrap();
        assert_eq!(progress.phase, AgentPhase::RunningTool);
        assert_eq!(progress.tool_started_at_ms, Some(started));
        assert!(progress.tool_elapsed_ms.is_some());
        let last_output = progress.last_output_ms.unwrap();
        assert!(last_output >= started);
        let debug = format!("{progress:?}");
        assert!(!debug.contains("secret-output") && !debug.contains("secret-error"));
        assert!(!debug.contains("printf"));

        let mut done = running;
        done.status = ToolStatus::Done;
        run.tool(&done);
        let progress = feed.progress().unwrap();
        assert!(progress.tool_started_at_ms.is_none());
        assert!(progress.tool_elapsed_ms.is_none());
        assert_eq!(progress.last_output_ms, Some(last_output));
        Ok(())
    }
    #[tokio::test]
    async fn stop_background_descendants_and_time_out() -> Result<()> {
        let root = tempfile::tempdir()?;
        let out = execute(
            root.path(),
            json!({"command":"sleep 30 & echo done","timeout_ms":2000}),
        )
        .await?;
        assert!(out.contains("done"));
        let timeout = execute(root.path(), json!({"command":"sleep 30","timeout_ms":50}))
            .await
            .unwrap_err();
        assert!(timeout.to_string().contains("timed out"));
        Ok(())
    }
}
