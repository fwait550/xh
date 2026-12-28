//! Selection is local to the current terminal and uses the visible, unstyled text.
use super::Line;
use crossterm::event::{Event, KeyEventKind, MouseButton, MouseEventKind};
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

#[derive(Default)]
pub(super) struct Selection {
    press: Option<Point>,
    previous_click: Option<(Point, Instant, u8)>,
    pub span: Option<Span>,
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

    pub fn changed(&self, before: &[Line], after: &[Line]) -> bool {
        if let Some(span) = self.span {
            let rows = span.first.row..=span.last.row;
            return before.get(rows.clone()) != after.get(rows);
        }
        self.previous_click
            .is_some_and(|(pt, _, _)| before.get(pt.row) != after.get(pt.row))
    }

    fn copy(&self, lines: &[Line], primary: bool) -> Outcome {
        if let Some(span) = self.span {
            let text = span.text(lines);
            if !text.trim().is_empty() {
                return Outcome::Copy { text, primary };
            }
        }
        Outcome::Handled
    }

    pub fn input(&mut self, event: &mut Event, lines: &[Line]) -> Outcome {
        let Event::Mouse(mouse) = event else {
            if let Event::Key(key) = event {
                if key.kind == KeyEventKind::Release {
                    return Outcome::Pass;
                }
                if self.span.is_some() && super::shifted_ctrl(*key, 'c') {
                    if key.kind != KeyEventKind::Press {
                        return Outcome::Handled;
                    }
                    let result = self.copy(lines, false);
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
                self.press = Some(point);
                self.span = None;
                Outcome::Handled
            }
            MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Up(MouseButton::Left) => {
                let Some(anchor) = self.press else {
                    return Outcome::Handled;
                };
                if point != anchor || self.span.is_some() {
                    self.previous_click = None;
                    self.span = Some(Span {
                        first: point.min(anchor),
                        last: point.max(anchor),
                    });
                }
                if matches!(mouse.kind, MouseEventKind::Drag(_)) {
                    return Outcome::Handled;
                }
                self.press = None;
                let primary = cfg!(target_os = "linux");
                if self.span.is_some() {
                    return self.copy(lines, primary);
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
                    self.span = expand(lines, point, clicks == 3);
                    return self.copy(lines, primary);
                }
                // Send a click only once we know the pointer did not drag.
                mouse.kind = MouseEventKind::Down(MouseButton::Left);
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
        let lines = &[Line::new(Tone::Text, "echo file")];
        let mut selection = Selection::default();
        let input = |modifiers| Event::Key(KeyEvent::new(KeyCode::Char('c'), modifiers));
        for shifted in [false, true] {
            for mut event in [
                mouse(MouseEventKind::Down(MouseButton::Left), 0),
                mouse(MouseEventKind::Drag(MouseButton::Left), 3),
            ] {
                assert!(matches!(
                    selection.input(&mut event, lines),
                    Outcome::Handled
                ));
            }
            assert!(selection.pressed());
            assert_eq!(selection.span.unwrap().text(lines), "echo");
            let mut release = mouse(MouseEventKind::Up(MouseButton::Left), 3);
            assert!(matches!(
                selection.input(&mut release, lines),
                Outcome::Copy { text, primary } if text == "echo" && primary == cfg!(target_os = "linux")
            ));
            assert!(!selection.pressed());
            assert!(selection.span.is_some());
            if shifted {
                let mut copy = input(KeyModifiers::CONTROL | KeyModifiers::SHIFT);
                assert!(matches!(
                    selection.input(&mut copy, lines),
                    Outcome::Copy { text, primary: false } if text == "echo"
                ));
            } else {
                let mut ctrl_c = input(KeyModifiers::CONTROL);
                assert!(matches!(selection.input(&mut ctrl_c, lines), Outcome::Pass));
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
