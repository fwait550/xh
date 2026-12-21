//! Resolve paths from open directory descriptors without following links.
use super::{Catalog, function};
use crate::{detail::Preview, protocol::Workspace};
use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fmt::Write as _,
    fs::{File, Permissions},
    io::{Read, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Component, Path},
};
use uuid::Uuid;

mod edit_diff;

const MAX_FILE: u64 = 1024 * 1024;
const MAX_TEXT: usize = 48 * 1024;
const MAX_ENTRIES: usize = 4000;
const MAX_LINES: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Output {
    Text(String),
    Annotated(String, Preview),
    Image {
        mime: &'static str,
        bytes: Vec<u8>,
        raster: Option<crate::raster::Raster>,
    },
}

pub(super) fn definitions(
    can_edit: bool,
    delegate: bool,
    mail: bool,
    catalog: &Catalog,
) -> Vec<Value> {
    let path = json!({"type":"string","description":"Absolute path or path relative to the session directory. Use an absolute path outside the project, without .. or symlinks."});
    let mut properties = json!({"path":path,"start_line":{"type":"integer","minimum":1},"end_line":{"type":"integer","minimum":1}});
    let mut description = String::from(
        "Read a file, an image (PNG/JPEG/GIF/WebP), or a directory listing with path. Use . for the project root. Lines start at 1. Up to 200 per call.",
    );
    let skills = !catalog.skills.is_empty();
    if skills {
        properties["skill"] = json!({"type":"string","description":"Name of a listed skill"});
        description.push_str(" Or supply skill instead of path to load instructions.");
    }
    if delegate {
        properties["agent"] = json!({"type":"object","additionalProperties":false,"required":["action"],"properties":{
            "action":{"type":"string","enum":["message","reply","steer","wait","status","stop","close"]},
            "name":{"type":"string","description":"Choose a short worker name, e.g. scout. Reuse it for follow-ups.","pattern":"^[A-Za-z0-9_-]{1,64}$"},
            "message":{"type":"string","description":"Task for this worker or a follow-up message."}}});
        if !catalog.agents.is_empty() {
            properties["agent"]["properties"]["profile"] = json!({
                "type":"string", "enum":catalog.profile_names(),
                "description":"Optional role for a new worker only. Omit for follow-ups."
            });
        }
        description.push_str(concat!(
            r#" Or delegate a task with {"agent":{"action":"message","name":"scout","message":"Find the entry point"}}."#,
            " This starts a worker or queues work for an existing one and returns immediately. By default workers inherit your tools and MCP servers. Profiles can restrict access. Workers cannot delegate.",
            " Workers use DeepSeek Flash with persistent effort. Reports arrive automatically.",
            " Use reply to answer a waiting worker. Use steer to guide a running worker at its next safe boundary.",
            " Use wait for a message or report, status for progress, stop to cancel, and close to forget a worker."
        ));
    }
    if mail {
        properties["agent"] = json!({"type":"object","additionalProperties":false,"required":["action","name","kind","message"],"properties":{
            "action":{"type":"string","enum":["message"]},
            "name":{"type":"string","enum":["parent"]},
            "kind":{"type":"string","enum":["progress","finding","blocked","question"]},
            "message":{"type":"string"}}});
        description.push_str(" Or use agent instead of path to message the parent agent. progress updates your own view only. finding, blocked or question wakes the main agent; question waits for its reply. Use name parent.");
    }
    let mut tools = vec![function(
        "read",
        &description,
        properties,
        if delegate || mail || skills {
            &[]
        } else {
            &["path"]
        },
    )];
    if can_edit {
        tools.push(function(
            "edit",
            "Create or replace a UTF-8 file, creating missing parent directories.",
            json!({"path":path,"content":{"type":"string"}}),
            &["path", "content"],
        ));
    }
    tools
}

#[derive(Deserialize)]
#[serde(
    tag = "name",
    content = "args",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum Request {
    Read {
        path: String,
        start_line: Option<usize>,
        end_line: Option<usize>,
    },
    Edit {
        path: String,
        content: String,
    },
}

