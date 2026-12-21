//! Lazily capture login state once, then replay it in fresh non-interactive
//! shells. Neither startup output nor the replay script is tool output.
use super::sandbox::Sandbox;
use super::{Environment, Group, Kind, Login, Shell, startup::StartupFiles};
use crate::protocol::Workspace;
use anyhow::{Context, Result, ensure};
use std::{
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{io::AsyncReadExt, time::timeout};

const MAX_CAPTURE: u64 = 8 * 1024 * 1024;
const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) struct Snapshot {
    pub env: Environment,
    pub replay: Vec<u8>,
    workspace: Workspace,
    startup_path: Option<PathBuf>,
    files: StartupFiles,
}

impl Shell {
    fn files(&self, login: &Login, loaded: Option<&Path>) -> StartupFiles {
        let variable = if login.kind == Kind::Bash {
            "BASH_ENV"
        } else {
            "ZDOTDIR"
        };
        StartupFiles::inspect(login.kind, &login.home, self.client.path(variable), loaded)
    }

    pub(super) async fn snapshot(
        &self,
        login: &Login,
        ws: &Workspace,
        reload: bool,
        sandbox: Option<&Sandbox>,
    ) -> Result<Arc<Snapshot>> {
        // Serialize startup, not command execution. A cancelled capture drops
        // the group and lock without publishing a partial snapshot.
        let mut cached = self.cached.lock().await;
        if !reload
            && let Some(old) = &*cached
            && old.workspace == *ws
            && old.files == self.files(login, old.startup_path.as_deref())
        {
            return Ok(old.clone());
        }
        *cached = None;
        let before = self.files(login, None);
        let (env, replay, startup_path) = timeout(
            STARTUP_TIMEOUT,
            self.capture_login(login, &ws.root, sandbox),
        )
        .await
        .context("shell startup timed out, try profile clean")??;
        let files = self.files(login, startup_path.as_deref());
        let snapshot = Arc::new(Snapshot {
            env,
            replay,
            workspace: ws.clone(),
            startup_path,
            files,
        });
        // An edit during startup must cause another capture next time.
        if before == self.files(login, None) {
            *cached = Some(snapshot.clone());
        }
        Ok(snapshot)
    }

    async fn capture_login(
        &self,
        login: &Login,
        root: &Path,
        sandbox: Option<&Sandbox>,
    ) -> Result<(Environment, Vec<u8>, Option<PathBuf>)> {
        let mut cmd = match sandbox {
            Some(sandbox) => {
                let env = sandbox.environment(None);
                sandbox.command(login, &env)?
            }
            None => login.command(&self.client, root),
        };
        let script = match login.kind {
            Kind::Zsh => {
                cmd.args(["-l", "-i", "+m"]);
                ZSH
            }
            Kind::Bash => {
                cmd.args(["--login", "-O", "expand_aliases"]);
                BASH
            }
            Kind::Sh => unreachable!("sh has no login snapshot"),
        };
        // Startup files may print arbitrary text. Frame the binary sections
        // with a fresh nonce so banners and logout messages are not replayed.
        let nonce = crate::new_id();
        cmd.arg("-c")
            .arg(script.replace("@ID@", &nonce))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut group = Group::spawn(cmd)?;
        let stdout = group
            .child
            .stdout
            .take()
            .context("missing startup output")?;
        let mut data = Vec::new();
        let mut output = stdout.take(MAX_CAPTURE + 1);
        let read = async {
            let size = output.read_to_end(&mut data).await?;
            ensure!(
                size as u64 <= MAX_CAPTURE,
                "shell startup state exceeds 8 MiB, try profile clean"
            );
            Ok::<_, anyhow::Error>(())
        };
        let (status, ()) =
            tokio::try_join!(async { Ok::<_, anyhow::Error>(group.wait().await?) }, read)?;
        ensure!(
            status.success(),
            "shell startup failed ({status}), try profile clean"
        );
        parse(&data, &nonce)
    }
}

fn parse(data: &[u8], nonce: &str) -> Result<(Environment, Vec<u8>, Option<PathBuf>)> {
    let mut fields = data.split(|b| *b == 0);
    let marker = nonce.as_bytes();
    let missing = "incomplete shell startup, check login files or try profile clean";
    fields.find(|s| *s == marker).context(missing)?;
    let path = fields.next().context(missing)?;
    let startup_path = (!path.is_empty()).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(path)));
    let env = Environment::from_entries(fields.by_ref().take_while(|s| *s != marker))?;
    let replay = fields.next().context(missing)?;
    ensure!(fields.next() == Some(marker), "{missing}");
    Ok((env, replay.to_vec(), startup_path))
}

// Dump the environment via a fixed executable, even if the user's PATH is
// empty. Restore functions before aliases so function names stay literal.
const ZSH: &str = r#"
\builtin printf '\000@ID@\000%s\000' "${ZDOTDIR-}"
/usr/bin/env -0 || \builtin exit 1
\builtin printf '@ID@\000'
\builtin print -r -- '\builtin unalias -a'
\builtin functions
\builtin alias -L
for opt in nullglob globdots extendedglob nocaseglob shwordsplit pipefail; do
    if [[ -o $opt ]]; then \builtin printf '\\builtin setopt %s\n' "$opt"; fi
done
\builtin printf '\000@ID@\000'
"#;
const BASH: &str = r#"
\builtin printf '\000@ID@\000%s\000' "${BASH_ENV-}"
/usr/bin/env -0 || \builtin exit 1
\builtin printf '@ID@\000'
\builtin declare -f || :
\builtin alias -p
\builtin shopt -p nullglob dotglob globstar extglob nocaseglob 2>/dev/null || :
if [[ -o pipefail ]]; then \builtin printf 'set -o pipefail\n'; fi
\builtin printf '\000@ID@\000'
"#;
