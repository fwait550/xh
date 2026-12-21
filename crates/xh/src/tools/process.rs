//! Own the process group for the lifetime of a tool call or MCP connection.
use anyhow::{Context, Result};
use rustix::process::{Pid, Signal, kill_process_group};
use std::{path::Path, process::ExitStatus};
use tokio::process::{Child, Command};

/// Stdio MCP uses a minimal environment plus its explicit server settings.
pub(super) fn mcp_command(program: &str, root: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .current_dir(root)
        .env_clear()
        .env(
            "PATH",
            std::env::var_os("PATH").unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into()),
        )
        .env("LANG", "C.UTF-8")
        .env("TERM", "dumb")
        .env("PWD", root)
        .env("HOME", root);
    command
}

pub(crate) struct Group {
    pub(crate) child: Child,
    pgid: Option<Pid>,
}

impl Group {
    pub(crate) fn spawn(mut command: Command) -> Result<Self> {
        let child = command
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
            .context("cannot start tool process")?;
        let pgid = child
            .id()
            .and_then(|id| Pid::from_raw(id as i32))
            .context("missing tool process ID")?;
        Ok(Self {
            child,
            pgid: Some(pgid),
        })
    }
    fn kill(&mut self) {
        if let Some(pgid) = self.pgid.take() {
            let _ = kill_process_group(pgid, Signal::KILL);
        }
    }
    /// On success, wl-copy and xclip leave a clipboard owner serving paste
    /// requests. Only this client-side operation needs that child to survive.
    pub(crate) async fn wait_clipboard_owner(&mut self) -> std::io::Result<ExitStatus> {
        let status = self.child.wait().await?;
        if status.success() {
            self.pgid = None;
        }
        Ok(status)
    }
    pub(crate) async fn wait(&mut self) -> std::io::Result<ExitStatus> {
        let status = self.child.wait().await;
        // A background descendant may still own the output pipes.
        self.kill();
        status
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        self.kill();
    }
}
