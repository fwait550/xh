//! In-place overwrites that restore the changed prefix on failure, keeping
//! symlinks, hardlinks, permissions and untouched large-file tails intact.
use super::check_cancelled;
use anyhow::{Context, Result, anyhow, bail};
use std::{
    fs::File,
    io::{self, ErrorKind, Read, Seek, Write},
};

pub(super) fn overwrite(file: &File, content: &str) -> Result<()> {
    overwrite_with(file, content, None, true, true, write_slice)
}

pub(super) fn overwrite_checked(file: &File, content: &str, expected: &str) -> Result<()> {
    overwrite_with(file, content, Some(expected), true, true, write_slice)
}

// Batch rollback does not check cancellation or back up its own write.
pub(super) fn overwrite_unchecked(file: &File, content: &str, expected: &str) -> Result<()> {
    overwrite_with(file, content, Some(expected), false, false, write_slice)
}

// Write-only files cannot be read back; failures report that partial writes
// cannot be restored.
pub(super) fn overwrite_unreadable(file: &File, content: &str) -> Result<()> {
    overwrite_with(file, content, None, true, false, write_slice).map_err(|err| {
        anyhow!("{err:#}; file is not readable, so any partial write cannot be restored")
    })
}

fn write_slice(mut file: &File, buf: &[u8]) -> io::Result<usize> {
    file.write(buf)
}

fn overwrite_with(
    file: &File,
    content: &str,
    expected: Option<&str>,
    cancellable: bool,
    recover: bool,
    write: impl FnMut(&File, &[u8]) -> io::Result<usize>,
) -> Result<()> {
    if cancellable {
        check_cancelled()?;
    }
    let metadata = file.metadata().context("inspect file before write")?;
    anyhow::ensure!(metadata.is_file(), "expected an existing regular file");
    let original_len = metadata.len();
    let bytes = content.as_bytes();
    let verify = recover || expected.is_some();
    let original = if let Some(expected) = expected {
        let expected = expected.as_bytes();
        if original_len != expected.len() as u64 || !matches(file, expected)? {
            bail!("file changed during edit");
        }
        if expected == bytes {
            return Ok(());
        }
        if recover {
            expected[..bytes.len().min(expected.len())].to_vec()
        } else {
            Vec::new()
        }
    } else if recover {
        if original_len == bytes.len() as u64 && matches(file, bytes)? {
            return Ok(());
        }
        let len = bytes
            .len()
            .min(usize::try_from(original_len).unwrap_or(usize::MAX));
        read_head(file, len).context("read original file before write")?
    } else {
        Vec::new()
    };
    ensure_size_limit(bytes.len() as u64)?;

    let mut written = 0;
    let result = (|| {
        write_bytes(file, bytes, &mut written, cancellable, write)?;
        let len = file.metadata()?.len();
        if len != original_len.max(bytes.len() as u64) {
            bail!("file changed during write");
        }
        if verify {
            // A shorter edit must not truncate a concurrently changed suffix.
            let tail = expected
                .and_then(|s| s.as_bytes().get(bytes.len()..))
                .unwrap_or_default();
            let actual = read_head(file, bytes.len() + tail.len())?;
            if actual.strip_prefix(bytes) != Some(tail) {
                bail!("file changed during write");
            }
        }
        if cancellable {
            check_cancelled()?;
        }
        if len != bytes.len() as u64 {
            file.set_len(bytes.len() as u64)?;
        }
        Ok(())
    })();
    if let Err(err) = result {
        if recover && let Err(rollback) = rollback(file, bytes, written, original_len, &original) {
            bail!("{err:#}; rollback incomplete: {rollback:#}");
        }
        return Err(err);
    }
    Ok(())
}

