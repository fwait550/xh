//! Transcript selections use layout rows. Other panes use screen coordinates.
use super::{Frame, Line, transcript::Transcript};
use crossterm::event::{Event, KeyEventKind, MouseButton, MouseEvent, MouseEventKind};
use std::{
    ops::Range,
    time::{Duration, Instant},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Point {
    row: usize,
    col: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Span {
    first: Point,
    last: Point,
}

impl Span {
    pub fn includes(self, row: u16, col: u16) -> bool {
        let point = Point {
            row: row.into(),
            col: col.into(),
        };
        self.first <= point && point <= self.last
    }

    // Endpoints include the whole grapheme, even on the second cell of a
    // wide character. Display padding isn't part of a selected line.
    pub fn range(self, row: usize, line: &Line) -> Option<Range<usize>> {
        if row < self.first.row || row > self.last.row {
            return None;
        }
        let start = if row == self.first.row {
            self.first.col
        } else {
            0
        };
        let end = if row == self.last.row {
            self.last.col
        } else {
            usize::MAX
        };
        let mut col = line.inset;
        let mut selected = None;
        let mut until = 0;
        for (pos, g) in line.text[line.inset..].grapheme_indices(true) {
            if col > end {
                break;
            }
            col += g.width();
            if col > start {
                selected.get_or_insert(line.inset + pos);
                until = line.inset + pos + g.len();
            }
        }
        selected.map(|from| from..until)
    }

    fn text(self, lines: &[Line]) -> String {
        let mut result = String::new();
        for (row, line) in lines
            .iter()
            .enumerate()
            .take(self.last.row + 1)
            .skip(self.first.row)
        {
            if row > self.first.row {
                match line.continuation {
                    Some(spaces) => result.extend(std::iter::repeat_n(' ', spaces as usize)),
                    None => result.push('\n'),
                }
            }
            if let Some(range) = self.range(row, line) {
                result.push_str(line.text[range].trim_end_matches(' '));
            }
        }
        result
    }
}

#[derive(Clone, Copy)]
pub(super) struct Viewport {
    pub start: usize,
    pub top: usize,
    pub bottom: usize,
    pub padding: usize,
    pub can_scroll_up: bool,
    pub can_scroll_down: bool,
    pub prepended: usize,
}

impl Viewport {
    fn document(self, point: Point) -> Point {
        Point {
            row: self.start + (point.row.clamp(self.top, self.bottom) - self.top),
            ..point
        }
    }

    fn project(self, span: Span) -> Option<Span> {
        let end = self.start + (self.bottom - self.top);
        if span.last.row < self.start || span.first.row > end {
            return None;
        }
        Some(Span {
            first: Point {
                row: self.top + span.first.row.saturating_sub(self.start),
                col: if span.first.row < self.start {
                    0
                } else {
                    span.first.col
                },
            },
            last: Point {
                row: self.top + (span.last.row.min(end) - self.start),
                col: if span.last.row > end {
                    usize::MAX
                } else {
                    span.last.col
                },
            },
        })
    }
}

#[derive(Default)]
pub(super) struct Selection {
    press: Option<Point>,
    previous_click: Option<(Point, Instant, u8)>,
    span: Option<Span>,
    transcript: bool,
    pointer: Option<MouseEvent>,
    pub scroll_at: Option<Instant>,
    scrolling: bool,
    // A later redraw or scroll must not change what Ctrl+Shift+C copies.
    released: Option<String>,
}

pub(super) enum Outcome {
    Pass,
    Handled,
    Copy { text: String, primary: bool },
    Picture(crate::raster::Raster),
}

impl Selection {
    pub fn pressed(&self) -> bool {
        self.press.is_some()
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn freeze(&self, frame: &Frame) -> bool {
        // A history reply extends the scrollable page above the anchor, so it
        // must be applied even while dragging at the current top edge.
        self.pressed() && !self.scrolling && !frame.viewport.is_some_and(|v| v.prepended > 0)
    }

    pub fn visible(&self, frame: &Frame) -> Option<Span> {
        if self.transcript {
            frame.viewport?.project(self.span?)
        } else {
            self.span
        }
    }

    fn extend(&mut self, point: Point) {
        if let Some(anchor) = self.press
            && (point != anchor || self.span.is_some())
        {
            self.previous_click = None;
            self.span = Some(Span {
                first: point.min(anchor),
                last: point.max(anchor),
            });
        }
    }

    // Keep the original anchor while the page moves under a stationary pointer.
    pub fn update(&mut self, before: &Frame, after: &Frame) {
        self.scrolling = false;
        if self.transcript {
            let Some(view) = after.viewport else {
                return self.clear();
            };
            if let Some(anchor) = &mut self.press {
                anchor.row += view.prepended;
            }
            if let Some(span) = &mut self.span {
                span.first.row += view.prepended;
                span.last.row += view.prepended;
            }
            if let Some(pointer) = self.pointer {
                self.drag(pointer, view);
            }
        } else if let Some(span) = self.span {
            let rows = span.first.row..=span.last.row;
            if before.lines.get(rows.clone()) != after.lines.get(rows) {
                self.clear();
            }
        }
        if self
            .previous_click
            .is_some_and(|(pt, _, _)| before.lines.get(pt.row) != after.lines.get(pt.row))
        {
            self.previous_click = None;
        }
    }

    fn drag(&mut self, mouse: MouseEvent, view: Viewport) {
        let row = usize::from(mouse.row);
        self.extend(view.document(Point {
            row,
            col: mouse.column.into(),
        }));
        self.pointer = Some(mouse);
        let edge = view.top < view.bottom
            && ((row <= view.top && view.can_scroll_up)
                || (row >= view.bottom && view.can_scroll_down));
        if edge {
            self.scroll_at
                .get_or_insert_with(|| Instant::now() + Duration::from_millis(100));
        } else {
            self.scroll_at = None;
        }
    }

    pub fn auto_scroll(&mut self, frame: &Frame) -> Option<Event> {
        self.scroll_at = None;
        let mut mouse = self.pointer?;
        mouse.kind = if usize::from(mouse.row) <= frame.viewport?.top {
            MouseEventKind::ScrollUp
        } else {
            MouseEventKind::ScrollDown
        };
        Some(Event::Mouse(mouse))
    }

    fn copy(&mut self, frame: &Frame, transcript: Option<&Transcript>, primary: bool) -> Outcome {
        let Some(span) = self.span else {
            return Outcome::Handled;
        };
        if let Some(text) = self.released.take() {
            return Outcome::Copy { text, primary };
        }
        let text = if self.transcript
            && let Some(view) = frame.viewport
        {
            // Prefer the frozen frame for on-screen drags. Streaming output can
            // already have changed the live transcript before button release.
            if span.first.row >= view.start
                && span.last.row <= view.start + (view.bottom - view.top)
            {
                view.project(span).unwrap().text(&frame.lines)
            } else if let Some(transcript) = transcript {
                let count = span.last.row - span.first.row + 1;
                let mut lines = transcript.visible(span.first.row, count);
                for line in &mut lines {
                    line.inset(view.padding);
                }
                let mut local = span;
                local.first.row = 0;
                local.last.row = count - 1;
                local.text(&lines)
            } else {
                return Outcome::Handled;
            }
        } else {
            span.text(&frame.lines)
        };
        if text.trim().is_empty() {
            return Outcome::Handled;
        }
        if !self.pressed() {
            self.released = Some(text.clone());
        }
        Outcome::Copy { text, primary }
    }

    pub fn input(
        &mut self,
        event: &mut Event,
        frame: &Frame,
        transcript: Option<&Transcript>,
    ) -> Outcome {
        let lines = &frame.lines;
        let Event::Mouse(mouse) = event else {
            if let Event::Key(key) = event {
                if key.kind == KeyEventKind::Release {
                    return Outcome::Pass;
                }
                if self.span.is_some() && super::shifted_ctrl(*key, 'c') {
                    if key.kind != KeyEventKind::Press {
                        return Outcome::Handled;
                    }
                    let result = self.copy(frame, transcript, false);
                    self.clear();
                    return result;
                }
            }
            self.clear();
            return Outcome::Pass;
        };
        let point = Point {
            row: usize::from(mouse.row),
            col: usize::from(mouse.column),
        };
        if point.row >= lines.len() {
            self.clear();
            return Outcome::Handled;
        }
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let view = frame
                    .viewport
                    .filter(|v| (v.top..=v.bottom).contains(&point.row));
                *self = Self {
                    previous_click: self.previous_click,
                    press: Some(view.map_or(point, |v| v.document(point))),
                    transcript: view.is_some(),
                    ..Self::default()
                };
                Outcome::Handled
            }
            MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left) => {
                if !self.pressed() {
                    return Outcome::Handled;
                }
                if self.transcript
                    && let Some(view) = frame.viewport
                {
                    self.drag(*mouse, view);
                } else {
                    self.extend(point);
                }
                if matches!(mouse.kind, MouseEventKind::Drag(_)) {
                    return Outcome::Handled;
                }
                self.press = None;
                self.pointer = None;
                self.scroll_at = None;
                let primary = cfg!(target_os = "linux");
                if self.span.is_some() {
                    return self.copy(frame, transcript, primary);
                }
                // Hit-test the displayed, clipped line only after excluding drags.
                if let Some(picture) = lines[point.row]
                    .pictures
                    .iter()
                    .find(|picture| (picture.x..picture.x + picture.cols).contains(&point.col))
                {
                    self.previous_click = None;
                    return Outcome::Picture(picture.image.clone());
                }
                let clicks = match self.previous_click {
                    Some((last, time, count))
                        if last == point && time.elapsed() < Duration::from_millis(400) =>
                    {
                        count + 1
                    }
                    _ => 1,
                };
                self.previous_click = (clicks < 3).then_some((point, Instant::now(), clicks));
                if clicks > 1 {
                    self.span = expand(lines, point, clicks == 3).map(|span| {
                        if self.transcript
                            && let Some(view) = frame.viewport
                        {
                            Span {
                                first: view.document(span.first),
                                last: view.document(span.last),
                            }
                        } else {
                            span
                        }
                    });
                    return self.copy(frame, transcript, primary);
                }
                // Send a click only once we know the pointer did not drag.
                mouse.kind = MouseEventKind::Down(MouseButton::Left);
                Outcome::Pass
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown if self.transcript => {
                self.previous_click = None;
                if self.pressed() {
                    self.pointer = Some(*mouse);
                    self.scrolling = true;
                }
                Outcome::Pass
            }
            MouseEventKind::Moved => Outcome::Pass,
            _ => {
                self.clear();
                Outcome::Pass
            }
        }
    }
}

fn expand(lines: &[Line], point: Point, whole: bool) -> Option<Span> {
    let line = lines.get(point.row)?;
    if whole {
        if point.col < line.inset || line.inset >= line.text.len() {
            return None;
        }
        let col_end = line.inset + line.text[line.inset..].width();
        if point.col >= col_end {
            return None;
        }
        let mut first_row = point.row;
        while first_row > 0 && lines[first_row].continuation.is_some() {
            first_row -= 1;
        }
        let mut last_row = point.row;
        while last_row + 1 < lines.len() && lines[last_row + 1].continuation.is_some() {
            last_row += 1;
        }
        let first_line = &lines[first_row];
        let last_line = &lines[last_row];
        let last_end = (last_line.inset + last_line.text[last_line.inset..].width())
            .saturating_sub(1)
            .max(last_line.inset);
        return Some(Span {
            first: Point {
                row: first_row,
                col: first_line.inset,
            },
            last: Point {
                row: last_row,
                col: last_end,
            },
        });
    }
    let mut col = line.inset;
    let mut start = col;
    for g in line.text[line.inset..].graphemes(true) {
        if !g.chars().any(|c| c.is_alphanumeric() || c == '_') {
            if col > point.col {
                break;
            }
            start = col + g.width();
        }
        col += g.width();
    }
    (start <= point.col && point.col < col).then(|| Span {
        first: Point {
            col: start,
            ..point
        },
        last: Point {
            col: col - 1,
            ..point
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::Tone;
    use crate::ui::text::wrap_line;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent};

    fn mouse(kind: MouseEventKind, column: u16) -> Event {
        Event::Mouse(MouseEvent {
            kind,
            column,
            row: 0,
            modifiers: KeyModifiers::NONE,
        })
    }

    #[test]
    fn drag_copies_on_release_and_only_shifted_ctrl_c_copies_again() {
        let frame = Frame {
            lines: vec![Line::new(Tone::Text, "echo file")],
            ..Frame::default()
        };
        let lines = &frame.lines;
        let mut selection = Selection::default();
        let input = |modifiers| Event::Key(KeyEvent::new(KeyCode::Char('c'), modifiers));
        for shifted in [false, true] {
            for mut event in [
                mouse(MouseEventKind::Down(MouseButton::Left), 0),
                mouse(MouseEventKind::Drag(MouseButton::Left), 3),
            ] {
                assert!(matches!(
                    selection.input(&mut event, &frame, None),
                    Outcome::Handled
                ));
            }
            assert!(selection.pressed());
            assert_eq!(selection.span.unwrap().text(lines), "echo");
            let mut release = mouse(MouseEventKind::Up(MouseButton::Left), 3);
            assert!(matches!(
                selection.input(&mut release, &frame, None),
                Outcome::Copy { text, primary } if text == "echo" && primary == cfg!(target_os = "linux")
            ));
            assert!(!selection.pressed());
            assert!(selection.span.is_some());
            if shifted {
                let mut copy = input(KeyModifiers::CONTROL | KeyModifiers::SHIFT);
                assert!(matches!(
                    selection.input(&mut copy, &frame, None),
                    Outcome::Copy { text, primary: false } if text == "echo"
                ));
            } else {
                let mut ctrl_c = input(KeyModifiers::CONTROL);
                assert!(matches!(
                    selection.input(&mut ctrl_c, &frame, None),
                    Outcome::Pass
                ));
            }
            assert!(selection.span.is_none());
        }
    }

    #[test]
    fn selection_rejoins_wrapped_commands_and_keeps_hard_breaks_and_indent() {
        let code = "    echo alpha  beta 中文\n\n  echo a_long_identifier_123";
        for width in [7, 11, 24, 80] {
            let mut lines = wrap_line(&Line::new(Tone::Code, code), width);
            for line in &mut lines {
                line.inset(2);
            }
            let span = Span {
                first: Point { row: 0, col: 0 },
                last: Point {
                    row: lines.len() - 1,
                    col: width + 1,
                },
            };
            assert_eq!(span.text(&lines), code);
        }
    }

    #[test]
    fn endpoints_and_multiple_clicks_follow_graphemes_not_bytes() {
        let mut line = Line::new(Tone::Text, "中e\u{301} var_42!");
        line.inset(2);
        let pt = |col| Point { row: 0, col };
        let span = Span {
            first: pt(3),
            last: pt(4),
        };
        let lines = &[line];
        assert_eq!(span.text(lines), "中e\u{301}");
        assert_eq!(expand(lines, pt(7), false).unwrap().text(lines), "var_42");
        assert_eq!(
            expand(lines, pt(7), true).unwrap().text(lines),
            "中e\u{301} var_42!"
        );
        assert!(expand(lines, pt(0), false).is_none());

        // Triple-clicking any row of a soft-wrapped URL selects the full URL without newlines.
        let mut r0 = Line::new(Tone::Accent, "https://example.com/oauth?a=1");
        r0.inset(2);
        let mut r1 = Line::new(Tone::Accent, "&response_type=code&state=xyz");
        r1.continuation = Some(0);
        r1.inset(2);
        let wrapped = [r0, r1];
        assert_eq!(
            expand(&wrapped, Point { row: 0, col: 4 }, true)
                .unwrap()
                .text(&wrapped),
            "https://example.com/oauth?a=1&response_type=code&state=xyz"
        );
        assert_eq!(
            expand(&wrapped, Point { row: 1, col: 4 }, true)
                .unwrap()
                .text(&wrapped),
            "https://example.com/oauth?a=1&response_type=code&state=xyz"
        );
    }
}
