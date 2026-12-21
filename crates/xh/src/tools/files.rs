//! Resolve paths from open directory descriptors without following links.
use super::{Tool, function};
use crate::{detail::Preview, protocol::Workspace};
use anyhow::{Context, Result, bail, ensure};
#[cfg(unix)]
use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fmt::Write as _,
    fs::File,
    io::Read,
    path::{Component, Path},
};
#[cfg(unix)]
use std::{
    fs::Permissions,
    io::Write,
    os::unix::fs::{MetadataExt, PermissionsExt},
};
#[cfg(unix)]
use uuid::Uuid;

#[cfg(unix)]
mod batch;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows::{apply as apply_batch, delete, move_file, mutate};
#[cfg(unix)]
use {
    batch::apply as apply_batch,
    ops::{delete, move_file},
};
mod edit;
mod edit_diff;
mod guard;
mod ops;
mod search;

use edit::Replacement;

const MAX_PATH: usize = 4096;
const MAX_DEPTH: usize = 64;
const MAX_FILE: u64 = 1024 * 1024;
const MAX_TEXT: usize = 48 * 1024;
const MAX_ENTRIES: usize = 4000;
const MAX_LINES: usize = 200;
const MAX_FILES: usize = 32;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileEdit {
    path: String,
    edits: Vec<Replacement>,
    edit_range: Option<String>,
}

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

