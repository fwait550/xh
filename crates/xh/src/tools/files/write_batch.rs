//! A batch retains the original file handles and locks through rollback. New
//! files are reserved with create_new, so a racing creator is never overwritten.
use super::{
    EditLock, MAX_FILE, MAX_FILES, Output, WriteFile, check_cancelled, edit_diff, identity,
    open_file, preview_text, resolve, worker::open_unchecked, write,
};
use crate::{
    detail::Preview,
    protocol::{ToolMode, Workspace},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, ErrorKind, Read, Seek, Write},
    path::{Path, PathBuf},
};
use tempfile::SpooledTempFile;

pub(super) fn batch(ws: &Workspace, files: Vec<WriteFile>) -> Result<Output> {
    run(ws, files, |_| Ok(()))
}

struct Target {
    request: WriteFile,
    path: PathBuf,
    file: Option<File>,
    created: bool,
}

impl Target {
    fn inspect(ws: &Workspace, request: WriteFile) -> Result<Self> {
        crate::provider::ensure_not_compacted_placeholder("content", &request.content)?;
        ensure!(
            request.content.len() <= MAX_FILE as usize && !request.content.contains('\0'),
            "oversized or binary file"
        );
        write::ensure_size_limit(request.content.len() as u64)?;
        let path = resolve(ws, &request.path)?;
        let file = match fs::metadata(&path) {
            Ok(meta) => {
                ensure!(meta.is_file(), "expected a regular file");
                let file = open_file(File::options().read(true).write(true), &path)
                    .context("batch overwrite needs read and write access for rollback")?;
                ensure!(file.metadata()?.is_file(), "expected a regular file");
                Some(file)
            }
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        Ok(Self {
            request,
            path,
            created: file.is_none(),
            file,
        })
    }

    fn reserve(&mut self) -> Result<()> {
        if self.created {
            check_cancelled()?;
            if let Some(parent) = self.path.parent() {
                fs::create_dir_all(parent)?;
            }
            self.file = Some(open_file(
                File::options().create_new(true).read(true).write(true),
                &self.path,
            )?);
        }
        Ok(())
    }

    fn handle(&self) -> &File {
        self.file.as_ref().expect("all targets reserved")
    }

    fn verify_path(&self) -> Result<()> {
        let current = open_unchecked(File::options().read(true), &self.path)?;
        ensure!(
            identity(&current)? == identity(self.handle())?,
            "target changed during write"
        );
        Ok(())
    }

    fn preview(&self) -> Result<Preview> {
        let mut file = self.handle();
        file.rewind()?;
        let before = if self.created {
            None
        } else {
            preview_text(file)
        };
        let content = &self.request.content;
        Ok(Preview::Write {
            path: self.request.path.clone(),
            created: self.created,
            lines: content.lines().count(),
            bytes: content.len(),
            diff: edit_diff::build(self.created, before.as_deref(), content),
        })
    }

    fn verify_written(&self) -> Result<()> {
        self.verify_path()?;
        let file = self.handle();
        let expected = self.request.content.as_bytes();
        ensure!(
            file.metadata()?.len() == expected.len() as u64 && write::matches(file, expected)?,
            "file changed concurrently"
        );
        Ok(())
    }

    fn rollback(&self, backup: Option<&mut Backup>, committed: bool) -> Result<()> {
        if committed {
            self.verify_written()?;
        }
        if self.created && self.file.is_some() {
            if !committed {
                self.verify_path()?;
                ensure!(
                    self.handle().metadata()?.len() == 0,
                    "new file changed concurrently"
                );
            }
            ensure!(
                fs::symlink_metadata(&self.path)?.is_file(),
                "new file replaced by a link"
            );
            fs::remove_file(&self.path)?;
        } else if committed {
            // Cancellation stops new writes, but must not interrupt recovery.
            let backup = backup.context("missing backup")?;
            let mut file = self.handle();
            backup.data.rewind()?;
            file.rewind()?;
            ensure!(
                io::copy(&mut backup.data, &mut file)? == backup.len,
                "incomplete restore"
            );
            file.set_len(backup.len)?;
        }
        Ok(())
    }
}

// Keep small originals in memory and spill larger ones to auto-cleaned files.
// An existing target can be much larger than the 1 MiB replacement limit.
struct Backup {
    data: SpooledTempFile,
    len: u64,
}

impl Backup {
    fn save(mut file: &File) -> Result<Self> {
        let len = file.metadata()?.len();
        let mut data = tempfile::spooled_tempfile(64 * 1024);
        file.rewind()?;
        let mut buf = [0u8; 16384];
        let mut remaining = len;
        while remaining > 0 {
            check_cancelled()?;
            let n = remaining.min(buf.len() as u64) as usize;
            file.read_exact(&mut buf[..n])?;
            data.write_all(&buf[..n])?;
            remaining -= n as u64;
        }
        Ok(Self { data, len })
    }

