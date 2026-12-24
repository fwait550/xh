//! Local prompt editor, grapheme-safe cursor motion, and large-paste folding.
use super::Action;
use super::text::{draft_rows, next_boundary, paste_boundary, prev_boundary};
use crate::protocol::{ImageData, MAX_PROMPT_BYTES};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub(super) const LARGE_PASTE_CHARS: usize = 1000;
pub(super) const LARGE_PASTE_LINES: usize = 10;

fn cell_width(g: &str, width: usize) -> usize {
    let cells = g.width();
    if cells > width { 1 } else { cells }
}

fn cursor_in_row(
    text: &str,
    row: &std::ops::Range<usize>,
    desired: usize,
    width: usize,
) -> (usize, usize) {
    let logical_end = row.end == text.len() || text.as_bytes().get(row.end) == Some(&b'\n');
    let limit = if logical_end {
        row.end
    } else {
        text[row.start..row.end]
            .grapheme_indices(true)
            .next_back()
            .map_or(row.start, |(index, _)| row.start + index)
    };
    let mut col = 0;
    let mut cursor = row.start;
    for (index, g) in text[row.start..limit].grapheme_indices(true) {
        let cells = cell_width(g, width);
        if col + cells > desired {
            break;
        }
        col += cells;
        cursor = row.start + index + g.len();
    }
    (cursor, col)
}

#[derive(Debug)]
pub(super) struct PromptHistory {
    pub(super) id: String,
    pub(super) draft: Editor,
    pub(super) images: Vec<ImageData>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PastedBlock {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) id: usize,
    pub(super) label: String,
    pub(super) text: String,
    pub(super) start: usize,
}

impl PastedBlock {
    pub(super) fn end(&self) -> usize {
        self.start + self.label.len()
    }
}

#[derive(Debug, Default)]
pub(super) struct Editor {
    pub(super) history: Option<Box<PromptHistory>>,
    pub(super) thumbnails: Vec<Option<crate::raster::Raster>>,
    pub(super) pasted: Vec<PastedBlock>,
    pub(super) next_paste_id: usize,
    pub(super) text: String,
    pub(super) cursor: usize,
    pub(super) limit_hit: bool,
    pub(super) preferred_visual_col: Option<usize>,
}

impl Editor {
    fn is_valid_block(&self, block: &PastedBlock) -> bool {
        self.text.get(block.start..block.end()) == Some(block.label.as_str())
    }

    pub(super) fn replace_text_range(&mut self, range: std::ops::Range<usize>, replacement: &str) {
        let old_len = range.end - range.start;
        let new_len = replacement.len();
        self.text.replace_range(range.clone(), replacement);
        self.pasted.retain_mut(|block| {
            if block.end() <= range.start {
                true
            } else if block.start >= range.end {
                block.start = block.start - old_len + new_len;
                true
            } else {
                false
            }
        });
    }

    pub(super) fn expanded_len(&self) -> usize {
        let mut total = self.text.len();
        let mut last_end = 0;
        for block in &self.pasted {
            if block.start >= last_end && self.is_valid_block(block) {
                total = total - block.label.len() + block.text.len();
                last_end = block.end();
            }
        }
        total
    }

    pub(super) fn expanded_text(&self) -> String {
        if self.pasted.is_empty() {
            return self.text.clone();
        }
        let mut out = String::with_capacity(self.expanded_len());
        let mut cursor = 0;
        for block in &self.pasted {
            if block.start >= cursor && self.is_valid_block(block) {
                out.push_str(&self.text[cursor..block.start]);
                out.push_str(&block.text);
                cursor = block.end();
            }
        }
        out.push_str(&self.text[cursor..]);
        out
    }