fn write_bytes(
    file: &File,
    bytes: &[u8],
    written: &mut usize,
    cancellable: bool,
    mut write: impl FnMut(&File, &[u8]) -> io::Result<usize>,
) -> Result<()> {
    let mut file = file;
    file.rewind()?;
    while *written < bytes.len() {
        if cancellable {
            check_cancelled()?;
        }
        match write(file, &bytes[*written..]) {
            Ok(0) => bail!("failed to write file"),
            Ok(count) => *written += count,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

fn rollback(
    file: &File,
    bytes: &[u8],
    written: usize,
    original_len: u64,
    original: &[u8],
) -> Result<()> {
    if written == 0 {
        return Ok(());
    }
    if file.metadata().context("inspect file")?.len() != original_len.max(written as u64)
        || read_head(file, written)? != bytes[..written]
    {
        bail!("file changed concurrently; not overwritten");
    }
    let mut file = file;
    file.rewind()?;
    file.write_all(&original[..written.min(original.len())])?;
    if written as u64 > original_len {
        file.set_len(original_len)?;
    }
    Ok(())
}

fn read_head(mut file: &File, len: usize) -> io::Result<Vec<u8>> {
    let mut data = vec![0; len];
    file.rewind()?;
    file.read_exact(&mut data)?;
    Ok(data)
}

pub(super) fn matches(file: &File, bytes: &[u8]) -> Result<bool> {
    match read_head(file, bytes.len()) {
        Ok(data) => Ok(data == bytes),
        Err(err) if err.kind() == ErrorKind::UnexpectedEof => Ok(false),
        Err(err) => Err(err.into()),
    }
}

#[cfg(unix)]
pub(super) fn ensure_size_limit(len: u64) -> Result<()> {
    use rustix::process::{Resource, getrlimit};
    if let Some(limit) = getrlimit(Resource::Fsize).current
        && len > limit
    {
        bail!("write of {len} bytes exceeds the file size limit of {limit} bytes");
    }
    Ok(())
}

#[cfg(not(unix))]
pub(super) fn ensure_size_limit(_len: u64) -> Result<()> {
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{
        env,
        fs::{self, OpenOptions, Permissions},
        io::{Seek, SeekFrom, Write},
        os::unix::fs::{MetadataExt, PermissionsExt, symlink},
        process::Command,
    };

    fn open(path: &std::path::Path) -> Result<File> {
        Ok(OpenOptions::new().read(true).write(true).open(path)?)
    }

    // Write up to `limit` bytes, optionally make one concurrent change, then
    // fail the next write call.
    fn partial_write(
        limit: usize,
        mut hook: impl FnMut(&File) -> io::Result<()>,
    ) -> impl FnMut(&File, &[u8]) -> io::Result<usize> {
        let mut state = 0usize;
        let mut hooked = false;
        move |file, buf| {
            if state == limit {
                if !hooked {
                    hooked = true;
                    hook(file)?;
                }
                return Err(io::Error::other("injected"));
            }
            let n = (limit - state).min(buf.len());
            let mut file = file;
            file.write_all(&buf[..n])?;
            state += n;
            Ok(n)
        }
    }

    #[test]
    fn partial_failure_restores_prefix_links_and_permissions() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("target");
        let link = tmp.path().join("symlink");
        let hard = tmp.path().join("hard");
        let original = vec![b'x'; 256 * 1024];
        fs::write(&path, &original)?;
        fs::set_permissions(&path, Permissions::from_mode(0o640))?;
        symlink(&path, &link)?;
        fs::hard_link(&path, &hard)?;
        let inode = fs::metadata(&path)?.ino();
        let file = open(&path)?;
        let content = "0123456789".repeat(5_000);
        let err = overwrite_with(
            &file,
            &content,
            None,
            true,
            true,
            partial_write(4_000, |_| Ok(())),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("injected"), "{err:#}");
        assert_eq!(fs::read(&path)?, original);
        assert_eq!(fs::read(&hard)?, original);
        assert_eq!(fs::read(&link)?, original);
        assert!(fs::symlink_metadata(&link)?.file_type().is_symlink());
        let meta = fs::metadata(&path)?;
        assert_eq!(meta.ino(), inode);
        assert_eq!(meta.mode() & 0o777, 0o640);
        Ok(())
    }

    #[test]
    fn extension_failure_restores_original_length() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("target");
        fs::write(&path, b"abc")?;
        let file = open(&path)?;
        let content = "z".repeat(100_000);
        let err = overwrite_with(
            &file,
            &content,
            None,
            true,
            true,
            partial_write(60_000, |_| Ok(())),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("injected"), "{err:#}");
        assert_eq!(fs::read(&path)?, b"abc");
        Ok(())
    }

    #[test]
    fn rollback_respects_concurrent_changes_and_reports_incomplete() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("prefix");
        fs::write(&path, b"abcdefghij")?;
        let err = overwrite_with(
            &open(&path)?,
            "0123456789",
            None,
            true,
            true,
            partial_write(5, |file| {
                let mut file = file;
                file.seek(SeekFrom::Start(2))?;
                file.write_all(b"X")
            }),
        )
        .unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("rollback incomplete"), "{message}");
        assert!(message.contains("changed concurrently"), "{message}");
        assert_eq!(fs::read(&path)?, b"01X34fghij");

        // Changes outside the written prefix survive a successful rollback.
        let path = tmp.path().join("tail");
        fs::write(&path, b"abcdefghij")?;
        let err = overwrite_with(
            &open(&path)?,
            "0123456789",
            None,
            true,
            true,
            partial_write(5, |file| {
                let mut file = file;
                file.seek(SeekFrom::Start(7))?;
                file.write_all(b"Z")
            }),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("injected"), "{err:#}");
        assert_eq!(fs::read(&path)?, b"abcdefgZij");
        Ok(())
    }

    #[test]
    fn shortening_edit_preserves_a_concurrently_changed_tail() -> Result<()> {
        let file = tempfile::tempfile()?;
        (&file).write_all(b"original")?;
        let result = overwrite_with(
            &file,
            "new",
            Some("original"),
            true,
            true,
            |mut file, bytes| {
                file.write_all(bytes)?;
                file.write_all(b"OTHER")?;
                Ok(bytes.len())
            },
        );
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("changed during write")
        );
        assert_eq!(read_head(&file, 8)?, b"oriOTHER");
        Ok(())
    }

    #[test]
    fn checked_overwrite_rejects_changed_original_before_writing() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("target");
        fs::write(&path, b"current")?;
        let file = open(&path)?;
        let err = overwrite_checked(&file, "replacement", "stale").unwrap_err();
        assert!(
            format!("{err:#}").contains("file changed during edit"),
            "{err:#}"
        );
        assert_eq!(fs::read(&path)?, b"current");
        overwrite_checked(&file, "replacement", "current")?;
        assert_eq!(fs::read(&path)?, b"replacement");
        Ok(())
    }

    #[test]
    fn large_binary_success_preserves_inode_mode_and_links() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("target");
        let link = tmp.path().join("symlink");
        let hard = tmp.path().join("hard");
        let original: Vec<u8> = (0..(2 * 1024 * 1024)).map(|i| i as u8).collect();
        fs::write(&path, original)?;
        fs::set_permissions(&path, Permissions::from_mode(0o751))?;
        symlink(&path, &link)?;
        fs::hard_link(&path, &hard)?;
        let inode = fs::metadata(&path)?.ino();
        overwrite(&open(&path)?, "small binary\0tail")?;
        assert_eq!(fs::read(&path)?, b"small binary\0tail");
        assert_eq!(fs::read(&hard)?, b"small binary\0tail");
        assert_eq!(fs::read(&link)?, b"small binary\0tail");
        assert!(fs::symlink_metadata(&link)?.file_type().is_symlink());
        let meta = fs::metadata(&path)?;
        assert_eq!(meta.ino(), inode);
        assert_eq!(meta.mode() & 0o777, 0o751);
        Ok(())
    }

    #[test]
    fn write_only_fallback_keeps_existing_behavior() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("target");
        fs::write(&path, b"original long content")?;
        let file = OpenOptions::new().write(true).open(&path)?;
        overwrite_unreadable(&file, "replacement")?;
        assert_eq!(fs::read(&path)?, b"replacement");
        Ok(())
    }

    #[test]
    fn rlimit_failure_preserves_file_in_isolated_process() -> Result<()> {
        const CHILD: &str = "XH_RLIMIT_CHILD";
        let test_name =
            "tools::files::write::tests::rlimit_failure_preserves_file_in_isolated_process";
        if env::var_os(CHILD).is_some() {
            return rlimit_child();
        }
        let output = Command::new(env::current_exe()?)
            .arg("--exact")
            .arg(test_name)
            .arg("--nocapture")
            .env(CHILD, "1")
            .output()?;
        assert!(
            output.status.success(),
            "child failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        Ok(())
    }

    fn rlimit_child() -> Result<()> {
        use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("target");
        fs::write(&path, b"0123456789abc")?;
        let file = open(&path)?;
        let old = getrlimit(Resource::Fsize);
        setrlimit(
            Resource::Fsize,
            Rlimit {
                current: Some(8),
                maximum: old.maximum,
            },
        )?;
        let too_long = overwrite(&file, "0123456789xy");
        let short = overwrite(&file, "short");
        setrlimit(Resource::Fsize, old)?;
        let err = too_long.unwrap_err();
        assert!(format!("{err:#}").contains("size limit"), "{err:#}");
        short?;
        assert_eq!(fs::read(&path)?, b"short");
        Ok(())
    }
}
