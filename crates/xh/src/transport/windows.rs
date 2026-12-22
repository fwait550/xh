//! Windows-specific isolation for spawning the background service.
use anyhow::Result;
use std::io;

/// Redirecting the daemon's stdio alone leaves other inheritable copies of
/// the caller's pipes open until the idle service exits. Clear only INHERIT,
/// before spawning any background process. The client's handles stay open.
pub(super) fn isolate_stdio() -> Result<()> {
    use std::{mem::ManuallyDrop, os::windows::io::AsRawHandle};
    use winwrap::{
        handle::{FileHandle, Handle},
        um::handleapi::{HandleFlags, set_handle_information},
    };
    for raw in [
        io::stdin().as_raw_handle(),
        io::stdout().as_raw_handle(),
        io::stderr().as_raw_handle(),
    ] {
        if raw.is_null() || raw as isize == -1 {
            continue;
        }
        // The standard library owns this handle. Never close it here.
        let handle = ManuallyDrop::new(FileHandle::new(raw.cast()));
        set_handle_information(
            &*handle,
            &HandleFlags::HANDLE_FLAG_INHERIT,
            &HandleFlags::empty(),
        )
        .map_err(|err| anyhow::anyhow!("cannot isolate standard handles: {err:?}"))?;
    }
    Ok(())
}

pub(super) fn system_environment(command: &mut tokio::process::Command) {
    for name in [
        "SystemRoot",
        "SystemDrive",
        "WINDIR",
        "COMSPEC",
        "PATHEXT",
        "USERPROFILE",
        "TEMP",
        "TMP",
        "LOCALAPPDATA",
        "APPDATA",
        "PROGRAMDATA",
        "ProgramFiles",
    ] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
}
