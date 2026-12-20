//! GFM pipe tables rendered as aligned, width-bounded plain text.

use super::super::text::wrap_plain;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Align {
    Left,
    Center,
    Right,
}

pub(super) fn render(lines: &[&str], width: usize) -> Option<(usize, Vec<String>)> {
    if width == 0 || lines.len() < 2 || !lines[0].contains('|') || !lines[1].contains('|') {
        return None;
    }
    let header_raw = strip_cr(lines[0]);
    let delim_raw = strip_cr(lines[1]);
    if interrupts(header_raw) || interrupts(delim_raw) {
        return None;
    }
    let (header_cells, header_pipe) = split_row(header_raw);
    let (delim_cells, delim_pipe) = split_row(delim_raw);
    if !header_pipe
        || !delim_pipe
        || header_cells.is_empty()
        || header_cells.len() != delim_cells.len()
    {
        return None;
    }
    let aligns = delim_cells
        .iter()
        .map(|cell| alignment(cell))
        .collect::<Option<Vec<_>>>()?;
    let cols = header_cells.len();
    // Reject impossible grids before allocating the rectangular cell matrix.
    if cols * 2 + 1 > width {
        return None;
    }
    let header: Vec<String> = header_cells.iter().map(|cell| render_cell(cell)).collect();
    let mut rows = Vec::new();
    let mut consumed = 2;
    for line in &lines[2..] {
        let raw = strip_cr(line);
        if interrupts(raw) {
            break;
        }
        let (cells, had_pipe) = split_row(raw);
        if !had_pipe {
            break;
        }
        rows.push(
            cells
                .into_iter()
                .take(cols)
                .map(render_cell)
                .collect::<Vec<_>>(),
        );
        consumed += 1;
    }
    let out = layout(&header, &rows, &aligns, width)?;
    Some((consumed, out))
}

fn strip_cr(line: &str) -> &str {
    line.strip_suffix('\r').unwrap_or(line)
}

fn interrupts(line: &str) -> bool {
    let trimmed = line.trim_start_matches(' ');
    let indent = line.len() - trimmed.len();
    if indent > 3 || trimmed.starts_with('\t') || trimmed.is_empty() {
        return true;
    }
    if super::fence(line).is_some() {
        return true;
    }
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes)
        && matches!(trimmed.as_bytes().get(hashes), None | Some(b' ' | b'\t'))
    {
        return true;
    }
    trimmed.starts_with('>')
}

