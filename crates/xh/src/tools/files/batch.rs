//! Verified multi-file edits built from the single-file editor.
//!
//! All arguments, paths, locks, identities, ranges and replacements are
//! validated before any target changes. Targets are overwritten in place
//! through the already opened and locked file, so symlinks and hardlinks to a
//! target keep pointing at the same file.
//!
//! There is no single atomic write across multiple files: a crash in the
//! middle of the commit leaves a mix of old and new files. Rollback restores
//! files that were already overwritten when a later step fails, and refuses to
//! overwrite a target that another process changed after it was committed.
use super::{
    EditLock, FileEdit, MAX_FILES, Output, Replacement, edit, edit_diff, guard, identity,
    overwrite, preview_text, resolve,
};
use crate::{
    detail::Preview,
    protocol::{ToolMode, Workspace},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::HashSet,
    fs::{File, OpenOptions},
    io::{ErrorKind, Seek, SeekFrom},
    path::{Path, PathBuf},
};

pub(super) fn apply(ws: &Workspace, files: Vec<FileEdit>) -> Result<Output> {
    apply_with(ws, files, |_| Ok(()), |_| Ok(()))
}

pub(super) fn single(ws: &Workspace, file: FileEdit) -> Result<Output> {
    run(ws, vec![file], true, |_| Ok(()), |_| Ok(()))
}

fn apply_with(
    ws: &Workspace,
    files: Vec<FileEdit>,
    before_commit: impl FnMut(&str) -> Result<()>,
    after_commit: impl FnMut(&str) -> Result<()>,
) -> Result<Output> {
    run(ws, files, false, before_commit, after_commit)
}

fn run(
    ws: &Workspace,
    files: Vec<FileEdit>,
    single: bool,
    mut before_commit: impl FnMut(&str) -> Result<()>,
    mut after_commit: impl FnMut(&str) -> Result<()>,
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

    let mut opened = Vec::with_capacity(files.len());
    let mut identities = HashSet::new();
    for FileEdit {
        path,
        edits,
        edit_range,
    } in files
    {
        let resolved = resolve(ws, &path).map_err(|err| path_error(&path, err))?;
        let file = match OpenOptions::new().read(true).write(true).open(&resolved) {
            Ok(file) => file,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                bail!("{path}: edit requires an existing file")
            }
            Err(err) => {
                if std::fs::metadata(&resolved).is_ok_and(|meta| !meta.is_file()) {
                    bail!("{path}: expected an existing regular file");
                }
                return Err(path_error(&path, err.into()));
            }
        };
        let meta = file
            .metadata()
            .map_err(|err| path_error(&path, err.into()))?;
        ensure!(meta.is_file(), "{path}: expected an existing regular file");
        let id = identity(&file).map_err(|err| path_error(&path, err))?;
        ensure!(
            identities.insert(id),
            "{path}: file is listed more than once in the batch"
        );
        opened.push(Opened {
            path: resolved,
            display: path,
            edits,
            edit_range,
            file,
            id,
        });
    }

    // Lock in a stable identity order so two batches cannot wait on each other
    // in different orders if locking ever changes to blocking.
    let mut lock_order: Vec<usize> = (0..opened.len()).collect();
    lock_order.sort_unstable_by_key(|&index| opened[index].id);
    let _locks = lock_order
        .iter()
        .map(|&index| {
            EditLock::acquire(&opened[index].file)
                .map_err(|err| path_error(&opened[index].display, err))
        })
        .collect::<Result<Vec<_>>>()?;

    let mut targets = Vec::with_capacity(opened.len());
    for opened in &opened {
        let original = read_locked(&opened.file).with_context(|| {
            format!(
                "{}: edit requires a UTF-8 text file up to 1 MiB",
                opened.display
            )
        })?;
        let updated = match opened.edit_range.as_deref() {
            Some(token) => guard::apply(&opened.display, &original, token, &opened.edits),
            None => edit::apply(&original, &opened.edits),
        }
        .map_err(|err| path_error(&opened.display, err))?;
        let diff = edit_diff::build(false, Some(&original), &updated);
        targets.push(Target {
            preview: Preview::Write {
                path: opened.display.clone(),
                created: false,
                lines: updated.lines().count(),
                bytes: updated.len(),
                diff,
            },
            original,
            updated,
            committed: false,
            write_failed: false,
        });
    }

    // Verify every target before the first write so a concurrent change on a
    // later target does not leave earlier targets partially edited.
    for (opened, target) in opened.iter().zip(&targets) {
        verify_target(opened, target)?;
    }

    let outcome = (0..targets.len()).try_for_each(|index| {
        let target = &mut targets[index];
        before_commit(&opened[index].display)?;
        commit_one(&opened[index], target, &mut after_commit)
    });
    if let Err(err) = outcome {
        let problems = rollback(&opened, &mut targets);
        if problems.is_empty() {
            return Err(err);
        }
        bail!("{err:#}; rollback incomplete: {}", problems.join("; "));
    }

    let mut previews = Vec::with_capacity(targets.len());
    let mut total_bytes = 0usize;
    for target in targets {
        let Preview::Write { bytes, .. } = &target.preview else {
            unreachable!("targets always have write previews");
        };
        total_bytes += *bytes;
        previews.push(target.preview);
    }
    if single {
        let preview = previews.remove(0);
        return Ok(Output::Annotated(
            format!("Wrote {total_bytes} bytes"),
            preview,
        ));
    }
    let count = previews.len();
    let summary = format!(
        "Wrote {total_bytes} bytes to {count} {}",
        if count == 1 { "file" } else { "files" }
    );
    Ok(Output::Annotated(summary, Preview::batch(previews)))
}

