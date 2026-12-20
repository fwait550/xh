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

pub(super) fn take_tail_chars(raw: &str, max: usize) -> (&str, bool) {
    match raw.grapheme_indices(true).rev().nth(max) {
        None => (raw, false),
        Some((index, ch)) => (&raw[index + ch.len()..], true),
    }
}

pub(super) fn append_ellipsis(text: &str, width: usize) -> String {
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
    let expanded = text.replace('\t', "    ");
    let mut rows = layout(&expanded, None, width).lines;
    for row in &mut rows {
        row.truncate(row.trim_end_matches(' ').len());
    }
    rows
}

/// A soft wrap retains the original whitespace in the draft. The byte at
/// the start of a wrapped row belongs to that row, even at an exact fit.
pub(super) fn layout_draft(text: &str, cursor: usize, width: usize) -> DraftLayout {
    layout(text, Some(cursor), width)
}

fn layout(text: &str, cursor: Option<usize>, width: usize) -> DraftLayout {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut line = String::new();
    let mut used = 0;
    let mut pos = None;
    let mut last_break = None;
    let mut has_word = false;
    for (index, g) in text.grapheme_indices(true) {
        if g == "\n" {
            if Some(index) == cursor {
                pos = Some((lines.len(), used));
            }
            lines.push(std::mem::take(&mut line));
            used = 0;
            last_break = None;
            has_word = false;
            continue;
        }
        let (g, cells) = match g.width() {
            n if n > width => ("?", 1),
            n => (g, n),
        };
        if cursor.is_none() && g == " " && used == width && has_word {
            continue;
        }
        if used + cells > width {
            let (split, columns) =
                if g == " " { None } else { last_break }.unwrap_or((line.len(), used));
            let tail = line.split_off(split);
            if let Some((row, col)) = pos
                && row == lines.len()
                && col >= columns
            {
                pos = Some((row + 1, col - columns));
            }
            lines.push(line);
            line = tail;
            used -= columns;
            last_break = None;
            has_word = !line.is_empty();
            // A long unbroken word can still be wider than the next row.
            if used + cells > width {
                lines.push(std::mem::take(&mut line));
                used = 0;
            }
        }
        if Some(index) == cursor {
            pos = Some((lines.len(), used));
        }
        line.push_str(g);
        used += cells;
        if g != " " {
            has_word = true;
        } else if has_word {
            last_break = Some((line.len(), used));
        }
    }
    if cursor == Some(text.len()) && used == width {
        lines.push(std::mem::take(&mut line));
        used = 0;
    }
    let (cursor_line, cursor_col) = pos.unwrap_or((lines.len(), used));
    lines.push(line);
    DraftLayout {
        lines,
        cursor_line,
        cursor_col,
    }
}
