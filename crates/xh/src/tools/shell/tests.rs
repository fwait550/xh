use super::*;

async fn execute(root: &Path, args: Value) -> Result<String> {
    let ws = Workspace::at(root.canonicalize()?, crate::protocol::ToolMode::Full)?;
    let client = Environment::decode(b"PATH=/usr/bin:/bin\0HOME=/nonexistent\0")?;
    Shell::new(ws.root.clone(), client, Some("/bin/sh".into()))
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
    assert!(failure.contains("abc") && failure.contains("def") && failure.contains("exit code: 7"));
    let out = execute(
        root.path(),
        json!({"command":"pwd; env; printf 'HEAD_OUT'; yes HEADOUT 2>/dev/null | head -c 160000; printf 'TAIL_OUT'; printf 'ERR_HEAD' >&2; yes ERRHEAD 2>/dev/null | head -c 160000 >&2; printf 'ERR_TAIL' >&2"}),
    )
    .await?;
    assert!(out.contains(root.path().to_str().unwrap()));
    assert!(out.contains("HEAD_OUT") && out.contains("TAIL_OUT"));
    assert!(out.contains("ERR_HEAD") && out.contains("ERR_TAIL"));
    assert_eq!(out.matches("[truncated: ").count(), 2);
    assert_eq!(out.matches("[truncated: 143632 bytes omitted]").count(), 1);
    assert_eq!(out.matches("truncated").count(), 2);
    assert!(!out.contains("XH_SERVER_") && out.len() < 40 * 1024);
    let failure = execute(
        root.path(),
        json!({"command":"printf 'FAIL_OUT_HEAD'; yes FAILOUT 2>/dev/null | head -c 160000; printf 'FAIL_OUT_TAIL'; printf 'FAIL_ERR_HEAD' >&2; yes FAILERR 2>/dev/null | head -c 160000 >&2; printf 'FAIL_ERR_TAIL' >&2; exit 7"}),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(failure.contains("exit code: 7"), "{failure}");
    assert!(failure.contains("FAIL_OUT_HEAD") && failure.contains("FAIL_OUT_TAIL"));
    assert!(failure.contains("FAIL_ERR_HEAD") && failure.contains("FAIL_ERR_TAIL"));
    assert_eq!(
        failure.matches("[truncated: 143642 bytes omitted]").count(),
        2
    );
    assert!(failure.len() < 40 * 1024, "{}", failure.len());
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
    let shell = Shell::new(ws.root.clone(), client, Some("/bin/sh".into()));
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

#[tokio::test]
async fn executes_with_current_account_access_outside_workspace() -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    let root = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let outside = home.path().join("outside");
    std::fs::write(&outside, "host-file")?;
    let written = home.path().join("written");
    let client = Environment::decode(
        format!("PATH=/usr/bin:/bin\0HOME={}\0", home.path().display()).as_bytes(),
    )?;
    let ws = Workspace::at(root.path().canonicalize()?, crate::protocol::ToolMode::Full)?;
    let shell = Shell::new(ws.root.clone(), client, Some("/bin/sh".into()));
    let uid = std::fs::metadata(home.path())?.uid();
    let out = shell
        .execute(
            &ws,
            json!({"command": "cat \"$HOME/outside\"; printf written > \"$HOME/written\"; printf 'uid=%s' \"$(id -u)\""}),
            None,
        )
        .await?;
    assert!(out.contains("host-file"));
    assert_eq!(std::fs::read_to_string(written)?, "written");
    assert!(out.contains(&format!("uid={uid}")));
    Ok(())
}

#[tokio::test]
async fn preserves_user_profile_clean_and_reload() -> Result<()> {
    if !Path::new("/bin/bash").is_file() {
        return Ok(());
    }
    let root = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let startup = home.path().join(".bash_profile");
    std::fs::write(
        &startup,
        "export XH_PROFILE=first\nprintf 'startup-banner\\n'\n",
    )?;
    let client = Environment::decode(
        format!("PATH=/usr/bin:/bin\0HOME={}\0", home.path().display()).as_bytes(),
    )?;
    let ws = Workspace::at(root.path().canonicalize()?, crate::protocol::ToolMode::Full)?;
    let shell = Shell::new(ws.root.clone(), client, Some("/bin/bash".into()));
    let probe = json!({"command": "printf '%s' \"${XH_PROFILE-unset}\""});

    let user = shell.execute(&ws, probe.clone(), None).await?;
    assert!(user.contains("first") && !user.contains("startup-banner"));
    let clean = shell
        .execute(
            &ws,
            json!({"command": "printf '%s' \"${XH_PROFILE-unset}\"", "profile": "clean"}),
            None,
        )
        .await?;
    assert!(clean.contains("unset") && !clean.contains("first"));

    std::fs::write(&startup, "export XH_PROFILE=second\n")?;
    let reloaded = shell
        .execute(
            &ws,
            json!({"command": "printf '%s' \"${XH_PROFILE-unset}\"", "reload": true}),
            None,
        )
        .await?;
    assert!(reloaded.contains("second") && !reloaded.contains("first"));
    Ok(())
}

#[tokio::test]
async fn refuses_compacted_placeholder_commands_but_allows_literal_mentions() -> Result<()> {
    let root = tempfile::tempdir()?;
    let err = execute(
        root.path(),
        json!({"command": "[xh compacted command: 272 bytes, 1 lines]"}),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("refused compacted placeholder in command"),
        "{err}"
    );

    let out = execute(
        root.path(),
        json!({"command": "printf '%s' '[xh compacted command: 272 bytes, 1 lines]'"}),
    )
    .await?;
    assert!(out.contains("[xh compacted command: 272 bytes, 1 lines]"));
    Ok(())
}