pub(super) fn definitions(can_edit: bool) -> Vec<Tool> {
    let path = json!({"type":"string","description":"Absolute path or path relative to the session directory. Use an absolute path outside the project, without .. or symlinks."});
    let include_ignored = json!({"type":"boolean","description":"Include paths skipped by .gitignore and build/cache filters. Protected paths and links stay excluded."});
    let exclude = json!({"type":"string","description":"Skip matching files or subdirectories using a glob relative to path."});
    let offset = json!({"type":"integer","minimum":0,"description":"Number of results to skip. Reuse next_offset with the same filters."});
    let cursor = json!({"type":"string","description":"Copy next_cursor from a partial scan to resume it with the same path, pattern and filters."});
    let limit = json!({"type":"integer","minimum":1,"maximum":MAX_LINES,"default":MAX_LINES});
    let mut tools = vec![
        function(
            "read",
            "Inspect files, images or one directory. Use path=. to list the working directory. For large files, read up to 200 lines at a time using 1-based start_line and end_line.",
            json!({
                "path":path, "start_line":{"type":"integer","minimum":1},
                "end_line":{"type":"integer","minimum":1},
                "start_column":{"type":"integer","minimum":1,"description":"Continue a truncated text line from this 1-based Unicode character. Provide start_line only. Cannot be combined with for_edit."},
                "for_edit":{"type":"boolean","description":"Return an edit_range for the complete lines shown. Set start_line and end_line to select a specific range."}
            }),
            &["path"],
        ),
        function(
            "stat",
            "Inspect file or directory metadata including size, permissions, modification time, text line count and line endings without reading the content into the conversation.",
            json!({"path":path}),
            &["path"],
        ),
        function(
            "grep",
            "Search UTF-8 files for a literal string (or set regex=true). Matches use path:line:text and context uses path-line-text. Path defaults to the project root.",
            json!({
                "pattern":{"type":"string","minLength":1}, "path":path,
                "include":{"type":"string","description":"File glob relative to path, e.g. *.rs or src/**/*.rs. A glob without / matches file names recursively."},
                "include_ignored":include_ignored, "exclude":exclude, "offset":offset, "limit":limit,"cursor":cursor,
                "mode":{"type":"string","enum":["matches","files_with_matches","count"],"default":"matches"},
                "context_lines":{"type":"integer","minimum":0,"maximum":5},
                "case_insensitive":{"type":"boolean"}, "regex":{"type":"boolean"}
            }),
            &["pattern"],
        ),
        function(
            "glob",
            "Find files by a glob relative to path. A glob without / searches file names recursively. Path defaults to the project root. Set include_ignored to search build and cache directories.",
            json!({"pattern":{"type":"string","minLength":1}, "path":path, "include_ignored":include_ignored,
                "exclude":exclude,"offset":offset,"limit":limit,"cursor":cursor,"mode":{"type":"string","enum":["matches","count"],"default":"matches"}}),
            &["pattern"],
        ),
    ];
    if can_edit {
        let old = json!({"type":"string","minLength":1,"description":"Exact original text without read line numbers. Include enough context for a unique match."});
        let new = json!({"type":"string","description":"Replacement text. Use an empty string to delete the match."});
        let all = json!({"type":"boolean","description":"Replace every non-overlapping match instead of requiring a unique match."});
        let edits = json!({"type":"array","minItems":1,"maxItems":edit::MAX_EDITS,"items":{
            "type":"object", "additionalProperties":false,
            "properties":{"old_string":old,"new_string":new,"replace_all":all},
            "required":["old_string","new_string"]
        }});
        let range = json!({"type":"string","description":"Optional edit_range from read(for_edit=true). Rejects stale reads and restricts matching to the displayed lines."});
        tools.push(function(
            "edit",
            "Change existing UTF-8 files up to 1 MiB. LF input preserves CRLF. Use path with old_string and new_string or an edits array. For multiple files use files alone. Non-overlapping changes match the original text. All files are checked before writing, with rollback on failure.",
            json!({
                "path":path, "old_string":old, "new_string":new, "replace_all":all,
                "edit_range":range, "edits":edits,
                "files":{"type":"array","minItems":1,"maxItems":MAX_FILES,"items":{
                    "type":"object","additionalProperties":false,"required":["path","edits"],
                    "properties":{"path":path,"edits":edits,"edit_range":range}
                }}
            }),
            &[],
        ));
        tools.push(function(
            "write",
            "Create or intentionally replace an entire UTF-8 file up to 1 MiB, creating missing parent directories. Prefer edit for targeted changes.",
            json!({"path":path,"content":{"type":"string"}}),
            &["path", "content"],
        ));
        tools.push(function("move", "Move or rename one regular file to a new path on the same filesystem. The destination directory must exist. Never overwrites.",json!({"path":path,"destination":path}), &["path","destination"]));
        tools.push(function("delete", "Delete one regular file only when the user requested its removal. Directories and links are rejected.", json!({"path":path}), &["path"]));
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
        start_column: Option<usize>,
        #[serde(default)]
        for_edit: bool,
    },
    Stat {
        path: String,
    },
    Move {
        path: String,
        destination: String,
    },
    Delete {
        path: String,
    },
    Grep {
        #[serde(default = "root_path")]
        path: String,
        pattern: String,
        include: Option<String>,
        cursor: Option<String>,
        exclude: Option<String>,
        mode: Option<String>,
        offset: Option<usize>,
        limit: Option<usize>,
        #[serde(default)]
        include_ignored: bool,
        #[serde(default)]
        context_lines: usize,
        #[serde(default)]
        case_insensitive: bool,
        #[serde(default)]
        regex: bool,
    },
    Glob {
        #[serde(default = "root_path")]
        path: String,
        pattern: String,
        cursor: Option<String>,
        exclude: Option<String>,
        mode: Option<String>,
        offset: Option<usize>,
        limit: Option<usize>,
        #[serde(default)]
        include_ignored: bool,
    },
    Edit {
        files: Option<Vec<FileEdit>>,
        path: Option<String>,
        old_string: Option<String>,
        new_string: Option<String>,
        replace_all: Option<bool>,
        edits: Option<Vec<Replacement>>,
        edit_range: Option<String>,
    },
    Write {
        path: String,
        content: String,
    },
}

fn root_path() -> String {
    ".".into()
}

fn check_profile(file: &File, profile: Option<(u64, u64)>) -> Result<()> {
    if let Some(id) = profile {
        ensure!(identity(file)? != id, "protected path");
    }
    Ok(())
}

#[cfg(unix)]
fn identity(file: &File) -> Result<(u64, u64)> {
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino()))
}
#[cfg(windows)]
use crate::winfs::id as identity;

