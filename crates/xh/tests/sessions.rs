//! Exercise the actual loopback TCP protocol, durable state and executable in a
//! private profile. No test relies on another user's daemon or credentials.
mod support;
use aws_lc_rs::{
    hmac::{self, HMAC_SHA256, Key},
    rand,
};
use serde_json::{Value, json};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use support::{Loopback, Reply};

struct Profile(tempfile::TempDir);

fn decode_token(token: &str) -> [u8; 32] {
    assert_eq!(token.len(), 64, "token must be 64 lowercase hex characters");
    assert!(
        token
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
        "token must be lowercase hex"
    );
    let mut key = [0; 32];
    for (index, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&token[index * 2..index * 2 + 2], 16).unwrap();
    }
    key
}

impl Profile {
    fn new() -> Self {
        #[cfg(unix)]
        let mut builder = tempfile::Builder::new();
        #[cfg(not(unix))]
        let builder = tempfile::Builder::new();
        #[cfg(unix)]
        builder.permissions(fs::Permissions::from_mode(0o700));
        Self(builder.tempdir().unwrap())
    }

    fn endpoint_path(&self) -> std::path::PathBuf {
        self.0.path().join("server.json")
    }

    fn endpoint(&self) -> Value {
        serde_json::from_slice(&fs::read(self.endpoint_path()).unwrap()).unwrap()
    }

    fn connect(&self) -> TcpStream {
        let endpoint = self.endpoint();
        let port = u16::try_from(endpoint["port"].as_u64().unwrap()).unwrap();
        assert_ne!(port, 0, "endpoint port must be assigned");
        let token = endpoint["token"].as_str().unwrap();
        let key = Key::new(HMAC_SHA256, &decode_token(token));
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(6)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(6)))
            .unwrap();
        let mut nonce = [0; 32];
        rand::fill(&mut nonce).unwrap();
        stream.write_all(&nonce).unwrap();
        let mut hello = [0; 64];
        stream.read_exact(&mut hello).unwrap();
        let mut transcript = Vec::with_capacity(70);
        transcript.extend_from_slice(b"server");
        transcript.extend_from_slice(&nonce);
        transcript.extend_from_slice(&hello[..32]);
        assert!(
            hmac::verify(&key, &transcript, &hello[32..]).is_ok(),
            "server handshake MAC mismatch"
        );
        transcript.clear();
        transcript.extend_from_slice(b"client");
        transcript.extend_from_slice(&nonce);
        transcript.extend_from_slice(&hello[..32]);
        let response = hmac::sign(&key, &transcript);
        stream.write_all(response.as_ref()).unwrap();
        stream.flush().unwrap();
        stream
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
        let mut socket = self.connect();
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

struct Watch(BufReader<TcpStream>);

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
fn server_start_publishes_loopback_endpoint_and_stop_cleans_it_up() {
    let profile = Profile::new();
    let endpoint = profile.endpoint_path();
    assert!(!endpoint.exists());
    let started = profile.run(&["server", "start"]);
    assert_eq!(started["running"], true);
    let info = profile.endpoint();
    let port = info["port"].as_u64().unwrap();
    assert!((1..=65535).contains(&port));
    assert!(info["pid"].as_u64().is_some_and(|pid| pid > 0));
    assert_eq!(info["pid"], started["pid"]);
    let token = info["token"].as_str().unwrap();
    assert_eq!(token.len(), 64);
    assert!(
        token
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
        "token must be lowercase hex"
    );
    let mut stream = profile.connect();
    writeln!(stream, "{}", json!({"op":"status"})).unwrap();
    stream.flush().unwrap();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    assert!(reader.read_line(&mut line).unwrap() > 0);
    let status: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(status["type"], "server");
    assert_eq!(status["running"], true);
    assert_eq!(profile.run(&["server", "stop"])["running"], false);
    assert!(!endpoint.exists(), "stop returned before endpoint cleanup");
}

