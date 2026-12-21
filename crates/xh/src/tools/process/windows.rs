//! Windows job object management for tool process trees.
use anyhow::{Context, Result};
use std::{ffi::OsString, path::Path};
use tokio::process::{Child, Command};
use win32job::{ExtendedLimitInfo, Job};

/// Parent variables Windows programs need to load system libraries, resolve
/// executables, and locate temporary or per-user configuration paths.
const SYSTEM_ENV: &[&str] = &[
    "SystemRoot",
    "SystemDrive",
    "WINDIR",
    "ComSpec",
    "PATHEXT",
    "OS",
    "PROCESSOR_ARCHITECTURE",
    "NUMBER_OF_PROCESSORS",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "COMMONPROGRAMFILES",
    "COMMONPROGRAMFILES(X86)",
    "TEMP",
    "TMP",
];

pub(super) fn apply_mcp_env(command: &mut Command, root: &Path) {
    for &key in SYSTEM_ENV {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command
        .env(
            "PATH",
            std::env::var_os("PATH").unwrap_or_else(default_path),
        )
        .env("LANG", "C.UTF-8")
        .env("TERM", "dumb")
        .env("PWD", root)
        .env("HOME", root);
}

fn default_path() -> OsString {
    let system_root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let root = Path::new(&system_root);
    std::env::join_paths([
        root.join("System32"),
        root.to_path_buf(),
        root.join("System32").join("Wbem"),
    ])
    .unwrap_or_else(|_| r"C:\Windows\System32;C:\Windows".into())
}

pub(super) fn assign(child: &Child) -> Result<Job> {
    let mut info = ExtendedLimitInfo::new();
    info.limit_kill_on_job_close();
    let job = Job::create_with_limit_info(&info).context("cannot create tool job object")?;
    let handle = child.raw_handle().context("missing tool process handle")?;
    job.assign_process(handle as isize)
        .context("cannot assign tool process to job object")?;
    Ok(job)
}

/// Drop the job without killing its processes so a clipboard owner survives.
pub(super) fn detach(job: &mut Option<Job>) {
    let Some(job) = job.take() else {
        return;
    };
    if let Ok(mut info) = job.query_extended_limit_info() {
        info.clear_limits();
        let _ = job.set_extended_limit_info(&info);
    }
}