    pub(super) fn snap_cursor_out_of_pasted(&mut self, move_to_end: bool, fallback_col: usize) {
        if let Some(block) = self
            .pasted
            .iter()
            .find(|b| self.is_valid_block(b) && b.start < self.cursor && self.cursor < b.end())
        {
            self.cursor = if move_to_end {
                block.end()
            } else {
                block.start
            };
            self.preferred_visual_col.get_or_insert(fallback_col);
        }
    }

    pub(super) fn insert_char(&mut self, c: char) -> bool {
        if c.is_control() {
            return false;
        }
        if self.expanded_len() + c.len_utf8() > MAX_PROMPT_BYTES {
            if self.limit_hit {
                return false;
            }
            self.limit_hit = true;
            return true;
        }
        let mut buf = [0u8; 4];
        let encoded = c.encode_utf8(&mut buf);
        self.history = None;
        self.replace_text_range(self.cursor..self.cursor, encoded);
        self.cursor += encoded.len();
        self.limit_hit = false;
        self.preferred_visual_col = None;
        true
    }

    pub(super) fn insert_text(&mut self, raw: &str) -> bool {
        let clean = sanitize_input(raw);
        if clean.is_empty() {
            return false;
        }
        let end = paste_boundary(&clean, MAX_PROMPT_BYTES.saturating_sub(self.expanded_len()));
        let was_limited = self.limit_hit;
        self.limit_hit = end < clean.len();
        if end > 0 {
            self.replace_text_range(self.cursor..self.cursor, &clean[..end]);
            self.cursor += end;
            self.history = None;
            self.preferred_visual_col = None;
        }
        end > 0 || self.limit_hit != was_limited
    }

    pub(super) fn paste_text(&mut self, raw: &str) -> bool {
        let clean = sanitize_input(raw);
        if clean.is_empty() {
            return false;
        }
        let end = paste_boundary(&clean, MAX_PROMPT_BYTES.saturating_sub(self.expanded_len()));
        let was_limited = self.limit_hit;
        self.limit_hit = end < clean.len();
        if end == 0 {
            return self.limit_hit != was_limited;
        }
        let slice = &clean[..end];
        let line_count = slice
            .strip_suffix('\n')
            .unwrap_or(slice)
            .split('\n')
            .count();
        let id = self.next_paste_id + 1;
        let noun = if line_count == 1 { "line" } else { "lines" };
        let label = format!("[Pasted text #{id}, {line_count} {noun}]");
        let should_fold = (slice.chars().take(LARGE_PASTE_CHARS + 1).count() > LARGE_PASTE_CHARS
            || line_count > LARGE_PASTE_LINES)
            && slice.len() > label.len();
        if should_fold {
            self.next_paste_id = id;
            let start = self.cursor;
            self.replace_text_range(start..start, &label);
            self.cursor += label.len();
            let pos = self.pasted.partition_point(|block| block.start < start);
            self.pasted.insert(
                pos,
                PastedBlock {
                    id,
                    label,
                    text: slice.to_owned(),
                    start,
                },
            );
        } else {
            self.replace_text_range(self.cursor..self.cursor, slice);
            self.cursor += slice.len();
        }
        self.history = None;
        self.preferred_visual_col = None;
        true
    }

    pub(super) fn backspace(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let prev = self
            .pasted
            .iter()
            .find(|b| self.is_valid_block(b) && b.end() == self.cursor)
            .map_or_else(|| prev_boundary(&self.text, self.cursor), |b| b.start);
        self.history = None;
        self.replace_text_range(prev..self.cursor, "");
        self.cursor = prev;
        self.limit_hit = false;
        self.preferred_visual_col = None;
        true
    }

    pub(super) fn delete(&mut self) -> bool {
        if self.cursor >= self.text.len() {
            return false;
        }
        let next = self
            .pasted
            .iter()
            .find(|b| self.is_valid_block(b) && b.start == self.cursor)
            .map_or_else(|| next_boundary(&self.text, self.cursor), PastedBlock::end);
        self.history = None;
        self.replace_text_range(self.cursor..next, "");
        self.limit_hit = false;
        self.preferred_visual_col = None;
        true
    }

