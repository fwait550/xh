mod support;
use std::collections::HashSet;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::Barrier;
use std::thread;
#[cfg(unix)]
use std::{fs, os::unix::fs::PermissionsExt};
use support::{Loopback, Reply};
use tempfile::TempDir;

fn xh(home: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xh"));
    command.args(args).env("XH_HOME", home);
    command.output().expect("run xh")
}

fn json(output: &Output) -> serde_json::Value {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    serde_json::from_slice(&output.stdout).expect("xh JSON")
}

fn concurrent(home: &Path, commands: &[&[&str]]) -> Vec<Output> {
    let barrier = Barrier::new(commands.len());
    thread::scope(|scope| {
        let handles: Vec<_> = commands
            .iter()
            .map(|&args| {
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    xh(home, args)
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    })
}

struct TestHome(TempDir, Option<String>);
impl Drop for TestHome {
    fn drop(&mut self) {
        let home = self.0.path();
        let mut stopped = xh(home, &["server", "stop", "--json"]).status.success();
        if !stopped && let Some(session) = &self.1 {
            let _ = xh(home, &["cancel", session, "--turn", "duplicate", "--json"]);
            stopped = xh(home, &["server", "stop", "--json"]).status.success();
        }
        assert!(stopped || thread::panicking(), "stop failed");
    }
}

#[test]
fn concurrent_new_and_idempotent_ask_share_one_service() {
    const N: usize = 6;
    let model = Loopback::start([Reply::Complete("known concurrent reply")]);
    let dir = tempfile::tempdir().expect("create XH_HOME");
    #[cfg(unix)]
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).expect("chmod XH_HOME");
    let mut home = TestHome(dir, None);
    model.configure(home.0.path());

    let news = concurrent(home.0.path(), &[&["new", "--json"][..]; N]);
    let mut ids = HashSet::new();
    for output in &news {
        let reply = json(output);
        assert_eq!(reply["type"], "created");
        assert!(ids.insert(reply["session"].as_str().expect("id").to_owned()));
    }

    let status = json(&xh(home.0.path(), &["server", "status", "--json"]));
    assert!(status["type"] == "server" && status["running"] == true);
    assert!(status["pid"].as_u64().is_some());
    let sessions = json(&xh(home.0.path(), &["sessions", "--json"]));
    assert!(
        sessions["sessions"]
            .as_array()
            .expect("sessions")
            .is_empty()
    );
    for id in &ids {
        assert_eq!(
            json(&xh(home.0.path(), &["history", id, "--json"]))["turns"],
            serde_json::json!([])
        );
    }

    let session = ids.into_iter().next().expect("id");
    home.1 = Some(session.clone());
    let ask_text = format!("ask --session {session} --request-id duplicate --detach --json hello");
    let ask: Vec<&str> = ask_text.split(' ').collect();
    let asks = concurrent(home.0.path(), &[ask.as_slice(); N]);
    for reply in asks.iter().map(json) {
        assert_eq!(reply["type"], "turn");
        assert_eq!(reply["session"], session.as_str());
        assert_eq!(reply["turn"]["id"], "duplicate");
        assert_eq!(reply["turn"]["prompt"], "hello");
    }

    let completion = json(&xh(
        home.0.path(),
        &[
            "ask",
            "--session",
            &session,
            "--request-id",
            "duplicate",
            "--json",
            "hello",
        ],
    ));
    assert_eq!(completion["turn"]["status"], "completed");
    assert_eq!(completion["turn"]["output"], "known concurrent reply");
    assert_eq!(model.request_count(), 1);

    let history = || json(&xh(home.0.path(), &["history", "--json", &session]));
    let saved = json(&xh(home.0.path(), &["sessions", "--json"]));
    assert_eq!(saved["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(saved["sessions"][0]["id"], session);
    let first = history();
    assert_eq!(first["turns"].as_array().expect("turns").len(), 1);
    assert_eq!(first["turns"][0]["id"], "duplicate");
    assert_eq!(first["turns"][0]["prompt"], "hello");
    assert_eq!(first["turns"][0]["output"], "known concurrent reply");

    let mut conflict = ask.clone();
    *conflict.last_mut().expect("prompt") = "goodbye";
    let output = xh(home.0.path(), &conflict);
    assert!(!output.status.success() && output.stdout.is_empty());
    let error: serde_json::Value = serde_json::from_slice(&output.stderr).expect("error JSON");
    assert_eq!(error["type"], "error");
    let message = error["message"].as_str().expect("message");
    assert!(message.contains("request ID already used"));
    assert_eq!(history()["turns"].as_array().expect("turns").len(), 1);
}