fn allowed(name: &str) -> bool {
    #[cfg(windows)]
    let lowered = name.to_ascii_lowercase();
    #[cfg(windows)]
    let name = lowered.as_str();
    #[cfg(windows)]
    if !crate::winfs::valid_name(name) {
        return false;
    }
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

pub(super) fn components(path: &str) -> Result<Vec<&str>> {
    ensure!(!path.is_empty() && path.len() <= MAX_PATH, "invalid path");
    #[cfg(windows)]
    if Path::new(path).has_root()
        || matches!(
            Path::new(path).components().next(),
            Some(Component::Prefix(_))
        )
    {
        crate::winfs::drive_root(Path::new(path))?;
    }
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
            #[cfg(unix)]
            Component::Prefix(_) => bail!("invalid path prefix"),
            #[cfg(windows)]
            Component::Prefix(_) => (),
        }
    }
    // Virtual files can look regular and expose live process data.
    #[cfg(unix)]
    if Path::new(path).is_absolute() {
        ensure!(
            !matches!(parts.first(), Some(&"proc" | &"sys" | &"dev")),
            "protected path"
        );
    }
    ensure!(parts.len() <= MAX_DEPTH, "path too deep");
    Ok(parts)
}

#[cfg(windows)]
pub(super) use crate::winfs::open_child as open;

#[cfg(windows)]
fn single_link(file: &File, _: &std::fs::Metadata) -> Result<bool> {
    Ok(winx::winapi_util::file::information(file)?.number_of_links() == 1)
}
#[cfg(unix)]
fn single_link(_: &File, meta: &std::fs::Metadata) -> Result<bool> {
    Ok(meta.nlink() == 1)
}

#[cfg(unix)]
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

fn page<'a>(
    lines: impl Iterator<Item = &'a str>,
    start: usize,
    end: usize,
    column: Option<usize>,
) -> Result<String> {
    let mut out = String::new();
    for (offset, line) in lines.skip(start - 1).take(end - start + 1).enumerate() {
        let number = start + offset;
        let line = if let Some(col) = column.filter(|&col| col > 1) {
            let (index, _) = line
                .char_indices()
                .nth(col - 1)
                .context("start_column is past end of line")?;
            &line[index..]
        } else {
            line
        };
        // Start a fresh page when the next line no longer fits.
        if offset >= MAX_LINES || (offset > 0 && out.len() + line.len() + 24 > MAX_TEXT) {
            out.push_str("[more lines available]\n");
            break;
        }
        let limit = line.floor_char_boundary(MAX_TEXT - 24);
        writeln!(out, "{number}\t{}", &line[..limit])?;
        if limit < line.len() {
            let next = column.unwrap_or(1) + line[..limit].chars().count();
            writeln!(
                out,
                "[line truncated, continue with start_line={number} start_column={next}]"
            )?;
            break;
        }
    }
    Ok(out)
}

#[derive(Default)]
struct DirectoryEntries {
    names: Vec<String>,
    scanned: usize,
    unreadable: usize,
    truncated: bool,
}

#[cfg(windows)]
fn directory_entries(file: &File, skip: usize, limit: usize) -> Result<DirectoryEntries> {
    let mut entries = DirectoryEntries::default();
    for entry in std::fs::read_dir(crate::winfs::path(file)?)?.skip(skip) {
        if entries.scanned == limit {
            entries.truncated = true;
            break;
        }
        entries.scanned += 1;
        let Ok(name) = entry?.file_name().into_string() else {
            continue;
        };
        if !allowed(&name) {
            continue;
        }
        match open(file, &name, false) {
            Ok(child) if child.metadata()?.is_dir() => entries.names.push(format!("{name}/")),
            Ok(_) => entries.names.push(name),
            Err(_) => entries.unreadable += 1,
        }
    }
    entries.names.sort_unstable();
    Ok(entries)
}

