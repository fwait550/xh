use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Output};
use tempfile::{Builder, TempDir};

fn private_xh_home() -> TempDir {
    let mut builder = Builder::new();
    #[cfg(unix)]
    builder.permissions(fs::Permissions::from_mode(0o700));
    builder
        .prefix("xh-cli-test-")
        .tempdir()
        .expect("create private XH_HOME")
}

fn run_xh(home: &TempDir, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_xh"))
        .args(args)
        .env("XH_HOME", home.path())
        .output()
        .expect("run xh")
}

#[test]
fn help_succeeds_and_prints_usage() {
    let home = private_xh_home();
    let output = run_xh(&home, &["--help"]);
    assert!(
        output.status.success(),
        "xh --help failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "xh --help wrote to stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Usage: xh"),
        "xh --help output did not contain usage: {stdout}"
    );
}

#[test]
fn version_prints_package_version() {
    let home = private_xh_home();
    let output = run_xh(&home, &["--version"]);
    assert!(
        output.status.success(),
        "xh --version failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "xh --version wrote to stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.trim(), format!("xh {}", env!("CARGO_PKG_VERSION")));
}

#[test]
fn invalid_arguments_exit_with_usage_error() {
    let home = private_xh_home();
    let output = run_xh(&home, &["--definitely-invalid"]);
    assert_eq!(
        output.status.code(),
        Some(2),
        "invalid argument should exit with code 2"
    );
    assert!(
        output.stdout.is_empty(),
        "invalid argument wrote to stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.trim().is_empty(),
        "invalid argument should print an error to stderr"
    );
    let lower = stderr.to_lowercase();
    assert!(
        lower.contains("help") && lower.contains("usage"),
        "usage error should mention help and usage: {stderr}"
    );
}

#[cfg(unix)]
#[test]
fn profile_must_be_private_and_an_existing_file_is_never_replaced() {
    let home = private_xh_home();
    fs::set_permissions(home.path(), fs::Permissions::from_mode(0o755)).unwrap();
    let output = run_xh(&home, &["new"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("private directory"));
    assert!(fs::read_dir(home.path()).unwrap().next().is_none());
    fs::set_permissions(home.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let slot = home.path().join("server.json");
    fs::write(&slot, "keep me").unwrap();
    let output = run_xh(&home, &["server", "start", "--foreground"]);
    assert!(!output.status.success());
    assert_eq!(fs::read_to_string(slot).unwrap(), "keep me");
}

#[test]
fn server_status_json_reports_not_running_without_starting_service() {
    let home = private_xh_home();
    assert_eq!(
        fs::read_dir(home.path()).expect("read XH_HOME").count(),
        0,
        "XH_HOME should start empty"
    );

    let output = run_xh(&home, &["server", "status", "--json"]);
    assert!(
        output.status.success(),
        "xh server status --json failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stderr.is_empty(),
        "xh server status --json wrote to stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let status: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("server status --json should emit JSON");
    assert_eq!(status["type"], "server");
    assert_eq!(status["running"], false);
    assert!(
        status["pid"].is_null(),
        "stopped server should have null pid"
    );
    assert_eq!(status["connected"], 0);
    assert_eq!(status["busy"], 0);

    assert!(
        !home.path().join("server.json").exists(),
        "server status must not create server.json"
    );
    let entries: Vec<_> = fs::read_dir(home.path())
        .expect("read XH_HOME")
        .map(|entry| entry.expect("read XH_HOME entry").file_name())
        .collect();
    assert!(
        entries.is_empty(),
        "server status must not create files in XH_HOME: {entries:?}"
    );
}
