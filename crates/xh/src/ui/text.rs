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
            // The next word starts a row. Wrapping at a previous space would
            // move the last word and join it to the next one.
            last_break = None;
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
    fn a_space_at_the_right_edge_cannot_join_two_words() {
        assert_eq!(wrap_plain("one two three", 7), ["one two", "three"]);
        assert_eq!(wrap_plain("中 文  后续", 5), ["中 文", "后续"]);
        let draft = layout_draft("one two three", 8, 7);
        assert_eq!(draft.lines.concat(), "one two three");
    }
}
