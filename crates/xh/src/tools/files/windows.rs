//! Windows file changes. Keep the verified parent directory open without
//! FILE_SHARE_DELETE until all staging, replacement and rollback have finished.
use super::{
    EditLock, FileEdit, MAX_FILE, MAX_FILES, Output, check_profile, edit, edit_diff, guard, open,
    open_parent, preview_text,
};
use crate::{
    detail::Preview,
    protocol::{ToolMode, Workspace},
    winfs,
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::Write,
    path::PathBuf,
    time::SystemTime,
};
use uuid::Uuid;

type Id = (u64, u64);

// Windows replacement needs all xh handles to the destination closed. Serialize
// the final check and rename across sessions, including rollback and move/delete.
static COMMIT: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[derive(Clone, Copy, PartialEq, Eq)]
struct Version {
    id: Id,
    len: u64,
    modified: SystemTime,
}

fn version(file: &File) -> Result<Version> {
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && !meta.permissions().readonly(),
        "expected a writable regular file"
    );
    Ok(Version {
        id: winfs::id(file)?,
        len: meta.len(),
        modified: meta.modified()?,
    })
}

struct Target {
    dir: File,
    leaf: String,
    path: PathBuf,
    file: Option<File>,
    before: Option<Version>,
}

impl Target {
    fn resolve(ws: &Workspace, profile: Option<Id>, path: &str, create: bool) -> Result<Self> {
        ensure!(
            matches!(ws.mode, ToolMode::Edit | ToolMode::Full),
            "file changes are disabled"
        );
        let (dir, leaf) = open_parent(ws, profile, path, create)?;
        let leaf = leaf.context("file path required")?.to_owned();
        let path = winfs::path(&dir)?.join(&leaf);
        let file = match open(&dir, &leaf, false) {
            Ok(file) => {
                check_profile(&file, profile)?;
                Some(file)
            }
            Err(err) if create && winfs::missing(&err) => None,
            Err(err) => return Err(err.context("expected an existing regular file")),
        };
        let before = file.as_ref().map(version).transpose()?;
        Ok(Self {
            dir,
            leaf,
            path,
            file,
            before,
        })
    }

    fn lock(&self) -> Result<Option<EditLock<'_>>> {
        self.file.as_ref().map(EditLock::acquire).transpose()
    }

    fn verify(&self, expected: Version) -> Result<()> {
        let current = open(&self.dir, &self.leaf, false)?;
        ensure!(version(&current)? == expected, "file changed during edit");
        Ok(())
    }

    fn temp(&self) -> PathBuf {
        self.path
            .with_file_name(format!(".xh-tmp-{}", Uuid::new_v4().simple()))
    }

    fn stage(&self, path: String, content: &str, original: Option<&str>) -> Result<Staged> {
        ensure!(
            content.len() <= MAX_FILE as usize && !content.contains('\0'),
            "oversized or binary file"
        );
        let tmp = self.temp();
        let mut file = File::create_new(&tmp)?;
        let temp = TempFile(tmp);
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        drop(file);
        let after = version(&temp.open(&self.dir)?)?;
        let created = self.before.is_none();
        Ok(Staged {
            temp,
            after,
            preview: Preview::Write {
                path,
                created,
                lines: content.lines().count(),
                bytes: content.len(),
                diff: edit_diff::build(created, original, content),
            },
        })
    }
}

struct TempFile(PathBuf);
impl TempFile {
    fn open(&self, parent: &File) -> Result<File> {
        let name = self
            .0
            .file_name()
            .and_then(|s| s.to_str())
            .context("invalid staged path")?;
        open(parent, name, false)
    }
    fn keep(mut self) -> PathBuf {
        std::mem::take(&mut self.0)
    }
}
impl Drop for TempFile {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = fs::remove_file(&self.0);
        }
    }
}

struct Staged {
    temp: TempFile,
    after: Version,
    preview: Preview,
}

impl Staged {
    fn publish(&self, target: &Target) -> Result<()> {
        let temp_path = &self.temp.0;
        ensure!(
            version(&self.temp.open(&target.dir)?)? == self.after,
            "temporary file changed"
        );
        if let Some(before) = target.before {
            target.verify(before)?;
            fs::rename(temp_path, &target.path)?;
        } else {
            // Hard-link publication is create-if-absent. Drop removes the temporary name.
            fs::hard_link(temp_path, &target.path)?;
        }
        Ok(())
    }
}

pub(super) fn mutate(
    ws: &Workspace,
    profile: Option<Id>,
    path: &str,
    create: bool,
    transform: impl FnOnce(Option<&str>) -> Result<String>,
) -> Result<Output> {
    let mut target = Target::resolve(ws, profile, path, create)?;
    let lock = target.lock()?;
    let before = target.file.as_ref().and_then(preview_text);
    let content = transform(before.as_deref())?;
    let staged = target.stage(path.to_owned(), &content, before.as_deref())?;
    let _commit = COMMIT.lock().unwrap_or_else(|e| e.into_inner());
    drop(lock);
    drop(target.file.take());
    staged.publish(&target)?;
    Ok(Output::Annotated(
        format!("Wrote {} bytes", content.len()),
        staged.preview,
    ))
}

