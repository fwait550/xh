//! Verified multi-file edits built from the single-file editor.
//!
//! All arguments, paths, locks, identities, ranges and replacements are
//! validated and staged as temporary files before any target changes. Each
//! committed file is replaced with an atomic exchange that keeps the original
//! at the temporary name until the transaction finishes, allowing runtime
//! errors to roll back files that have already been exchanged.
//!
//! There is no single atomic rename across multiple files: a crash in the
//! middle of the commit leaves a mix of old and new files and may leave a
//! `.xh-tmp-*` backup behind. Rollback handles ordinary errors, not crashes,
//! and refuses to overwrite a target that another process replaced after it
//! was committed.
use super::{
    MAX_FILE, Output, Replacement, check_profile, edit, edit_diff, guard, open, open_parent,
    preview_text,
};
use crate::{
    detail::Preview,
    protocol::{ToolMode, Workspace},
};
use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{self, AtFlags, Mode, OFlags, RenameFlags};
use serde::Deserialize;
use std::{
    collections::HashSet,
    fs::{File, Metadata, Permissions},
    io::Write,
    os::unix::fs::{MetadataExt, PermissionsExt},
};
use uuid::Uuid;

pub(super) const MAX_FILES: usize = 32;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FileEdit {
    pub path: String,
    pub edits: Vec<super::Replacement>,
    pub edit_range: Option<String>,
}

pub(super) fn apply(
    ws: &Workspace,
    profile: Option<(u64, u64)>,
    files: Vec<FileEdit>,
) -> Result<Output> {
    apply_with(ws, profile, files, |_| Ok(()), |_| Ok(()))
}

