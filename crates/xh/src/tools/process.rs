//! Own the process group for the lifetime of a tool call or MCP connection.
use anyhow::{Context, Result};
#[cfg(unix)]
use rustix::process::{Pid, Signal, kill_process_group};
use std::{path::Path, process::ExitStatus};
use tokio::process::{Child, Command};

#[cfg(windows)]
mod windows;

/// Stdio MCP uses a minimal environment plus its explicit server settings.
pub(super) fn mcp_command(program: &str, root: &Path) -> Command {
    let mut command = Command::new(program);
    command.current_dir(root).env_clear();
    #[cfg(unix)]
    command
        .env(
            "PATH",
            std::env::var_os("PATH").unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into()),
        )
        .env("LANG", "C.UTF-8")
        .env("TERM", "dumb")
        .env("PWD", root)
        .env("HOME", root);
    #[cfg(windows)]
    windows::apply_mcp_env(&mut command, root);
    command
}

pub(crate) struct Group {
    pub(crate) child: Child,
    #[cfg(unix)]
    pgid: Option<Pid>,
    #[cfg(windows)]
    job: Option<win32job::Job>,
}

impl Group {
    #[cfg(unix)]
    pub(crate) fn spawn(mut command: Command) -> Result<Self> {
        command.process_group(0).kill_on_drop(true);
        // A concurrent fork() in another thread briefly duplicates open write
        // descriptors until its execve() closes O_CLOEXEC handles (ETXTBSY).
        let mut attempts = 0u32;
        let child = loop {
            match command.spawn() {
                Ok(child) => break child,
                Err(err)
                    if err.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 8 =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(1 << attempts.min(3)));
                    attempts += 1;
                }
                Err(err) => return Err(err).context("cannot start tool process"),
            }
        };
        let pgid = child
            .id()
            .and_then(|id| Pid::from_raw(id as i32))
            .context("missing tool process ID")?;
        Ok(Self {
            child,
            pgid: Some(pgid),
        })
    }
    #[cfg(windows)]
    pub(crate) fn spawn(mut command: Command) -> Result<Self> {
        let child = command
            .kill_on_drop(true)
            .spawn()
            .context("cannot start tool process")?;
        let job = windows::assign(&child)?;
        Ok(Self {
            child,
            job: Some(job),
        })
    }
    #[cfg(unix)]
    fn kill(&mut self) {
        if let Some(pgid) = self.pgid.take() {
            let _ = kill_process_group(pgid, Signal::KILL);
        }
    }
    #[cfg(windows)]
    fn kill(&mut self) {
        // Closing the job's last handle terminates every process in it.
        self.job = None;
    }
    /// On success, wl-copy and xclip leave a clipboard owner serving paste
    /// requests. Only this client-side operation needs that child to survive.
    pub(crate) async fn wait_clipboard_owner(&mut self) -> std::io::Result<ExitStatus> {
        let status = self.child.wait().await?;
        if status.success() {
            #[cfg(unix)]
            {
                self.pgid = None;
            }
            #[cfg(windows)]
            windows::detach(&mut self.job);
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
