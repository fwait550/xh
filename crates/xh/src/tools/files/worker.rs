//! A dropped tool future must also signal its blocking worker. `sync_scope`
//! confines the signal to this call, even when Tokio reuses the thread.
use super::{Output, Workspace};
use anyhow::{Context, Result};
use serde_json::Value;
use std::{
    fs::{File, OpenOptions},
    io,
    path::Path,
};
use tokio::sync::oneshot;

tokio::task_local! {
    pub(super) static CALLER: oneshot::Sender<()>;
}

pub(in crate::tools) async fn run(ws: Workspace, name: String, args: Value) -> Result<Output> {
    let (caller, guard) = oneshot::channel();
    let result = tokio::task::spawn_blocking(move || {
        CALLER.sync_scope(caller, || super::execute(&ws, &name, args))
    })
    .await
    .context("file worker failed")?;
    drop(guard);
    result
}

pub(super) fn check_cancelled() -> io::Result<()> {
    if CALLER.try_with(oneshot::Sender::is_closed).unwrap_or(false) {
        return Err(io::Error::other("file operation cancelled"));
    }
    Ok(())
}

pub(super) fn open_read(path: &Path) -> io::Result<File> {
    open_file(File::options().read(true), path)
}

pub(super) fn open_file(options: &mut OpenOptions, path: &Path) -> io::Result<File> {
    check_cancelled()?;
    open_unchecked(options, path)
}

// Rollback still needs to verify the target after cancellation.
pub(super) fn open_unchecked(options: &mut OpenOptions, path: &Path) -> io::Result<File> {
    // FIFOs must not wait for a peer during open or block on a full pipe.
    // Setting the flag at open time also handles links and path replacement.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::libc::O_NONBLOCK);
    }
    options.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ToolMode;
    use serde_json::json;

    #[test]
    fn dropping_caller_cancels_queued_writes_and_does_not_affect_next_job() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let ws = Workspace::at(tmp.path().canonicalize()?, ToolMode::Edit)?;
        let target = ws.root.join("new/file");
        let (caller, guard) = oneshot::channel();
        let write =
            || super::super::execute(&ws, "write", json!({"path":"new/file", "content":"after"}));
        CALLER.sync_scope(caller, || {
            check_cancelled()?;
            drop(guard);
            assert!(write().is_err());
            assert!(!target.parent().unwrap().exists());
            Ok::<_, io::Error>(())
        })?;
        write()?;
        assert_eq!(std::fs::read_to_string(target)?, "after");
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pipe_without_reader_has_no_deferred_write() -> Result<()> {
        use std::{io::Read, os::unix::fs::symlink, time::Duration};
        let tmp = tempfile::tempdir()?;
        let ws = Workspace::at(tmp.path().canonicalize()?, ToolMode::Edit)?;
        let pipe = ws.root.join("pipe");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&pipe)
                .status()?
                .success()
        );
        symlink(&pipe, ws.root.join("alias"))?;
        let args = json!({"path":"alias", "content":"queued"});
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            run(ws.clone(), "write".into(), args.clone()),
        )
        .await;
        // Open even on timeout so a regressed blocking worker can exit.
        let mut reader = open_read(&pipe)?;
        assert!(result?.is_err());
        let mut buf = [0; 16];
        assert_eq!(reader.read(&mut buf)?, 0);
        run(ws, "write".into(), args).await?;
        let n = reader.read(&mut buf)?;
        assert_eq!(&buf[..n], b"queued");
        Ok(())
    }
}