struct Opened {
    path: PathBuf,
    display: String,
    edits: Vec<Replacement>,
    edit_range: Option<String>,
    file: File,
    id: (u64, u64),
}

struct Target {
    original: String,
    updated: String,
    preview: Preview,
    committed: bool,
    write_failed: bool,
}

fn path_error(path: &str, err: anyhow::Error) -> anyhow::Error {
    anyhow::anyhow!("{path}: {err:#}")
}

// Read through the already locked handle, seeking back to the start after
// writes and prior reads. Opening another handle to read a locked file can
// conflict on Windows.
fn read_locked(file: &File) -> Option<String> {
    let mut file = file;
    file.seek(SeekFrom::Start(0)).ok()?;
    preview_text(file)
}

fn path_identity(path: &Path, id: (u64, u64)) -> bool {
    File::open(path).ok().and_then(|file| identity(&file).ok()) == Some(id)
}

// Require the path to still name the validated file, matching symlinks and
// hardlinks, and read its current text through the locked handle.
fn current_text(opened: &Opened) -> Option<String> {
    if !path_identity(&opened.path, opened.id) {
        return None;
    }
    read_locked(&opened.file)
}

fn verify_target(opened: &Opened, target: &Target) -> Result<()> {
    ensure!(
        current_text(opened).as_deref() == Some(target.original.as_str()),
        "{}: file changed during edit",
        opened.display
    );
    Ok(())
}

fn commit_one(
    opened: &Opened,
    target: &mut Target,
    after_commit: &mut impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    verify_target(opened, target)?;
    // An in-place write that fails can leave a partial file behind, so include
    // it in rollback even when overwrite returns an error.
    target.committed = true;
    if let Err(err) = overwrite(&opened.file, &target.updated) {
        target.write_failed = true;
        return Err(path_error(&opened.display, err));
    }
    ensure!(
        current_text(opened).as_deref() == Some(target.updated.as_str()),
        "{}: file changed during edit",
        opened.display
    );
    after_commit(&opened.display)
}

