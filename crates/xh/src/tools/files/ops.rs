//! Bounded file metadata and conservative file move/delete operations.
//!
//! Paths are resolved relative to open directory descriptors without following
//! links. Mutations only touch existing single-link regular files and never
//! overwrite a destination or delete recursively.
use super::{MAX_FILE, Output, edit, image_mime};
use crate::protocol::Workspace;
use anyhow::Result;
use serde_json::{Value, json};
use std::{
    fs::{File, Metadata},
    io::Read,
};
#[cfg(unix)]
use {
    super::{EditLock, check_profile, open, open_parent},
    crate::protocol::ToolMode,
    anyhow::{Context, bail, ensure},
    rustix::fs::{self, AtFlags, FileType, RenameFlags},
    std::os::unix::fs::MetadataExt,
};

const STAT_HEAD: u64 = 12;
const STAT_SAMPLE: u64 = 64 * 1024;

fn modified_ms(meta: &Metadata) -> Result<i64> {
    let millis = match meta.modified()?.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_millis() as i128,
        Err(e) => -(e.duration().as_nanos().div_ceil(1_000_000) as i128),
    };
    Ok(i64::try_from(millis)?)
}

fn line_endings(text: &str) -> &'static str {
    if edit::is_pure_crlf(text) {
        "crlf"
    } else if !text.contains('\r') && !text.contains('\n') {
        "none"
    } else if !text.contains('\r') {
        "lf"
    } else {
        "mixed"
    }
}

fn read_limited(file: &File, limit: u64, data: &mut Vec<u8>) -> Result<()> {
    file.take(limit).read_to_end(data)?;
    Ok(())
}

fn inspect_file(file: &File, meta: &Metadata, value: &mut Value) -> Result<()> {
    let size = meta.len();
    let mut data = Vec::new();
    read_limited(file, STAT_HEAD, &mut data)?;
    if let Some(mime) = image_mime(&data) {
        value["mime"] = json!(mime);
        value["binary"] = json!(true);
        return Ok(());
    }
    if size > MAX_FILE {
        // Large files are only sampled: never load their full contents just
        // to report metadata.
        let want = STAT_SAMPLE.saturating_sub(data.len() as u64);
        if want > 0 {
            read_limited(file, want, &mut data)?;
        }
        if data.contains(&0) {
            value["binary"] = json!(true);
        }
        value["truncated"] = json!(true);
        return Ok(());
    }
    let want = MAX_FILE.saturating_add(1).saturating_sub(data.len() as u64);
    if want > 0 {
        read_limited(file, want, &mut data)?;
    }
    if data.len() as u64 > MAX_FILE {
        // The file grew while being inspected; treat it like a large file.
        if data.contains(&0) {
            value["binary"] = json!(true);
        }
        value["truncated"] = json!(true);
        return Ok(());
    }
    if data.contains(&0) {
        value["binary"] = json!(true);
        return Ok(());
    }
    let Ok(text) = std::str::from_utf8(&data) else {
        value["binary"] = json!(true);
        return Ok(());
    };
    value["lines"] = json!(text.lines().count());
    value["line_endings"] = json!(line_endings(text));
    value["final_newline"] = json!(text.ends_with('\n'));
    Ok(())
}

pub(super) fn stat(ws: &Workspace, profile: Option<(u64, u64)>, path: &str) -> Result<Output> {
    let file = super::open_source(ws, profile, path)?;
    let meta = file.metadata()?;
    let kind = if meta.is_dir() { "directory" } else { "file" };
    let mut value = json!({
        "path": path,
        "kind": kind,
        "bytes": meta.len(),
        "modified_ms": modified_ms(&meta)?,
    });
    #[cfg(unix)]
    {
        value["mode"] = json!(format!("{:04o}", meta.mode() & 0o7777));
    }
    #[cfg(windows)]
    {
        value["readonly"] = json!(meta.permissions().readonly());
    }
    if meta.is_file() {
        inspect_file(&file, &meta, &mut value)?;
    }
    Ok(Output::Text(serde_json::to_string(&value)?))
}

#[cfg(unix)]
fn require_edit(ws: &Workspace) -> Result<()> {
    ensure!(
        matches!(ws.mode, ToolMode::Edit | ToolMode::Full),
        "file changes are disabled"
    );
    Ok(())
}

