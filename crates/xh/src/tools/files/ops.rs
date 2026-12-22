//! File metadata (`stat`). `stat` follows symbolic links.
use super::{MAX_FILE, Output, edit, image_mime};
use crate::protocol::Workspace;
use anyhow::Result;
use serde_json::{Value, json};
use std::{
    fs::{self, File, Metadata},
    io::Read,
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
        let file = super::open_read(&resolved)?;
        inspect_file(&file, &meta, &mut value)?;
    }
    Ok(Output::Text(serde_json::to_string(&value)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ToolMode;
    use std::path::Path;

    fn setup(mode: ToolMode) -> Result<(tempfile::TempDir, Workspace)> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("work");
        std::fs::create_dir(&root)?;
        let ws = Workspace::at(root.canonicalize()?, mode)?;
        Ok((tmp, ws))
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
}