#[test]
fn stop_releases_profile_before_acknowledging_even_with_a_partial_request() {
    let profile = Profile::new();
    let started = profile.run(&["server", "start"]);
    let endpoint = profile.endpoint_path();
    let mut partial = profile.connect();
    partial.write_all(b"{").unwrap();
    assert_eq!(profile.run(&["server", "stop"])["running"], false);
    assert!(!endpoint.exists(), "stop returned before endpoint cleanup");
    let restarted = profile.run(&["server", "start"]);
    assert_eq!(restarted["running"], true);
    assert_ne!(restarted["pid"], started["pid"]);
}

#[test]
fn two_subscribers_share_order_and_resume_exactly_after_a_cursor() {
    let model = Loopback::start([Reply::Complete("known shared reply")]);
    let profile = Profile::new();
    model.configure(profile.0.path());
    let created = profile.run(&["new", "--title", "shared"]);
    let id = created["session"].as_str().unwrap();
    let mut a = profile.watch(id, None);
    assert_eq!(a.read()["session"]["seq"], 0);
    assert_eq!(a.read()["connected"], 1);
    let mut b = profile.watch(id, Some(0));
    assert_eq!(b.read()["connected"], 2);
    assert_eq!(a.read()["connected"], 2);
    assert_eq!(
        profile.run(&["sessions"])["sessions"],
        serde_json::json!([])
    );
    let prompt = "two clients · 两个终端";
    profile.submit(id, "a", prompt);
    assert_eq!(profile.run(&["sessions"])["sessions"][0]["connected"], 2);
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
    assert_eq!(result["turn"]["output"], "known shared reply");
    let history = profile.run(&["history", id]);
    assert_eq!(history["turns"].as_array().unwrap().len(), 1);
    assert_eq!(history["turns"][0]["status"], "completed");
    assert_eq!(history["turns"][0]["output"], "known shared reply");
    assert_eq!(model.request_count(), 1);
    drop(again);
    drop(a);
}

#[test]
fn a_failed_start_keeps_the_queue_busy_and_recovers_without_a_viewer() {
    let model = Loopback::start([Reply::Complete("known recovered reply")]);
    let profile = Profile::new();
    model.configure(profile.0.path());
    let created = profile.run(&["new"]);
    let id = created["session"].as_str().unwrap();
    let db = rusqlite::Connection::open(profile.0.path().join("sessions.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_start BEFORE UPDATE OF status ON turns WHEN NEW.status='running'
                      BEGIN SELECT raise(FAIL, 'injected start failure'); END;",
    )
    .unwrap();
    let mut observer = profile.watch(id, Some(0));
    assert_eq!(observer.read()["type"], "ready");
    profile.submit(id, "first", "unattended");
    assert_eq!(observer.event()["kind"], "queued");
    // The failed actor drops its stream before the service replaces it.
    assert_eq!(observer.0.read_line(&mut String::new()).unwrap(), 0);
    assert_eq!(profile.run(&["server", "status"])["busy"], 1);
    db.execute_batch("DROP TRIGGER fail_start").unwrap();
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        let status: String = db
            .query_row("SELECT status FROM turns WHERE id='first'", [], |r| {
                r.get(0)
            })
            .unwrap();
        if status == "completed" {
            break;
        }
        assert!(Instant::now() < deadline, "stuck in {status}");
        std::thread::sleep(Duration::from_millis(20));
    }
    let history = profile.run(&["history", id]);
    assert_eq!(history["turns"][0]["output"], "known recovered reply");
    assert_eq!(model.request_count(), 1);
}

