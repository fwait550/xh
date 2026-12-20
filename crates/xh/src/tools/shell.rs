use super::{
    function,
    process::{Group, command},
};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    time::timeout,
};

const LIMIT: usize = 30 * 1024;
const MAX_MS: u64 = 600_000;

pub(super) fn definition() -> Value {
    function(
        "shell",
        "Run /bin/sh in the session directory. Returns the exit code and bounded stdout and stderr. No interactive input. Background processes stop when the command ends.",
        json!({"command":{"type":"string"},"timeout_ms":{"type":"integer","minimum":1,"maximum":MAX_MS}}),
        &["command"],
    )
}

async fn capture(mut pipe: impl AsyncRead + Unpin) -> std::io::Result<String> {
    let mut bytes = Vec::new();
    let mut buf = [0; 8192];
    let mut total = 0;
    loop {
        let count = pipe.read(&mut buf).await?;
        if count == 0 {
            break;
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

pub(super) async fn execute(root: &Path, args: Value) -> Result<String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {
        command: String,
        timeout_ms: Option<u64>,
    }
    let args: Args =
        serde_json::from_value(args).context("expected command and optional timeout_ms")?;
    let ms = args.timeout_ms.unwrap_or(120_000);
    ensure!(
        (1..=MAX_MS).contains(&ms)
            && !args.command.trim().is_empty()
            && !args.command.contains('\0'),
        "invalid command or timeout"
    );
    let mut cmd = command("/bin/sh", root);
    cmd.arg("-c")
        .arg(&args.command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut process = Group::spawn(cmd)?;
    let stdout = process.child.stdout.take().context("missing stdout")?;
    let stderr = process.child.stderr.take().context("missing stderr")?;
    let result = timeout(Duration::from_millis(ms), async {
        tokio::try_join!(process.wait(), capture(stdout), capture(stderr))
    })
    .await
    .with_context(|| format!("command timed out after {ms} ms"))??;
    let (status, stdout, stderr) = result;
    let code = status
        .code()
        .map_or_else(|| status.to_string(), |code| format!("exit code: {code}"));
    let response = format!("{code}\nstdout:\n{stdout}\nstderr:\n{stderr}");
    ensure!(status.success(), "{response}");
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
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