fn apply_with(
    ws: &Workspace,
    profile: Option<(u64, u64)>,
    files: Vec<FileEdit>,
    mut before_commit: impl FnMut(&str) -> Result<()>,
    mut after_exchange: impl FnMut(&str) -> Result<()>,
) -> Result<Output> {
    ensure!(
        matches!(ws.mode, ToolMode::Edit | ToolMode::Full),
        "file changes are disabled"
    );
    ensure!(!files.is_empty(), "at least one file is required");
    ensure!(
        files.len() <= MAX_FILES,
        "at most {MAX_FILES} files are allowed"
    );
    for file in &files {
        ensure!(
            !file.edits.is_empty(),
            "{}: at least one replacement is required",
            file.path
        );
    }
    let total_edits: usize = files.iter().map(|file| file.edits.len()).sum();
    ensure!(
        total_edits <= edit::MAX_EDITS,
        "at most {} replacements are allowed",
        edit::MAX_EDITS
    );

    let mut targets = Vec::with_capacity(files.len());
    let mut identities = HashSet::new();
    for (order, file) in files.into_iter().enumerate() {
        let FileEdit {
            path,
            edits,
            edit_range,
        } = file;
        let (dir, leaf) =
            open_parent(ws, profile, &path, false).map_err(|err| path_error(&path, err))?;
        let Some(leaf) = leaf else {
            bail!("{path}: file path required");
        };
        let leaf = leaf.to_owned();
        match fs::statat(&dir, leaf.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
            Err(rustix::io::Errno::NOENT) => bail!("{path}: edit requires an existing file"),
            Err(err) => return Err(path_error(&path, err.into())),
            Ok(_) => (),
        }
        let handle = open(&dir, leaf.as_str(), false).map_err(|err| path_error(&path, err))?;
        check_profile(&handle, profile).map_err(|err| path_error(&path, err))?;
        let meta = handle.metadata()?;
        ensure!(meta.is_file(), "{path}: expected an existing regular file");
        ensure!(
            identities.insert((meta.dev(), meta.ino())),
            "{path}: file is listed more than once in the batch"
        );
        targets.push(Target {
            order,
            path,
            edits,
            edit_range,
            dir,
            leaf,
            file: LockedFile(handle),
            meta,
            content: None,
            staged: None,
            preview: None,
        });
    }

    // Lock and commit in a stable inode order so two batches cannot wait on
    // each other in different orders if locking ever changes to blocking.
    targets.sort_by_key(|target| (target.meta.dev(), target.meta.ino()));
    for target in &mut targets {
        target.file.lock(&target.path)?;
        verify_target(target)?;
    }

    for target in &mut targets {
        let original = preview_text(&target.file).with_context(|| {
            format!(
                "{}: edit requires a UTF-8 text file up to 1 MiB",
                target.path
            )
        })?;
        let updated = match target.edit_range.as_deref() {
            Some(token) => guard::apply(&target.path, &original, token, &target.edits),
            None => edit::apply(&original, &target.edits),
        }
        .map_err(|err| path_error(&target.path, err))?;
        ensure!(updated != original, "{}: edits make no change", target.path);
        let diff = edit_diff::build(false, Some(&original), &updated);
        target.preview = Some(Preview::Write {
            path: target.path.clone(),
            created: false,
            lines: updated.lines().count(),
            bytes: updated.len(),
            diff,
        });
        target.content = Some(updated);
    }

    // Staging only creates hidden temporary files in each target directory.
    for index in 0..targets.len() {
        if let Err(err) = stage_target(&mut targets[index]) {
            cleanup(&mut targets);
            return Err(err);
        }
    }

    for index in 0..targets.len() {
        if let Err(err) = verify_target(&targets[index]) {
            cleanup(&mut targets);
            return Err(err);
        }
    }

    let outcome = targets.iter_mut().try_for_each(|target| {
        before_commit(&target.path)?;
        commit_one(target, &mut after_exchange)
    });
    if let Err(err) = outcome {
        let problems = rollback(&mut targets);
        cleanup(&mut targets);
        if problems.is_empty() {
            return Err(err);
        }
        bail!("{err:#}; rollback incomplete: {}", problems.join("; "));
    }

    for target in &targets {
        if let Some(staged) = &target.staged
            && staged.committed
        {
            let _ = fs::unlinkat(&target.dir, staged.name.as_str(), AtFlags::empty());
        }
    }

    let mut previews = Vec::with_capacity(targets.len());
    let mut total_bytes = 0usize;
    for target in &mut targets {
        let preview = target.preview.take().expect("validated preview");
        if let Preview::Write { bytes, .. } = &preview {
            total_bytes += *bytes;
        }
        previews.push((target.order, preview));
    }
    previews.sort_by_key(|(order, _)| *order);
    let files: Vec<Preview> = previews.into_iter().map(|(_, preview)| preview).collect();
    let count = files.len();
    let summary = format!(
        "Wrote {total_bytes} bytes to {count} {}",
        if count == 1 { "file" } else { "files" }
    );
    drop(targets);
    Ok(Output::Annotated(summary, Preview::batch(files)))
}

struct Target {
    order: usize,
    path: String,
    edits: Vec<Replacement>,
    edit_range: Option<String>,
    dir: File,
    leaf: String,
    file: LockedFile,
    meta: Metadata,
    content: Option<String>,
    staged: Option<Staged>,
    preview: Option<Preview>,
}

struct Staged {
    name: String,
    _file: LockedFile,
    meta: Metadata,
    committed: bool,
    target_meta: Option<Metadata>,
    backup_meta: Option<Metadata>,
}

// Closing a descriptor need not release flock immediately: a concurrent fork
// may hold a duplicate until exec. Unlock the open file description.
struct LockedFile(File);

impl LockedFile {
    fn lock(&self, path: &str) -> Result<()> {
        self.0
            .try_lock()
            .with_context(|| format!("{path}: another edit of this file is in progress"))?;
        Ok(())
    }
}

impl std::ops::Deref for LockedFile {
    type Target = File;

    fn deref(&self) -> &File {
        &self.0
    }
}