fn split_row(line: &str) -> (Vec<&str>, bool) {
    let line = line.trim();
    let bytes = line.as_bytes();
    let mut cells = Vec::new();
    let mut start = 0;
    let mut i = 0;
    let mut had_pipe = false;
    let mut code = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if code > 0 {
            if b == b'`' {
                let run = run_len(bytes, i, b'`');
                if run == code {
                    code = 0;
                }
                i += run;
            } else {
                i += 1;
            }
            continue;
        }
        match b {
            b'\\' => {
                if bytes.get(i + 1).is_some_and(|b| b.is_ascii()) {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            b'`' => {
                let run = run_len(bytes, i, b'`');
                if find_backticks(bytes, i + run, run).is_some() {
                    code = run;
                }
                i += run;
            }
            b'|' => {
                cells.push(&line[start..i]);
                start = i + 1;
                had_pipe = true;
                i += 1;
            }
            _ => i += 1,
        }
    }
    cells.push(&line[start..]);
    if had_pipe && cells.first().is_some_and(|cell| cell.trim().is_empty()) {
        cells.remove(0);
    }
    if had_pipe && cells.last().is_some_and(|cell| cell.trim().is_empty()) {
        cells.pop();
    }
    (cells, had_pipe)
}

fn alignment(cell: &str) -> Option<Align> {
    let cell = cell.trim();
    let (left, rest) = cell
        .strip_prefix(':')
        .map_or((false, cell), |rest| (true, rest));
    let (right, dashes) = rest
        .strip_suffix(':')
        .map_or((false, rest), |rest| (true, rest));
    if dashes.is_empty() || !dashes.bytes().all(|b| b == b'-') {
        return None;
    }
    Some(match (left, right) {
        (true, true) => Align::Center,
        (false, true) => Align::Right,
        _ => Align::Left,
    })
}

fn render_cell(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .filter_map(|c| match c {
            '\t' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect();
    let mut line = super::Line::default();
    super::inline(&mut line, clean.trim(), super::Tone::Text);
    line.text.replace("\\|", "|")
}

fn run_len(bytes: &[u8], i: usize, mark: u8) -> usize {
    bytes[i..].iter().take_while(|&&b| b == mark).count()
}

pub(super) fn find_backticks(bytes: &[u8], mut i: usize, run: usize) -> Option<usize> {
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let n = run_len(bytes, i, b'`');
            if n == run {
                return Some(i);
            }
            i += n;
        } else {
            i += 1;
        }
    }
    None
}

fn layout(
    header: &[String],
    rows: &[Vec<String>],
    aligns: &[Align],
    width: usize,
) -> Option<Vec<String>> {
    let cols = header.len();
    let mut natural = vec![1usize; cols];
    let mut min = vec![1usize; cols];
    for row in std::iter::once(header).chain(rows.iter().map(Vec::as_slice)) {
        for (j, cell) in row.iter().enumerate().take(cols) {
            natural[j] = natural[j].max(cell.width());
            min[j] = min[j].max(max_grapheme(cell));
        }
    }
    for j in 0..cols {
        natural[j] = natural[j].max(min[j]);
    }
    let total: usize = natural.iter().sum();
    let min_total: usize = min.iter().sum();
    let overhead = |pad: usize| cols + 1 + 2 * pad * cols;
    let pad = usize::from(total + overhead(1) <= width);
    let avail = width.checked_sub(overhead(pad))?;
    if avail < min_total {
        return None;
    }
    // Give every column room for its widest grapheme, then share the
    // remaining cells between columns that still need room.
    let mut widths = min;
    let mut free = avail - min_total;
    while free > 0 {
        let before = free;
        for (size, &target) in widths.iter_mut().zip(&natural) {
            if free > 0 && *size < target {
                *size += 1;
                free -= 1;
            }
        }
        if before == free {
            break;
        }
    }
    let mut out = vec![rule("┌", "┬", "┐", &widths, pad)];
    for (idx, row) in std::iter::once(header)
        .chain(rows.iter().map(Vec::as_slice))
        .enumerate()
    {
        let cells: Vec<_> = widths
            .iter()
            .enumerate()
            .map(|(i, &size)| wrap_plain(row.get(i).map_or("", String::as_str), size))
            .collect();
        push_row(&mut out, &cells, aligns, &widths, pad);
        if idx == 0 {
            out.push(rule("├", "┼", "┤", &widths, pad));
        }
    }
    out.push(rule("└", "┴", "┘", &widths, pad));
    Some(out)
}

fn max_grapheme(text: &str) -> usize {
    text.graphemes(true)
        .map(|g| g.width())
        .max()
        .unwrap_or(0)
        .max(1)
}

fn rule(left: &str, mid: &str, right: &str, widths: &[usize], pad: usize) -> String {
    let mut line = String::from(left);
    for (j, width) in widths.iter().enumerate() {
        if j > 0 {
            line.push_str(mid);
        }
        line.push_str(&"─".repeat(width + 2 * pad));
    }
    line.push_str(right);
    line
}

fn push_row(
    out: &mut Vec<String>,
    cells: &[Vec<String>],
    aligns: &[Align],
    widths: &[usize],
    pad: usize,
) {
    let height = cells.iter().map(Vec::len).max().unwrap_or(1);
    for line in 0..height {
        let mut row = String::from("│");
        for j in 0..widths.len() {
            let text = cells[j].get(line).map_or("", String::as_str);
            let extra = widths[j].saturating_sub(text.width());
            let (left, right) = match aligns[j] {
                Align::Left => (0, extra),
                Align::Right => (extra, 0),
                Align::Center => (extra / 2, extra - extra / 2),
            };
            row.push_str(&" ".repeat(pad + left));
            row.push_str(text);
            row.push_str(&" ".repeat(right + pad));
            row.push('│');
        }
        out.push(row);
    }
}

#[cfg(test)]
mod tests {
    use super::super::Markdown;
    use super::*;

    fn assert_safe(lines: &[String], width: usize) {
        for line in lines {
            assert!(line.width() <= width, "line exceeds {width}: {line:?}");
            assert!(
                !line.chars().any(char::is_control),
                "control char in {line:?}"
            );
        }
    }

    #[test]
    fn renders_aligned_table_with_wide_chars_and_inline() {
        let lines = [
            "| Name | Score | Note |",
            "| :--- | :---: | ---: |",
            "| 你好 | 7 | `a|b` |",
            "| x | 100 | a \\| b |",
        ];
        let (used, out) = Markdown::table(&lines, 60).unwrap();
        assert_eq!(used, 4);
        assert_safe(&out, 60);
        assert_eq!(
            out,
            [
                "┌──────┬───────┬───────┐",
                "│ Name │ Score │  Note │",
                "├──────┼───────┼───────┤",
                "│ 你好 │   7   │   a|b │",
                "│ x    │  100  │ a | b │",
                "└──────┴───────┴───────┘",
            ]
        );
    }

    #[test]
    fn narrow_columns_wrap_without_losing_content() {
        let lines = [
            "| Name | Value |",
            "| --- | --- |",
            "| 中文 | superlongword |",
        ];
        let (used, out) = Markdown::table(&lines, 12).unwrap();
        assert_eq!(used, 3);
        assert_safe(&out, 12);
        assert_eq!(
            out,
            [
                "┌────┬─────┐",
                "│Name│Value│",
                "├────┼─────┤",
                "│中文│super│",
                "│    │longw│",
                "│    │ord  │",
                "└────┴─────┘",
            ]
        );
        assert!(Markdown::table(&lines, 5).is_none());
    }

    #[test]
    fn handles_escaped_pipes_code_spans_and_inline_markers() {
        let lines = [
            "| A | B |",
            "| --- | --- |",
            "| a \\| b | `x|y` |",
            "| **bold** | ``c|`d`` |",
            "| \\*lit\\* | `a  b` |",
        ];
        let (used, out) = Markdown::table(&lines, 40).unwrap();
        assert_eq!(used, 5);
        assert_safe(&out, 40);
        assert!(out.iter().any(|l| l.contains("a | b") && l.contains("x|y")));
        assert!(out.iter().any(|l| l.contains("bold") && l.contains("c|`d")));
        assert!(
            out.iter()
                .any(|l| l.contains("*lit*") && l.contains("a  b"))
        );
        assert!(
            !out.iter()
                .any(|l| l.contains("\\|") || l.contains("**") || l.contains("``"))
        );
    }

    #[test]
    fn rejects_empty_incomplete_and_too_narrow_tables() {
        assert!(Markdown::table(&[], 40).is_none());
        assert!(Markdown::table(&["| a |"], 40).is_none());
        assert!(Markdown::table(&["| a |", "not a delimiter"], 40).is_none());
        assert!(Markdown::table(&["| a | b |", "| --- |"], 40).is_none());
        assert!(Markdown::table(&["| a |", "| --x |"], 40).is_none());
        assert!(Markdown::table(&["a", "---"], 40).is_none());
        assert!(Markdown::table(&["```", "| a |", "| - |", "| 1 |"], 40).is_none());
        assert!(Markdown::table(&["| 中 | b |", "| - | - |", "| 1 | 2 |"], 5).is_none());
    }

    #[test]
    fn stops_before_blocks_and_handles_optional_pipes_and_cell_counts() {
        let lines = [
            "a | b",
            ":--- | ---:",
            "1 |",
            "2 | 3 | 4",
            "```x|y",
            "| 5 | 6 |",
        ];
        let (used, out) = Markdown::table(&lines, 40).unwrap();
        assert_eq!(used, 4);
        assert_safe(&out, 40);
        assert!(out.iter().any(|l| l.contains('1')));
        assert!(out.iter().any(|l| l.contains('2') && l.contains('3')));
        assert!(!out.iter().any(|l| l.contains('4') || l.contains('5')));

        let (used, out) = Markdown::table(&["| a | b |", "| - | - |"], 40).unwrap();
        assert_eq!(used, 2);
        assert_safe(&out, 40);

        let lines = [
            "| a | b |",
            "| - | - |",
            "| 1 | 2 |",
            "# next | heading",
            "    | 3 | 4 |",
            "a \\| b",
        ];
        let (used, _) = Markdown::table(&lines, 40).unwrap();
        assert_eq!(used, 3);
    }

    #[test]
    fn removes_control_characters_from_cells() {
        let lines = ["| a | b |", "| - | - |", "| x\x1b[31m | y\tz |"];
        let (_, out) = Markdown::table(&lines, 40).unwrap();
        assert_safe(&out, 40);
        assert!(out.iter().any(|l| l.contains("x[31m") && l.contains("y z")));
    }
}