fn rollback(opened: &[Opened], targets: &mut [Target]) -> Vec<String> {
    let mut problems = Vec::new();
    for (index, target) in targets.iter_mut().enumerate().rev() {
        if !target.committed {
            continue;
        }
        let opened = &opened[index];
        // A failed in-place write may have left partial content, so restoring
        // only needs the path to still name our file. After a successful write,
        // require the expected content so an external change is never
        // overwritten by rollback.
        let ours = if target.write_failed {
            path_identity(&opened.path, opened.id)
        } else {
            current_text(opened).as_deref() == Some(target.updated.as_str())
        };
        if !ours {
            problems.push(format!(
                "{}: rollback skipped because the target changed",
                opened.display
            ));
            continue;
        }
        match overwrite(&opened.file, &target.original) {
            Ok(()) => target.committed = false,
            Err(err) => problems.push(format!("{}: rollback failed: {err:#}", opened.display)),
        }
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::super::MAX_FILE;
    use super::*;
    use crate::protocol::ToolMode;
    use std::fs;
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

    fn same_identity(ws: &Workspace, left: &str, right: &str) -> Result<bool> {
        let left = File::open(ws.root.join(left))?;
        let right = File::open(ws.root.join(right))?;
        Ok(identity(&left)? == identity(&right)?)
    }

    #[cfg(unix)]
    fn symlink_file(original: &Path, link: &Path) -> std::io::Result<()> {
        std::os::unix::fs::symlink(original, link)
    }

    #[cfg(windows)]
    fn symlink_file(original: &Path, link: &Path) -> std::io::Result<()> {
        std::os::windows::fs::symlink_file(original, link)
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
        let err = error(apply(&ws, Vec::new()));
        assert!(err.contains("at least one file"), "{err}");

        let mut empty = file("a", &[("old", "new")]);
        empty.edits.clear();
        let err = error(apply(&ws, vec![empty]));
        assert!(err.contains("at least one replacement"), "{err}");
        assert!(!ws.root.join("a").exists());

        let too_many_files: Vec<FileEdit> = (0..33)
            .map(|index| file(&format!("f{index}"), &[("a", "b")]))
            .collect();
        let err = error(apply(&ws, too_many_files));
        assert!(err.contains("32"), "{err}");

        let mut over_edits = file("a", &[("a", "b")]);
        over_edits.edits = (0..101)
            .map(|index| replacement(&format!("{index:03}"), "x"))
            .collect();
        let err = error(apply(&ws, vec![over_edits]));
        assert!(err.contains("100"), "{err}");

        let (_read_tmp, read_ws) = setup(ToolMode::Read)?;
        write(&read_ws, "a", "old")?;
        let err = error(apply(&read_ws, vec![file("a", &[("old", "new")])]));
        assert!(err.contains("file changes are disabled"), "{err}");
        assert_eq!(read(&read_ws, "a")?, "old");
        Ok(())
    }

    #[test]
    fn batch_applies_changes_with_previews_modes_and_nested_paths() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Edit)?;
        write(&ws, "a", "alpha\nbeta\n")?;
        write(&ws, "b", "one\r\ntwo\r\n")?;
        write(&ws, "untouched", "same")?;
        fs::create_dir_all(ws.root.join("nested/dir"))?;
        let nested = "nested/dir/my note (1).txt";
        let nested_alias = "nested/dir/../dir/my note (1).txt";
        write(&ws, nested, "value")?;
        write(&ws, ".env", "SECRET=1")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(ws.root.join("a"), fs::Permissions::from_mode(0o751))?;
        }
        let output = apply(
            &ws,
            vec![
                file("b", &[("one\ntwo", "ONE\nTWO")]),
                file(nested_alias, &[("value", "changed")]),
                file(".env", &[("SECRET=1", "SECRET=2")]),
                file("a", &[("alpha", "ALPHA"), ("beta", "BETA")]),
            ],
        )?;
        let Output::Annotated(summary, Preview::Batch { files }) = output else {
            panic!("expected batch preview");
        };
        assert_eq!(summary, "Wrote 36 bytes to 4 files");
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
        assert_eq!(
            previews,
            [
                ("b", 2, 10, true),
                (nested_alias, 1, 7, true),
                (".env", 1, 8, true),
                ("a", 2, 11, true),
            ]
        );
        assert_eq!(read(&ws, "a")?, "ALPHA\nBETA\n");
        assert_eq!(read(&ws, "b")?, "ONE\r\nTWO\r\n");
        assert_eq!(read(&ws, nested)?, "changed");
        assert_eq!(read(&ws, ".env")?, "SECRET=2");
        assert_eq!(read(&ws, "untouched")?, "same");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(ws.root.join("a"))?.permissions().mode() & 0o777,
                0o751
            );
        }
        Ok(())
    }

    #[test]
    fn single_edit_uses_write_preview_while_apply_keeps_batch_preview() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Edit)?;
        write(&ws, "a", "alpha")?;
        let output = single(&ws, file("a", &[("alpha", "ALPHA")]))?;
        let Output::Annotated(
            summary,
            Preview::Write {
                path,
                created,
                lines,
                bytes,
                diff,
            },
        ) = output
        else {
            panic!("expected write preview");
        };
        assert_eq!(summary, "Wrote 5 bytes");
        assert_eq!(path, "a");
        assert!(!created);
        assert_eq!(lines, 1);
        assert_eq!(bytes, 5);
        assert!(diff.is_some());
        assert_eq!(read(&ws, "a")?, "ALPHA");

        write(&ws, "b", "beta")?;
        let output = apply(&ws, vec![file("b", &[("beta", "BETA")])])?;
        let Output::Annotated(summary, Preview::Batch { files }) = output else {
            panic!("expected batch preview");
        };
        assert_eq!(summary, "Wrote 4 bytes to 1 file");
        assert_eq!(files.len(), 1);
        assert_eq!(read(&ws, "b")?, "BETA");

        let (_read_tmp, read_ws) = setup(ToolMode::Read)?;
        write(&read_ws, "a", "old")?;
        let err = error(single(&read_ws, file("a", &[("old", "new")])));
        assert!(err.contains("file changes are disabled"), "{err}");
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
            let err = error(apply(&ws, edits));
            assert!(err.contains(expected), "{target}: {err}");
            assert_eq!(read(&ws, "a")?, "abcd", "{target}");
            assert_eq!(read(&ws, "b")?, "hello", "{target}");
        }

        fs::create_dir(ws.root.join("dir"))?;
        let err = error(apply(
            &ws,
            vec![file("a", &[("a", "A")]), file("dir", &[("x", "y")])],
        ));
        assert!(err.contains("regular file"), "{err}");
        assert_eq!(read(&ws, "a")?, "abcd");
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
        let err = error(apply(&ws, vec![scoped, stale]));
        assert!(
            err.contains("file or range changed") || err.contains("invalid edit_range"),
            "{err}"
        );
        assert_eq!(read(&ws, "a")?, "head\nbody\ntail\n");
        assert_eq!(read(&ws, "b")?, "first\nsecond\nthird\n");

        let mut scoped = file("a", &[("head", "HEAD")]);
        scoped.edit_range = Some(token);
        apply(&ws, vec![scoped])?;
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
                vec![
                    file("a", &[("value", "first")]),
                    file(alias, &[("value", "second")]),
                ],
            ));
            assert!(err.contains("more than once"), "{alias}: {err}");
            assert_eq!(read(&ws, "a")?, "value");
            assert_eq!(read(&ws, "b")?, "other");
        }
        Ok(())
    }

    #[test]
    fn symlink_and_hardlink_edits_write_in_place_and_keep_links() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Edit)?;
        write(&ws, "target.txt", "alpha")?;
        fs::hard_link(ws.root.join("target.txt"), ws.root.join("hard.txt"))?;
        let symlink_ok = match symlink_file(&ws.root.join("target.txt"), &ws.root.join("link.txt"))
        {
            Ok(()) => true,
            Err(err) if err.kind() == ErrorKind::PermissionDenied => false,
            Err(err) => return Err(err.into()),
        };
        assert!(same_identity(&ws, "target.txt", "hard.txt")?);

        let symlink_target = if symlink_ok { "link.txt" } else { "hard.txt" };
        let err = error(apply(
            &ws,
            vec![
                file("target.txt", &[("alpha", "one")]),
                file(symlink_target, &[("alpha", "two")]),
            ],
        ));
        assert!(err.contains("more than once"), "{err}");
        assert_eq!(read(&ws, "target.txt")?, "alpha");

        apply(&ws, vec![file(symlink_target, &[("alpha", "ALPHA")])])?;
        assert_eq!(read(&ws, "target.txt")?, "ALPHA");
        assert_eq!(read(&ws, "hard.txt")?, "ALPHA");
        assert!(same_identity(&ws, "target.txt", "hard.txt")?);
        if symlink_ok {
            assert_eq!(read(&ws, "link.txt")?, "ALPHA");
            assert!(
                fs::symlink_metadata(ws.root.join("link.txt"))?
                    .file_type()
                    .is_symlink()
            );
        }

        apply(&ws, vec![file("hard.txt", &[("ALPHA", "BETA")])])?;
        assert_eq!(read(&ws, "target.txt")?, "BETA");
        assert_eq!(read(&ws, "hard.txt")?, "BETA");
        if symlink_ok {
            assert_eq!(read(&ws, "link.txt")?, "BETA");
            assert!(
                fs::symlink_metadata(ws.root.join("link.txt"))?
                    .file_type()
                    .is_symlink()
            );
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
        let output = apply(&ws, files)?;
        let Output::Annotated(summary, Preview::Batch { files }) = output else {
            panic!("expected batch preview");
        };
        assert_eq!(files.len(), 32);
        assert!(summary.ends_with(" to 32 files"), "{summary}");
        for index in 0..32 {
            assert_eq!(read(&ws, &format!("f{index:02}"))?, "changed");
        }

        let mut over = Vec::new();
        for index in 0..33 {
            over.push(file(&format!("missing{index:02}"), &[("a", "b")]));
        }
        let err = error(apply(&ws, over));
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
        let err = error(apply(&ws, too_many));
        assert!(err.contains("100"), "{err}");
        assert!(read(&ws, "x")?.starts_with("item00"));
        let output = apply(&ws, hundred())?;
        let Output::Annotated(_, Preview::Batch { files }) = output else {
            panic!("expected batch preview");
        };
        assert_eq!(files.len(), 2);
        assert!(read(&ws, "x")?.starts_with("changed00"));
        assert!(read(&ws, "y")?.starts_with("changed00"));
        Ok(())
    }

    #[test]
    fn rollback_on_injected_failure_restores_committed_files() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Edit)?;
        write(&ws, "a", "alpha")?;
        write(&ws, "b", "beta")?;
        write(&ws, "c", "gamma")?;
        let mut calls = 0usize;
        let err = error(apply_with(
            &ws,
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

        let output = apply_with(
            &ws,
            vec![
                file("a", &[("alpha", "ALPHA")]),
                file("b", &[("beta", "BETA")]),
            ],
            |_| Ok(()),
            |_| Ok(()),
        )?;
        assert!(matches!(
            output,
            Output::Annotated(_, Preview::Batch { .. })
        ));
        assert_eq!(read(&ws, "a")?, "ALPHA");
        assert_eq!(read(&ws, "b")?, "BETA");
        Ok(())
    }

    #[test]
    fn post_commit_failure_is_included_in_rollback() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Edit)?;
        write(&ws, "a", "alpha")?;
        write(&ws, "b", "beta")?;
        let mut committed = 0usize;
        let err = error(apply_with(
            &ws,
            vec![
                file("a", &[("alpha", "ALPHA")]),
                file("b", &[("beta", "BETA")]),
            ],
            |_| Ok(()),
            |_| {
                committed += 1;
                if committed == 1 {
                    anyhow::bail!("injected post-commit failure");
                }
                Ok(())
            },
        ));
        assert!(err.contains("injected post-commit failure"), "{err}");
        assert_eq!(read(&ws, "a")?, "alpha");
        assert_eq!(read(&ws, "b")?, "beta");
        Ok(())
    }

    #[test]
    fn concurrent_locks_and_external_changes_are_detected() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Edit)?;
        write(&ws, "a", "one")?;
        write(&ws, "b", "two")?;
        let held = OpenOptions::new()
            .read(true)
            .write(true)
            .open(ws.root.join("a"))?;
        held.try_lock()?;
        let err = error(apply(
            &ws,
            vec![file("a", &[("one", "ONE")]), file("b", &[("two", "TWO")])],
        ));
        assert!(err.contains("another edit"), "{err}");
        assert_eq!(read(&ws, "a")?, "one");
        assert_eq!(read(&ws, "b")?, "two");
        held.unlock()?;

        write(&ws, "a", "alpha")?;
        write(&ws, "b", "beta")?;
        let root = ws.root.clone();
        let mut calls = 0usize;
        let err = error(apply_with(
            &ws,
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
        Ok(())
    }

    #[test]
    fn rollback_skips_concurrently_changed_committed_target() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Edit)?;
        write(&ws, "a", "alpha")?;
        write(&ws, "b", "beta")?;
        let root = ws.root.clone();
        let mut first: Option<String> = None;
        let mut calls = 0usize;
        let err = error(apply_with(
            &ws,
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
        let other = if first == "a" { "b" } else { "a" };
        assert_eq!(read(&ws, &first)?, "concurrent");
        assert_eq!(
            read(&ws, other)?,
            if first == "a" { "beta" } else { "alpha" }
        );
        Ok(())
    }
}
