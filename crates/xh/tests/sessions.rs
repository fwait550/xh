//! Exercise the actual loopback HTTP/WebSocket IPC protocol, durable state
//! and executable in a private profile. No test relies on another user's daemon
//! or credentials.
mod support;
use aws_lc_rs::{
    hmac::{self, HMAC_SHA256, Key},
    rand,
};
use base64::prelude::{BASE64_STANDARD, Engine as _};
use serde_json::{Value, json};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    collections::HashMap,
    fmt::Write as _,
    fs,
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    net::TcpStream,
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use support::{Loopback, Reply};

struct Profile(tempfile::TempDir);

fn decode_hex32(text: &str) -> [u8; 32] {
    assert_eq!(text.len(), 64, "expected 64 hex characters");
    assert!(
        text.bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
        "expected lowercase hex"
    );
    let mut key = [0; 32];
    for (index, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).unwrap();
    }
    key
}

fn encode_hex32(bytes: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for byte in bytes {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

struct WsClient(BufReader<TcpStream>);

impl WsClient {
    fn send_frame(&mut self, opcode: u8, payload: &[u8]) {
        let mut mask = [0u8; 4];
        rand::fill(&mut mask).unwrap();
        let mut frame = Vec::with_capacity(14 + payload.len());
        frame.push(0x80 | (opcode & 0x0F));
        let len = payload.len();
        if len < 126 {
            frame.push(0x80 | (len as u8));
        } else if len <= u16::MAX as usize {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        for (idx, &byte) in payload.iter().enumerate() {
            frame.push(byte ^ mask[idx & 3]);
        }
        let stream = self.0.get_mut();
        stream.write_all(&frame).unwrap();
        stream.flush().unwrap();
    }

    fn send_binary(&mut self, payload: &[u8]) {
        self.send_frame(0x2, payload);
    }

    fn send_text(&mut self, text: &str) {
        self.send_frame(0x1, text.as_bytes());
    }

    fn send_raw(&mut self, bytes: &[u8]) {
        let stream = self.0.get_mut();
        stream.write_all(bytes).unwrap();
        stream.flush().unwrap();
    }

    fn read_exact_opt(&mut self, buf: &mut [u8]) -> bool {
        let mut offset = 0;
        while offset < buf.len() {
            match self.0.read(&mut buf[offset..]) {
                Ok(0) => return false,
                Ok(n) => offset += n,
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err)
                    if matches!(
                        err.kind(),
                        ErrorKind::ConnectionReset | ErrorKind::UnexpectedEof
                    ) =>
                {
                    return false;
                }
                Err(err) => panic!("websocket read failed: {err}"),
            }
        }
        true
    }

    fn read_text(&mut self) -> Option<String> {
        let mut message = Vec::new();
        let mut reading_text = false;
        loop {
            let mut head = [0u8; 2];
            if !self.read_exact_opt(&mut head) {
                return None;
            }
            let fin = (head[0] & 0x80) != 0;
            let opcode = head[0] & 0x0F;
            let masked = (head[1] & 0x80) != 0;
            let mut len = (head[1] & 0x7F) as usize;
            if len == 126 {
                let mut ext = [0u8; 2];
                if !self.read_exact_opt(&mut ext) {
                    return None;
                }
                len = u16::from_be_bytes(ext) as usize;
            } else if len == 127 {
                let mut ext = [0u8; 8];
                if !self.read_exact_opt(&mut ext) {
                    return None;
                }
                len = usize::try_from(u64::from_be_bytes(ext)).unwrap();
            }
            let mut mask = [0u8; 4];
            if masked && !self.read_exact_opt(&mut mask) {
                return None;
            }
            let mut payload = vec![0u8; len];
            if !self.read_exact_opt(&mut payload) {
                return None;
            }
            if masked {
                for (idx, byte) in payload.iter_mut().enumerate() {
                    *byte ^= mask[idx & 3];
                }
            }
            match opcode {
                0x8 => return None,
                0x9 => self.send_frame(0xA, &payload),
                0xA => {}
                0x1 => {
                    message.clear();
                    message.extend_from_slice(&payload);
                    reading_text = true;
                    if fin {
                        return Some(String::from_utf8(message).unwrap());
                    }
                }
                0x0 => {
                    assert!(reading_text, "unexpected continuation frame");
                    message.extend_from_slice(&payload);
                    if fin {
                        return Some(String::from_utf8(message).unwrap());
                    }
                }
                other => panic!("unexpected websocket opcode {other}"),
            }
        }
    }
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

    fn connect(&self) -> WsClient {
        let endpoint = self.endpoint();
        let port = u16::try_from(endpoint["port"].as_u64().unwrap()).unwrap();
        assert_ne!(port, 0, "endpoint port must be assigned");
        let token = endpoint["token"].as_str().unwrap();
        let key = Key::new(HMAC_SHA256, &decode_hex32(token));
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_nodelay(true).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(6)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(6)))
            .unwrap();
        let mut client_nonce = [0; 32];
        rand::fill(&mut client_nonce).unwrap();
        let mut ws_key = [0; 16];
        rand::fill(&mut ws_key).unwrap();
        let upgrade = format!(
            "GET /api/v1/ipc HTTP/1.1\r\n\
             Host: 127.0.0.1:{port}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {}\r\n\
             Sec-WebSocket-Version: 13\r\n\
             X-XH-Nonce: {}\r\n\r\n",
            BASE64_STANDARD.encode(ws_key),
            encode_hex32(&client_nonce)
        );
        stream.write_all(upgrade.as_bytes()).unwrap();
        stream.flush().unwrap();

        let mut reader = BufReader::new(stream);
        let mut status = String::new();
        reader.read_line(&mut status).unwrap();
        assert!(
            status.starts_with("HTTP/1.1 101 "),
            "expected 101 Switching Protocols, got {status:?}"
        );
        let mut headers = HashMap::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                break;
            }
            if let Some((name, value)) = trimmed.split_once(':') {
                headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
            }
        }
        let server_nonce = decode_hex32(headers.get("x-xh-nonce").expect("missing x-xh-nonce"));
        let server_proof = decode_hex32(headers.get("x-xh-proof").expect("missing x-xh-proof"));
        let mut transcript = Vec::with_capacity(70);
        transcript.extend_from_slice(b"server");
        transcript.extend_from_slice(&client_nonce);
        transcript.extend_from_slice(&server_nonce);
        assert!(
            hmac::verify(&key, &transcript, &server_proof).is_ok(),
            "server handshake MAC mismatch"
        );
        transcript.clear();
        transcript.extend_from_slice(b"client");
        transcript.extend_from_slice(&client_nonce);
        transcript.extend_from_slice(&server_nonce);
        let response = hmac::sign(&key, &transcript);
        let mut client = WsClient(reader);
        client.send_binary(response.as_ref());
        client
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
        socket.send_text(&json!({"op":"watch","session":id,"after":after}).to_string());
        Watch(socket)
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

struct Watch(WsClient);

impl Watch {
    fn read(&mut self) -> Value {
        let text = self.0.read_text().expect("unexpected EOF");
        serde_json::from_str(&text).unwrap()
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
    let mut client = profile.connect();
    client.send_text(&json!({"op":"status"}).to_string());
    let status: Value = serde_json::from_str(&client.read_text().unwrap()).unwrap();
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
    // Send a partial masked WebSocket text frame (claims 5 payload bytes, delivers 1).
    partial.send_raw(&[0x81, 0x85, 0x01, 0x02, 0x03, 0x04, b'{' ^ 0x01]);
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
    assert!(observer.0.read_text().is_none());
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