// A trailing slash marks directories and keeps the order of full paths stable.
#[cfg(unix)]
fn directory_entries(file: &File, mut skip: usize, limit: usize) -> Result<DirectoryEntries> {
    let mut entries = DirectoryEntries::default();
    for entry in Dir::read_from(file)? {
        let entry = entry?;
        if matches!(entry.file_name().to_bytes(), b"." | b"..") {
            continue;
        }
        if skip != 0 {
            skip -= 1;
            continue;
        }
        if entries.scanned == limit {
            entries.truncated = true;
            break;
        }
        entries.scanned += 1;
        let Ok(name) = entry.file_name().to_str() else {
            continue;
        };
        if !allowed(name) {
            continue;
        }
        let Ok(stat) = fs::statat(file, name, AtFlags::SYMLINK_NOFOLLOW) else {
            entries.unreadable += 1;
            continue;
        };
        match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory => entries.names.push(format!("{name}/")),
            FileType::RegularFile if stat.st_nlink == 1 => entries.names.push(name.to_owned()),
            _ => (),
        }
    }
    entries.names.sort_unstable();
    Ok(entries)
}

fn read(file: &File, start: usize, end: usize, column: Option<usize>) -> Result<Output> {
    if file.metadata()?.is_dir() {
        ensure!(column.is_none(), "start_column requires a text file");
        let entries = directory_entries(file, 0, MAX_ENTRIES)?;
        let mut out = page(entries.names.iter().map(String::as_str), start, end, None)?;
        if entries.truncated {
            out.push_str("[directory truncated]\n");
        }
        return Ok(Output::Annotated(out, Preview::Directory));
    }
    let data = bytes(file)?;
    if let Some(mime) = image_mime(&data) {
        ensure!(column.is_none(), "start_column requires a text file");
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
    let mut out = page(text.lines(), start, end, column)?;
    if text.is_empty() {
        out.push_str("[empty file]\n");
    } else if out.is_empty() {
        writeln!(out, "[past end of file, {} lines]", text.lines().count())?;
    } else {
        note_endings(&text, start, &mut out);
    }
    Ok(Output::Text(out))
}

// Numbered reads omit CRs from CRLF. In mixed files, report the exact
// boundaries needed to reconstruct the original text for a multiline edit.
fn note_endings(text: &str, start: usize, out: &mut String) {
    if !text.contains("\r\n") {
        return;
    }
    if edit::is_pure_crlf(text) {
        out.push_str("[CRLF]\n");
        return;
    }
    let count = out.lines().filter(|s| s.contains('\t')).count();
    let crlf: Vec<_> = text
        .split_inclusive('\n')
        .skip(start - 1)
        .take(count)
        .enumerate()
        .filter(|(_, line)| line.ends_with("\r\n"))
        .map(|(offset, _)| (start + offset).to_string())
        .collect();
    let list = if crlf.is_empty() {
        "none".to_owned()
    } else {
        crlf.join(", ")
    };
    out.push_str(&format!(
        "[mixed line endings, CRLF after displayed lines {list}, match line endings exactly]\n"
    ));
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

#[cfg(unix)]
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
    fn acquire(file: &'a File) -> Result<Self> {
        file.try_lock()
            .context("another edit of this file is in progress")?;
        Ok(Self(file))
    }
}
impl Drop for EditLock<'_> {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn open_parent<'a>(
    ws: &Workspace,
    profile: Option<(u64, u64)>,
    path: &'a str,
    create_dirs: bool,
) -> Result<(File, Option<&'a str>)> {
    let mut parts = components(path)?;
    let leaf = parts.pop();
    let mut dir = if Path::new(path).is_absolute() {
        ws.verify()?;
        #[cfg(unix)]
        let root = File::open("/")?;
        #[cfg(windows)]
        let root = crate::winfs::open_dir(&crate::winfs::drive_root(Path::new(path))?)?;
        root
    } else {
        ws.open_root()?
    };
    // A custom XH_HOME need not be named .xh. Check each opened directory.
    check_profile(&dir, profile)?;
    for part in &parts {
        dir = match open(&dir, part, true) {
            #[cfg(windows)]
            Err(e) if create_dirs && crate::winfs::missing(&e) => {
                let child = crate::winfs::path(&dir)?.join(part);
                if let Err(err) = std::fs::create_dir(child)
                    && err.kind() != std::io::ErrorKind::AlreadyExists
                {
                    return Err(err.into());
                }
                open(&dir, part, true)?
            }
            #[cfg(unix)]
            Err(e)
                if create_dirs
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
        check_profile(&dir, profile)?;
    }
    Ok((dir, leaf))
}

fn open_source(ws: &Workspace, profile: Option<(u64, u64)>, path: &str) -> Result<File> {
    let (dir, leaf) = open_parent(ws, profile, path, false)?;
    let file = match leaf {
        Some(name) => open(&dir, name, false)?,
        None => dir,
    };
    check_profile(&file, profile)?;
    Ok(file)
}

// Lock the original inode while building a replacement. The final identity
// check detects a renamed target. New paths use atomic create-if-absent.
#[cfg(unix)]
fn mutate(
    ws: &Workspace,
    profile: Option<(u64, u64)>,
    path: &str,
    create: bool,
    transform: impl FnOnce(Option<&str>) -> Result<String>,
) -> Result<Output> {
    use crate::protocol::ToolMode;
    ensure!(
        matches!(ws.mode, ToolMode::Edit | ToolMode::Full),
        "file changes are disabled"
    );
    let (dir, leaf) = open_parent(ws, profile, path, create)?;
    let leaf = leaf.context("file path required")?;
    let file = match fs::statat(&dir, leaf, AtFlags::SYMLINK_NOFOLLOW) {
        Err(rustix::io::Errno::NOENT) if create => None,
        Err(rustix::io::Errno::NOENT) => bail!("edit requires an existing file"),
        Err(e) => return Err(e.into()),
        Ok(_) => Some(open(&dir, leaf, false)?),
    };
    let previous = file.as_ref().map(File::metadata).transpose()?;
    if let Some(meta) = &previous {
        ensure!(meta.is_file(), "expected an existing regular file");
    }
    let lock = file.as_ref().map(EditLock::acquire).transpose()?;
    let created = previous.is_none();
    let before = file.as_ref().and_then(preview_text);
    let content = transform(before.as_deref())?;
    let result = write_file(&dir, leaf, &content, previous)?;
    drop(lock);
    let diff = edit_diff::build(created, before.as_deref(), &content);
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

pub(super) fn execute(
    ws: &Workspace,
    profile: Option<(u64, u64)>,
    name: &str,
    args: Value,
) -> Result<Output> {
    // Report how to correct the call without echoing argument values into the error.
    let request: Request = serde_json::from_value(json!({"name":name,"args":args}))
        .context(match name {
            "stat" | "delete" => "expected one path",
            "move" => "expected path and destination",
            "edit" => "invalid edit arguments. Supply path and either old_string + new_string or edits, or files for a batch. Use write for a complete file",
            "write" => "invalid write arguments. Supply path and the complete content as strings",
            "read" => "invalid read arguments. Supply path and optional positive start_line, end_line, start_column or boolean for_edit",
            "grep" | "glob" => "invalid search arguments. Supply a string pattern and only the options in the tool definition",
            _ => "unknown file tool",
        })?;
    match request {
        Request::Stat { path } => ops::stat(ws, profile, &path),
        Request::Move { path, destination } => move_file(ws, profile, &path, &destination),
        Request::Delete { path } => delete(ws, profile, &path),
        Request::Write { path, content } => {
            ensure!(
                content.len() <= MAX_FILE as usize && !content.contains('\0'),
                "oversized or binary file"
            );
            mutate(ws, profile, &path, true, |_| Ok(content))
        }
        Request::Edit {
            files: Some(files),
            path: None,
            old_string: None,
            new_string: None,
            replace_all: None,
            edits: None,
            edit_range: None,
        } => apply_batch(ws, profile, files),
        Request::Edit { files: Some(_), .. } => bail!("files must be supplied alone"),
        Request::Edit {
            files: None,
            path,
            old_string,
            new_string,
            replace_all,
            edits,
            edit_range,
        } => {
            let path = path.context("edit requires path or files")?;
            let edits = match (edits, old_string, new_string, replace_all) {
                (Some(batch), None, None, None) => batch,
                (None, Some(old_string), Some(new_string), all) => vec![Replacement {
                    old_string,
                    new_string,
                    replace_all: all.unwrap_or(false),
                }],
                _ => bail!("provide old_string and new_string or an edits array, not both"),
            };
            mutate(ws, profile, &path, false, |before| {
                let original = before.context("edit requires a UTF-8 text file up to 1 MiB")?;
                match edit_range {
                    Some(token) => guard::apply(&path, original, &token, &edits),
                    None => edit::apply(original, &edits),
                }
            })
        }
        Request::Read {
            path,
            start_line,
            end_line,
            start_column,
            for_edit,
        } => {
            let (start, end) = range(start_line, end_line)?;
            if let Some(col) = start_column {
                ensure!(
                    col > 0
                        && !for_edit
                        && start_line.is_some()
                        && end_line.is_none_or(|end| end == start),
                    "start_column requires one start_line, a positive column and no for_edit"
                );
            }
            let file = open_source(ws, profile, &path)?;
            if for_edit {
                return guard::read(&file, &path, start, end_line);
            }
            read(
                &file,
                start,
                if start_column.is_some() { start } else { end },
                start_column,
            )
        }
        Request::Glob {
            path,
            pattern,
            include_ignored,
            exclude,
            mode,
            offset,
            limit,
            cursor,
        } => search::run(
            &open_source(ws, profile, &path)?,
            &path,
            profile,
            search::Query::Glob { pattern: &pattern },
            search::Options {
                include_ignored,
                cursor: cursor.as_deref(),
                exclude: exclude.as_deref(),
                mode: mode.as_deref().unwrap_or("matches"),
                offset: offset.unwrap_or(0),
                limit: limit.unwrap_or(MAX_LINES),
            },
        ),
        Request::Grep {
            path,
            pattern,
            include,
            exclude,
            mode,
            offset,
            limit,
            cursor,
            include_ignored,
            context_lines,
            case_insensitive,
            regex,
        } => search::run(
            &open_source(ws, profile, &path)?,
            &path,
            profile,
            search::Query::Grep {
                pattern: &pattern,
                include: include.as_deref(),
                context_lines,
                case_insensitive,
                regex,
            },
            search::Options {
                include_ignored,
                cursor: cursor.as_deref(),
                exclude: exclude.as_deref(),
                mode: mode.as_deref().unwrap_or("matches"),
                offset: offset.unwrap_or(0),
                limit: limit.unwrap_or(MAX_LINES),
            },
        ),
    }
}

#[cfg(all(test, unix))]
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
        let (_tmp, ws) = setup(ToolMode::Full)?;
        let path = ws.root.join("a");
        std::fs::write(&path, "before")?;
        std::fs::write(ws.root.join("b"), "before")?;
        let file = File::open(&path)?;
        let lock = EditLock::acquire(&file)?;
        let other = File::open(&path)?;
        let _inherited = file.try_clone()?;
        assert!(EditLock::acquire(&other).is_err());
        let change = |path| {
            run(
                &ws,
                "edit",
                json!({"path":path,"old_string":"before","new_string":"after"}),
            )
        };
        assert!(change("a").is_err());
        assert!(run(&ws, "write", json!({"path":"a","content":"bad"})).is_err());
        change("b")?;
        run(&ws, "write", json!({"path":"c","content":"new"}))?;
        assert_eq!(std::fs::read_to_string(&path)?, "before");
        assert_eq!(std::fs::read_to_string(ws.root.join("b"))?, "after");
        drop(lock);
        drop(file);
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
                "write",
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
        run(&ws, "write", json!({"path":"many","content":many}))?;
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

        for name in ["write_file", "list_files", "grep_files", "edit_file"] {
            assert!(run(&ws, name, json!({})).is_err());
        }
        assert!(run(&ws, "read", json!({"path":"dir","extra":1})).is_err());

        std::fs::write(root.join(".env"), "hidden")?;
        symlink(tmp.path(), root.join("escape"))?;
        symlink(root.join("dir/note"), root.join("note_link"))?;
        std::fs::hard_link(root.join(".env"), root.join("link"))?;
        assert!(components("/")?.is_empty());
        assert!(run(&ws, "write", json!({"path":"/", "content":"bad"})).is_err());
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
            assert!(run(&ws, "write", json!({"path":path,"content":"bad"})).is_err());
            assert!(
                run(
                    &ws,
                    "edit",
                    json!({"path":path,"old_string":"hidden","new_string":"bad"})
                )
                .is_err()
            );
            for name in ["grep", "glob"] {
                assert!(run(&ws, name, json!({"path":path, "pattern":"hidden"})).is_err());
            }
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
            run(&ws, "write", json!({"path":target,"content":"changed"}))?;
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
                run(&ws, "write", json!({"path":path, "content":"bad"})).is_err(),
                "{name}"
            );
        }
        std::fs::hard_link(&file, parent.join("other"))?;
        assert!(run(&ws, "read", json!({"path":file})).is_err());
        assert!(run(&ws, "write", json!({"path":file,"content":"bad"})).is_err());
        assert!(
            run(
                &ws,
                "edit",
                json!({"path":file,"old_string":"changed","new_string":"bad"})
            )
            .is_err()
        );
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
    fn definitions_separate_read_search_edit_and_write() -> Result<()> {
        let names = |can_edit| {
            definitions(can_edit)
                .into_iter()
                .map(|d| d.name)
                .collect::<Vec<_>>()
        };
        assert_eq!(names(false), ["read", "stat", "grep", "glob"]);
        assert_eq!(
            names(true),
            [
                "read", "stat", "grep", "glob", "edit", "write", "move", "delete"
            ]
        );
        Ok(())
    }

    #[test]
    fn edit_keeps_executable_bits_without_copying_special_bits() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Edit)?;
        let path = ws.root.join("script");
        std::fs::write(&path, "before")?;
        std::fs::set_permissions(&path, Permissions::from_mode(0o1751))?;
        run(
            &ws,
            "edit",
            json!({"path":"script","old_string":"before","new_string":"after"}),
        )?;
        assert_eq!(std::fs::metadata(path)?.mode() & 0o7777, 0o751);
        Ok(())
    }

    #[test]
    fn edit_is_atomic_preserves_mode_and_rejects_concurrent_changes() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Edit)?;
        let root = &ws.root;
        assert_eq!(
            run(&ws, "write", json!({"path":"dir/note","content":"first"}))?,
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
            run(
                &ws,
                "edit",
                json!({"path":"dir/note","old_string":"first","new_string":"second"})
            )?,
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
                "write",
                json!({"path":"dir/note","content":"x".repeat(MAX_FILE as usize + 1)})
            )
            .is_err()
        );
        assert!(run(&ws, "write", json!({"path":"dir/note","content":"a\u{0}b"})).is_err());
        assert_eq!(std::fs::read_to_string(root.join("dir/note"))?, "second");
        assert!(run(&ws, "write", json!({"path":".","content":"x"})).is_err());
        assert!(run(&ws, "write", json!({"path":"dir","content":"x"})).is_err());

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
            "write",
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
            json!({"path":"diff.txt","edits":[
                {"old_string":"line2", "new_string":"TWO"},
                {"old_string":"line5", "new_string":"FIVE"}
            ]}),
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
        let binary = run(&ws, "write", json!({"path":"binary","content":"text\n"}))?;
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
        let oversized = run(&ws, "write", json!({"path":"large","content":"small"}))?;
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
        let huge = run(&ws, "write", json!({"path":"many","content":"tiny"}))?;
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
        let created = run(&ws, "write", json!({"path":"capped","content":capped}))?;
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
    fn invalid_edits_never_create_or_replace_a_file() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Edit)?;
        let file = ws.root.join("src.txt");
        std::fs::write(&file, "before")?;
        for args in [
            json!({"path":"src.txt","content":"legacy"}),
            json!({"path":"src.txt","old_string":"before","new_string":"after","edits":[]}),
            json!({"path":"src.txt","edits":[],"replace_all":true}),
            json!({"path":"src.txt","old_string":"before"}),
            json!({"path":"missing/new.txt","old_string":"before","new_string":"after"}),
        ] {
            assert!(run(&ws, "edit", args).is_err());
        }
        assert_eq!(std::fs::read_to_string(file)?, "before");
        assert!(!ws.root.join("missing").exists());
        Ok(())
    }

    #[test]
    fn mixed_endings_are_identifiable_for_exact_edits() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Edit)?;
        let path = ws.root.join("mixed.txt");
        std::fs::write(&path, "a\r\nb\nc\r\nd\n")?;
        let page = text(run(&ws, "read", json!({"path":"mixed.txt"}))?);
        assert!(page.contains("CRLF after displayed lines 1, 3,"));
        let page = text(run(
            &ws,
            "read",
            json!({"path":"mixed.txt", "start_line":2,"for_edit":true}),
        )?);
        assert!(page.contains("CRLF after displayed lines 3,"));
        let (_, token) = page.split_once("edit_range: ").unwrap();
        run(
            &ws,
            "edit",
            json!({"path":"mixed.txt","old_string":"b\nc\r\nd","new_string":"B\nC\r\nD","edit_range":token.trim()}),
        )?;
        assert_eq!(std::fs::read(&path)?, b"a\r\nB\nC\r\nD\n");
        Ok(())
    }

    #[test]
    fn open_ended_edit_ranges_cover_only_displayed_lines() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Edit)?;
        let path = ws.root.join("page");
        std::fs::write(&path, format!("{}unseen\n", "repeated\n".repeat(MAX_LINES)))?;
        let page = text(run(&ws, "read", json!({"path":"page","for_edit":true}))?);
        assert!(page.contains("[more lines available]") && !page.contains("unseen"));
        let (_, token) = page.split_once("edit_range: ").unwrap();
        let apply = |token: &str| {
            run(
                &ws,
                "edit",
                json!({"path":"page","old_string":"unseen","new_string":"updated","edit_range":token.trim()}),
            )
        };
        assert!(apply(token).is_err());
        let last = text(run(
            &ws,
            "read",
            json!({"path":"page","start_line":201,"for_edit":true}),
        )?);
        assert!(last.starts_with("201\tunseen\n"));
        apply(last.split_once("edit_range: ").unwrap().1)?;
        assert!(std::fs::read_to_string(&path)?.ends_with("updated\n"));
        for args in [
            json!({"path":"page","start_column":2}),
            json!({"path":"page","start_line":1,"start_column":0}),
            json!({"path":"page","start_line":1,"start_column":1,"for_edit":true}),
            json!({"path":"page","start_line":1,"start_column":1,"end_line":2}),
            json!({"path":"page","start_line":usize::MAX,"for_edit":true}),
        ] {
            assert!(run(&ws, "read", args).is_err());
        }
        Ok(())
    }

    #[test]
    fn edit_range_scopes_duplicate_text_and_rejects_stale_reads() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Full)?;
        let path = ws.root.join("lines");
        std::fs::write(&path, "重复\r\n重复\r\n尾行")?;
        let read_range = |n| {
            run(
                &ws,
                "read",
                json!({"path":"lines", "for_edit":true, "start_line":2, "end_line":n}),
            )
            .map(text)
        };
        assert!(read_range(4).is_err());
        let page = read_range(2)?;
        let token = page
            .strip_prefix("2\t重复\n[CRLF]\nedit_range: ")
            .unwrap()
            .trim();
        let apply = |old, replacement| {
            run(
                &ws,
                "edit",
                json!({"path":"lines","old_string":old,"new_string":replacement,"edit_range":token}),
            )
        };
        assert!(apply("尾行", "bad").is_err());
        apply("重复", "changed")?;
        assert_eq!(std::fs::read_to_string(&path)?, "重复\r\nchanged\r\n尾行");
        assert!(apply("changed", "bad").is_err());
        let current = read_range(2)?;
        let token = current
            .lines()
            .last()
            .unwrap()
            .strip_prefix("edit_range: ")
            .unwrap();
        std::fs::write(&path, "重复\r\nchanged\r\n并发")?;
        assert!(
            run(
                &ws,
                "edit",
                json!({"path":"lines","old_string":"changed","new_string":"bad","edit_range":token})
            )
            .is_err()
        );
        assert_eq!(std::fs::read_to_string(&path)?, "重复\r\nchanged\r\n并发");
        Ok(())
    }
}
