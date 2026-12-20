//! Exercise the actual socket protocol, durable state and executable in a
//! private profile. No test relies on another user's daemon or credentials.
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{fs::PermissionsExt, net::UnixStream},
    process::{Command, Stdio},
    time::Duration,
};

struct Profile(tempfile::TempDir);

impl Profile {
    fn new() -> Self {
        Self(
            tempfile::Builder::new()
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir()
                .unwrap(),
        )
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_xh"));
        cmd.env_clear()
            .env("XH_HOME", self.0.path())
            .stdin(Stdio::null());
        cmd
    }

    fn run(&self, args: &[&str]) -> Value {
        let output = self.command().args(args).arg("--json").output().unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stderr.is_empty());
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn watch(&self, id: &str, after: Option<u64>) -> Watch {
        let mut socket = UnixStream::connect(self.0.path().join("xh.sock")).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(6)))
            .unwrap();
        writeln!(
            socket,
            "{}",
            json!({"op":"watch","session":id,"after":after})
        )
        .unwrap();
        Watch(BufReader::new(socket))
    }

    fn submit(&self, session: &str, id: &str, prompt: &str) -> Value {
        self.run(&[
            "ask",
            "--session",
            session,
            "--request-id",
            id,
            "--detach",
            prompt,
        ])
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        let _ = self.command().args(["server", "stop"]).output();
    }
}

struct Watch(BufReader<UnixStream>);

impl Watch {
    fn read(&mut self) -> Value {
        let mut line = String::new();
        assert!(self.0.read_line(&mut line).unwrap() > 0, "unexpected EOF");
        serde_json::from_str(&line).unwrap()
    }

    fn event(&mut self) -> Value {
        loop {
            let reply = self.read();
            match reply["type"].as_str().unwrap() {
                "event" => return reply["event"].clone(),
                "presence" => continue,
                _ => panic!("unexpected frame {reply}"),
            }
        }
    }
}

#[test]
fn stop_releases_profile_before_acknowledging_even_with_a_partial_request() {
    let profile = Profile::new();
    let started = profile.run(&["server", "start"]);
    let socket = profile.0.path().join("xh.sock");
    let mut partial = UnixStream::connect(&socket).unwrap();
    partial.write_all(b"{").unwrap();
    assert_eq!(profile.run(&["server", "stop"])["running"], false);
    assert!(!socket.exists(), "stop returned before socket cleanup");
    let restarted = profile.run(&["server", "start"]);
    assert_eq!(restarted["running"], true);
    assert_ne!(restarted["pid"], started["pid"]);
}

#[test]
fn two_subscribers_share_order_and_resume_exactly_after_a_cursor() {
    let profile = Profile::new();
    let created = profile.run(&["new", "--title", "shared"]);
    let id = created["session"].as_str().unwrap();
    let mut a = profile.watch(id, None);
    assert_eq!(a.read()["session"]["seq"], 0);
    assert_eq!(a.read()["connected"], 1);
    let mut b = profile.watch(id, Some(0));
    assert_eq!(b.read()["connected"], 2);
    assert_eq!(a.read()["connected"], 2);
    assert_eq!(profile.run(&["sessions"])["sessions"][0]["connected"], 2);
    let prompt = "two clients · 两个终端";
    profile.submit(id, "a", prompt);
    for kind in ["queued", "started", "delta"] {
        let event = a.event();
        assert_eq!(event["kind"], kind);
        assert_eq!(event, b.event());
    }
    drop(b);
    let mut seq = 3;
    let mut missed = vec![];
    while missed
        .last()
        .is_none_or(|e: &Value| e["kind"] != "finished")
    {
        let event = a.event();
        seq += 1;
        assert_eq!(event["seq"], seq);
        missed.push(event);
    }
    let mut again = profile.watch(id, Some(3));
    for event in missed {
        assert_eq!(again.event(), event);
    }
    assert_eq!(again.read()["seq"], seq);
    let result = profile.submit(id, "a", prompt);
    assert_eq!(result["turn"]["output"], prompt);
    let history = profile.run(&["history", id]);
    assert_eq!(history["turns"].as_array().unwrap().len(), 1);
    assert_eq!(history["turns"][0]["status"], "completed");
    drop(again);
    drop(a);
}