    fn verify(&mut self, mut file: &File) -> Result<()> {
        ensure!(
            file.metadata()?.len() == self.len,
            "file size changed during write"
        );
        self.data.rewind()?;
        file.rewind()?;
        let mut saved = [0u8; 16384];
        let mut current = [0u8; 16384];
        let mut remaining = self.len;
        while remaining > 0 {
            check_cancelled()?;
            let n = remaining.min(saved.len() as u64) as usize;
            self.data.read_exact(&mut saved[..n])?;
            file.read_exact(&mut current[..n])?;
            ensure!(current[..n] == saved[..n], "file changed during write");
            remaining -= n as u64;
        }
        Ok(())
    }
}

// Resolve existing ancestors before comparing names, including symlinked
// directories. create_new also catches aliases on case-insensitive volumes.
fn key(path: &Path) -> Result<PathBuf> {
    let mut suffix = Vec::new();
    let mut parent = path;
    let mut base = loop {
        match parent.canonicalize() {
            Ok(base) => break base,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                suffix.push(parent.components().next_back().context("invalid path")?);
                parent = parent.parent().context("missing parent directory")?;
            }
            Err(e) => return Err(e.into()),
        }
    };
    for part in suffix.into_iter().rev() {
        if part == std::path::Component::ParentDir {
            base.pop();
        } else {
            base.push(part);
        }
    }
    Ok(base)
}

fn run(
    ws: &Workspace,
    files: Vec<WriteFile>,
    mut after: impl FnMut(&str) -> Result<()>,
) -> Result<Output> {
    ensure!(
        matches!(ws.mode, ToolMode::Edit | ToolMode::Full),
        "file changes are disabled"
    );
    ensure!(
        (1..=MAX_FILES).contains(&files.len()),
        "expected 1 to {MAX_FILES} files"
    );
    let mut names = Vec::new();
    let mut ids = HashSet::new();
    let mut targets = Vec::with_capacity(files.len());
    for request in files {
        check_cancelled()?;
        let name = request.path.clone();
        let target = Target::inspect(ws, request).with_context(|| name.clone())?;
        let path = key(&target.path).with_context(|| name.clone())?;
        ensure!(
            !names
                .iter()
                .any(|other: &PathBuf| other.starts_with(&path) || path.starts_with(other)),
            "{name}: duplicate or conflicting target"
        );
        names.push(path);
        if let Some(file) = &target.file {
            ensure!(ids.insert(identity(file)?), "{name}: duplicate target");
        }
        targets.push(target);
    }

    let mut backups = Vec::new();
    let mut previews = Vec::new();
    let mut locks = Vec::new();
    let mut committed = 0;
    let reserved = targets
        .iter_mut()
        .try_for_each(|t| t.reserve().with_context(|| t.request.path.clone()));
    let outcome = reserved.and_then(|_| {
        for t in &targets {
            check_cancelled()?;
            let file = t.handle();
            let name = || t.request.path.clone();
            locks.push(EditLock::acquire(file).with_context(name)?);
            t.verify_path().with_context(name)?;
            ensure!(
                !t.created || file.metadata()?.len() == 0,
                "{}: new file changed",
                name()
            );
            backups.push(Backup::save(file).with_context(name)?);
            previews.push(t.preview().with_context(name)?);
        }
        for (t, original) in targets.iter().zip(&mut backups) {
            let name = || t.request.path.clone();
            check_cancelled()?;
            t.verify_path().with_context(name)?;
            original.verify(t.handle()).with_context(name)?;
            write::overwrite(t.handle(), &t.request.content).with_context(name)?;
            committed += 1;
            t.verify_written().with_context(name)?;
            after(&t.request.path)?;
        }
        check_cancelled()?;
        Ok(())
    });
    if let Err(err) = outcome {
        let mut problems = Vec::new();
        for (i, t) in targets.iter().enumerate().rev() {
            if let Err(e) = t.rollback(backups.get_mut(i), i < committed) {
                problems.push(format!("{}: {e:#}", t.request.path));
            }
        }
        if !problems.is_empty() {
            bail!("{err:#}; rollback incomplete: {}", problems.join("; "));
        }
        return Err(err);
    }
    let bytes: usize = targets.iter().map(|t| t.request.content.len()).sum();
    let count = targets.len();
    let noun = if count == 1 { "file" } else { "files" };
    let mut summary = format!("Wrote {bytes} bytes to {count} {noun}");
    for target in &targets {
        let action = if target.created { "created" } else { "updated" };
        let path = &target.request.path;
        let end = path.floor_char_boundary(256);
        let suffix = if end == path.len() { "" } else { "…" };
        summary.push_str(&format!(
            "\n{action} {}{suffix} ({} B)",
            &path[..end],
            target.request.content.len()
        ));
    }
    Ok(Output::Annotated(summary, Preview::batch(previews)))
}