#[cfg(unix)]
fn open_existing_file(
    dir: &File,
    name: &str,
    profile: Option<(u64, u64)>,
    action: &str,
) -> Result<File> {
    let info = match fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(info) => info,
        Err(rustix::io::Errno::NOENT) => {
            bail!("{action} requires an existing regular file")
        }
        Err(e) => return Err(e.into()),
    };
    ensure!(
        FileType::from_raw_mode(info.st_mode) == FileType::RegularFile,
        "{action} requires an existing regular file, no directories or links"
    );
    ensure!(info.st_nlink == 1, "linked or special file");
    let file = open(dir, name, false)?;
    check_profile(&file, profile)?;
    Ok(file)
}

#[cfg(unix)]
fn ensure_no_destination(dir: &File, name: &str) -> Result<()> {
    match fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Err(rustix::io::Errno::NOENT) => Ok(()),
        Ok(_) => bail!("destination already exists"),
        Err(e) => Err(e.into()),
    }
}

// Re-open the path immediately before committing and require the same inode
// with unchanged metadata. The caller holds the original file's EditLock.
#[cfg(unix)]
fn verify_unchanged(
    dir: &File,
    name: &str,
    profile: Option<(u64, u64)>,
    before: &Metadata,
    action: &str,
) -> Result<()> {
    let current = open_existing_file(dir, name, profile, action)?;
    let meta = current.metadata()?;
    ensure!(
        meta.dev() == before.dev()
            && meta.ino() == before.ino()
            && meta.len() == before.len()
            && meta.ctime() == before.ctime()
            && meta.ctime_nsec() == before.ctime_nsec()
            && meta.mtime() == before.mtime()
            && meta.mtime_nsec() == before.mtime_nsec(),
        "file changed during {action}"
    );
    Ok(())
}

#[cfg(unix)]
pub(super) fn move_file(
    ws: &Workspace,
    profile: Option<(u64, u64)>,
    path: &str,
    destination: &str,
) -> Result<Output> {
    require_edit(ws)?;
    let (source_dir, source_leaf) = open_parent(ws, profile, path, false)?;
    let source_leaf = source_leaf.context("move requires an existing file path")?;
    let source = open_existing_file(&source_dir, source_leaf, profile, "move")?;
    let lock = EditLock::acquire(&source)?;
    let before = source.metadata()?;
    ensure!(
        before.is_file() && before.nlink() == 1,
        "linked or special file"
    );

    let (dest_dir, dest_leaf) = open_parent(ws, profile, destination, false)?;
    let dest_leaf = dest_leaf.context("move requires a destination file path")?;
    ensure_no_destination(&dest_dir, dest_leaf)?;
    let dest_dev = dest_dir.metadata()?.dev();
    ensure!(
        before.dev() == dest_dev,
        "move requires source and destination on the same filesystem"
    );

    verify_unchanged(&source_dir, source_leaf, profile, &before, "move")?;
    ensure_no_destination(&dest_dir, dest_leaf)?;
    match fs::renameat_with(
        &source_dir,
        source_leaf,
        &dest_dir,
        dest_leaf,
        RenameFlags::NOREPLACE,
    ) {
        Ok(()) => (),
        Err(rustix::io::Errno::XDEV) => {
            bail!("move requires source and destination on the same filesystem")
        }
        Err(rustix::io::Errno::EXIST) => bail!("destination already exists"),
        Err(e) => return Err(e.into()),
    }
    drop(lock);
    Ok(Output::Text(format!("Moved {path} to {destination}")))
}