pub(super) fn apply(ws: &Workspace, profile: Option<Id>, files: Vec<FileEdit>) -> Result<Output> {
    ensure!(
        (1..=MAX_FILES).contains(&files.len()),
        "expected 1 to {MAX_FILES} files"
    );
    ensure!(
        files.iter().map(|f| f.edits.len()).sum::<usize>() <= edit::MAX_EDITS,
        "too many replacements"
    );
    let mut targets = Vec::with_capacity(files.len());
    let mut seen = HashSet::new();
    for request in &files {
        let target = Target::resolve(ws, profile, &request.path, false)?;
        ensure!(
            seen.insert(target.before.context("missing file")?.id),
            "file is listed more than once in the batch"
        );
        targets.push(target);
    }
    let locks = targets
        .iter()
        .map(Target::lock)
        .collect::<Result<Vec<_>>>()?;
    let mut staged = Vec::with_capacity(files.len());
    for (target, request) in targets.iter().zip(files) {
        let original = target
            .file
            .as_ref()
            .and_then(preview_text)
            .context("edit requires a UTF-8 text file up to 1 MiB")?;
        let updated = match request.edit_range {
            Some(token) => guard::apply(&request.path, &original, &token, &request.edits),
            None => edit::apply(&original, &request.edits),
        }
        .with_context(|| format!("cannot edit {}", request.path))?;
        ensure!(original != updated, "edits make no change");
        staged.push(target.stage(request.path, &updated, Some(&original))?);
    }
    // Preserve the original inode under a private name. An ordinary rename
    // replaces the target in one operation, without a missing-file window.
    let _commit = COMMIT.lock().unwrap_or_else(|e| e.into_inner());
    drop(locks);
    for target in &mut targets {
        drop(target.file.take());
    }
    let mut backups = Vec::new();
    for (target, change) in targets.iter().zip(&staged) {
        let result = (|| -> Result<()> {
            let original = target.before.context("missing file")?;
            target.verify(original)?;
            let backup = target.temp();
            fs::hard_link(&target.path, &backup)?;
            let backup = TempFile(backup);
            // Both names intentionally have two links at this point.
            ensure!(
                version(&File::open(&backup.0)?)? == original
                    && version(&File::open(&target.path)?)? == original,
                "original changed during edit"
            );
            ensure!(
                version(&change.temp.open(&target.dir)?)? == change.after,
                "temporary file changed"
            );
            fs::rename(&change.temp.0, &target.path)?;
            backups.push(backup);
            Ok(())
        })();
        if let Err(err) = result {
            let mut kept = Vec::new();
            for (index, backup) in backups.into_iter().enumerate().rev() {
                let target = &targets[index];
                if target.verify(staged[index].after).is_err()
                    || backup
                        .open(&target.dir)
                        .and_then(|file| version(&file))
                        .ok()
                        != target.before
                    || fs::rename(&backup.0, &target.path).is_err()
                {
                    kept.push(backup.keep().display().to_string());
                }
            }
            if kept.is_empty() {
                return Err(err);
            }
            bail!(
                "{err:#}. Rollback incomplete, backups kept at {}",
                kept.join(", ")
            );
        }
    }
    let bytes: u64 = staged.iter().map(|s| s.after.len).sum();
    let count = staged.len();
    let files = staged.into_iter().map(|s| s.preview).collect();
    Ok(Output::Annotated(
        format!("Wrote {bytes} bytes to {count} files"),
        Preview::batch(files),
    ))
}

pub(super) fn move_file(
    ws: &Workspace,
    profile: Option<Id>,
    path: &str,
    destination: &str,
) -> Result<Output> {
    let source = Target::resolve(ws, profile, path, false)?;
    let _lock = source.lock()?;
    let _commit = COMMIT.lock().unwrap_or_else(|e| e.into_inner());
    let (dir, leaf) = open_parent(ws, profile, destination, false)?;
    let dest = winfs::path(&dir)?.join(leaf.context("move requires a destination file path")?);
    source.verify(source.before.context("missing source")?)?;
    fs::hard_link(&source.path, &dest)
        .context("move requires an unused destination on the same volume")?;
    if let Err(error) = fs::remove_file(&source.path) {
        let _ = fs::remove_file(dest);
        return Err(error.into());
    }
    Ok(Output::Text(format!("Moved {path} to {destination}")))
}

pub(super) fn delete(ws: &Workspace, profile: Option<Id>, path: &str) -> Result<Output> {
    let target = Target::resolve(ws, profile, path, false)?;
    let _lock = target.lock()?;
    let _commit = COMMIT.lock().unwrap_or_else(|e| e.into_inner());
    target.verify(target.before.context("missing file")?)?;
    fs::remove_file(&target.path)?;
    Ok(Output::Text(format!("Deleted {path}")))
}