#[cfg(test)]
mod tests {
    use super::super::worker::CALLER;
    use super::*;

    fn setup() -> Result<(tempfile::TempDir, Workspace)> {
        let tmp = tempfile::tempdir()?;
        let ws = Workspace::at(tmp.path().canonicalize()?, ToolMode::Edit)?;
        Ok((tmp, ws))
    }

    fn file(path: &str, content: &str) -> WriteFile {
        WriteFile {
            path: path.into(),
            content: content.into(),
        }
    }

    #[test]
    fn creates_and_overwrites_in_place() -> Result<()> {
        let (_tmp, ws) = setup()?;
        let path = |name: &str| ws.root.join(name);
        fs::write(path("a"), "old")?;
        fs::hard_link(path("a"), path("hard"))?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(path("a"), path("sym"))?;
        let name = if cfg!(unix) { "sym" } else { "a" };
        let output = batch(&ws, vec![file(name, "new"), file("nested/b", "created")])?;
        let Output::Annotated(summary, Preview::Batch { files }) = output else {
            panic!("missing previews")
        };
        assert_eq!(
            summary,
            format!("Wrote 10 bytes to 2 files\nupdated {name} (3 B)\ncreated nested/b (7 B)")
        );
        assert!(matches!(files[0], Preview::Write { created: false, .. }));
        assert!(matches!(files[1], Preview::Write { created: true, .. }));
        assert_eq!(fs::read(path("hard"))?, b"new");
        assert_eq!(fs::read(path("nested/b"))?, b"created");
        Ok(())
    }

    #[test]
    fn validates_before_writing() -> Result<()> {
        let (_tmp, mut ws) = setup()?;
        fs::write(ws.root.join("a"), "old")?;
        fs::hard_link(ws.root.join("a"), ws.root.join("hard"))?;
        for second in [
            file("hard", "new"),
            file("./a", "new"),
            file("bin", "\0"),
            file(".", "new"),
            file("big", &"x".repeat(MAX_FILE as usize + 1)),
        ] {
            assert!(batch(&ws, vec![file("a", "changed"), second]).is_err());
            assert_eq!(fs::read(ws.root.join("a"))?, b"old");
        }
        for conflict in ["new/child", "sub/../new", "new"] {
            assert!(batch(&ws, vec![file("new", "first"), file(conflict, "second")]).is_err());
            assert!(!ws.root.join("new").exists());
        }
        assert!(batch(&ws, vec![]).is_err());
        assert!(batch(&ws, (0..33).map(|i| file(&i.to_string(), "")).collect()).is_err());
        ws.mode = ToolMode::Read;
        assert!(batch(&ws, vec![file("new", "x")]).is_err());
        Ok(())
    }

    #[test]
    fn cancellation_restores_large_original_and_removes_new_files() -> Result<()> {
        let (_tmp, ws) = setup()?;
        let original = vec![0xff; MAX_FILE as usize + 1];
        fs::write(ws.root.join("a"), &original)?;
        let (caller, guard) = tokio::sync::oneshot::channel();
        let mut guard = Some(guard);
        let result = CALLER.sync_scope(caller, || {
            run(
                &ws,
                vec![
                    file("a", "short"),
                    file("nested/b", "new"),
                    file("later", "x"),
                ],
                |name| {
                    if name == "nested/b" {
                        drop(guard.take());
                    }
                    Ok(())
                },
            )
        });
        let err = format!("{:#}", result.unwrap_err());
        assert!(
            err.contains("cancelled") && !err.contains("rollback incomplete"),
            "{err}"
        );
        assert_eq!(fs::read(ws.root.join("a"))?, original);
        assert!(!ws.root.join("nested/b").exists() && !ws.root.join("later").exists());
        Ok(())
    }

    #[test]
    fn rollback_leaves_concurrent_changes_intact() -> Result<()> {
        let (_tmp, ws) = setup()?;
        let a = ws.root.join("a");
        fs::write(&a, "original")?;
        let result = run(&ws, vec![file("a", "new"), file("b", "new")], |_| {
            // Use a new directory entry, which works even with Windows file locks.
            fs::rename(&a, ws.root.join("moved"))?;
            fs::write(&a, "external")?;
            bail!("injected failure")
        });
        let err = format!("{:#}", result.unwrap_err());
        assert!(err.contains("rollback incomplete"), "{err}");
        assert_eq!(fs::read(a)?, b"external");
        assert!(!ws.root.join("b").exists());
        Ok(())
    }
}
