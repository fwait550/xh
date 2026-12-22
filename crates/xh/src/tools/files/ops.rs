//! File metadata and single-file move/delete operations.
//!
//! `stat` follows symbolic links. Moves and deletes act on the named entry
//! itself, including symbolic links (also dangling ones), never recurse into
//! directories, and moves never overwrite an existing destination.
use super::{MAX_FILE, Output, edit, image_mime};
use crate::protocol::{ToolMode, Workspace};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    fs::{self, File, Metadata},
    io::Read,
    path::Path,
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

pub(super) fn stat(ws: &Workspace, path: &str) -> Result<Output> {
    let resolved = super::resolve(ws, path)?;
    // Follow links so metadata describes the target, as readers observe it.
    let meta = fs::metadata(&resolved)?;
    let kind = if meta.is_dir() { "directory" } else { "file" };
    let mut value = json!({
        "path": path,
        "kind": kind,
        "bytes": meta.len(),
        "modified_ms": modified_ms(&meta)?,
    });
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        value["mode"] = json!(format!("{:04o}", meta.mode() & 0o7777));
    }
    #[cfg(windows)]
    {
        value["readonly"] = json!(meta.permissions().readonly());
    }
    if meta.is_file() {
        let file = File::open(&resolved)?;
        inspect_file(&file, &meta, &mut value)?;
    }
    Ok(Output::Text(serde_json::to_string(&value)?))
}

fn require_edit(ws: &Workspace) -> Result<()> {
    ensure!(
        matches!(ws.mode, ToolMode::Edit | ToolMode::Full),
        "file changes are disabled"
    );
    Ok(())
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "watchos",
    target_os = "visionos",
    target_os = "redox"
))]
fn rename_noreplace(source: &Path, destination: &Path) -> std::io::Result<()> {
    // Atomic no-replace rename: fails with EEXIST instead of replacing any
    // destination entry, including dangling symbolic links.
    rustix::fs::renameat_with(
        rustix::fs::CWD,
        source,
        rustix::fs::CWD,
        destination,
        rustix::fs::RenameFlags::NOREPLACE,
    )
    .map_err(std::io::Error::from)
}

#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos",
        target_os = "visionos",
        target_os = "redox"
    ))
))]
fn rename_noreplace(source: &Path, destination: &Path) -> std::io::Result<()> {
    // linkat without AT_SYMLINK_FOLLOW links the entry itself and fails
    // atomically if the destination already exists.
    fs::hard_link(source, destination)?;
    if let Err(error) = fs::remove_file(source) {
        let _ = fs::remove_file(destination);
        return Err(error);
    }
    Ok(())
}

#[cfg(windows)]
fn rename_noreplace(source: &Path, destination: &Path) -> std::io::Result<()> {
    use std::os::windows::fs::FileTypeExt;
    let meta = fs::symlink_metadata(source)?;
    if meta.file_type().is_symlink() {
        // Recreate the link at the destination first; symlink creation refuses
        // to replace an existing entry, including a dangling link.
        let target = fs::read_link(source)?;
        let created = if meta.file_type().is_symlink_dir() {
            std::os::windows::fs::symlink_dir(&target, destination)
        } else {
            std::os::windows::fs::symlink_file(&target, destination)
        };
        created?;
        if let Err(error) = remove_entry(source) {
            let _ = remove_entry(destination);
            return Err(error);
        }
        Ok(())
    } else {
        // A hard link is atomically refused if the destination name exists.
        fs::hard_link(source, destination)?;
        if let Err(error) = fs::remove_file(source) {
            let _ = fs::remove_file(destination);
            return Err(error);
        }
        Ok(())
    }
}

fn crosses_devices(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::CrossesDevices
        || (cfg!(windows) && error.raw_os_error() == Some(17))
}

pub(super) fn move_file(ws: &Workspace, path: &str, destination: &str) -> Result<Output> {
    require_edit(ws)?;
    let source = super::resolve(ws, path)?;
    let destination_path = super::resolve(ws, destination)?;
    // Inspect the named entry without following links: moving a symlink moves
    // the link itself, and a dangling link is still an existing entry.
    let meta = fs::symlink_metadata(&source)
        .with_context(|| format!("move requires an existing file: {path}"))?;
    ensure!(!meta.is_dir(), "move does not support directories");
    if let Err(error) = rename_noreplace(&source, &destination_path) {
        if crosses_devices(&error) {
            bail!("move requires source and destination on the same filesystem");
        }
        if error.kind() == std::io::ErrorKind::AlreadyExists
            || fs::symlink_metadata(&destination_path).is_ok()
        {
            bail!("destination already exists");
        }
        return Err(error.into());
    }
    Ok(Output::Text(format!("Moved {path} to {destination}")))
}

