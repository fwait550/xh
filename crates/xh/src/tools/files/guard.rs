//! Optional optimistic concurrency guard for a fully displayed range of lines.
//! Never grants access. Paths and permissions are verified again on each call.
use super::{MAX_LINES, MAX_TEXT, Output, Replacement, edit, preview_text};
use anyhow::{Context, Result, ensure};
use std::{
    fmt::Write as _,
    fs::File,
    hash::{DefaultHasher, Hash, Hasher},
};

fn token(path: &str, text: &str, start: usize, end: usize) -> String {
    let mut tag = DefaultHasher::new();
    (path, text, start, end).hash(&mut tag);
    format!("{start}:{end}:{:016x}", tag.finish())
}

pub(super) fn read(file: &File, path: &str, start: usize, end: Option<usize>) -> Result<Output> {
    ensure!(
        start > 0 && end.is_none_or(|n| n >= start && n - start < MAX_LINES),
        "for_edit requires a range of 1 to {MAX_LINES} lines"
    );
    let text = preview_text(file).context("for_edit requires a UTF-8 file up to 1 MiB")?;
    let mut lines = text.split_inclusive('\n');
    let offset: usize = lines.by_ref().take(start - 1).map(str::len).sum();
    let mut limit = offset;
    let mut out = String::new();
    // An explicit end is a promise to show the entire requested range. An
    // open-ended read only guards the complete lines in the displayed page.
    let mut shown = 0;
    for line in lines {
        if end.is_some_and(|n| start + shown > n) {
            break;
        }
        let content = line
            .strip_suffix("\r\n")
            .or_else(|| line.strip_suffix('\n'))
            .unwrap_or(line);
        if shown == MAX_LINES || out.len() + content.len() + 24 > MAX_TEXT {
            ensure!(
                shown > 0,
                "line too long for edit_range. Use read without for_edit and match a unique snippet"
            );
            ensure!(end.is_none(), "edit range too large, request fewer lines");
            out.push_str("[more lines available]\n");
            break;
        }
        limit += line.len();
        writeln!(out, "{}\t{content}", start + shown)?;
        shown += 1;
    }
    ensure!(
        shown > 0 && end.is_none_or(|n| shown == n - start + 1),
        "edit range exceeds file length"
    );
    super::note_endings(&text, start, &mut out);
    writeln!(out, "edit_range: {}", token(path, &text, offset, limit))?;
    Ok(Output::Text(out))
}

pub(super) fn apply(path: &str, text: &str, range: &str, edits: &[Replacement]) -> Result<String> {
    let mut parts = range.split(':');
    let mut index = || {
        parts
            .next()
            .and_then(|s| s.parse::<usize>().ok())
            .context("invalid edit_range")
    };
    let (start, end) = (index()?, index()?);
    ensure!(
        token(path, text, start, end) == range,
        "file or range changed, read the current file again"
    );
    edit::apply_in(text, start..end, edits)
}
