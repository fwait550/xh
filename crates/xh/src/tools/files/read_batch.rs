//! Batch text reads with per-item labels, failures and a shared output budget.
use super::{
    MAX_FILE, MAX_FILES, MAX_TEXT, Output, ReadFile, Workspace, check_cancelled, guard, image_mime,
    open_read, resolve, text_page, validate_read,
};
use anyhow::{Context, Result, ensure};
use std::{fs::File, io::Read};

const FOOTER_RESERVE: usize = 512;
const NOTE_RESERVE: usize = 2048;

pub(super) fn run(ws: &Workspace, files: Vec<ReadFile>) -> Result<Output> {
    ensure!(!files.is_empty(), "files must not be empty");
    ensure!(
        files.len() <= MAX_FILES,
        "at most {MAX_FILES} files are allowed"
    );
    // Keep enough room for the explicit truncation footer.
    let limit = MAX_TEXT - FOOTER_RESERVE;
    let mut out = String::new();
    let mut omitted = Vec::new();
    for (index, item) in files.iter().enumerate() {
        check_cancelled()?;
        let header = format!("==> {} <==\n", clip(&item.path, 512));
        if out.len() + header.len() + 16 > limit {
            omitted.extend(
                files[index..]
                    .iter()
                    .enumerate()
                    .map(|(offset, item)| (index + offset + 1, item.path.as_str())),
            );
            break;
        }
        let budget = limit - out.len() - header.len();
        let body = match render(ws, item, budget) {
            Ok(Some(body)) if body.len() <= budget => body,
            Ok(_) => {
                omitted.extend(
                    files[index..]
                        .iter()
                        .enumerate()
                        .map(|(offset, item)| (index + offset + 1, item.path.as_str())),
                );
                break;
            }
            Err(err) => clip_error(format!("error: {err:#}\n"), budget),
        };
        out.push_str(&header);
        out.push_str(&body);
    }
    if !omitted.is_empty() {
        out.push_str(&footer(&omitted));
    }
    debug_assert!(out.len() <= MAX_TEXT);
    Ok(Output::Text(out))
}

fn render(ws: &Workspace, item: &ReadFile, budget: usize) -> Result<Option<String>> {
    let (start, end) = validate_read(
        item.start_line,
        item.end_line,
        item.start_column,
        item.for_edit,
    )?;
    if budget < 128 {
        return Ok(None);
    }
    let text = read_text(&open_read(&resolve(ws, &item.path)?)?)?;
    let max_text = budget - (budget / 4).min(NOTE_RESERVE);
    if item.for_edit {
        return guard::batch_read(&text, &item.path, start, item.end_line, max_text);
    }
    Ok(Some(text_page(
        &text,
        start,
        if item.start_column.is_some() {
            start
        } else {
            end
        },
        item.start_column,
        max_text,
        true,
    )?))
}

fn read_text(file: &File) -> Result<String> {
    let mut file = file;
    let meta = file.metadata()?;
    ensure!(meta.is_file(), "batch read only supports text files");
    let mut data = Vec::new();
    Read::by_ref(&mut file).take(12).read_to_end(&mut data)?;
    ensure!(
        image_mime(&data).is_none(),
        "images are not supported in batch read"
    );
    ensure!(meta.len() <= MAX_FILE, "file exceeds 1 MiB");
    Read::by_ref(&mut file)
        .take(MAX_FILE + 1 - data.len() as u64)
        .read_to_end(&mut data)?;
    ensure!(data.len() as u64 <= MAX_FILE, "file exceeds 1 MiB");
    ensure!(!data.contains(&0), "binary file");
    String::from_utf8(data).context("file must be UTF-8")
}

fn clip(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let end = text.floor_char_boundary(max.saturating_sub(4));
    let mut out = text[..end].to_owned();
    out.push('…');
    out
}

fn clip_error(mut text: String, budget: usize) -> String {
    if text.len() <= budget {
        return text;
    }
    let end = text.floor_char_boundary(budget.saturating_sub(4));
    text.truncate(end);
    text.push_str("...\n");
    text
}

