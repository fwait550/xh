//! File tools run with the current account's filesystem permissions.
use super::{Tool, function};
use crate::{detail::Preview, protocol::Workspace};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::{
    fmt::Write as _,
    fs::{self, File},
    io::{Read, Write},
    path::Path,
};

mod batch;
mod edit;
mod edit_diff;
mod guard;
mod ops;
mod paths;
mod read_batch;
mod search;
mod worker;
mod write;
mod write_batch;

use edit::Replacement;
use paths::resolve;
pub(super) use worker::run;
use worker::{check_cancelled, open_file, open_read};
use write::{overwrite, overwrite_checked, overwrite_unchecked, overwrite_unreadable};

const MAX_FILE: u64 = 1024 * 1024;
const MAX_TEXT: usize = 24 * 1024;
const MAX_ENTRIES: usize = 4000;
const MAX_LINES: usize = 200;
pub(super) const MAX_CONTEXT_LINES: usize = 5;
const MAX_FILES: usize = 32;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileEdit {
    path: String,
    edits: Vec<Replacement>,
    edit_range: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteFile {
    path: String,
    content: String,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum WriteRequest {
    Single(WriteFile),
    Batch { files: Vec<WriteFile> },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadFile {
    path: String,
    start_line: Option<usize>,
    end_line: Option<usize>,
    start_column: Option<usize>,
    #[serde(default)]
    for_edit: bool,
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
    let path = json!({"type":"string"});
    let read_path = json!({"type":"string","description":"Relative or absolute path, file URL or ~/ path. Supports .. and symlinks."});
    let include_ignored = json!({"type":"boolean","description":"Include ignored, build and cache paths. To follow a symlink, pass it as path."});
    let exclude = json!({"type":"string","description":"Skip matching files or directories with a glob relative to path."});
    let limit = json!({"type":"integer","minimum":1,"maximum":MAX_LINES,"default":MAX_LINES});
    let offset = json!({"type":"integer","minimum":0,"description":"Skip results using next_offset with unchanged filters."});
    let cursor = json!({"type":"string","description":"Resume with next_cursor and the same path, pattern and filters."});
    let mut tools = vec![
        function(
            "read",
            "Read a file, image or directory. Text ranges are 1-based, up to 200 lines.",
            json!({
                "path":read_path, "start_line":{"type":"integer","minimum":1},
                "end_line":{"type":"integer","minimum":1},
                "start_column":{"type":"integer","minimum":1,"description":"Continue a truncated line from this 1-based Unicode character. Use with start_line only, not end_line or for_edit."},
                "for_edit":{"type":"boolean","description":"Return edit_range for the complete lines shown. Set start_line and end_line to select a range."},
                "files":{"type":"array","minItems":1,"maxItems":MAX_FILES,"description":"Use files alone to batch text ranges. Results are labeled by path.","items":{
                    "type":"object","additionalProperties":false,"required":["path"],
                    "properties":{"path":path,"start_line":{"type":"integer","minimum":1},"end_line":{"type":"integer","minimum":1},"start_column":{"type":"integer","minimum":1},"for_edit":{"type":"boolean"}}
                }}
            }),
            &[],
        ),
        function(
            "stat",
            "Get size, permissions, modification time, line count and line endings without returning file contents.",
            json!({"path":path}),
            &["path"],
        ),
        function(
            "grep",
            "Search UTF-8 files from path (default project root). Matches use path:line:text, context uses path-line-text.",
            json!({
                "pattern":{"type":"string","minLength":1,"description":"Literal text by default. For alternatives supply both pattern and regex, e.g. {\"pattern\":\"foo|bar\",\"regex\":true}."}, "path":path,
                "include":{"type":"string","description":"File glob relative to path, e.g. *.rs or src/**/*.rs. A glob without / matches file names recursively."},
                "include_ignored":include_ignored, "exclude":exclude, "offset":offset, "limit":limit,"cursor":cursor,
                "mode":{"type":"string","enum":["matches","files_with_matches","count"],"default":"matches"},
                "context_lines":{"type":"integer","minimum":0,"maximum":MAX_CONTEXT_LINES},
                "case_insensitive":{"type":"boolean"}, "regex":{"type":"boolean"}
            }),
            &["pattern"],
        ),
        function(
            "glob",
            "Find files relative to path (default project root). Globs without / match file names recursively.",
            json!({"pattern":{"type":"string","minLength":1}, "path":path, "include_ignored":include_ignored,
                "exclude":exclude,"offset":offset,"limit":limit,"cursor":cursor,"mode":{"type":"string","enum":["matches","count"],"default":"matches"}}),
            &["pattern"],
        ),
    ];
    if can_edit {
        // Describe replacements once, even when the same fields occur in nested batches.
        let old = json!({"type":"string","minLength":1});
        let new = json!({"type":"string"});
        let all = json!({"type":"boolean"});
        let edits = json!({"type":"array","minItems":1,"maxItems":edit::MAX_EDITS,"items":{
            "type":"object", "additionalProperties":false,
            "properties":{"old_string":old,"new_string":new,"replace_all":all},
            "required":["old_string","new_string"]
        }});
        let range = json!({"type":"string","description":"Optional edit_range from read(for_edit=true). Rejects stale reads and restricts matching to the displayed lines."});
        tools.push(function(
            "edit",
            concat!(
                "Edit UTF-8 files up to 1 MiB. LF preserves CRLF. Use path with old_string/new_string or edits, or files alone. ",
                "Match exact original text without line numbers, uniquely unless replace_all. Matches must not overlap. ",
                "Empty new_string deletes. Checks all files before writing and attempts rollback on failure."
            ),
            json!({
                "path":path, "old_string":old, "new_string":new, "replace_all":all,
                "edit_range":range, "edits":edits,
                "files":{"type":"array","minItems":1,"maxItems":MAX_FILES,"items":{
                    "type":"object","additionalProperties":false,"required":["path","edits"],
                    "properties":{"path":path,"edits":edits,"edit_range":{"type":"string"}}
                }}
            }),
            &[],
        ));
        tools.push(function(
            "write",
            "Create or replace UTF-8 files and create missing directories. Use path and content or files alone. Max 1 MiB each, 2 MiB total JSON. Batches check all targets first and attempt rollback on failure.",
            json!({
                "path":path, "content":{"type":"string"},
                "files":{"type":"array","minItems":1,"maxItems":MAX_FILES,"items":{
                    "type":"object","additionalProperties":false,"required":["path","content"],
                    "properties":{"path":path,"content":{"type":"string"}}
                }}
            }),
            &[],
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
        files: Option<Vec<ReadFile>>,
        path: Option<String>,
        start_line: Option<usize>,
        end_line: Option<usize>,
        start_column: Option<usize>,
        for_edit: Option<bool>,
    },
    Stat {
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
    Write(WriteRequest),
}

fn root_path() -> String {
    ".".into()
}

#[cfg(unix)]
fn identity(file: &File) -> Result<(u64, u64)> {
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino()))
}
#[cfg(windows)]
use crate::winfs::id as identity;

fn bytes(mut file: &File) -> Result<Vec<u8>> {
    let meta = file.metadata()?;
    // Detect images from their bytes so a .png suffix alone cannot expand the text budget.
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

pub(crate) use xh_protocol::raster::image_mime;

fn range(start: Option<usize>, end: Option<usize>) -> Result<(usize, usize)> {
    let start = start.unwrap_or(1);
    let end = end.unwrap_or(usize::MAX);
    ensure!(start > 0 && start <= end, "invalid line range");
    Ok((start, end))
}

fn validate_read(
    start_line: Option<usize>,
    end_line: Option<usize>,
    start_column: Option<usize>,
    for_edit: bool,
) -> Result<(usize, usize)> {
    let (start, end) = range(start_line, end_line)?;
    if let Some(col) = start_column {
        ensure!(
            col > 0 && !for_edit && start_line.is_some() && end_line.is_none_or(|end| end == start),
            "start_column requires one start_line, a positive column and no for_edit"
        );
    }
    Ok((start, end))
}

fn page<'a>(
    lines: impl Iterator<Item = &'a str>,
    start: usize,
    end: usize,
    column: Option<usize>,
) -> Result<String> {
    page_with(lines, start, end, column, MAX_TEXT, false)
}

fn page_with<'a>(
    lines: impl Iterator<Item = &'a str>,
    start: usize,
    end: usize,
    column: Option<usize>,
    max_text: usize,
    continuation: bool,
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
        if offset >= MAX_LINES || (offset > 0 && out.len() + line.len() + 24 > max_text) {
            if continuation {
                writeln!(
                    out,
                    "[more lines available, continue with start_line={number}]"
                )?;
            } else {
                out.push_str("[more lines available]\n");
            }
            break;
        }
        let limit = line.floor_char_boundary(max_text - 24);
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

fn directory_entries(
    dir: &Path,
    skip: usize,
    limit: usize,
    recursive: bool,
) -> Result<DirectoryEntries> {
    let mut entries = DirectoryEntries::default();
    for entry in fs::read_dir(dir)?.skip(skip) {
        check_cancelled()?;
        if entries.scanned == limit {
            entries.truncated = true;
            break;
        }
        entries.scanned += 1;
        let entry = entry?;
        let (Ok(mut name), Ok(kind)) = (entry.file_name().into_string(), entry.file_type()) else {
            entries.unreadable += 1;
            continue;
        };
        if kind.is_dir() {
            name.push('/');
        } else if recursive && !kind.is_file() {
            continue;
        }
        entries.names.push(name);
    }
    entries.names.sort_unstable();
    Ok(entries)
}

fn read(path: &Path, start: usize, end: usize, column: Option<usize>) -> Result<Output> {
    if path.is_dir() {
        ensure!(column.is_none(), "start_column requires a text file");
        let entries = directory_entries(path, 0, MAX_ENTRIES, false)?;
        let mut out = page(entries.names.iter().map(String::as_str), start, end, None)?;
        if entries.truncated {
            out.push_str("[directory truncated]\n");
        }
        return Ok(Output::Annotated(out, Preview::Directory));
    }
    let data = bytes(&open_read(path)?)?;
    if let Some(mime) = image_mime(&data) {
        ensure!(column.is_none(), "start_column requires a text file");
        let (prepared, raster) = crate::raster::prepare_preview(&data)?;
        let data = match prepared {
            std::borrow::Cow::Borrowed(_) => data,
            std::borrow::Cow::Owned(prepared) => prepared,
        };
        return Ok(Output::Image {
            mime,
            raster,
            bytes: data,
        });
    }
    ensure!(!data.contains(&0), "binary file");
    let text = String::from_utf8(data).context("file must be UTF-8")?;
    Ok(Output::Text(text_page(
        &text, start, end, column, MAX_TEXT, false,
    )?))
}

fn text_page(
    text: &str,
    start: usize,
    end: usize,
    column: Option<usize>,
    max_text: usize,
    continuation: bool,
) -> Result<String> {
    let mut out = page_with(text.lines(), start, end, column, max_text, continuation)?;
    if text.is_empty() {
        out.push_str("[empty file]\n");
    } else if out.is_empty() {
        writeln!(out, "[past end of file, {} lines]", text.lines().count())?;
    } else {
        note_endings(text, start, &mut out);
    }
    Ok(out)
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

fn write_file(ws: &Workspace, path: &str, content: &str) -> Result<Output> {
    use crate::protocol::ToolMode;
    ensure!(
        matches!(ws.mode, ToolMode::Edit | ToolMode::Full),
        "file changes are disabled"
    );
    let target = resolve(ws, path)?;
    let created = !target.try_exists()?;
    if created {
        write::ensure_size_limit(content.len() as u64)?;
        check_cancelled()?;
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
    }
    // A FIFO opened read+write would act as its own reader. Only request
    // read access for regular files, to back up bytes under the same lock.
    let regular = created || target.is_file();
    let mut options = File::options();
    options.read(regular).write(true).create(created);
    let (mut file, readable) = match open_file(&mut options, &target) {
        Ok(file) => (file, regular),
        Err(err) if regular && !created && err.kind() == std::io::ErrorKind::PermissionDenied => {
            (open_file(options.read(false), &target)?, false)
        }
        Err(err) => return Err(err.into()),
    };
    check_cancelled()?;
    let before = if file.metadata()?.is_file() {
        let _lock = EditLock::acquire(&file)?;
        if readable {
            let before = if created { None } else { preview_text(&file) };
            overwrite(&file, content)?;
            before
        } else {
            overwrite_unreadable(&file, content)?;
            None
        }
    } else {
        check_cancelled()?;
        file.write_all(content.as_bytes())?;
        None
    };
    let diff = edit_diff::build(created, before.as_deref(), content);
    Ok(Output::Annotated(
        format!("Wrote {} bytes", content.len()),
        Preview::Write {
            path: path.to_owned(),
            created,
            lines: content.lines().count(),
            bytes: content.len(),
            diff,
        },
    ))
}

pub(super) fn execute(ws: &Workspace, name: &str, args: Value) -> Result<Output> {
    check_cancelled()?;
    // Report how to correct the call without echoing argument values into the error.
    let request: Request = serde_json::from_value(json!({"name":name,"args":args}))
        .context(match name {
            "stat" => "expected one path",
            "edit" => "invalid edit arguments. Supply path and either old_string + new_string or edits, or files for a batch. Use write for a complete file",
            "write" => "invalid write arguments. Supply path and the complete content as strings, or files alone for a batch",
            "read" => "invalid read arguments. Supply path or files, with optional positive start_line, end_line, start_column or boolean for_edit",
            "grep" | "glob" => "invalid search arguments. Supply a string pattern and only the options in the tool definition",
            _ => "unknown file tool",
        })?;
    match request {
        Request::Stat { path } => ops::stat(ws, &path),
        Request::Write(WriteRequest::Batch { files }) => write_batch::batch(ws, files),
        Request::Write(WriteRequest::Single(WriteFile { path, content })) => {
            crate::provider::ensure_not_compacted_placeholder("content", &content)?;
            ensure!(
                content.len() <= MAX_FILE as usize && !content.contains('\0'),
                "oversized or binary file"
            );
            write_file(ws, &path, &content)
        }
        Request::Edit {
            files: Some(files),
            path: None,
            old_string: None,
            new_string: None,
            replace_all: None,
            edits: None,
            edit_range: None,
        } => batch::apply(ws, files),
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
            batch::single(
                ws,
                FileEdit {
                    path,
                    edits,
                    edit_range,
                },
            )
        }
        Request::Read {
            files: Some(files),
            path: None,
            start_line: None,
            end_line: None,
            start_column: None,
            for_edit: None,
        } => read_batch::run(ws, files),
        Request::Read { files: Some(_), .. } => bail!("files must be supplied alone"),
        Request::Read {
            files: None,
            path,
            start_line,
            end_line,
            start_column,
            for_edit,
        } => {
            let path = path.context("read requires path or files")?;
            let for_edit = for_edit.unwrap_or(false);
            let (start, end) = validate_read(start_line, end_line, start_column, for_edit)?;
            let resolved = resolve(ws, &path)?;
            if for_edit {
                return guard::read(&open_read(&resolved)?, &path, start, end_line);
            }
            read(
                &resolved,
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
            &resolve(ws, &path)?,
            &path,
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
        } => {
            // Context only affects how much surrounding text is displayed. Keep the
            // original matches and paging instead of requiring another model round trip.
            let mut output = search::run(
                &resolve(ws, &path)?,
                &path,
                search::Query::Grep {
                    pattern: &pattern,
                    include: include.as_deref(),
                    context_lines: context_lines.min(MAX_CONTEXT_LINES),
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
            )?;
            if context_lines > MAX_CONTEXT_LINES
                && mode.as_deref().is_none_or(|m| m == "matches")
                && let Output::Annotated(text, _) = &mut output
            {
                text.push_str(&format!("[context_lines capped at {MAX_CONTEXT_LINES}]\n"));
            }
            Ok(output)
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::protocol::ToolMode;
    use std::{
        fs::Permissions,
        os::unix::fs::{PermissionsExt, symlink},
    };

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
        execute(ws, name, args)
    }

    #[test]
    fn grep_caps_excess_context_without_changing_matches_or_paging() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Read)?;
        fs::write(
            ws.root.join("sample"),
            "before\n".repeat(6) + "hit\nhit\nafter\n",
        )?;
        let grep = |n: Value, mode: &str| {
            run(
                &ws,
                "grep",
                json!({
                    "path":"sample", "pattern":"hit", "context_lines":n, "limit":1, "mode":mode
                }),
            )
        };
        let Output::Annotated(normal, preview) = grep(json!(5), "matches")? else {
            unreachable!()
        };
        assert!(normal.starts_with("sample-2-before\n"));
        assert!(normal.contains("sample:7:hit\n"));
        assert!(normal.contains("[next_offset: 1]"));
        for n in [6, 32, usize::MAX] {
            assert_eq!(
                grep(json!(n), "matches")?,
                Output::Annotated(
                    format!("{normal}[context_lines capped at 5]\n"),
                    preview.clone()
                )
            );
        }
        for mode in ["count", "files_with_matches"] {
            assert_eq!(grep(json!(6), mode)?, grep(json!(5), mode)?);
        }
        for n in [json!(-1), json!("6"), json!(0.5)] {
            assert!(grep(n, "matches").is_err());
        }
        Ok(())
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
        assert_eq!(
            text(run(&ws, "read", json!({"path":"."}))?),
            "1\t.env\n2\tdir/\n3\tescape\n4\tlink\n5\tmany\n6\tnote_link\n"
        );
        for path in [
            "escape/note",
            ".git/config",
            "./.xh/settings.json",
            "link",
            "note_link",
        ] {
            run(&ws, "write", json!({"path":path,"content":"updated"}))?;
            assert_eq!(
                text(run(&ws, "read", json!({"path":path}))?),
                "1\tupdated\n"
            );
        }
        for path in ["../note", ".env", "dir/note"] {
            assert_eq!(
                text(run(&ws, "read", json!({"path":path}))?),
                "1\tupdated\n"
            );
        }
        Ok(())
    }

    #[test]
    fn reads_and_writes_null_device() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let ws = Workspace::at(tmp.path().canonicalize()?, ToolMode::Edit)?;
        run(
            &ws,
            "write",
            json!({"path":"/dev/null", "content":"discard"}),
        )?;
        assert_eq!(
            text(run(&ws, "read", json!({"path":"/dev/null"}))?),
            "[empty file]\n"
        );
        Ok(())
    }

    #[test]
    fn absolute_reads_and_edits_follow_links_and_parent_components() -> Result<()> {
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
            run(&ws, "write", json!({"path":path, "content":"changed"}))?;
            assert_eq!(
                text(run(&ws, "read", json!({"path":path}))?),
                "1\tchanged\n"
            );
        }
        std::fs::hard_link(&file, parent.join("other"))?;
        run(
            &ws,
            "edit",
            json!({"path":"../alias","old_string":"changed","new_string":"ok"}),
        )?;
        assert!(parent.join("alias").is_symlink());
        assert_eq!(fs::read_to_string(parent.join("other"))?, "ok");
        assert_eq!(fs::read_to_string(&file)?, "ok");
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
            ["read", "stat", "grep", "glob", "edit", "write"]
        );
        let grep = definitions(false)
            .into_iter()
            .find(|tool| tool.name == "grep")
            .unwrap();
        assert_eq!(
            grep.parameters["properties"]["context_lines"]["maximum"],
            MAX_CONTEXT_LINES
        );
        let write = definitions(true)
            .into_iter()
            .find(|tool| tool.name == "write")
            .unwrap();
        let batch = &write.parameters["properties"]["files"];
        assert_eq!(batch["minItems"], 1);
        assert_eq!(batch["maxItems"], MAX_FILES);
        assert_eq!(batch["items"]["required"], json!(["path", "content"]));
        Ok(())
    }

    #[test]
    fn single_and_batched_edits_share_replacement_constraints() {
        let edit = definitions(true)
            .into_iter()
            .find(|tool| tool.name == "edit")
            .unwrap();
        let props = &edit.parameters["properties"];
        let edits = &props["edits"];
        let batch = &props["files"]["items"];
        assert_eq!(batch["required"], json!(["path", "edits"]));
        assert_eq!(&batch["properties"]["edits"], edits);
        assert_eq!(edits["maxItems"], edit::MAX_EDITS);
        assert_eq!(
            edits["items"]["required"],
            json!(["old_string", "new_string"])
        );
        assert_eq!(props["old_string"]["minLength"], 1);
        for key in ["old_string", "new_string", "replace_all"] {
            assert_eq!(edits["items"]["properties"][key], props[key]);
        }
    }

    #[test]
    fn write_requires_one_unambiguous_form() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Edit)?;
        for args in [
            json!({"path":"a", "content":"a", "files":[{"path":"b", "content":"b"}]}),
            json!({"path":"a", "files":[{"path":"b", "content":"b"}]}),
            json!({"files":[{"path":"a"}]}),
            json!({"files":[{"path":"a", "content":"a", "extra":true}]}),
        ] {
            assert!(run(&ws, "write", args).is_err());
        }
        assert_eq!(fs::read_dir(ws.root)?.count(), 0);
        Ok(())
    }

    #[test]
    fn edit_preserves_executable_bits() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Edit)?;
        let path = ws.root.join("script");
        std::fs::write(&path, "before")?;
        std::fs::set_permissions(&path, Permissions::from_mode(0o751))?;
        run(
            &ws,
            "edit",
            json!({"path":"script","old_string":"before","new_string":"after"}),
        )?;
        assert_eq!(std::fs::metadata(path)?.mode() & 0o7777, 0o751);
        Ok(())
    }

    #[test]
    fn edit_preserves_mode_and_invalid_writes_leave_content_unchanged() -> Result<()> {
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

    #[test]
    fn write_and_edit_refuse_compacted_placeholders() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Edit)?;
        let placeholder = "[xh compacted content: 40000 bytes, 1 lines]";
        let err = run(
            &ws,
            "write",
            json!({"path": "single.txt", "content": placeholder}),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("refused compacted placeholder in content"),
            "{err}"
        );
        assert!(!ws.root.join("single.txt").exists());

        let batch_err = format!(
            "{:#}",
            run(
                &ws,
                "write",
                json!({"files": [
                    {"path": "ok.txt", "content": "real"},
                    {"path": "bad.txt", "content": placeholder}
                ]})
            )
            .unwrap_err()
        );
        assert!(
            batch_err.contains("refused compacted placeholder in content"),
            "{batch_err}"
        );
        assert!(!ws.root.join("ok.txt").exists());
        assert!(!ws.root.join("bad.txt").exists());

        let target = ws.root.join("edit.txt");
        std::fs::write(&target, "before\n")?;
        let err = run(
            &ws,
            "edit",
            json!({
                "path": "edit.txt",
                "old_string": "before",
                "new_string": "[xh compacted new_string: 20000 bytes, 10 lines]"
            }),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("refused compacted placeholder in new_string"),
            "{err}"
        );
        assert_eq!(std::fs::read_to_string(&target)?, "before\n");

        // Writing legitimate source code that mentions the marker must still succeed.
        run(
            &ws,
            "write",
            json!({"path": "test.rs", "content": "let s = \"[xh compacted content: 40000 bytes, 1 lines]\";\n"}),
        )?;
        assert!(
            std::fs::read_to_string(ws.root.join("test.rs"))?.contains("[xh compacted content:")
        );
        Ok(())
    }

    #[test]
    fn text_budget_reads_preserve_utf8_and_continue_completely() -> Result<()> {
        let (_tmp, ws) = setup(ToolMode::Read)?;
        let cut = MAX_TEXT - 24;
        let long = format!(
            "{}{}{}",
            "a".repeat(cut - 1),
            "中文测试",
            "z".repeat(MAX_TEXT)
        );
        std::fs::write(ws.root.join("long.txt"), format!("{long}\n"))?;
        let mut column = None;
        let mut parts = String::new();
        let mut pages = 0;
        loop {
            let args = match column {
                Some(column) => {
                    json!({"path":"long.txt","start_line":1,"start_column":column})
                }
                None => json!({"path":"long.txt"}),
            };
            let page = text(run(&ws, "read", args)?);
            pages += 1;
            assert!(pages < 10);
            assert!(page.len() <= MAX_TEXT + 64, "{}", page.len());
            assert!(!page.contains('\u{fffd}'));
            let content = page
                .lines()
                .next()
                .and_then(|line| line.strip_prefix("1\t"))
                .expect("numbered line content");
            parts.push_str(content);
            let Some(note) = page
                .lines()
                .find(|line| line.starts_with("[line truncated,"))
            else {
                assert!(!page.contains("line truncated"));
                break;
            };
            column = Some(
                note.rsplit_once("start_column=")
                    .and_then(|(_, value)| value.trim_end_matches(']').parse::<usize>().ok())
                    .expect("start_column continuation"),
            );
        }
        assert!(pages > 1);
        assert_eq!(parts, long);

        let lines: Vec<String> = (1..=300)
            .map(|i| format!("line{i:03}-{}", "x".repeat(120)))
            .collect();
        std::fs::write(ws.root.join("many.txt"), format!("{}\n", lines.join("\n")))?;
        let mut start = 1;
        let mut shown = 0;
        let mut pages = 0;
        loop {
            let page = text(run(
                &ws,
                "read",
                json!({"path":"many.txt","start_line":start}),
            )?);
            pages += 1;
            assert!(pages < 10);
            assert!(!page.contains('\u{fffd}'));
            if pages == 1 {
                assert!(page.len() <= MAX_TEXT + 64, "{}", page.len());
            }
            let numbered: Vec<_> = page
                .lines()
                .filter_map(|line| line.split_once('\t'))
                .collect();
            assert!(!numbered.is_empty());
            for (number, content) in &numbered {
                let number: usize = number.parse()?;
                shown += 1;
                assert_eq!(number, shown);
                assert_eq!(*content, lines[shown - 1]);
            }
            if page.contains("[more lines available]") {
                assert!(!page.contains("start_line="));
                start = shown + 1;
            } else {
                break;
            }
        }
        assert!(pages > 1);
        assert_eq!(shown, lines.len());
        Ok(())
    }
}