fn allowed(name: &str) -> bool {
    !matches!(
        name,
        ".git"
            | ".xh"
            | ".fx"
            | ".ssh"
            | ".aws"
            | ".gnupg"
            | ".config"
            | ".netrc"
            | ".npmrc"
            | ".magpie"
            | "id_rsa"
            | "id_ed25519"
    ) && !name.starts_with(".env")
        && !name.ends_with(".pem")
        && !name.ends_with(".key")
        && !name.starts_with(".xh-tmp-")
        && !name.chars().any(char::is_control)
}

fn components(path: &str) -> Result<Vec<&str>> {
    ensure!(!path.is_empty() && path.len() <= 4096, "invalid path");
    let mut parts = Vec::new();
    for piece in Path::new(path).components() {
        match piece {
            Component::CurDir | Component::RootDir => (),
            Component::Normal(name) => {
                let name = name.to_str().context("invalid path")?;
                ensure!(allowed(name), "protected path");
                parts.push(name);
            }
            Component::ParentDir => bail!("parent components (..) are not supported"),
            Component::Prefix(_) => bail!("invalid path prefix"),
        }
    }
    // Virtual files can look regular and expose live process data.
    if Path::new(path).is_absolute() {
        ensure!(
            !matches!(parts.first(), Some(&"proc" | &"sys" | &"dev")),
            "protected path"
        );
    }
    ensure!(parts.len() <= 64, "path too deep");
    Ok(parts)
}

pub(super) fn open(parent: &File, name: &str, directory: bool) -> Result<File> {
    let kind =
        FileType::from_raw_mode(fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?.st_mode);
    ensure!(
        kind == FileType::Directory || !directory && kind == FileType::RegularFile,
        "expected a regular file or directory, no symlinks"
    );
    let mut flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    if directory {
        flags |= OFlags::DIRECTORY;
    }
    let f = File::from(fs::openat(parent, name, flags, Mode::empty())?);
    let meta = f.metadata()?;
    ensure!(
        meta.is_dir() || meta.is_file() && meta.nlink() == 1,
        "linked or special file"
    );
    Ok(f)
}

fn bytes(mut file: &File) -> Result<Vec<u8>> {
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "expected a regular file");
    // Read the signature from the verified descriptor. A .png suffix alone
    // must not expand the text file budget or authorize a second open.
    let mut data = Vec::new();
    Read::by_ref(&mut file).take(12).read_to_end(&mut data)?;
    let image = image_mime(&data).is_some();
    let limit = if image {
        crate::raster::MAX_SOURCE_BYTES as u64
    } else {
        MAX_FILE
    };
    let error = if image {
        "image exceeds 64 MiB"
    } else {
        "file exceeds 1 MiB"
    };
    ensure!(meta.len() <= limit, error);
    file.take(limit + 1 - data.len() as u64)
        .read_to_end(&mut data)?;
    ensure!(data.len() as u64 <= limit, error);
    Ok(data)
}

pub(crate) fn image_mime(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if data.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

fn range(start: Option<usize>, end: Option<usize>) -> Result<(usize, usize)> {
    let start = start.unwrap_or(1);
    let end = end.unwrap_or(usize::MAX);
    ensure!(start > 0 && start <= end, "invalid line range");
    Ok((start, end))
}

fn page<'a>(lines: impl Iterator<Item = &'a str>, start: usize, end: usize) -> Result<String> {
    let mut out = String::new();
    for (offset, line) in lines.skip(start - 1).take(end - start + 1).enumerate() {
        if offset >= MAX_LINES || out.len() >= MAX_TEXT {
            out.push_str("[more lines available]\n");
            break;
        }
        let end = line.floor_char_boundary(MAX_TEXT.saturating_sub(out.len()));
        writeln!(out, "{}\t{}", start + offset, &line[..end])?;
        if end < line.len() {
            out.push_str("[line truncated]\n");
            break;
        }
    }
    Ok(out)
}