#[test]
fn failed_delta_is_interrupted_without_stranding_other_work() {
    let model = Loopback::start([
        Reply::Complete("discarded known reply"),
        Reply::Complete("known safe reply"),
    ]);
    let profile = Profile::new();
    model.configure(profile.0.path());
    let created = profile.run(&["new"]);
    let id = created["session"].as_str().unwrap();
    // A trigger in this disposable database fails exactly the first job's output.
    let db = rusqlite::Connection::open(profile.0.path().join("sessions.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_output BEFORE UPDATE OF output ON turns WHEN OLD.id='bad'
                      BEGIN SELECT raise(FAIL, 'injected write failure'); END;",
    )
    .unwrap();
    let mut view = profile.watch(id, Some(0));
    assert_eq!(view.read()["type"], "ready");
    profile.submit(id, "bad", "failed output");
    profile.submit(id, "next", "safe queue");
    let mut done = Vec::new();
    while done.len() < 2 {
        let event = view.event();
        if event["kind"] == "finished" {
            done.push(event);
        }
    }
    assert_eq!(done[0]["status"], "interrupted");
    assert_eq!(done[0]["error"], "Could not save the response");
    assert_eq!(done[1]["status"], "completed");
    assert!(done[1].get("error").is_none());
    let history = profile.run(&["history", id]);
    assert_eq!(history["turns"][0]["error"], done[0]["error"]);
    assert_eq!(
        profile.submit(id, "bad", "failed output")["turn"]["error"],
        done[0]["error"]
    );
    assert_eq!(history["turns"][0]["output"], "");
    assert_eq!(history["turns"][1]["output"], "known safe reply");
    assert_eq!(model.request_count(), 2);
}

#[test]
fn crash_preserves_partial_output_and_restarts_only_the_queue() {
    let model = Loopback::start([
        Reply::Partial("known partial reply"),
        Reply::Complete("known queued reply"),
    ]);
    let profile = Profile::new();
    model.configure(profile.0.path());
    let mut child = profile
        .command()
        .args(["server", "start", "--foreground"])
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(6);
    while !profile.endpoint_path().exists() {
        assert!(child.try_wait().unwrap().is_none());
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    let created = profile.run(&["new"]);
    let id = created["session"].as_str().unwrap();
    let mut reader = profile.watch(id, Some(0));
    assert_eq!(reader.read()["type"], "ready");
    profile.submit(id, "a", "important unfinished work");
    profile.submit(id, "b", "durable queue");
    let partial = loop {
        let event = reader.event();
        if event["kind"] == "delta" {
            break event;
        }
    };
    assert_eq!(partial["text"], "known partial reply");
    assert!(
        !profile
            .command()
            .args(["server", "stop"])
            .output()
            .unwrap()
            .status
            .success()
    );
    child.kill().unwrap();
    child.wait().unwrap();
    drop(reader);
    let stale = profile.endpoint();
    assert_eq!(profile.run(&["server", "status"])["running"], false);
    let status = profile.run(&["server", "start"]);
    assert!(status["running"].as_bool().unwrap());
    let fresh = profile.endpoint();
    assert_eq!(fresh["pid"], status["pid"]);
    assert_ne!(fresh["pid"], stale["pid"]);
    let mut resumed = profile.watch(id, Some(partial["seq"].as_u64().unwrap()));
    let mut completed = vec![];
    while completed.len() < 2 {
        let frame = resumed.read();
        if frame["type"] == "ready" {
            continue;
        }
        let event = &frame["event"];
        assert_ne!(
            (&event["id"], &event["kind"]),
            (&json!("a"), &json!("started"))
        );
        if event["kind"] == "finished" {
            completed.push((event["id"].clone(), event["status"].clone()));
        }
    }
    assert_eq!(
        completed,
        vec![
            (json!("a"), json!("interrupted")),
            (json!("b"), json!("completed"))
        ]
    );
    let history = profile.run(&["history", id]);
    let rows = history["turns"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["output"], "known partial reply");
    assert_eq!(rows[1]["output"], "known queued reply");
    assert_eq!(model.request_count(), 2);
    assert_eq!(
        profile.submit(id, "a", "important unfinished work")["turn"]["status"],
        "interrupted"
    );
    assert_eq!(profile.run(&["server", "stop"])["running"], false);
    loop {
        let frame = resumed.read();
        match frame["type"].as_str().unwrap() {
            "ready" | "presence" => continue,
            "closing" => break,
            other => panic!("unexpected frame {other}: {frame}"),
        }
    }
}
