//! GFM pipe tables rendered as aligned, width-bounded styled lines.

use super::super::text::wrap_line;
use super::{Line, Tone, find_backticks, inline, run_len};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Align {
    Left,
    Center,
    Right,
}

pub(super) fn render(lines: &[&str], width: usize) -> Option<(usize, Vec<Line>)> {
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
    let mut aligns = delim_cells
        .iter()
        .map(|cell| alignment(cell))
        .collect::<Option<Vec<_>>>()?;
    let cols = header_cells.len();
    // Reject impossible grids before allocating the rectangular cell matrix.
    if cols * 2 + 1 > width {
        return None;
    }
    let mut header: Vec<Line> = header_cells
        .iter()
        .map(|cell| render_cell(cell, Tone::Bold))
        .collect();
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
        // Model output can contain a wider row than its header. Preserve its
        // values with unnamed columns, or use text when the grid cannot fit.
        if cells.len() > header.len() {
            if cells.len() * 2 + 1 > width {
                return None;
            }
            header.resize_with(cells.len(), Line::default);
            aligns.resize(cells.len(), Align::Left);
        }
        rows.push(
            cells
                .into_iter()
                .map(|cell| render_cell(cell, Tone::Text))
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
    while i < bytes.len() {
        let b = bytes[i];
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
                i = find_backticks(bytes, i + run, run).map_or(i + run, |end| end + run);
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

fn render_cell(raw: &str, base: Tone) -> Line {
    let clean: String = raw
        .chars()
        .filter_map(|c| match c {
            '\t' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect();
    let text = clean.trim().replace("\\|", "|");
    let mut line = Line::default();
    inline(&mut line, &text, base);
    line
}

fn layout(
    header: &[Line],
    rows: &[Vec<Line>],
    aligns: &[Align],
    width: usize,
) -> Option<Vec<Line>> {
    let cols = header.len();
    let mut natural = vec![1usize; cols];
    let mut min = vec![1usize; cols];
    for row in std::iter::once(header).chain(rows.iter().map(Vec::as_slice)) {
        for (j, cell) in row.iter().enumerate() {
            natural[j] = natural[j].max(cell.width());
            min[j] = min[j].max(max_grapheme(&cell.text));
        }
    }
    for j in 0..cols {
        natural[j] = natural[j].max(min[j]);
    }
    let min_total: usize = min.iter().sum();
    let overhead = |pad: usize| cols + 1 + 2 * pad * cols;
    // Reserve padding before wrapping long cells. On tiny screens prefer
    // readable words to a grid of one-letter columns.
    let comfortable: usize = natural.iter().map(|&w| w.min(4)).sum();
    let pad = usize::from(overhead(1) + comfortable <= width);
    let avail = width.checked_sub(overhead(pad))?;
    if avail < min_total {
        return None;
    }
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
    let separator = rule("├", "┼", "┤", &widths, pad);
    for (idx, row) in std::iter::once(header)
        .chain(rows.iter().map(Vec::as_slice))
        .enumerate()
    {
        let cells: Vec<Vec<Line>> = widths
            .iter()
            .enumerate()
            .map(|(i, &size)| {
                row.get(i)
                    .map_or_else(|| vec![Line::default()], |cell| wrap_line(cell, size))
            })
            .collect();
        push_row(&mut out, &cells, aligns, &widths, pad);
        // One separator per logical row, never between wrapped cell lines.
        if idx < rows.len() {
            out.push(separator.clone());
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

fn rule(left: &str, mid: &str, right: &str, widths: &[usize], pad: usize) -> Line {
    let mut text = String::from(left);
    for (j, width) in widths.iter().enumerate() {
        if j > 0 {
            text.push_str(mid);
        }
        text.push_str(&"─".repeat(width + 2 * pad));
    }
    text.push_str(right);
    Line::new(Tone::Rule, text)
}

fn push_row(
    out: &mut Vec<Line>,
    cells: &[Vec<Line>],
    aligns: &[Align],
    widths: &[usize],
    pad: usize,
) {
    let height = cells.iter().map(Vec::len).max().unwrap_or(1);
    for line in 0..height {
        let mut row = Line::new(Tone::Rule, "│");
        for j in 0..widths.len() {
            let cell = cells[j].get(line);
            let used = cell.map_or(0, Line::width);
            let extra = widths[j].saturating_sub(used);
            let (left, right) = match aligns[j] {
                Align::Left => (0, extra),
                Align::Right => (extra, 0),
                Align::Center => (extra / 2, extra - extra / 2),
            };
            row.push(Tone::Text, &" ".repeat(pad + left));
            if let Some(cell) = cell {
                row.append(cell);
            }
            row.push(Tone::Text, &" ".repeat(right + pad));
            row.push(Tone::Rule, "│");
        }
        out.push(row);
    }
}

#[cfg(test)]
mod tests {
    use super::super::Markdown;
    use super::*;

    fn assert_safe(lines: &[Line], width: usize) {
        for line in lines {
            assert!(
                line.width() <= width,
                "line exceeds {width}: {:?}",
                line.text
            );
            assert!(
                !line.text.chars().any(char::is_control),
                "control char in {:?}",
                line.text
            );
        }
    }

    fn texts(lines: &[Line]) -> Vec<&str> {
        lines.iter().map(|line| line.text.as_str()).collect()
    }

    fn tone_at(line: &Line, needle: &str) -> Option<Tone> {
        let position = line.text.find(needle)?;
        let mut start = 0;
        for &(end, tone) in line.runs() {
            if position >= start && position < end {
                return Some(tone);
            }
            start = end;
        }
        None
    }

    fn tone_text(lines: &[Line], tone: Tone) -> String {
        let mut out = String::new();
        for line in lines {
            let mut start = 0;
            for &(end, run_tone) in line.runs() {
                if run_tone == tone {
                    out.push_str(&line.text[start..end]);
                }
                start = end;
            }
        }
        out
    }

    fn is_border(c: char) -> bool {
        matches!(
            c,
            '┌' | '┬' | '┐' | '├' | '┼' | '┤' | '└' | '┴' | '┘' | '─' | '│'
        )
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
            texts(&out),
            [
                "┌──────┬───────┬───────┐",
                "│ Name │ Score │  Note │",
                "├──────┼───────┼───────┤",
                "│ 你好 │   7   │   a|b │",
                "├──────┼───────┼───────┤",
                "│ x    │  100  │ a | b │",
                "└──────┴───────┴───────┘",
            ]
        );
        assert_eq!(tone_at(&out[1], "Name"), Some(Tone::Bold));
        assert_eq!(tone_at(&out[3], "a|b"), Some(Tone::InlineCode));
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
            texts(&out),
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
        assert!(
            out.iter()
                .any(|line| line.text.contains("a | b") && line.text.contains("x|y"))
        );
        assert!(
            out.iter()
                .any(|line| line.text.contains("bold") && line.text.contains("c|`d"))
        );
        assert!(
            out.iter()
                .any(|line| line.text.contains("*lit*") && line.text.contains("a  b"))
        );
        assert!(
            !out.iter()
                .any(|line| line.text.contains("\\|") || line.text.contains("**"))
        );
        let escaped = out.iter().find(|line| line.text.contains("a | b")).unwrap();
        assert_eq!(tone_at(escaped, "a | b"), Some(Tone::Text));
        assert_eq!(tone_at(escaped, "x|y"), Some(Tone::InlineCode));
        let bold = out.iter().find(|line| line.text.contains("bold")).unwrap();
        assert_eq!(tone_at(bold, "bold"), Some(Tone::Bold));
        assert_eq!(tone_at(bold, "c|`d"), Some(Tone::InlineCode));
        let literal = out.iter().find(|line| line.text.contains("*lit*")).unwrap();
        assert_eq!(tone_at(literal, "*lit*"), Some(Tone::Text));
        assert_eq!(tone_at(literal, "a  b"), Some(Tone::InlineCode));
    }

    #[test]
    fn preserves_inline_styles_and_unified_border_color() {
        let lines = [
            "| Name | Code | Bold |",
            "| --- | --- | --- |",
            "| x | **`usql`** | **bold** |",
        ];
        let (used, out) = Markdown::table(&lines, 40).unwrap();
        assert_eq!(used, 3);
        assert_safe(&out, 40);
        assert_eq!(
            texts(&out),
            [
                "┌──────┬──────┬──────┐",
                "│ Name │ Code │ Bold │",
                "├──────┼──────┼──────┤",
                "│ x    │ usql │ bold │",
                "└──────┴──────┴──────┘",
            ]
        );
        assert_eq!(tone_at(&out[1], "Name"), Some(Tone::Bold));
        assert_eq!(tone_at(&out[3], "usql"), Some(Tone::InlineCode));
        assert_eq!(tone_at(&out[3], "bold"), Some(Tone::Bold));
        assert_eq!(tone_at(&out[3], "x"), Some(Tone::Text));
        assert!(
            !out.iter()
                .any(|line| line.text.contains('`') || line.text.contains('*'))
        );
        for line in &out {
            let mut start = 0;
            for &(end, tone) in line.runs() {
                if line.text[start..end].chars().any(is_border) {
                    assert_eq!(tone, Tone::Rule, "border tone mismatch: {:?}", line.text);
                }
                start = end;
            }
        }
    }

    #[test]
    fn narrow_code_cells_wrap_with_style() {
        let lines = ["| A | B |", "| - | - |", "| `abcdefghij` | 中文 |"];
        let (_, out) = Markdown::table(&lines, 14).unwrap();
        assert_safe(&out, 14);
        assert_eq!(tone_text(&out, Tone::InlineCode), "abcdefghij");
        let all: String = out.iter().map(|line| line.text.as_str()).collect();
        assert!(all.contains("中文"));
        assert!(!all.contains('`'));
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
    fn short_headers_never_hide_extra_cells_in_generated_tables() {
        let lines = ["| 文件和内容 |", "| --- |", "| `note.txt` | `tree-86` |"];
        let (_, out) = Markdown::table(&lines, 64).unwrap();
        assert_safe(&out, 64);
        assert_eq!(tone_at(&out[3], "note.txt"), Some(Tone::InlineCode));
        assert_eq!(tone_at(&out[3], "tree-86"), Some(Tone::InlineCode));
        assert_eq!(out[1].text.matches('│').count(), 3);
        assert!(Markdown::table(&lines, 4).is_none());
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
        assert!(out.iter().any(|line| line.text.contains('1')));
        assert!(
            out.iter()
                .any(|line| line.text.contains('2') && line.text.contains('3'))
        );
        assert!(out.iter().any(|line| line.text.contains('4')));
        assert!(!out.iter().any(|line| line.text.contains('5')));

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
        assert!(
            out.iter()
                .any(|line| line.text.contains("x[31m") && line.text.contains("y z"))
        );
    }
}