    pub(super) fn move_left(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        if let Some(block) = self
            .pasted
            .iter()
            .find(|b| self.is_valid_block(b) && b.end() == self.cursor)
        {
            self.cursor = block.start;
        } else {
            self.cursor = prev_boundary(&self.text, self.cursor);
        }
        self.preferred_visual_col = None;
        true
    }

    pub(super) fn move_right(&mut self) -> bool {
        if self.cursor >= self.text.len() {
            return false;
        }
        if let Some(block) = self
            .pasted
            .iter()
            .find(|b| self.is_valid_block(b) && b.start == self.cursor)
        {
            self.cursor = block.end();
        } else {
            self.cursor = next_boundary(&self.text, self.cursor);
        }
        self.preferred_visual_col = None;
        true
    }

    pub(super) fn move_home(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        self.cursor = 0;
        self.preferred_visual_col = None;
        true
    }

    pub(super) fn move_end(&mut self) -> bool {
        if self.cursor >= self.text.len() {
            return false;
        }
        self.cursor = self.text.len();
        self.preferred_visual_col = None;
        true
    }

    pub(super) fn move_up(&mut self, width: usize) -> bool {
        self.move_vertical(width, false)
    }

    pub(super) fn move_down(&mut self, width: usize) -> bool {
        self.move_vertical(width, true)
    }

    fn move_vertical(&mut self, width: usize, down: bool) -> bool {
        let width = width.max(1);
        let (rows, current_row, current_col) = draft_rows(&self.text, self.cursor, width);
        let target_row = if down {
            if current_row + 1 >= rows.len() {
                // The renderer adds a cursor-only row when the last row fills the width.
                if self.cursor != self.text.len()
                    && self.text[rows[current_row].clone()].width() == width
                {
                    self.cursor = self.text.len();
                    self.preferred_visual_col.get_or_insert(current_col);
                    return true;
                }
                return false;
            }
            current_row + 1
        } else {
            if current_row == 0 {
                return false;
            }
            current_row - 1
        };
        let desired = self.preferred_visual_col.unwrap_or(current_col);
        let (cursor, landed) = cursor_in_row(&self.text, &rows[target_row], desired, width);
        self.cursor = cursor;
        self.preferred_visual_col = (landed < desired).then_some(desired);
        self.snap_cursor_out_of_pasted(down, current_col);
        true
    }

    pub(super) fn submit(&mut self) -> Option<Action> {
        let expanded = self.expanded_text();
        let trimmed = expanded.trim();
        if trimmed.is_empty() {
            return None;
        }
        if trimmed == "/detach" {
            self.clear();
            return Some(Action::Detach);
        }
        if trimmed == "/cancel" {
            self.clear();
            return Some(Action::Cancel);
        }
        self.clear();
        Some(Action::Submit(expanded))
    }

    pub(super) fn take(&mut self) -> String {
        let text = if self.pasted.is_empty() {
            std::mem::take(&mut self.text)
        } else {
            self.expanded_text()
        };
        self.clear();
        text
    }

    pub(super) fn clear(&mut self) {
        self.history = None;
        self.thumbnails.clear();
        self.pasted.clear();
        self.next_paste_id = 0;
        self.text.clear();
        self.cursor = 0;
        self.limit_hit = false;
        self.preferred_visual_col = None;
    }

    pub(super) fn restore(&mut self, text: String) {
        self.history = None;
        self.thumbnails.clear();
        self.pasted.clear();
        self.next_paste_id = 0;
        self.text = sanitize_input(&text);
        self.cursor = self.text.len();
        self.limit_hit = false;
        self.preferred_visual_col = None;
    }
}

pub(super) fn sanitize_input(raw: &str) -> String {
    raw.replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\t', "    ")
        .chars()
        .filter(|&c| c == '\n' || !c.is_control())
        .collect()
}
