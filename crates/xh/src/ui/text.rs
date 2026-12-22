//! Keep terminal columns separate from the editor's UTF-8 byte offsets.
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub(super) fn prev_boundary(text: &str, index: usize) -> usize {
    text[..index]
        .grapheme_indices(true)
        .next_back()
        .map_or(0, |(i, _)| i)
}

pub(super) fn next_boundary(text: &str, index: usize) -> usize {
    index + text[index..].graphemes(true).next().map_or(0, str::len)
}

pub(super) fn paste_boundary(text: &str, limit: usize) -> usize {
    if limit >= text.len() {
        return text.len();
    }
    text.grapheme_indices(true)
        .take_while(|(i, _)| *i <= limit)
        .last()
        .map_or(0, |(i, _)| i)
}

pub(super) fn take_head_chars(raw: &str, max: usize) -> String {
    match raw.grapheme_indices(true).nth(max) {
        None => raw.to_owned(),
        Some((index, _)) => format!("{}…", &raw[..index]),
    }
}

fn append_ellipsis(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let mut cells = 0;
    let mut result = String::new();
    for g in text.graphemes(true) {
        if g.chars().any(char::is_control) {
            continue;
        }
        cells += g.width();
        if cells >= width {
            break;
        }
        result.push_str(g);
    }
    result.push('…');
    result
}

// Retain the project name even for long paths. Never split a wide grapheme.
pub(super) fn path_tail(raw: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let path: String = raw.chars().filter(|c| !c.is_control()).collect();
    if path.width() <= width {
        return path;
    }
    let mut start = path.len();
    let mut cells = 1;
    for (i, g) in path.grapheme_indices(true).rev() {
        cells += g.width();
        if cells > width {
            break;
        }
        start = i;
    }
    format!("…{}", &path[start..])
}

pub(super) fn truncate_line(text: &str, width: usize) -> String {
    if text.width() > width {
        return append_ellipsis(text, width);
    }
    text.chars().filter(|c| !c.is_control()).collect()
}

pub(super) struct DraftLayout {
    pub lines: Vec<String>,
    pub cursor_line: usize,
    pub cursor_col: usize,
}

pub(super) fn wrap_plain(text: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    let expanded = text.replace('\t', "    ");
    layout(&expanded, None, width, |range, replacement| {
        out.push(if replacement {
            "?".into()
        } else {
            expanded[range].to_owned()
        });
    });
    out
}

pub(super) fn wrap_line(line: &super::Line, width: usize) -> Vec<super::Line> {
    let mut rows = Vec::new();
    let mut previous_end = None;
    layout(&line.text, None, width, |range, replacement| {
        let mut row = super::Line::default();
        if let Some(end) = previous_end {
            let gap = &line.text[end..range.start];
            if !gap.contains('\n') {
                row.continuation = Some(gap.len() as u32);
            }
        }
        previous_end = Some(range.end);
        if replacement {
            row.push(super::Tone::Text, "?");
        } else {
            row.append_range(line, range);
        }
        rows.push(row);
    });
    rows
}

/// A soft wrap retains the original whitespace in the draft. The byte at
/// the start of a wrapped row belongs to that row, even at an exact fit.
pub(super) fn layout_draft(text: &str, cursor: usize, width: usize) -> DraftLayout {
    let mut lines = Vec::new();
    let (cursor_line, cursor_col) = layout(text, Some(cursor), width, |range, replacement| {
        lines.push(if replacement {
            "?".into()
        } else {
            text[range].to_owned()
        });
    });
    DraftLayout {
        lines,
        cursor_line,
        cursor_col,
    }
}

pub(super) fn draft_rows(
    text: &str,
    cursor: usize,
    width: usize,
) -> (Vec<std::ops::Range<usize>>, usize, usize) {
    let mut rows = Vec::new();
    let (cursor_line, cursor_col) = layout(text, Some(cursor), width, |range, _| {
        rows.push(range);
    });
    (rows, cursor_line, cursor_col)
}

// Measure graphemes once. The same source ranges drive plain text, styled
// spans and the local editor. Only the editor preserves trailing spaces.
fn layout(
    text: &str,
    cursor: Option<usize>,
    width: usize,
    mut emit: impl FnMut(std::ops::Range<usize>, bool),
) -> (usize, usize) {
    let width = width.max(1);
    let mut row = 0;
    let mut start = 0;
    let mut used = 0;
    let mut pos = None;
    let mut last_break = None;
    let mut has_word = false;
    let mut replacement = false;
    let mut output = |start: usize, end: usize, substitute: bool| {
        let len = if cursor.is_some() {
            end - start
        } else {
            text[start..end].trim_end_matches(' ').len()
        };
        emit(start..start + len, substitute);
    };
    for (index, g) in text.grapheme_indices(true) {
        if g == "\n" {
            if cursor == Some(index) {
                pos = Some((row, used));
            }
            output(start, index, replacement);
            row += 1;
            start = index + 1;
            used = 0;
            replacement = false;
            last_break = None;
            has_word = false;
            continue;
        }
        let cells = g.width();
        let oversized = cells > width;
        let cells = if oversized { 1 } else { cells };
        if cursor.is_none() && g == " " && used == width && has_word {
            last_break = None;
            continue;
        }
        // Chinese and Japanese prose may have a single space near the
        // beginning of a long sentence. Prefer a later wide-character boundary.
        if cursor.is_none() && cells == 2 && used > 0 && !"，。；：！？、）】》」』".contains(g)
        {
            last_break = Some((index, used));
        }
        if used + cells > width {
            let (split, columns) =
                if g == " " { None } else { last_break }.unwrap_or((index, used));
            if let Some((r, c)) = pos
                && r == row
                && c >= columns
            {
                pos = Some((r + 1, c - columns));
            }
            output(start, split, replacement);
            row += 1;
            start = split;
            used -= columns;
            replacement = false;
            last_break = None;
            has_word = used != 0;
            if used + cells > width {
                output(start, index, false);
                row += 1;
                start = index;
                used = 0;
            }
        }
        if cursor == Some(index) {
            pos = Some((row, used));
        }
        replacement |= oversized;
        used += cells;
        if g != " " {
            has_word = true;
        } else if has_word {
            last_break = Some((index + g.len(), used));
        }
    }
    if cursor == Some(text.len()) && used == width {
        output(start, text.len(), replacement);
        start = text.len();
        row += 1;
        used = 0;
        replacement = false;
    }
    output(start, text.len(), replacement);
    pos.unwrap_or((row, used))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_tail_is_cell_bounded_and_never_splits_a_grapheme() {
        let raw = format!("/{}\u{1b}\n/项目/e\u{301}", "long".repeat(80));
        assert_eq!(path_tail(&raw, 7), "…项目/e\u{301}");
        for width in 0..=raw.len() {
            let tail = path_tail(&raw, width);
            assert!(tail.width() <= width);
            assert!(!tail.chars().any(char::is_control));
        }
    }

    #[test]
    fn wide_prose_fills_the_line_even_after_an_early_space() {
        assert_eq!(wrap_plain("SQL 数据库客户端", 10), ["SQL 数据库", "客户端"]);
        assert_eq!(wrap_plain("中文测试。", 8), ["中文测", "试。"]);
    }

    #[test]
    fn a_space_at_the_right_edge_cannot_join_two_words() {
        assert_eq!(wrap_plain("one two three", 7), ["one two", "three"]);
        assert_eq!(wrap_plain("中 文  后续", 5), ["中 文", "后续"]);
        let draft = layout_draft("one two three", 8, 7);
        assert_eq!(draft.lines.concat(), "one two three");
    }
}