#[cfg(unix)]
pub(super) fn delete(ws: &Workspace, profile: Option<(u64, u64)>, path: &str) -> Result<Output> {
    require_edit(ws)?;
    let (dir, leaf) = open_parent(ws, profile, path, false)?;
    let leaf = leaf.context("delete requires an existing file path")?;
    let file = open_existing_file(&dir, leaf, profile, "delete")?;
    let lock = EditLock::acquire(&file)?;
    let before = file.metadata()?;
    ensure!(
        before.is_file() && before.nlink() == 1,
        "linked or special file"
    );
    verify_unchanged(&dir, leaf, profile, &before, "delete")?;
    fs::unlinkat(&dir, leaf, AtFlags::empty())?;
    drop(lock);
    Ok(Output::Text(format!("Deleted {path}")))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{
        fs::File,
        os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    };

    fn setup(mode: ToolMode) -> Result<(tempfile::TempDir, Workspace)> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("work");
        std::fs::create_dir(&root)?;
        let ws = Workspace::at(root.canonicalize()?, mode)?;
        Ok((tmp, ws))
    }

    fn text(output: Output) -> String {
        match output {
            Output::Text(text) => text,
            other => panic!("expected text, got {other:?}"),
        }
    }

    fn stat_json(ws: &Workspace, path: &str) -> Result<Value> {
        let Output::Text(text) = stat(ws, None, path)? else {
            panic!("expected JSON text");
        };
        Ok(serde_json::from_str(&text)?)
    }

    #[test]
    fn stat_reports_metadata_and_text_shape_as_json() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Read)?;
        let lf = ws.root.join("lf.txt");
        std::fs::write(&lf, "one\ntwo\n")?;
        std::fs::set_permissions(&lf, std::fs::Permissions::from_mode(0o640))?;
        let value = stat_json(&ws, "lf.txt")?;
        assert_eq!(value["path"].as_str(), Some("lf.txt"));
        assert_eq!(value["kind"].as_str(), Some("file"));
        assert_eq!(value["bytes"].as_u64(), Some(8));
        assert_eq!(value["mode"].as_str(), Some("0640"));
        assert!(value["modified_ms"].as_i64().is_some_and(|ms| ms > 0));
        assert_eq!(value["lines"].as_u64(), Some(2));
        assert_eq!(value["line_endings"].as_str(), Some("lf"));
        assert_eq!(value["final_newline"].as_bool(), Some(true));
        assert!(value.get("binary").is_none());
        assert!(value.get("truncated").is_none());

        std::fs::write(ws.root.join("crlf.txt"), "a\r\nb\r\n")?;
        let value = stat_json(&ws, "crlf.txt")?;
        assert_eq!(value["lines"].as_u64(), Some(2));
        assert_eq!(value["line_endings"].as_str(), Some("crlf"));
        assert_eq!(value["final_newline"].as_bool(), Some(true));

        std::fs::write(ws.root.join("mixed.txt"), "a\r\nb\n")?;
        let value = stat_json(&ws, "mixed.txt")?;
        assert_eq!(value["line_endings"].as_str(), Some("mixed"));

        std::fs::write(ws.root.join("none.txt"), "abc")?;
        let value = stat_json(&ws, "none.txt")?;
        assert_eq!(value["lines"].as_u64(), Some(1));
        assert_eq!(value["line_endings"].as_str(), Some("none"));
        assert_eq!(value["final_newline"].as_bool(), Some(false));

        std::fs::write(ws.root.join("empty"), "")?;
        let value = stat_json(&ws, "empty")?;
        assert_eq!(value["lines"].as_u64(), Some(0));
        assert_eq!(value["line_endings"].as_str(), Some("none"));
        assert_eq!(value["final_newline"].as_bool(), Some(false));

        std::fs::write(ws.root.join("binary"), [0u8, 1, 2])?;
        let value = stat_json(&ws, "binary")?;
        assert_eq!(value["binary"].as_bool(), Some(true));
        assert!(value.get("lines").is_none());

        std::fs::write(ws.root.join("badutf8"), [0xff, 0xfe])?;
        let value = stat_json(&ws, "badutf8")?;
        assert_eq!(value["binary"].as_bool(), Some(true));
        assert!(value.get("lines").is_none());

        std::fs::write(
            ws.root.join("pic.png"),
            b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR",
        )?;
        let value = stat_json(&ws, "pic.png")?;
        assert_eq!(value["mime"].as_str(), Some("image/png"));
        assert_eq!(value["binary"].as_bool(), Some(true));
        assert!(value.get("lines").is_none());

        std::fs::write(ws.root.join("large.txt"), vec![b'a'; MAX_FILE as usize + 1])?;
        let value = stat_json(&ws, "large.txt")?;
        assert_eq!(value["bytes"].as_u64(), Some(MAX_FILE + 1));
        assert_eq!(value["truncated"].as_bool(), Some(true));
        assert!(value.get("lines").is_none());

        let docs = ws.root.join("docs");
        std::fs::create_dir(&docs)?;
        std::fs::set_permissions(&docs, std::fs::Permissions::from_mode(0o750))?;
        let value = stat_json(&ws, "docs")?;
        assert_eq!(value["kind"].as_str(), Some("directory"));
        assert_eq!(value["mode"].as_str(), Some("0750"));
        assert!(value.get("lines").is_none());
        Ok(())
    }

    #[test]
    fn stat_rejects_links_special_and_protected_paths() -> Result<()> {
        let (tmp, ws) = setup(ToolMode::Read)?;
        let outside = tmp.path().join("outside");
        std::fs::write(&outside, "secret")?;
        symlink(&outside, ws.root.join("link"))?;
        assert!(stat(&ws, None, "link").is_err());

        std::fs::write(ws.root.join("real"), "data")?;
        std::fs::hard_link(ws.root.join("real"), ws.root.join("hard"))?;
        assert!(stat(&ws, None, "hard").is_err());

        std::fs::create_dir(ws.root.join(".git"))?;
        std::fs::write(ws.root.join(".git/config"), "x")?;
        assert!(stat(&ws, None, ".git/config").is_err());
        assert!(stat(&ws, None, "missing").is_err());

        std::fs::create_dir(ws.root.join("profile"))?;
        std::fs::write(ws.root.join("profile/private"), "x")?;
        let id = std::fs::metadata(ws.root.join("profile"))?;
        assert!(stat(&ws, Some((id.dev(), id.ino())), "profile/private").is_err());
        Ok(())
    }

    #[test]
    fn move_renames_existing_files_without_overwriting() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Full)?;
        std::fs::create_dir(ws.root.join("src"))?;
        std::fs::create_dir(ws.root.join("dst"))?;
        std::fs::write(ws.root.join("src/a.txt"), "data")?;
        let inode = std::fs::metadata(ws.root.join("src/a.txt"))?.ino();
        let output = move_file(&ws, None, "src/a.txt", "dst/b.txt")?;
        assert!(text(output).contains("Moved"));
        assert!(!ws.root.join("src/a.txt").exists());
        assert_eq!(std::fs::read_to_string(ws.root.join("dst/b.txt"))?, "data");
        assert_eq!(std::fs::metadata(ws.root.join("dst/b.txt"))?.ino(), inode);

        std::fs::write(ws.root.join("src/c.txt"), "new")?;
        std::fs::write(ws.root.join("dst/c.txt"), "keep")?;
        assert!(move_file(&ws, None, "src/c.txt", "dst/c.txt").is_err());
        assert_eq!(std::fs::read_to_string(ws.root.join("dst/c.txt"))?, "keep");
        assert_eq!(std::fs::read_to_string(ws.root.join("src/c.txt"))?, "new");

        assert!(move_file(&ws, None, "src/c.txt", "missing/c.txt").is_err());
        assert!(move_file(&ws, None, "src/c.txt", ".").is_err());
        assert!(move_file(&ws, None, "src/c.txt", ".env").is_err());
        assert!(move_file(&ws, None, "src/c.txt", "dst").is_err());
        assert!(ws.root.join("src/c.txt").exists());
        assert!(ws.root.join("dst").is_dir());

        let outside = ws.root.join("outside");
        std::fs::write(&outside, "keep")?;
        symlink(&outside, ws.root.join("src/link"))?;
        assert!(move_file(&ws, None, "src/link", "dst/link-out").is_err());
        assert!(outside.exists());
        assert!(!ws.root.join("dst/link-out").exists());

        symlink("nowhere", ws.root.join("dst/dangling"))?;
        assert!(move_file(&ws, None, "src/c.txt", "dst/dangling").is_err());
        assert!(ws.root.join("src/c.txt").exists());

        std::fs::write(ws.root.join("src/hard"), "x")?;
        std::fs::hard_link(ws.root.join("src/hard"), ws.root.join("src/hard2"))?;
        assert!(move_file(&ws, None, "src/hard", "dst/hard").is_err());
        assert!(ws.root.join("src/hard").exists());

        std::fs::create_dir(ws.root.join("src/dir"))?;
        assert!(move_file(&ws, None, "src/dir", "dst/dir").is_err());
        assert!(ws.root.join("src/dir").is_dir());

        std::fs::write(ws.root.join("src/locked"), "x")?;
        let held = File::open(ws.root.join("src/locked"))?;
        held.try_lock()?;
        assert!(move_file(&ws, None, "src/locked", "dst/locked").is_err());
        drop(held);
        assert!(ws.root.join("src/locked").exists());

        std::fs::create_dir(ws.root.join("profile"))?;
        let id = std::fs::metadata(ws.root.join("profile"))?;
        std::fs::write(ws.root.join("src/protected"), "x")?;
        assert!(
            move_file(
                &ws,
                Some((id.dev(), id.ino())),
                "src/protected",
                "profile/protected"
            )
            .is_err()
        );
        assert!(ws.root.join("src/protected").exists());

        let (_tmp_read, read_ws) = setup(ToolMode::Read)?;
        std::fs::write(read_ws.root.join("a"), "x")?;
        assert!(move_file(&read_ws, None, "a", "b").is_err());
        assert!(read_ws.root.join("a").exists());
        Ok(())
    }

    #[test]
    fn delete_removes_only_existing_single_link_regular_files() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Full)?;
        std::fs::write(ws.root.join("one"), "data")?;
        let output = delete(&ws, None, "one")?;
        assert!(text(output).contains("Deleted"));
        assert!(!ws.root.join("one").exists());
        assert!(delete(&ws, None, "one").is_err());

        std::fs::create_dir(ws.root.join("dir"))?;
        std::fs::write(ws.root.join("dir/child"), "keep")?;
        assert!(delete(&ws, None, "dir").is_err());
        assert!(ws.root.join("dir/child").exists());
        assert!(delete(&ws, None, ".").is_err());
        assert!(ws.root.join("dir/child").exists());

        let outside = ws.root.join("outside");
        std::fs::write(&outside, "keep")?;
        symlink(&outside, ws.root.join("link"))?;
        assert!(delete(&ws, None, "link").is_err());
        assert!(outside.exists());
        assert!(ws.root.join("link").symlink_metadata().is_ok());

        std::fs::write(ws.root.join("hard"), "keep")?;
        std::fs::hard_link(ws.root.join("hard"), ws.root.join("hard2"))?;
        assert!(delete(&ws, None, "hard").is_err());
        assert!(ws.root.join("hard").exists());
        assert!(ws.root.join("hard2").exists());

        std::fs::write(ws.root.join(".env"), "x")?;
        assert!(delete(&ws, None, ".env").is_err());
        assert!(ws.root.join(".env").exists());

        std::fs::write(ws.root.join("locked"), "x")?;
        let held = File::open(ws.root.join("locked"))?;
        held.try_lock()?;
        assert!(delete(&ws, None, "locked").is_err());
        drop(held);
        assert!(ws.root.join("locked").exists());

        let (_tmp_read, read_ws) = setup(ToolMode::Read)?;
        std::fs::write(read_ws.root.join("f"), "x")?;
        assert!(delete(&read_ws, None, "f").is_err());
        assert!(read_ws.root.join("f").exists());
        Ok(())
    }

    #[test]
    fn commit_verification_detects_modified_or_replaced_files() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Full)?;
        std::fs::write(ws.root.join("f"), "one")?;
        let (dir, leaf) = open_parent(&ws, None, "f", false)?;
        let leaf = leaf.unwrap();
        let file = open(&dir, leaf, false)?;
        let before = file.metadata()?;
        verify_unchanged(&dir, leaf, None, &before, "move")?;

        std::fs::write(ws.root.join("f"), "changed")?;
        let err = match verify_unchanged(&dir, leaf, None, &before, "move") {
            Ok(()) => panic!("expected change detection"),
            Err(err) => err.to_string(),
        };
        assert!(err.contains("changed during move"), "{err}");

        std::fs::remove_file(ws.root.join("f"))?;
        std::fs::write(ws.root.join("f"), "one")?;
        assert!(verify_unchanged(&dir, leaf, None, &before, "move").is_err());
        Ok(())
    }
}
