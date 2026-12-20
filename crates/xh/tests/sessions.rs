//! Exercise the actual socket protocol, durable state and executable in a
//! private profile. No test relies on another user's daemon or credentials.
use serde_json::Value;
use std::{
    fs,
    io::Write,
    os::unix::{fs::PermissionsExt, net::UnixStream},
    process::{Command, Stdio},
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
}

impl Drop for Profile {
    fn drop(&mut self) {
        let _ = self.command().args(["server", "stop"]).output();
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