fn read(file: &File, directory: bool, start: usize, end: usize) -> Result<Output> {
    if directory {
        let mut entries = Vec::new();
        let mut truncated = false;
        for (i, entry) in Dir::read_from(file)?.enumerate() {
            if i >= MAX_ENTRIES {
                truncated = true;
                break;
            }
            let entry = entry?;
            let Ok(name) = entry.file_name().to_str() else {
                continue;
            };
            if matches!(name, "." | "..") || !allowed(name) {
                continue;
            }
            let Ok(stat) = fs::statat(file, name, AtFlags::SYMLINK_NOFOLLOW) else {
                continue;
            };
            match FileType::from_raw_mode(stat.st_mode) {
                FileType::Directory => entries.push(format!("{name}/")),
                FileType::RegularFile if stat.st_nlink == 1 => entries.push(name.to_owned()),
                _ => (),
            }
        }
        entries.sort_unstable();
        let mut out = page(entries.iter().map(String::as_str), start, end)?;
        if truncated {
            out.push_str("[directory truncated]\n");
        }
        return Ok(Output::Annotated(out, Preview::Directory));
    }
    let data = bytes(file)?;
    if let Some(mime) = image_mime(&data) {
        let data = match crate::raster::prepare(&data)? {
            std::borrow::Cow::Borrowed(_) => data,
            std::borrow::Cow::Owned(prepared) => prepared,
        };
        return Ok(Output::Image {
            mime,
            raster: crate::raster::Raster::decode(&data),
            bytes: data,
        });
    }
    ensure!(!data.contains(&0), "binary file");
    let text = String::from_utf8(data).context("file must be UTF-8")?;
    Ok(Output::Text(page(text.lines(), start, end)?))
}

fn preview_text(file: &File) -> Option<String> {
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE {
        return None;
    }
    let mut data = Vec::new();
    let mut reader = file.take(MAX_FILE + 1);
    reader.read_to_end(&mut data).ok()?;
    if data.len() as u64 > MAX_FILE || data.contains(&0) {
        return None;
    }
    String::from_utf8(data).ok()
}

fn write_file(
    parent: &File,
    name: &str,
    content: &str,
    expected: Option<std::fs::Metadata>,
) -> Result<String> {
    ensure!(
        content.len() <= MAX_FILE as usize && !content.contains('\0'),
        "oversized or binary file"
    );
    let tmp = format!(".xh-tmp-{}", Uuid::new_v4().simple());
    let mut file = File::from(fs::openat(
        parent,
        tmp.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )?);
    let result = (|| -> Result<()> {
        file.write_all(content.as_bytes())?;
        if let Some(meta) = &expected {
            ensure!(meta.is_file(), "expected an existing regular file");
            file.set_permissions(Permissions::from_mode(meta.mode() & 0o777))?;
        }
        file.sync_all()?;
        if let Some(existing) = expected {
            let current = open(parent, name, false)?.metadata()?;
            ensure!(
                current.ino() == existing.ino()
                    && current.dev() == existing.dev()
                    && current.len() == existing.len()
                    && current.ctime() == existing.ctime()
                    && current.ctime_nsec() == existing.ctime_nsec()
                    && current.modified()? == existing.modified()?,
                "file changed during edit"
            );
            fs::renameat(parent, tmp.as_str(), parent, name)?;
        } else {
            // Atomic create-if-absent. Never clobber a concurrently created file.
            fs::linkat(parent, tmp.as_str(), parent, name, AtFlags::empty())?;
        }
        Ok(())
    })();
    let _ = fs::unlinkat(parent, tmp.as_str(), AtFlags::empty());
    result?;
    Ok(format!("Wrote {} bytes", content.len()))
}

// Closing the descriptor need not release flock immediately: a concurrent
// fork may hold a duplicate until exec. Unlock the open file description.
struct EditLock<'a>(&'a File);
impl<'a> EditLock<'a> {
    fn acquire(dir: &'a File) -> Result<Self> {
        dir.try_lock().context("another edit is in progress")?;
        Ok(Self(dir))
    }
}
impl Drop for EditLock<'_> {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

