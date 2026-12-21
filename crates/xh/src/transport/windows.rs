//! A fresh, owner-only named pipe per daemon. The profile records its name
//! and PID only after binding. A stale record cannot redirect a client to a
//! different process and receive its prompt or environment.
use anyhow::{Context, Result, ensure};
pub(crate) use interprocess::local_socket::tokio::Stream as LocalStream;
use interprocess::{
    local_socket::{
        GenericNamespaced, ListenerOptions,
        tokio::{Listener as Pipe, prelude::*},
        traits::StreamCommon,
    },
    os::windows::{local_socket::ListenerOptionsExt, security_descriptor::SecurityDescriptor},
};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};
use uuid::Uuid;
use widestring::u16cstr;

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

fn endpoint(path: &Path) -> Result<Option<(u32, Uuid)>> {
    // Windows may use a short alias in %TEMP%. Resolve the profile directory
    // once, then open only the fixed record name using its verified handle.
    let parent = crate::winfs::open_dir(path.parent().context("missing profile directory")?)?;
    let leaf = path
        .file_name()
        .and_then(|s| s.to_str())
        .context("invalid pipe record name")?;
    let file = match crate::winfs::open_child(&parent, leaf, false) {
        Ok(file) => file,
        Err(error) if crate::winfs::missing(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut data = String::new();
    file.take(128).read_to_string(&mut data)?;
    let (pid, name) = data.split_once(' ').context("invalid xh pipe record")?;
    Ok(Some((pid.parse()?, Uuid::parse_str(name)?)))
}

pub(super) async fn try_connect(path: &Path) -> Result<Option<LocalStream>> {
    let Some((pid, nonce)) = endpoint(path)? else {
        return Ok(None);
    };
    let name = format!("xh-{nonce}").to_ns_name::<GenericNamespaced>()?;
    match LocalStream::connect(name).await {
        Ok(stream) => {
            ensure!(
                stream.peer_creds()?.pid() == Some(pid),
                "unexpected xh service process"
            );
            Ok(Some(stream))
        }
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::BrokenPipe
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e).context("cannot connect to local xh service"),
    }
}

pub(crate) struct Listener {
    pipe: Pipe,
    record: PathBuf,
    nonce: Uuid,
}

impl Listener {
    pub(crate) fn bind(path: &Path) -> Result<Self> {
        // Deny network logons. Only the Windows owner of the pipe has access.
        let acl = SecurityDescriptor::deserialize(u16cstr!("D:P(D;;GA;;;NU)(A;;GA;;;OW)"))?;
        let nonce = Uuid::new_v4();
        let name = format!("xh-{nonce}").to_ns_name::<GenericNamespaced>()?;
        let pipe = ListenerOptions::new()
            .name(name)
            .security_descriptor(acl)
            .create_tokio()?;
        let record = path.to_owned();
        // The cross-process lock is already held. Never overwrite an unrelated file.
        if endpoint(path)?.is_some() {
            fs::remove_file(path)?;
        }
        let temp = path.with_extension(format!("pipe-{nonce}"));
        let mut file = File::create_new(&temp)?;
        let published = (|| -> Result<()> {
            write!(file, "{} {nonce}", std::process::id())?;
            file.sync_all()?;
            drop(file);
            // Publish a single-link record atomically so concurrent clients never
            // mistake a second temporary link for an invalid profile file.
            fs::rename(&temp, path)?;
            Ok(())
        })();
        let _ = fs::remove_file(temp);
        published?;
        Ok(Self {
            pipe,
            record,
            nonce,
        })
    }
    pub(crate) async fn accept(&self) -> io::Result<LocalStream> {
        self.pipe.accept().await
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        if matches!(endpoint(&self.record),Ok(Some((_,nonce))) if nonce == self.nonce) {
            let _ = fs::remove_file(&self.record);
        }
    }
}