fn footer(omitted: &[(usize, &str)]) -> String {
    let suffix = "; call read again with those files to continue]\n";
    let mut out = format!("[batch truncated: {} file(s) not shown: ", omitted.len());
    for (index, (position, path)) in omitted.iter().enumerate() {
        let room = FOOTER_RESERVE.saturating_sub(out.len() + suffix.len() + 8);
        if room < 8 {
            out.push_str("...");
            break;
        }
        if index > 0 {
            out.push_str(", ");
        }
        out.push_str(&format!("#{position} "));
        let room = FOOTER_RESERVE.saturating_sub(out.len() + suffix.len() + 4);
        out.push_str(&clip(path, room.min(96)));
    }
    out.push_str(suffix);
    if out.len() > FOOTER_RESERVE {
        let end = out.floor_char_boundary(FOOTER_RESERVE - 1);
        out.truncate(end);
        out.push('\n');
    }
    out
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::{MAX_LINES, MAX_TEXT, execute};
    use crate::protocol::{ToolMode, Workspace};
    use crate::tools::files::Output;
    use anyhow::Result;
    use serde_json::{Value, json};

    fn setup() -> Result<(tempfile::TempDir, Workspace)> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().join("work");
        std::fs::create_dir(&root)?;
        let ws = Workspace::at(root.canonicalize()?, ToolMode::Full)?;
        Ok((tmp, ws))
    }

    fn text(out: Output) -> String {
        match out {
            Output::Text(text) => text,
            _ => panic!("expected text output"),
        }
    }

    fn read(ws: &Workspace, args: Value) -> Result<String> {
        execute(ws, "read", args).map(text)
    }

    #[test]
    fn labels_items_and_isolates_failures() -> Result<()> {
        let (_tmp, ws) = setup()?;
        std::fs::write(ws.root.join("a.txt"), "one\ntwo\nthree\n")?;
        std::fs::write(ws.root.join("b.txt"), "alpha\nbeta\n")?;
        std::fs::create_dir(ws.root.join("dir"))?;
        std::fs::write(
            ws.root.join("image.png"),
            b"\x89PNG\r\n\x1a\nnot a real image",
        )?;
        let out = read(
            &ws,
            json!({"files":[
                {"path":"a.txt","start_line":2,"end_line":3},
                {"path":"missing.txt"},
                {"path":"b.txt"},
                {"path":"dir"},
                {"path":"image.png"}
            ]}),
        )?;
        let a = out
            .find("==> a.txt <==\n2\ttwo\n3\tthree\n")
            .expect("a section");
        let missing = out
            .find("==> missing.txt <==\nerror:")
            .expect("missing error");
        let b = out
            .find("==> b.txt <==\n1\talpha\n2\tbeta\n")
            .expect("b section");
        let dir = out.find("==> dir <==\nerror:").expect("dir error");
        let image = out.find("==> image.png <==\nerror:").expect("image error");
        assert!(a < missing && missing < b && b < dir && dir < image);
        assert!(out.contains("images are not supported in batch read"));
        assert!(out.contains("batch read only supports text files"));
        Ok(())
    }

    #[test]
    fn validates_arguments_and_per_item_errors() -> Result<()> {
        let (_tmp, ws) = setup()?;
        std::fs::write(ws.root.join("a.txt"), "a\n")?;
        std::fs::write(ws.root.join("b.txt"), "b\n")?;
        assert!(
            read(&ws, json!({"files":[]}))
                .unwrap_err()
                .to_string()
                .contains("must not be empty")
        );
        let too_many: Vec<_> = (0..=32).map(|i| json!({"path":format!("{i}")})).collect();
        assert!(
            read(&ws, json!({"files":too_many}))
                .unwrap_err()
                .to_string()
                .contains("at most 32")
        );
        assert!(read(&ws, json!({"path":"a.txt","files":[{"path":"a.txt"}]})).is_err());
        assert!(read(&ws, json!({"files":[{"path":"a.txt"}],"start_line":1})).is_err());
        assert!(read(&ws, json!({})).is_err());
        assert!(read(&ws, json!({"files":[{"path":"a.txt","extra":true}]})).is_err());
        let out = read(
            &ws,
            json!({"files":[
                {"path":"a.txt","start_line":0},
                {"path":"b.txt","for_edit":true,"start_column":1}
            ]}),
        )?;
        assert!(out.contains("==> a.txt <==\nerror: invalid line range"));
        assert!(out.contains("==> b.txt <==\nerror: start_column requires"));
        let out = read(
            &ws,
            json!({"files":[
                {"path":"a.txt","start_line":0},
                {"path":"b.txt"}
            ]}),
        )?;
        assert!(out.contains("==> b.txt <==\n1\tb\n"));
        Ok(())
    }

    #[test]
    fn continuation_and_total_limits_are_explicit() -> Result<()> {
        let (_tmp, ws) = setup()?;
        let long: String = (1..=MAX_LINES + 5).map(|i| format!("line{i}\n")).collect();
        std::fs::write(ws.root.join("long.txt"), &long)?;
        let first = read(&ws, json!({"files":[{"path":"long.txt"}]}))?;
        assert!(first.contains("[more lines available, continue with start_line=201]"));
        let second = read(&ws, json!({"files":[{"path":"long.txt","start_line":201}]}))?;
        assert!(second.contains("201\tline201\n"));
        assert!(second.contains("205\tline205\n"));
        assert!(!second.contains("more lines available"));
        // Original single-file wording stays unchanged.
        let single = read(&ws, json!({"path":"long.txt"}))?;
        assert!(single.contains("[more lines available]\n"));
        assert!(!single.contains("continue with start_line"));

        let big: String = (1..=MAX_LINES)
            .map(|i| format!("{i:03}{}\n", "x".repeat(197)))
            .collect();
        for name in [
            "big1.txt", "big2.txt", "big3.txt", "big4.txt", "big5.txt", "big6.txt",
        ] {
            std::fs::write(ws.root.join(name), &big)?;
        }
        let out = read(
            &ws,
            json!({"files":[
                {"path":"big1.txt"},{"path":"big2.txt"},{"path":"big3.txt"},
                {"path":"big4.txt"},{"path":"big5.txt"},{"path":"big6.txt"}
            ]}),
        )?;
        assert!(out.len() <= MAX_TEXT);
        assert!(out.contains("==> big1.txt <==\n"));
        assert!(out.contains("==> big2.txt <==\n"));
        assert!(out.contains("continue with start_line="));
        assert!(out.contains("[batch truncated:"));
        assert!(out.contains("#6 big6.txt"));
        assert!(out.contains("call read again"));

        let expected = "a".repeat(60_000);
        std::fs::write(ws.root.join("line.txt"), format!("{expected}\n"))?;
        let mut column = None;
        let mut joined = String::new();
        let mut pages = 0;
        loop {
            let args = match column {
                Some(column) => {
                    json!({"files":[{"path":"line.txt","start_line":1,"start_column":column}]})
                }
                None => json!({"files":[{"path":"line.txt"}]}),
            };
            let page = read(&ws, args)?;
            pages += 1;
            assert!(pages <= 10, "continuation should finish quickly");
            assert!(page.len() <= MAX_TEXT);
            let content = page
                .lines()
                .find_map(|line| line.strip_prefix("1\t"))
                .expect("numbered line content");
            joined.push_str(content);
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
            assert!(column.unwrap() > 1);
        }
        assert!(pages > 1);
        assert_eq!(joined, expected);
        Ok(())
    }

    #[test]
    fn keeps_for_edit_tokens_for_each_item() -> Result<()> {
        let (_tmp, ws) = setup()?;
        std::fs::write(ws.root.join("x.txt"), "a\nb\nc\n")?;
        std::fs::write(ws.root.join("y.txt"), "x\ny\n")?;
        let out = read(
            &ws,
            json!({"files":[
                {"path":"x.txt","for_edit":true},
                {"path":"y.txt","start_line":2,"end_line":2,"for_edit":true}
            ]}),
        )?;
        let x_header = out.find("==> x.txt <==\n").expect("x label");
        let y_header = out.find("==> y.txt <==\n").expect("y label");
        let first_token = out.find("edit_range: ").expect("first token");
        let second_token = out[first_token + 1..]
            .find("edit_range: ")
            .map(|offset| offset + first_token + 1)
            .expect("second token");
        assert!(x_header < first_token && first_token < y_header && y_header < second_token);
        let tokens: Vec<_> = out
            .lines()
            .filter_map(|line| line.strip_prefix("edit_range: "))
            .collect();
        assert_eq!(tokens.len(), 2);
        execute(
            &ws,
            "edit",
            json!({"path":"x.txt","old_string":"b","new_string":"B","edit_range":tokens[0]}),
        )?;
        execute(
            &ws,
            "edit",
            json!({"path":"y.txt","old_string":"y","new_string":"Y","edit_range":tokens[1]}),
        )?;
        assert_eq!(std::fs::read_to_string(ws.root.join("x.txt"))?, "a\nB\nc\n");
        assert_eq!(std::fs::read_to_string(ws.root.join("y.txt"))?, "x\nY\n");
        Ok(())
    }
}
