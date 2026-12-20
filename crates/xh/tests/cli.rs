use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Output};
use tempfile::{Builder, TempDir};

fn private_xh_home() -> TempDir {
    Builder::new()
        .prefix("xh-cli-test-")
        .permissions(fs::Permissions::from_mode(0o700))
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