impl Drop for LockedFile {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn path_error(path: &str, err: anyhow::Error) -> anyhow::Error {
    anyhow::anyhow!("{path}: {err:#}")
}

fn same_file(a: &Metadata, b: &Metadata) -> bool {
    a.is_file()
        && b.is_file()
        && a.dev() == b.dev()
        && a.ino() == b.ino()
        && a.len() == b.len()
        && matches!((a.modified(), b.modified()), (Ok(x), Ok(y)) if x == y)
}

fn same_metadata(a: &Metadata, b: &Metadata) -> bool {
    same_file(a, b) && a.ctime() == b.ctime() && a.ctime_nsec() == b.ctime_nsec()
}

fn path_meta(dir: &File, name: &str) -> Option<Metadata> {
    let file = open(dir, name, false).ok()?;
    file.metadata().ok()
}

fn path_matches(dir: &File, name: &str, expected: &Metadata) -> bool {
    path_meta(dir, name).is_some_and(|meta| same_metadata(&meta, expected))
}

fn exchange(dir: &File, old: &str, new: &str) -> rustix::io::Result<()> {
    // rustix maps RenameFlags::EXCHANGE to RENAME_EXCHANGE on Linux and to
    // RENAME_SWAP on Apple platforms; both atomically swap two existing names.
    fs::renameat_with(dir, old, dir, new, RenameFlags::EXCHANGE)
}

fn verify_target(target: &Target) -> Result<()> {
    ensure!(
        path_matches(&target.dir, &target.leaf, &target.meta),
        "{}: file changed during edit",
        target.path
    );
    Ok(())
}

fn stage_target(target: &mut Target) -> Result<()> {
    let content = target
        .content
        .take()
        .with_context(|| format!("{}: missing staged content", target.path))?;
    let mode = target.meta.mode() & 0o777;
    let staged = create_temp(&target.dir, &content, mode, &target.path)?;
    target.staged = Some(staged);
    Ok(())
}

fn create_temp(parent: &File, content: &str, mode: u32, path: &str) -> Result<Staged> {
    ensure!(
        content.len() <= MAX_FILE as usize && !content.contains('\0'),
        "{path}: oversized or binary file"
    );
    let name = format!(".xh-tmp-{}", Uuid::new_v4().simple());
    let file = File::from(fs::openat(
        parent,
        name.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )?);
    let result = write_temp(file, &name, content, mode, path);
    if result.is_err() {
        let _ = fs::unlinkat(parent, name.as_str(), AtFlags::empty());
    }
    result
}

fn write_temp(mut file: File, name: &str, content: &str, mode: u32, path: &str) -> Result<Staged> {
    file.write_all(content.as_bytes())?;
    file.set_permissions(Permissions::from_mode(mode))?;
    file.sync_all()?;
    let meta = file.metadata()?;
    let file = LockedFile(file);
    file.lock(path)?;
    Ok(Staged {
        name: name.to_owned(),
        _file: file,
        meta,
        committed: false,
        target_meta: None,
        backup_meta: None,
    })
}

fn commit_one(
    target: &mut Target,
    after_exchange: &mut impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    verify_target(target)?;
    let Target {
        path,
        dir,
        leaf,
        meta,
        staged,
        ..
    } = target;
    let path = path.as_str();
    let dir: &File = dir;
    let leaf = leaf.as_str();
    let meta: &Metadata = meta;
    let staged = staged.as_mut().context("missing staged file")?;
    ensure!(
        path_matches(dir, staged.name.as_str(), &staged.meta),
        "{path}: temporary file changed during edit"
    );
    exchange(dir, staged.name.as_str(), leaf).map_err(|err| path_error(path, err.into()))?;
    staged.committed = true;
    let target_now =
        path_meta(dir, leaf).ok_or_else(|| anyhow::anyhow!("{path}: file changed during edit"))?;
    let backup_now = path_meta(dir, staged.name.as_str())
        .ok_or_else(|| anyhow::anyhow!("{path}: original backup changed during edit"))?;
    // Exchange updates the ctime of both inodes, so compare the fields a
    // rename preserves before saving the post-exchange snapshots.
    ensure!(
        same_file(&target_now, &staged.meta),
        "{path}: file changed during edit"
    );
    ensure!(
        same_file(&backup_now, meta),
        "{path}: original backup changed during edit"
    );
    staged.target_meta = Some(target_now);
    staged.backup_meta = Some(backup_now);
    after_exchange(path)
}

fn rollback(targets: &mut [Target]) -> Vec<String> {
    let mut problems = Vec::new();
    // An exchange can succeed before the following metadata check fails.
    for target in targets.iter_mut().rev() {
        let Target {
            path,
            dir,
            leaf,
            staged,
            ..
        } = target;
        let Some(staged) = staged.as_mut().filter(|s| s.committed) else {
            continue;
        };
        let dir: &File = dir;
        let path = path.as_str();
        let leaf = leaf.as_str();
        // Without a post-exchange snapshot we cannot prove the target is
        // still ours, so never risk overwriting an external change.
        let (Some(target_meta), Some(backup_meta)) = (&staged.target_meta, &staged.backup_meta)
        else {
            problems.push(format!(
                "{path}: rollback skipped because the commit state could not be verified; original kept at {}",
                staged.name
            ));
            continue;
        };
        let target_ok = path_matches(dir, leaf, target_meta);
        let backup_ok = path_matches(dir, staged.name.as_str(), backup_meta);
        if !target_ok || !backup_ok {
            problems.push(format!(
                "{path}: rollback skipped because the target changed; original kept at {}",
                staged.name
            ));
            continue;
        }
        match exchange(dir, staged.name.as_str(), leaf) {
            Ok(()) => staged.committed = false,
            Err(err) => problems.push(format!(
                "{path}: rollback failed: {err}, original kept at {}",
                staged.name
            )),
        }
    }
    problems
}

fn cleanup(targets: &mut [Target]) {
    for target in targets {
        if let Some(staged) = &target.staged
            && !staged.committed
        {
            let _ = fs::unlinkat(&target.dir, staged.name.as_str(), AtFlags::empty());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ToolMode;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::Path;

    fn setup(mode: ToolMode) -> Result<(tempfile::TempDir, Workspace)> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("work");
        fs::create_dir(&root)?;
        let ws = Workspace::at(root.canonicalize()?, mode)?;
        Ok((tmp, ws))
    }

    fn replacement(old: &str, new: &str) -> Replacement {
        Replacement {
            old_string: old.to_owned(),
            new_string: new.to_owned(),
            replace_all: false,
        }
    }

    fn file(path: &str, edits: &[(&str, &str)]) -> FileEdit {
        FileEdit {
            path: path.to_owned(),
            edits: edits
                .iter()
                .map(|&(old, new)| replacement(old, new))
                .collect(),
            edit_range: None,
        }
    }

    fn error(result: Result<Output>) -> String {
        match result {
            Ok(output) => panic!("expected error, got {output:?}"),
            Err(err) => format!("{err:#}"),
        }
    }

    fn write(ws: &Workspace, path: &str, content: &str) -> Result<()> {
        fs::write(ws.root.join(path), content)?;
        Ok(())
    }

    fn read(ws: &Workspace, path: &str) -> Result<String> {
        Ok(fs::read_to_string(ws.root.join(path))?)
    }

    fn no_temp(dir: &Path) -> Result<bool> {
        Ok(fs::read_dir(dir)?.all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".xh-tmp-")
        }))
    }

    #[test]
    fn file_edit_deserializes_strictly_and_enforces_bounds() -> Result<()> {
        let parsed: FileEdit = serde_json::from_str(
            r#"{"path":"a","edits":[{"old_string":"old","new_string":"new"}],"edit_range":"0:1:x"}"#,
        )?;
        assert_eq!(parsed.path, "a");
        assert_eq!(parsed.edits.len(), 1);
        assert_eq!(parsed.edit_range.as_deref(), Some("0:1:x"));
        assert!(
            serde_json::from_str::<FileEdit>(r#"{"path":"a","edits":[],"unexpected":true}"#)
                .is_err()
        );
        assert!(serde_json::from_str::<FileEdit>(r#"{"path":"a"}"#).is_err());

        let (_tmp, ws) = setup(ToolMode::Edit)?;
        let err = error(apply(&ws, None, Vec::new()));
        assert!(err.contains("at least one file"), "{err}");

        let mut empty = file("a", &[("old", "new")]);
        empty.edits.clear();
        let err = error(apply(&ws, None, vec![empty]));
        assert!(err.contains("at least one replacement"), "{err}");
        assert!(!ws.root.join("a").exists());

        let too_many_files: Vec<FileEdit> = (0..33)
            .map(|index| file(&format!("f{index}"), &[("a", "b")]))
            .collect();
        let err = error(apply(&ws, None, too_many_files));
        assert!(err.contains("32"), "{err}");

        let mut over_edits = file("a", &[("a", "b")]);
        over_edits.edits = (0..101)
            .map(|index| replacement(&format!("{index:03}"), "x"))
            .collect();
        let err = error(apply(&ws, None, vec![over_edits]));
        assert!(err.contains("100"), "{err}");

        let (_read_tmp, read_ws) = setup(ToolMode::Read)?;
        write(&read_ws, "a", "old")?;
        let err = error(apply(&read_ws, None, vec![file("a", &[("old", "new")])]));
        assert!(err.contains("file changes are disabled"), "{err}");
        assert_eq!(read(&read_ws, "a")?, "old");
        Ok(())
    }

    #[test]
    fn batch_applies_changes_with_previews_modes_and_clean_temp_files() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Edit)?;
        write(&ws, "a", "alpha\nbeta\n")?;
        write(&ws, "b", "one\r\ntwo\r\n")?;
        write(&ws, "untouched", "same")?;
        fs::set_permissions(ws.root.join("a"), fs::Permissions::from_mode(0o751))?;
        let output = apply(
            &ws,
            None,
            vec![
                file("b", &[("one\ntwo", "ONE\nTWO")]),
                file("a", &[("alpha", "ALPHA"), ("beta", "BETA")]),
            ],
        )?;
        let Output::Annotated(summary, Preview::Batch { files }) = output else {
            panic!("expected batch preview");
        };
        assert_eq!(summary, "Wrote 21 bytes to 2 files");
        let previews: Vec<_> = files
            .iter()
            .map(|preview| match preview {
                Preview::Write {
                    path,
                    created,
                    lines,
                    bytes,
                    diff,
                } => {
                    assert!(!*created);
                    (path.as_str(), *lines, *bytes, diff.is_some())
                }
                other => panic!("unexpected preview: {other:?}"),
            })
            .collect();
        assert_eq!(previews, [("b", 2, 10, true), ("a", 2, 11, true)]);
        assert_eq!(read(&ws, "a")?, "ALPHA\nBETA\n");
        assert_eq!(read(&ws, "b")?, "ONE\r\nTWO\r\n");
        assert_eq!(read(&ws, "untouched")?, "same");
        assert_eq!(
            fs::metadata(ws.root.join("a"))?.permissions().mode() & 0o777,
            0o751
        );
        assert!(no_temp(&ws.root)?);
        Ok(())
    }

    #[test]
    fn validation_errors_leave_all_targets_untouched() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Edit)?;
        write(&ws, "a", "abcd")?;
        write(&ws, "b", "hello")?;
        fs::write(ws.root.join("binary"), [0u8, 1, 2])?;
        fs::write(ws.root.join("large"), vec![b'x'; MAX_FILE as usize + 1])?;

        let err = error(apply(
            &ws,
            None,
            vec![
                file("a", &[("ab", "X"), ("bcd", "Y")]),
                file("b", &[("hello", "HELLO")]),
            ],
        ));
        assert!(err.contains("overlaps"), "{err}");
        assert_eq!(read(&ws, "a")?, "abcd");
        assert_eq!(read(&ws, "b")?, "hello");

        for (target, expected) in [
            ("missing", "existing file"),
            ("binary", "UTF-8 text file"),
            ("large", "UTF-8 text file"),
            ("b", "not found"),
        ] {
            let edits = if target == "b" {
                vec![file("a", &[("a", "A")]), file("b", &[("absent", "x")])]
            } else {
                vec![file("a", &[("a", "A")]), file(target, &[("x", "y")])]
            };
            let err = error(apply(&ws, None, edits));
            assert!(err.contains(expected), "{target}: {err}");
            assert_eq!(read(&ws, "a")?, "abcd", "{target}");
            assert_eq!(read(&ws, "b")?, "hello", "{target}");
        }

        fs::create_dir(ws.root.join("dir"))?;
        symlink(ws.root.join("a"), ws.root.join("alias"))?;
        write(&ws, ".env", "secret")?;
        for target in ["dir", "alias", ".env"] {
            let err = error(apply(
                &ws,
                None,
                vec![file("a", &[("a", "A")]), file(target, &[("x", "y")])],
            ));
            assert!(
                err.contains("no symlinks")
                    || err.contains("protected path")
                    || err.contains("regular file"),
                "{target}: {err}"
            );
            assert_eq!(read(&ws, "a")?, "abcd", "{target}");
            assert_eq!(read(&ws, "b")?, "hello", "{target}");
        }
        assert!(no_temp(&ws.root)?);
        Ok(())
    }

    #[test]
    fn edit_range_is_checked_per_file_before_any_write() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Full)?;
        write(&ws, "a", "head\nbody\ntail\n")?;
        write(&ws, "b", "first\nsecond\nthird\n")?;
        let page =
            match super::super::guard::read(&File::open(ws.root.join("a"))?, "a", 1, Some(2))? {
                Output::Text(text) => text,
                other => panic!("expected text, got {other:?}"),
            };
        let token = page.split_once("edit_range: ").unwrap().1.trim().to_owned();
        let mut scoped = file("a", &[("head", "HEAD")]);
        scoped.edit_range = Some(token.clone());
        let mut stale = file("b", &[("first", "FIRST")]);
        stale.edit_range = Some(token.clone());
        let err = error(apply(&ws, None, vec![scoped, stale]));
        assert!(
            err.contains("file or range changed") || err.contains("invalid edit_range"),
            "{err}"
        );
        assert_eq!(read(&ws, "a")?, "head\nbody\ntail\n");
        assert_eq!(read(&ws, "b")?, "first\nsecond\nthird\n");
        assert!(no_temp(&ws.root)?);

        let mut scoped = file("a", &[("head", "HEAD")]);
        scoped.edit_range = Some(token);
        apply(&ws, None, vec![scoped])?;
        assert_eq!(read(&ws, "a")?, "HEAD\nbody\ntail\n");
        Ok(())
    }

    #[test]
    fn duplicate_paths_and_aliases_are_rejected() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Edit)?;
        write(&ws, "a", "value")?;
        write(&ws, "b", "other")?;
        let absolute = ws.root.join("a").to_str().unwrap().to_owned();
        for alias in ["a", "./a", absolute.as_str()] {
            let err = error(apply(
                &ws,
                None,
                vec![
                    file("a", &[("value", "first")]),
                    file(alias, &[("value", "second")]),
                ],
            ));
            assert!(err.contains("more than once"), "{alias}: {err}");
            assert_eq!(read(&ws, "a")?, "value");
            assert_eq!(read(&ws, "b")?, "other");
            assert!(no_temp(&ws.root)?);
        }
        Ok(())
    }

    #[test]
    fn accepts_32_files_and_100_edits_but_rejects_more() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Edit)?;
        let mut files = Vec::new();
        for index in 0..32 {
            let name = format!("f{index:02}");
            write(&ws, &name, "value")?;
            files.push(file(&name, &[("value", "changed")]));
        }
        let output = apply(&ws, None, files)?;
        let Output::Annotated(summary, Preview::Batch { files }) = output else {
            panic!("expected batch preview");
        };
        assert_eq!(files.len(), 32);
        assert!(summary.ends_with(" to 32 files"), "{summary}");
        for index in 0..32 {
            assert_eq!(read(&ws, &format!("f{index:02}"))?, "changed");
        }
        assert!(no_temp(&ws.root)?);

        let mut over = Vec::new();
        for index in 0..33 {
            over.push(file(&format!("missing{index:02}"), &[("a", "b")]));
        }
        let err = error(apply(&ws, None, over));
        assert!(err.contains("32"), "{err}");

        let content: String = (0..50).map(|index| format!("item{index:02}\n")).collect();
        write(&ws, "x", &content)?;
        write(&ws, "y", &content)?;
        let hundred = || -> Vec<FileEdit> {
            ["x", "y"]
                .into_iter()
                .map(|path| {
                    let edits = (0..50)
                        .map(|index| {
                            replacement(&format!("item{index:02}"), &format!("changed{index:02}"))
                        })
                        .collect();
                    FileEdit {
                        path: path.to_owned(),
                        edits,
                        edit_range: None,
                    }
                })
                .collect()
        };
        let mut too_many = hundred();
        too_many[0].edits.push(replacement("extra", "x"));
        let err = error(apply(&ws, None, too_many));
        assert!(err.contains("100"), "{err}");
        assert!(read(&ws, "x")?.starts_with("item00"));
        let output = apply(&ws, None, hundred())?;
        let Output::Annotated(_, Preview::Batch { files }) = output else {
            panic!("expected batch preview");
        };
        assert_eq!(files.len(), 2);
        assert!(read(&ws, "x")?.starts_with("changed00"));
        assert!(read(&ws, "y")?.starts_with("changed00"));
        assert!(no_temp(&ws.root)?);
        Ok(())
    }

    #[test]
    fn rollback_on_injected_failure_restores_committed_files_and_cleans_temp() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Edit)?;
        write(&ws, "a", "alpha")?;
        write(&ws, "b", "beta")?;
        write(&ws, "c", "gamma")?;
        let mut calls = 0usize;
        let err = error(apply_with(
            &ws,
            None,
            vec![
                file("a", &[("alpha", "ALPHA")]),
                file("b", &[("beta", "BETA")]),
                file("c", &[("gamma", "GAMMA")]),
            ],
            |_| {
                calls += 1;
                if calls == 2 {
                    anyhow::bail!("injected commit failure");
                }
                Ok(())
            },
            |_| Ok(()),
        ));
        assert!(err.contains("injected commit failure"), "{err}");
        assert_eq!(read(&ws, "a")?, "alpha");
        assert_eq!(read(&ws, "b")?, "beta");
        assert_eq!(read(&ws, "c")?, "gamma");
        assert!(no_temp(&ws.root)?);

        let output = apply(
            &ws,
            None,
            vec![
                file("a", &[("alpha", "ALPHA")]),
                file("b", &[("beta", "BETA")]),
            ],
        )?;
        assert!(matches!(
            output,
            Output::Annotated(_, Preview::Batch { .. })
        ));
        assert_eq!(read(&ws, "a")?, "ALPHA");
        assert_eq!(read(&ws, "b")?, "BETA");
        assert!(no_temp(&ws.root)?);
        Ok(())
    }

    #[test]
    fn post_exchange_failure_is_included_in_rollback() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Edit)?;
        write(&ws, "a", "alpha")?;
        write(&ws, "b", "beta")?;
        let mut exchanged = 0usize;
        let err = error(apply_with(
            &ws,
            None,
            vec![
                file("a", &[("alpha", "ALPHA")]),
                file("b", &[("beta", "BETA")]),
            ],
            |_| Ok(()),
            |_| {
                exchanged += 1;
                if exchanged == 1 {
                    anyhow::bail!("injected post-exchange failure");
                }
                Ok(())
            },
        ));
        assert!(err.contains("injected post-exchange failure"), "{err}");
        assert_eq!(read(&ws, "a")?, "alpha");
        assert_eq!(read(&ws, "b")?, "beta");
        assert!(no_temp(&ws.root)?);
        Ok(())
    }

    #[test]
    fn concurrent_locks_and_external_changes_are_detected() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Edit)?;
        write(&ws, "a", "one")?;
        write(&ws, "b", "two")?;
        let held = File::open(ws.root.join("a"))?;
        held.try_lock()?;
        let err = error(apply(
            &ws,
            None,
            vec![file("a", &[("one", "ONE")]), file("b", &[("two", "TWO")])],
        ));
        assert!(err.contains("another edit"), "{err}");
        assert_eq!(read(&ws, "a")?, "one");
        assert_eq!(read(&ws, "b")?, "two");
        assert!(no_temp(&ws.root)?);
        held.unlock()?;

        write(&ws, "a", "alpha")?;
        write(&ws, "b", "beta")?;
        let root = ws.root.clone();
        let mut calls = 0usize;
        let err = error(apply_with(
            &ws,
            None,
            vec![
                file("a", &[("alpha", "ALPHA")]),
                file("b", &[("beta", "BETA")]),
            ],
            |path| {
                calls += 1;
                if calls == 2 {
                    fs::write(root.join(path), "external")?;
                }
                Ok(())
            },
            |_| Ok(()),
        ));
        assert!(err.contains("file changed during edit"), "{err}");
        let a = read(&ws, "a")?;
        let b = read(&ws, "b")?;
        assert!(a == "alpha" || a == "external", "{a}");
        assert!(b == "beta" || b == "external", "{b}");
        assert!(a == "external" || b == "external");
        assert!(!a.contains("ALPHA") && !b.contains("BETA"));
        assert!(no_temp(&ws.root)?);
        Ok(())
    }

    #[test]
    fn rollback_keeps_backup_when_committed_target_changes_concurrently() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Edit)?;
        write(&ws, "a", "alpha")?;
        write(&ws, "b", "beta")?;
        let root = ws.root.clone();
        let mut first: Option<String> = None;
        let mut calls = 0usize;
        let err = error(apply_with(
            &ws,
            None,
            vec![
                file("a", &[("alpha", "ALPHA")]),
                file("b", &[("beta", "BETA")]),
            ],
            |path| {
                calls += 1;
                if calls == 1 {
                    first = Some(path.to_owned());
                    Ok(())
                } else {
                    let first = first.as_deref().unwrap();
                    fs::write(root.join(first), "concurrent")?;
                    anyhow::bail!("later failure");
                }
            },
            |_| Ok(()),
        ));
        assert!(err.contains("later failure"), "{err}");
        assert!(err.contains("rollback incomplete"), "{err}");
        assert!(err.contains("rollback skipped"), "{err}");
        let first = first.expect("first committed path");
        assert_eq!(read(&ws, &first)?, "concurrent");
        let backups: Vec<_> = fs::read_dir(&ws.root)?
            .filter_map(|entry| {
                let entry = entry.ok()?;
                let name = entry.file_name().to_string_lossy().into_owned();
                name.starts_with(".xh-tmp-").then_some((name, entry.path()))
            })
            .collect();
        assert_eq!(backups.len(), 1);
        let original = if first == "a" { "alpha" } else { "beta" };
        assert_eq!(fs::read_to_string(&backups[0].1)?, original);
        Ok(())
    }
}