pub(super) fn execute(
    ws: &Workspace,
    profile: Option<(u64, u64)>,
    name: &str,
    args: Value,
) -> Result<Output> {
    let request: Request = serde_json::from_value(json!({"name":name,"args":args}))
        .context("invalid file tool arguments")?;
    let path = match &request {
        Request::Read { path, .. } | Request::Edit { path, .. } => path.as_str(),
    };
    let edit_mode = matches!(request, Request::Edit { .. });
    let mut parts = components(path)?;
    let leaf = parts.pop();
    let mut dir = if Path::new(path).is_absolute() {
        ws.verify()?;
        File::open("/")?
    } else {
        ws.open_root()?
    };
    // A custom XH_HOME need not be named .xh. Check the opened directory,
    // including the final component of a directory listing.
    let check_profile = |file: &File| -> Result<()> {
        if let Some(id) = profile {
            let meta = file.metadata()?;
            ensure!((meta.dev(), meta.ino()) != id, "protected path");
        }
        Ok(())
    };
    check_profile(&dir)?;
    for part in &parts {
        dir = match open(&dir, part, true) {
            Err(e)
                if edit_mode
                    && e.downcast_ref::<rustix::io::Errno>() == Some(&rustix::io::Errno::NOENT) =>
            {
                match fs::mkdirat(&dir, *part, Mode::from_raw_mode(0o755)) {
                    Ok(()) | Err(rustix::io::Errno::EXIST) => (),
                    Err(e) => return Err(e.into()),
                }
                open(&dir, part, true)?
            }
            result => result?,
        };
        check_profile(&dir)?;
    }

    match &request {
        Request::Edit { content, .. } => {
            let leaf = leaf.context("file path required")?;
            let _lock = EditLock::acquire(&dir)?;
            let previous_file = match fs::statat(&dir, leaf, AtFlags::SYMLINK_NOFOLLOW) {
                Err(rustix::io::Errno::NOENT) => None,
                Err(e) => return Err(e.into()),
                Ok(_) => Some(open(&dir, leaf, false)?),
            };
            let previous = previous_file.as_ref().map(File::metadata).transpose()?;
            if let Some(meta) = &previous {
                ensure!(meta.is_file(), "expected an existing regular file");
            }
            let created = previous.is_none();
            // Best-effort preview only: an unreadable, binary, or oversized old
            // file never blocks the edit and simply leaves diff metadata absent.
            let before = previous_file.as_ref().and_then(preview_text);
            let result = write_file(&dir, leaf, content, previous)?;
            let diff = edit_diff::build(created, before.as_deref(), content);
            Ok(Output::Annotated(
                result,
                Preview::Write {
                    path: path.to_owned(),
                    created,
                    lines: content.lines().count(),
                    bytes: content.len(),
                    diff,
                },
            ))
        }
        Request::Read {
            start_line,
            end_line,
            ..
        } => {
            let (start, end) = range(*start_line, *end_line)?;
            let file = match leaf {
                Some(name) => open(&dir, name, false)?,
                None => dir,
            };
            let directory = file.metadata()?.is_dir();
            if directory {
                check_profile(&file)?;
            }
            read(&file, directory, start, end)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ToolMode;
    use std::os::unix::fs::symlink;

    fn setup(mode: ToolMode) -> Result<(tempfile::TempDir, Workspace)> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("work");
        std::fs::create_dir(&root)?;
        let ws = Workspace::at(root.canonicalize()?, mode)?;
        Ok((tmp, ws))
    }

    fn text(output: Output) -> String {
        match output {
            Output::Text(text) | Output::Annotated(text, _) => text,
            other => panic!("expected text, got {other:?}"),
        }
    }

    fn run(ws: &Workspace, name: &str, args: Value) -> Result<Output> {
        execute(ws, None, name, args)
    }

    fn no_temp(dir: &Path) -> Result<bool> {
        Ok(std::fs::read_dir(dir)?.all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".xh-tmp-")
        }))
    }

    #[test]
    fn edit_lock_is_released_even_if_a_child_inherits_a_descriptor() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = File::open(tmp.path())?;
        let lock = EditLock::acquire(&dir)?;
        let other = File::open(tmp.path())?;
        let _inherited = dir.try_clone()?;
        assert!(EditLock::acquire(&other).is_err());
        drop(lock);
        drop(dir);
        let _second = EditLock::acquire(&other)?;
        Ok(())
    }

    #[test]
    fn only_directory_results_allow_automatic_previews() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Read)?;
        std::fs::create_dir(ws.root.join("docs"))?;
        std::fs::write(ws.root.join("docs/readme"), "example")?;
        std::fs::write(ws.root.join("list"), "readme")?;
        let directory = run(&ws, "read", json!({"path":"docs"}))?;
        let file = run(&ws, "read", json!({"path":"list"}))?;
        assert!(matches!(
            directory,
            Output::Annotated(_, Preview::Directory)
        ));
        assert!(matches!(file, Output::Text(_)));
        assert_eq!(text(directory), text(file));
        Ok(())
    }

    #[test]
    fn read_pages_files_and_single_level_directories() -> Result<()> {
        let (tmp, ws) = setup(ToolMode::Edit)?;
        let root = &ws.root;
        assert_eq!(
            run(
                &ws,
                "edit",
                json!({"path":"dir/note","content":"first\n第二行\nlast"})
            )?,
            Output::Annotated(
                "Wrote 20 bytes".into(),
                Preview::Write {
                    path: "dir/note".into(),
                    created: true,
                    lines: 3,
                    bytes: 20,
                    diff: Some(edit_diff::build(true, None, "first\n第二行\nlast").unwrap()),
                }
            )
        );
        let page = text(run(
            &ws,
            "read",
            json!({"path":"dir/note","start_line":2,"end_line":2}),
        )?);
        assert_eq!(page, "2\t第二行\n");
        assert!(run(&ws, "read", json!({"path":"dir/note","start_line":0})).is_err());
        assert!(
            run(
                &ws,
                "read",
                json!({"path":"dir/note","start_line":2,"end_line":1})
            )
            .is_err()
        );
        let many: String = (1..=201).map(|i| format!("line{i}\n")).collect();
        run(&ws, "edit", json!({"path":"many","content":many}))?;
        let page = text(run(&ws, "read", json!({"path":"many"}))?);
        assert!(page.contains("200\tline200"));
        assert!(!page.contains("line201"));
        assert!(page.ends_with("[more lines available]\n"));

        std::fs::create_dir_all(root.join("dir/sub"))?;
        std::fs::write(root.join("dir/a.txt"), "a")?;
        std::fs::write(root.join("dir/z.txt"), "z")?;
        std::fs::write(root.join("dir/sub/deep"), "deep")?;
        assert_eq!(
            text(run(&ws, "read", json!({"path":"dir"}))?),
            "1\ta.txt\n2\tnote\n3\tsub/\n4\tz.txt\n"
        );
        assert_eq!(
            text(run(
                &ws,
                "read",
                json!({"path":"dir/","start_line":3,"end_line":3})
            )?),
            "3\tsub/\n"
        );
        assert_eq!(
            text(run(&ws, "read", json!({"path":"."}))?),
            "1\tdir/\n2\tmany\n"
        );

        for name in ["write", "list_files", "grep_files", "edit_file"] {
            assert!(run(&ws, name, json!({})).is_err());
        }
        assert!(run(&ws, "read", json!({"path":"dir","extra":1})).is_err());

        std::fs::write(root.join(".env"), "hidden")?;
        symlink(tmp.path(), root.join("escape"))?;
        symlink(root.join("dir/note"), root.join("note_link"))?;
        std::fs::hard_link(root.join(".env"), root.join("link"))?;
        assert!(components("/")?.is_empty());
        assert!(run(&ws, "edit", json!({"path":"/", "content":"bad"})).is_err());
        for path in [
            "..",
            "/../",
            "/proc",
            "/sys",
            "/dev",
            "escape/note",
            ".env",
            ".git/config",
            "./.xh/settings.json",
            "link",
            "note_link",
        ] {
            assert!(run(&ws, "read", json!({"path":path})).is_err());
            assert!(run(&ws, "edit", json!({"path":path,"content":"bad"})).is_err());
        }
        assert_eq!(
            text(run(&ws, "read", json!({"path":"."}))?),
            "1\tdir/\n2\tmany\n"
        );
        assert!(!tmp.path().join("note").exists());
        Ok(())
    }

    #[test]
    fn absolute_reads_and_edits_keep_path_guards() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Full)?;
        let parent = ws.root.parent().unwrap();
        let file = parent.join("note");
        std::fs::write(&file, "first\nsecond")?;
        assert_eq!(
            text(run(&ws, "read", json!({"path":file, "start_line":2}))?),
            "2\tsecond\n"
        );
        for target in [
            &file,
            &ws.root.join("new"),
            &parent.join("other-project/nested/note"),
        ] {
            run(&ws, "edit", json!({"path":target,"content":"changed"}))?;
            assert_eq!(std::fs::read_to_string(target)?, "changed");
            assert!(no_temp(target.parent().unwrap())?);
        }
        symlink(&file, parent.join("alias"))?;
        symlink(parent, parent.join("linked"))?;
        std::fs::write(parent.join(".env.local"), "hidden")?;
        std::fs::create_dir(parent.join(".ssh"))?;
        std::fs::write(parent.join(".ssh/config"), "hidden")?;
        for name in [
            "alias",
            "linked/note",
            ".env.local",
            ".ssh/config",
            "work/../note",
        ] {
            let path = parent.join(name);
            assert!(run(&ws, "read", json!({"path":path})).is_err(), "{name}");
            assert!(
                run(&ws, "edit", json!({"path":path, "content":"bad"})).is_err(),
                "{name}"
            );
        }
        std::fs::hard_link(&file, parent.join("other"))?;
        assert!(run(&ws, "read", json!({"path":file})).is_err());
        assert!(run(&ws, "edit", json!({"path":file,"content":"bad"})).is_err());
        assert_eq!(std::fs::read_to_string(&file)?, "changed");
        Ok(())
    }

    #[test]
    fn read_recognizes_images_and_rejects_binary_or_oversized_files() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Read)?;
        let root = &ws.root;
        for (name, format, mime) in [
            ("a.png", image::ImageFormat::Png, "image/png"),
            ("b.jpg", image::ImageFormat::Jpeg, "image/jpeg"),
            ("c.gif", image::ImageFormat::Gif, "image/gif"),
            ("d.gif", image::ImageFormat::Gif, "image/gif"),
            ("e.webp", image::ImageFormat::WebP, "image/webp"),
        ] {
            let mut buf = std::io::Cursor::new(Vec::new());
            image::DynamicImage::new_rgb8(2, 2).write_to(&mut buf, format)?;
            let mut data = buf.into_inner();
            if name == "c.gif" {
                data[..6].copy_from_slice(b"GIF87a");
            }
            std::fs::write(root.join(name), &data)?;
            match run(&ws, "read", json!({"path":name}))? {
                Output::Image {
                    mime: got, bytes, ..
                } => {
                    assert_eq!(got, mime);
                    assert_eq!(bytes, data);
                }
                other => panic!("expected image, got {other:?}"),
            }
        }
        let big = root.join("big.png");
        std::fs::write(&big, vec![b'x'; MAX_FILE as usize + 1])?;
        assert!(run(&ws, "read", json!({"path":"big.png"})).is_err());
        std::fs::write(&big, b"\x89PNG\r\n\x1a\n")?;
        File::options()
            .write(true)
            .open(&big)?
            .set_len(crate::raster::MAX_SOURCE_BYTES as u64 + 1)?;
        assert!(
            run(&ws, "read", json!({"path":"big.png"}))
                .unwrap_err()
                .to_string()
                .contains("64 MiB")
        );
        std::fs::write(root.join("binary"), [0u8, 1, 2])?;
        assert!(run(&ws, "read", json!({"path":"binary"})).is_err());
        std::fs::write(root.join("latin1"), [0xff, 0xfe])?;
        assert!(run(&ws, "read", json!({"path":"latin1"})).is_err());
        Ok(())
    }

    #[test]
    fn definitions_expose_edit_not_write() -> Result<()> {
        let names = |can_edit| {
            definitions(can_edit, false, false, &Catalog::default())
                .into_iter()
                .filter_map(|d| d["function"]["name"].as_str().map(str::to_owned))
                .collect::<Vec<_>>()
        };
        assert_eq!(names(false), ["read"]);
        assert_eq!(names(true), ["read", "edit"]);
        assert!(!names(true).iter().any(|name| name == "write"));
        Ok(())
    }

    #[test]
    fn edit_keeps_executable_bits_without_copying_special_bits() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Edit)?;
        let path = ws.root.join("script");
        std::fs::write(&path, "before")?;
        std::fs::set_permissions(&path, Permissions::from_mode(0o1751))?;
        run(&ws, "edit", json!({"path":"script","content":"after"}))?;
        assert_eq!(std::fs::metadata(path)?.mode() & 0o7777, 0o751);
        Ok(())
    }

    #[test]
    fn edit_is_atomic_preserves_mode_and_rejects_concurrent_changes() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Edit)?;
        let root = &ws.root;
        assert_eq!(
            run(&ws, "edit", json!({"path":"dir/note","content":"first"}))?,
            Output::Annotated(
                "Wrote 5 bytes".into(),
                Preview::Write {
                    path: "dir/note".into(),
                    created: true,
                    lines: 1,
                    bytes: 5,
                    diff: Some(edit_diff::build(true, None, "first").unwrap()),
                }
            )
        );
        assert_eq!(std::fs::read_to_string(root.join("dir/note"))?, "first");
        assert!(no_temp(&root.join("dir"))?);
        std::fs::set_permissions(
            root.join("dir/note"),
            std::fs::Permissions::from_mode(0o640),
        )?;
        assert!(matches!(
            run(&ws, "edit", json!({"path":"dir/note","content":"second"}))?,
            Output::Annotated(
                _,
                Preview::Write {
                    created: false,
                    lines: 1,
                    bytes: 6,
                    ..
                }
            )
        ));
        assert_eq!(std::fs::read_to_string(root.join("dir/note"))?, "second");
        assert_eq!(
            std::fs::metadata(root.join("dir/note"))?
                .permissions()
                .mode()
                & 0o777,
            0o640
        );
        assert!(
            run(
                &ws,
                "edit",
                json!({"path":"dir/note","content":"x".repeat(MAX_FILE as usize + 1)})
            )
            .is_err()
        );
        assert!(run(&ws, "edit", json!({"path":"dir/note","content":"a\u{0}b"})).is_err());
        assert_eq!(std::fs::read_to_string(root.join("dir/note"))?, "second");
        assert!(run(&ws, "edit", json!({"path":".","content":"x"})).is_err());
        assert!(run(&ws, "edit", json!({"path":"dir","content":"x"})).is_err());

        let dir = ws.open_root()?;
        let parent = open(&dir, "dir", true)?;
        let before = std::fs::metadata(root.join("dir/note"))?;
        std::fs::write(root.join("dir/note"), "changed elsewhere")?;
        assert!(write_file(&parent, "note", "lost", Some(before)).is_err());
        assert_eq!(
            std::fs::read_to_string(root.join("dir/note"))?,
            "changed elsewhere"
        );
        assert!(write_file(&parent, "note", "clobber", None).is_err());
        assert_eq!(
            std::fs::read_to_string(root.join("dir/note"))?,
            "changed elsewhere"
        );
        assert!(no_temp(&root.join("dir"))?);
        Ok(())
    }

    #[test]
    fn edit_preview_uses_real_before_and_after_content() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Edit)?;
        let created = run(
            &ws,
            "edit",
            json!({"path":"diff.txt","content":"line1\nline2\nline3\nline4\nline5\n"}),
        )?;
        let Output::Annotated(
            text,
            Preview::Write {
                created: is_new,
                lines,
                bytes,
                diff,
                ..
            },
        ) = created
        else {
            panic!("expected write preview");
        };
        assert_eq!(text, "Wrote 30 bytes");
        assert!(is_new);
        assert_eq!((lines, bytes), (5, 30));
        let diff = diff.expect("created diff");
        assert_eq!((diff.added, diff.removed, diff.truncated), (5, 0, false));
        assert_eq!((diff.hunks[0].old_start, diff.hunks[0].new_start), (0, 1));
        assert_eq!(diff.hunks[0].lines.len(), 5);
        assert!(diff.hunks[0].lines.iter().all(|line| {
            line.kind == crate::detail::EditLineKind::Added
                && line.old_line.is_none()
                && line.new_line.is_some()
        }));

        let updated = run(
            &ws,
            "edit",
            json!({"path":"diff.txt","content":"line1\nTWO\nline3\nline4\nFIVE\n"}),
        )?;
        let Output::Annotated(
            text,
            Preview::Write {
                created: is_new,
                lines,
                bytes,
                diff,
                ..
            },
        ) = updated
        else {
            panic!("expected write preview");
        };
        assert_eq!(text, "Wrote 27 bytes");
        assert!(!is_new);
        assert_eq!((lines, bytes), (5, 27));
        let diff = diff.expect("updated diff");
        assert_eq!((diff.added, diff.removed, diff.truncated), (2, 2, false));
        assert!(!diff.hunks.is_empty());
        let removed: Vec<_> = diff
            .hunks
            .iter()
            .flat_map(|hunk| &hunk.lines)
            .filter(|line| line.kind == crate::detail::EditLineKind::Removed)
            .map(|line| (line.old_line, line.text.as_str()))
            .collect();
        let added: Vec<_> = diff
            .hunks
            .iter()
            .flat_map(|hunk| &hunk.lines)
            .filter(|line| line.kind == crate::detail::EditLineKind::Added)
            .map(|line| (line.new_line, line.text.as_str()))
            .collect();
        assert_eq!(removed, [(Some(2), "line2"), (Some(5), "line5")]);
        assert_eq!(added, [(Some(2), "TWO"), (Some(5), "FIVE")]);
        assert!(!text.contains("TWO") && !text.contains("line2"));
        assert_eq!(
            std::fs::read_to_string(ws.root.join("diff.txt"))?,
            "line1\nTWO\nline3\nline4\nFIVE\n"
        );
        Ok(())
    }

    #[test]
    fn edit_diff_degrades_for_binary_oversized_and_large_inputs() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Edit)?;
        std::fs::write(ws.root.join("binary"), [0u8, 1, 2])?;
        let binary = run(&ws, "edit", json!({"path":"binary","content":"text\n"}))?;
        let Output::Annotated(
            _,
            Preview::Write {
                created: false,
                diff: None,
                ..
            },
        ) = binary
        else {
            panic!("expected degraded binary diff");
        };
        assert_eq!(std::fs::read_to_string(ws.root.join("binary"))?, "text\n");

        let large = vec![b'x'; MAX_FILE as usize + 1];
        std::fs::write(ws.root.join("large"), large)?;
        let oversized = run(&ws, "edit", json!({"path":"large","content":"small"}))?;
        let Output::Annotated(
            _,
            Preview::Write {
                created: false,
                diff: None,
                ..
            },
        ) = oversized
        else {
            panic!("expected degraded oversized diff");
        };
        assert_eq!(std::fs::read_to_string(ws.root.join("large"))?, "small");

        let many: String = (0..20_001).map(|i| format!("l{i}\n")).collect();
        std::fs::write(ws.root.join("many"), many)?;
        let huge = run(&ws, "edit", json!({"path":"many","content":"tiny"}))?;
        let Output::Annotated(
            _,
            Preview::Write {
                created: false,
                diff: None,
                ..
            },
        ) = huge
        else {
            panic!("expected degraded large diff");
        };
        assert_eq!(std::fs::read_to_string(ws.root.join("many"))?, "tiny");

        let capped: String = (1..=200).map(|i| format!("line{i}\n")).collect();
        let created = run(&ws, "edit", json!({"path":"capped","content":capped}))?;
        let Output::Annotated(
            _,
            Preview::Write {
                created: true,
                diff: Some(diff),
                ..
            },
        ) = created
        else {
            panic!("expected capped created diff");
        };
        assert_eq!(diff.added, 200);
        assert!(diff.truncated);
        assert_eq!(diff.hunks[0].lines.len(), 120);
        Ok(())
    }

    #[test]
    fn old_write_name_is_rejected_without_touching_files() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Edit)?;
        let error = run(&ws, "write", json!({"path":"old.txt","content":"no"}))
            .expect_err("old write name must fail");
        assert!(error.to_string().contains("invalid file tool arguments"));
        assert!(!ws.root.join("old.txt").exists());
        Ok(())
    }
}