#[cfg(unix)]
fn remove_entry(path: &Path) -> std::io::Result<()> {
    fs::remove_file(path)
}

#[cfg(windows)]
fn remove_entry(path: &Path) -> std::io::Result<()> {
    use std::os::windows::fs::FileTypeExt;
    if fs::symlink_metadata(path)?.file_type().is_symlink_dir() {
        fs::remove_dir(path)
    } else {
        fs::remove_file(path)
    }
}

pub(super) fn delete(ws: &Workspace, path: &str) -> Result<Output> {
    require_edit(ws)?;
    let resolved = super::resolve(ws, path)?;
    let meta = fs::symlink_metadata(&resolved)
        .with_context(|| format!("delete requires an existing file: {path}"))?;
    ensure!(!meta.is_dir(), "delete does not support directories");
    remove_entry(&resolved)?;
    Ok(Output::Text(format!("Deleted {path}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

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
        let Output::Text(text) = stat(ws, path)? else {
            panic!("expected JSON text");
        };
        Ok(serde_json::from_str(&text)?)
    }

    fn try_symlink_file(target: &Path, link: &Path) -> Result<bool> {
        let result = {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(target, link)
            }
            #[cfg(windows)]
            {
                std::os::windows::fs::symlink_file(target, link)
            }
        };
        match result {
            Ok(()) => Ok(true),
            Err(_) if cfg!(windows) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    fn try_symlink_dir(target: &Path, link: &Path) -> Result<bool> {
        let result = {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(target, link)
            }
            #[cfg(windows)]
            {
                std::os::windows::fs::symlink_dir(target, link)
            }
        };
        match result {
            Ok(()) => Ok(true),
            Err(_) if cfg!(windows) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    fn hard_link(source: &Path, link: &Path) -> Result<()> {
        std::fs::hard_link(source, link)?;
        Ok(())
    }

    #[test]
    fn stat_reports_metadata_and_text_shape_as_json() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Read)?;
        let lf = ws.root.join("lf.txt");
        std::fs::write(&lf, "one\ntwo\n")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&lf, std::fs::Permissions::from_mode(0o640))?;
        }
        let value = stat_json(&ws, "lf.txt")?;
        assert_eq!(value["path"].as_str(), Some("lf.txt"));
        assert_eq!(value["kind"].as_str(), Some("file"));
        assert_eq!(value["bytes"].as_u64(), Some(8));
        #[cfg(unix)]
        assert_eq!(value["mode"].as_str(), Some("0640"));
        #[cfg(windows)]
        assert_eq!(value["readonly"].as_bool(), Some(false));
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
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&docs, std::fs::Permissions::from_mode(0o750))?;
        }
        let value = stat_json(&ws, "docs")?;
        assert_eq!(value["kind"].as_str(), Some("directory"));
        #[cfg(unix)]
        assert_eq!(value["mode"].as_str(), Some("0750"));
        assert!(value.get("lines").is_none());
        Ok(())
    }

    #[test]
    fn stat_follows_links_and_allows_hardlinks_protected_names_and_outside_paths() -> Result<()> {
        let (tmp, ws) = setup(ToolMode::Read)?;
        let outside = tmp.path().join("outside");
        std::fs::write(&outside, "outside data")?;
        let link = ws.root.join("link");
        if try_symlink_file(&outside, &link)? {
            let value = stat_json(&ws, "link")?;
            assert_eq!(value["kind"].as_str(), Some("file"));
            assert_eq!(value["bytes"].as_u64(), Some(12));
            assert!(value.get("lines").is_some());

            let dir_link = ws.root.join("dir-link");
            assert!(try_symlink_dir(tmp.path(), &dir_link)?);
            let value = stat_json(&ws, "dir-link")?;
            assert_eq!(value["kind"].as_str(), Some("directory"));

            // A dangling link has no target to report.
            let dangling = ws.root.join("dangling");
            assert!(try_symlink_file(Path::new("missing-target"), &dangling)?);
            assert!(stat(&ws, "dangling").is_err());
        }

        let real = ws.root.join("real");
        std::fs::write(&real, "linked")?;
        let hard = ws.root.join("hard");
        hard_link(&real, &hard)?;
        let value = stat_json(&ws, "hard")?;
        assert_eq!(value["bytes"].as_u64(), Some(6));

        std::fs::create_dir(ws.root.join(".git"))?;
        std::fs::write(ws.root.join(".git/config"), "x")?;
        std::fs::write(ws.root.join(".env"), "SECRET=1")?;
        assert_eq!(
            stat_json(&ws, ".git/config")?["kind"].as_str(),
            Some("file")
        );
        assert_eq!(stat_json(&ws, ".env")?["bytes"].as_u64(), Some(8));
        assert!(stat(&ws, "missing").is_err());
        Ok(())
    }

    #[test]
    fn move_renames_files_without_overwriting() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Edit)?;
        let source = ws.root.join("source.txt");
        std::fs::write(&source, "moving\n")?;
        let destination = ws.root.join("destination.txt");
        std::fs::write(&destination, "existing\n")?;

        assert_eq!(
            text(move_file(&ws, "source.txt", "moved.txt")?),
            "Moved source.txt to moved.txt"
        );
        assert!(!source.exists());
        assert_eq!(
            std::fs::read_to_string(ws.root.join("moved.txt"))?,
            "moving\n"
        );

        let error = move_file(&ws, "moved.txt", "destination.txt")
            .expect_err("must not overwrite destination")
            .to_string();
        assert!(error.contains("destination already exists"), "{error}");
        assert_eq!(std::fs::read_to_string(&destination)?, "existing\n");
        assert_eq!(
            std::fs::read_to_string(ws.root.join("moved.txt"))?,
            "moving\n"
        );

        let moved = move_file(&ws, "moved.txt", "nested/moved.txt");
        assert!(moved.is_err());
        assert!(ws.root.join("moved.txt").exists());
        assert!(move_file(&ws, "missing", "other.txt").is_err());

        std::fs::create_dir(ws.root.join("dir"))?;
        std::fs::write(ws.root.join("dir/inside"), "inside")?;
        assert!(move_file(&ws, "dir", "renamed-dir").is_err());
        assert_eq!(
            std::fs::read_to_string(ws.root.join("dir/inside"))?,
            "inside"
        );

        // Moving a hard link touches only that name; the other name and data remain.
        hard_link(&destination, &ws.root.join("hard"))?;
        text(move_file(&ws, "hard", "hard-moved")?);
        assert!(!ws.root.join("hard").exists());
        assert_eq!(
            std::fs::read_to_string(ws.root.join("hard-moved"))?,
            "existing\n"
        );
        assert_eq!(std::fs::read_to_string(&destination)?, "existing\n");

        // Protected names have no special treatment.
        std::fs::create_dir(ws.root.join(".git"))?;
        std::fs::write(ws.root.join(".git/config"), "config\n")?;
        std::fs::write(ws.root.join(".env"), "secret\n")?;
        text(move_file(&ws, ".env", "renamed.env")?);
        text(move_file(&ws, ".git/config", "config")?);
        assert_eq!(
            std::fs::read_to_string(ws.root.join("renamed.env"))?,
            "secret\n"
        );
        assert_eq!(std::fs::read_to_string(ws.root.join("config"))?, "config\n");
        Ok(())
    }

    #[test]
    fn move_and_delete_act_on_symlinks_and_dangling_links() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Full)?;
        let target = ws.root.join("target.txt");
        std::fs::write(&target, "target\n")?;

        let link = ws.root.join("link");
        if try_symlink_file(&target, &link)? {
            text(move_file(&ws, "link", "moved-link")?);
            let moved = ws.root.join("moved-link");
            assert!(!link.exists());
            assert!(std::fs::symlink_metadata(&moved)?.file_type().is_symlink());
            assert_eq!(std::fs::read_to_string(&moved)?, "target\n");
            assert_eq!(std::fs::read_link(&moved)?, target);

            // Existing dangling destinations are not overwritten.
            let dangling_dest = ws.root.join("dangling-dest");
            assert!(try_symlink_file(Path::new("nowhere"), &dangling_dest)?);
            let error = move_file(&ws, "moved-link", "dangling-dest")
                .expect_err("must not overwrite dangling link")
                .to_string();
            assert!(error.contains("destination already exists"), "{error}");
            assert!(
                std::fs::symlink_metadata(&dangling_dest)?
                    .file_type()
                    .is_symlink()
            );
            assert!(std::fs::read_to_string(ws.root.join("moved-link"))?.starts_with("target"));

            text(delete(&ws, "moved-link")?);
            assert!(std::fs::symlink_metadata(ws.root.join("moved-link")).is_err());
            assert_eq!(std::fs::read_to_string(&target)?, "target\n");
        }

        let dangling = ws.root.join("dangling");
        if try_symlink_file(Path::new("nowhere"), &dangling)? {
            text(move_file(&ws, "dangling", "moved-dangling")?);
            assert!(std::fs::symlink_metadata(&dangling).is_err());
            let moved = ws.root.join("moved-dangling");
            assert!(std::fs::symlink_metadata(&moved)?.file_type().is_symlink());
            assert_eq!(std::fs::read_link(&moved)?, PathBuf::from("nowhere"));
            assert!(std::fs::metadata(&moved).is_err());

            text(delete(&ws, "moved-dangling")?);
            assert!(std::fs::symlink_metadata(&moved).is_err());
        }

        let folder = ws.root.join("folder");
        std::fs::create_dir(&folder)?;
        std::fs::write(folder.join("keep"), "keep\n")?;
        let dir_link = ws.root.join("dir-link");
        if try_symlink_dir(&folder, &dir_link)? {
            text(move_file(&ws, "dir-link", "moved-dir-link")?);
            assert!(std::fs::symlink_metadata(&dir_link).is_err());
            text(delete(&ws, "moved-dir-link")?);
            assert!(std::fs::symlink_metadata(ws.root.join("moved-dir-link")).is_err());
            assert_eq!(std::fs::read_to_string(folder.join("keep"))?, "keep\n");
        }

        // Links in parent components are ordinary path resolution.
        let alias = ws.root.join("alias");
        if try_symlink_dir(&folder, &alias)? {
            let value = stat_json(&ws, "alias/keep")?;
            assert_eq!(value["bytes"].as_u64(), Some(5));
            text(delete(&ws, "alias/keep")?);
            assert!(!folder.join("keep").exists());
            std::fs::write(folder.join("move"), "move\n")?;
            text(move_file(&ws, "alias/move", "moved-via-alias")?);
            assert!(!folder.join("move").exists());
            assert_eq!(
                std::fs::read_to_string(ws.root.join("moved-via-alias"))?,
                "move\n"
            );
        }
        Ok(())
    }

    #[test]
    fn delete_removes_single_files_only() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Edit)?;
        let file = ws.root.join("remove.txt");
        std::fs::write(&file, "remove\n")?;
        assert_eq!(text(delete(&ws, "remove.txt")?), "Deleted remove.txt");
        assert!(!file.exists());
        assert!(delete(&ws, "remove.txt").is_err());

        std::fs::write(&file, "kept\n")?;
        hard_link(&file, &ws.root.join("link.txt"))?;
        text(delete(&ws, "link.txt")?);
        assert!(!ws.root.join("link.txt").exists());
        assert_eq!(std::fs::read_to_string(&file)?, "kept\n");

        std::fs::write(ws.root.join(".env"), "secret\n")?;
        text(delete(&ws, ".env")?);
        assert!(!ws.root.join(".env").exists());

        let dir = ws.root.join("dir");
        std::fs::create_dir(&dir)?;
        std::fs::write(dir.join("inside.txt"), "inside\n")?;
        assert!(delete(&ws, "dir").is_err());
        assert_eq!(std::fs::read_to_string(dir.join("inside.txt"))?, "inside\n");
        Ok(())
    }

    #[test]
    fn mutations_require_edit_mode_but_stat_works_in_read_mode() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Read)?;
        std::fs::write(ws.root.join("file"), "data")?;
        assert_eq!(stat_json(&ws, "file")?["bytes"].as_u64(), Some(4));
        assert!(move_file(&ws, "file", "moved").is_err());
        assert!(delete(&ws, "file").is_err());
        assert!(ws.root.join("file").exists());

        let (_tmp, ws) = setup(ToolMode::Edit)?;
        std::fs::write(ws.root.join("file"), "data")?;
        text(move_file(&ws, "file", "moved")?);
        text(delete(&ws, "moved")?);

        let (_tmp, ws) = setup(ToolMode::Full)?;
        std::fs::write(ws.root.join("file"), "data")?;
        text(move_file(&ws, "file", "moved")?);
        text(delete(&ws, "moved")?);
        Ok(())
    }
}
