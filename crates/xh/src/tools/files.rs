//! Workspace-relative operations. Walk directory descriptors with NOFOLLOW
//! so a symlink cannot redirect a checked path between lookup and opening.
use super::function;
use crate::protocol::Workspace;
use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fmt::Write as _,
    fs::File,
    io::{Read, Write},
    os::unix::fs::MetadataExt,
    path::{Component, Path},
};
use uuid::Uuid;

const MAX_FILE: u64 = 1024 * 1024;
const MAX_TEXT: usize = 48 * 1024;
const MAX_ENTRIES: usize = 4000;

pub(super) fn definitions(write: bool) -> Vec<Value> {
    let path = json!({"type":"string","description":"Workspace-relative path"});
    let text = json!({"type":"string"});
    let mut tools = vec![
        function(
            "read_file",
            "Read a UTF-8 file with line numbers. Line numbers start at 1. Up to 200 lines per call.",
            json!({"path":path,"start_line":{"type":"integer","minimum":1},"end_line":{"type":"integer","minimum":1}}),
            &["path"],
        ),
        function(
            "list_files",
            "List files recursively below a relative directory, default .",
            json!({"path":path}),
            &[],
        ),
        function(
            "grep_files",
            "Search a file or directory for a literal string. Returns path, line number and text.",
            json!({"path":path,"pattern":text}),
            &["pattern"],
        ),
    ];
    if write {
        tools.push(function(
            "write_file",
            "Create or replace a UTF-8 file, creating missing parent directories.",
            json!({"path":path,"content":text}),
            &["path", "content"],
        ));
        tools.push(function(
            "edit_file",
            "Replace exactly one unique literal occurrence in an existing UTF-8 file.",
            json!({"path":path,"old_string":text,"new_string":text}),
            &["path", "old_string", "new_string"],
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
    ReadFile {
        path: String,
        start_line: Option<usize>,
        end_line: Option<usize>,
    },
    WriteFile {
        path: String,
        content: String,
    },
    EditFile {
        path: String,
        old_string: String,
        new_string: String,
    },
    ListFiles {
        path: Option<String>,
    },
    GrepFiles {
        path: Option<String>,
        pattern: String,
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
            Component::CurDir => (),
            Component::Normal(name) => {
                let name = name.to_str().context("invalid path")?;
                ensure!(allowed(name), "protected path");
                parts.push(name);
            }
            _ => bail!("use a relative path inside the workspace"),
        }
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

fn text(file: &File) -> Result<String> {
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.len() <= MAX_FILE,
        "expected a regular text file up to 1 MiB"
    );
    let mut data = String::new();
    file.take(MAX_FILE + 1).read_to_string(&mut data)?;
    ensure!(
        data.len() <= MAX_FILE as usize && !data.contains('\0'),
        "oversized or binary file"
    );
    Ok(data)
}

fn write(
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
            fs::fchmod(&file, Mode::from_raw_mode(meta.mode() & 0o777))?;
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

#[derive(Default)]
struct Search {
    visited: usize,
    files: usize,
    hits: usize,
    output: String,
    truncated: bool,
}
impl Search {
    fn visit(
        &mut self,
        file: &File,
        path: &str,
        pattern: Option<&str>,
        depth: usize,
    ) -> Result<()> {
        if file.metadata()?.is_file() {
            self.files += 1;
            if let Some(needle) = pattern {
                if let Ok(contents) = text(file) {
                    for (i, line) in contents.lines().enumerate() {
                        if line.contains(needle) {
                            self.hits += 1;
                            writeln!(
                                self.output,
                                "{path}:{}:{}",
                                i + 1,
                                &line[..line.floor_char_boundary(2048)]
                            )?;
                            if self.hits >= 200 || self.output.len() >= MAX_TEXT {
                                self.truncated = true;
                                break;
                            }
                        }
                    }
                }
            } else {
                writeln!(self.output, "{path}")?;
            }
            return Ok(());
        }
        if depth >= 20 {
            self.truncated = true;
            return Ok(());
        }
        let mut entries = Vec::new();
        for entry in Dir::read_from(file)? {
            if self.visited >= MAX_ENTRIES {
                self.truncated = true;
                break;
            }
            self.visited += 1;
            let entry = entry?;
            let Ok(name) = entry.file_name().to_str() else {
                continue;
            };
            if !matches!(name, "." | ".." | "target" | "node_modules" | "__pycache__")
                && allowed(name)
            {
                entries.push(name.to_owned());
            }
        }
        entries.sort_unstable();
        for name in entries {
            if self.files >= 500 || self.hits >= 200 || self.output.len() >= MAX_TEXT {
                self.truncated = true;
                break;
            }
            if let Ok(child) = open(file, &name, false) {
                let next = if path.is_empty() {
                    name
                } else {
                    format!("{path}/{name}")
                };
                self.visit(&child, &next, pattern, depth + 1)?;
            }
        }
        Ok(())
    }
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

pub(super) fn execute(ws: &Workspace, name: &str, args: Value) -> Result<String> {
    let request: Request = serde_json::from_value(json!({"name":name,"args":args}))
        .context("invalid file tool arguments")?;
    let path = match &request {
        Request::ReadFile { path, .. }
        | Request::EditFile { path, .. }
        | Request::WriteFile { path, .. } => path.as_str(),
        Request::ListFiles { path } | Request::GrepFiles { path, .. } => {
            path.as_deref().unwrap_or(".")
        }
    };
    let mut parts = components(path)?;
    let leaf = parts.pop();
    let mut dir = ws.open_root()?;
    for part in &parts {
        if matches!(request, Request::WriteFile { .. }) {
            match fs::mkdirat(&dir, *part, Mode::from_raw_mode(0o755)) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => (),
                Err(e) => return Err(e.into()),
            }
        }
        dir = open(&dir, part, true)?;
    }
    let _lock = matches!(
        request,
        Request::WriteFile { .. } | Request::EditFile { .. }
    )
    .then(|| EditLock::acquire(&dir))
    .transpose()?;
    let Some(leaf) = leaf else {
        ensure!(
            matches!(
                request,
                Request::ListFiles { .. } | Request::GrepFiles { .. }
            ),
            "file path required"
        );
        return search(&dir, "", &request);
    };
    if let Request::WriteFile { content, .. } = &request {
        let previous = match fs::statat(&dir, leaf, AtFlags::SYMLINK_NOFOLLOW) {
            Err(rustix::io::Errno::NOENT) => None,
            Err(e) => return Err(e.into()),
            Ok(_) => Some(open(&dir, leaf, false)?.metadata()?),
        };
        return write(&dir, leaf, content, previous);
    }
    let file = open(&dir, leaf, false)?;
    match &request {
        Request::ReadFile {
            start_line,
            end_line,
            ..
        } => {
            let contents = text(&file)?;
            let start = start_line.unwrap_or(1);
            let end = end_line.unwrap_or(usize::MAX);
            ensure!(start > 0 && start <= end, "invalid line range");
            let mut out = String::new();
            for (i, line) in contents
                .lines()
                .enumerate()
                .skip(start - 1)
                .take(end - start + 1)
            {
                if i - (start - 1) >= 200 || out.len() >= MAX_TEXT {
                    out.push_str("[more lines available]\n");
                    break;
                }
                writeln!(out, "{}\t{}", i + 1, line)?;
            }
            Ok(out)
        }
        Request::EditFile {
            old_string,
            new_string,
            ..
        } => {
            ensure!(!old_string.is_empty(), "old_string cannot be empty");
            let original = file.metadata()?;
            let data = text(&file)?;
            let at = data.find(old_string).context("no matching text")?;
            ensure!(data.rfind(old_string) == Some(at), "match is not unique");
            let updated = data.replacen(old_string, new_string, 1);
            write(&dir, leaf, &updated, Some(original))
        }
        _ => search(&file, path, &request),
    }
}

fn search(file: &File, path: &str, request: &Request) -> Result<String> {
    let pattern = match request {
        Request::GrepFiles { pattern, .. } => {
            ensure!(
                !pattern.is_empty() && pattern.len() <= 1024,
                "invalid search pattern"
            );
            Some(pattern.as_str())
        }
        _ => None,
    };
    let mut search = Search::default();
    search.visit(file, path, pattern, 0)?;
    if search.truncated {
        search.output.push_str("[search truncated]\n");
    }
    Ok(search.output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ToolMode;
    use std::os::unix::fs::symlink;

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
    fn page_search_and_atomic_edits_stay_in_the_workspace() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("work");
        std::fs::create_dir(&root)?;
        let ws = Workspace::at(root.canonicalize()?, ToolMode::Write)?;
        let run = |name, args| execute(&ws, name, args);
        run(
            "write_file",
            json!({"path":"dir/note","content":"first\n第二行\nlast"}),
        )?;
        let page = run(
            "read_file",
            json!({"path":"dir/note","start_line":2,"end_line":2}),
        )?;
        assert!(page.contains("第二行") && !page.contains("first") && !page.contains("last"));
        run(
            "edit_file",
            json!({"path":"dir/note","old_string":"last","new_string":"first"}),
        )?;
        assert!(
            run(
                "edit_file",
                json!({"path":"dir/note","old_string":"first","new_string":"x"})
            )
            .is_err()
        );
        assert_eq!(
            run("grep_files", json!({"pattern":"first"}))?
                .lines()
                .count(),
            2
        );
        std::fs::write(root.join(".env"), "hidden")?;
        symlink(tmp.path(), root.join("escape"))?;
        std::fs::hard_link(root.join(".env"), root.join("link"))?;
        for path in [
            "..",
            "/",
            "escape/note",
            ".env",
            ".git/config",
            "link",
            "./.xh/settings.json",
        ] {
            assert!(run("read_file", json!({"path":path})).is_err());
            assert!(run("write_file", json!({"path":path,"content":"bad"})).is_err());
        }
        assert!(!tmp.path().join("note").exists());
        assert_eq!(run("list_files", json!({}))?.trim(), "dir/note");
        let dir = ws.open_root()?;
        let before = std::fs::metadata(root.join("dir/note"))?;
        std::fs::write(root.join("dir/note"), "new contents")?;
        assert!(write(&open(&dir, "dir", true)?, "note", "lost", Some(before)).is_err());
        assert_eq!(
            std::fs::read_to_string(root.join("dir/note"))?,
            "new contents"
        );
        Ok(())
    }
}
