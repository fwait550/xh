//! A terminal cell holds two vertically adjacent pixels. Picture rows share the
//! normal layout, viewport, diffing and mouse targets with the rest of chat.
use super::{Frame, Line, Tone, truncate_line};
use crate::raster::Raster;
use std::fmt;
use unicode_width::UnicodeWidthStr;

/// One picture row's position and source. The raster's allocation address is
/// stable across the cheap clones carried by snapshots, so it also identifies
/// the image when the terminal renderer decides whether data was already sent.
#[derive(Clone)]
pub(super) struct Picture {
    pub image: Raster,
    pub key: u64,
    pub x: usize,
    pub source_x: usize,
    pub cols: usize,
    pub total_cols: usize,
    pub y: usize,
    pub rows: usize,
}

impl Picture {
    fn new(image: Raster, cols: usize, total_cols: usize, y: usize, rows: usize) -> Self {
        let (_, _, rgb) = image.pixels();
        Self {
            key: rgb.as_ptr() as usize as u64,
            image,
            x: 0,
            source_x: 0,
            cols,
            total_cols,
            y,
            rows,
        }
    }
}

impl PartialEq for Picture {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
            && self.x == other.x
            && self.source_x == other.source_x
            && self.cols == other.cols
            && self.total_cols == other.total_cols
            && self.y == other.y
            && self.rows == other.rows
    }
}

impl Eq for Picture {}

impl fmt::Debug for Picture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Picture")
            .field("key", &self.key)
            .field("x", &self.x)
            .field("source_x", &self.source_x)
            .field("cols", &self.cols)
            .field("total_cols", &self.total_cols)
            .field("y", &self.y)
            .field("rows", &self.rows)
            .finish()
    }
}

#[derive(Debug, Default)]
pub(super) struct Pictures {
    kitty: bool,
    cell_pixels: Option<(u16, u16)>,
    viewer: Option<Raster>,
}

impl Pictures {
    pub(super) fn configure(&mut self, kitty: bool, cell_pixels: Option<(u16, u16)>) {
        self.kitty = kitty;
        self.cell_pixels = cell_pixels;
    }

    pub(super) fn is_open(&self) -> bool {
        self.viewer.is_some()
    }

    pub(super) fn toggle(&mut self, image: Raster) {
        if self.viewer.take().is_none() {
            self.viewer = Some(image);
        }
    }

    pub(super) fn close(&mut self) {
        self.viewer = None;
    }

    pub(super) fn layout(&self, height: usize) -> Layout {
        Layout {
            kitty: self.kitty,
            cell_pixels: self.cell_pixels,
            tool_rows: (height.saturating_mul(2) / 3).clamp(1, 48),
        }
    }

    pub(super) fn frame(&self, width: usize, height: usize) -> Option<Frame> {
        let image = self.viewer.as_ref()?;
        let layout = self.layout(height);
        let show_hint = height >= 3;
        let space = height - usize::from(show_hint);
        // Bound resampling and style runs even on oversized virtual terminals.
        let (cols, rows) = image.fit_cells(width.min(480), space.min(200), self.cell_pixels);
        let mut lines = vec![Line::default(); height];
        let top = (space - rows) / 2;
        for y in 0..rows {
            let mut line = layout.row(image, cols, rows, y);
            line.inset((width - cols) / 2);
            lines[top + y] = line;
        }
        if show_hint {
            let (x, y) = image.size();
            let hint = truncate_line(&format!("Esc · Click to close   {x}×{y}"), width);
            let mut line = Line::new(Tone::Muted, hint);
            line.inset(width.saturating_sub(line.width()) / 2);
            lines[height - 1] = line;
        }
        Some(Frame {
            lines,
            ..Frame::default()
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Layout {
    kitty: bool,
    cell_pixels: Option<(u16, u16)>,
    tool_rows: usize,
}

impl Layout {
    pub(super) fn tool(self, pic: &Raster, width: usize, mut push: impl FnMut(Line)) {
        let (cols, rows) = pic.fit_cells(width.min(192), self.tool_rows.max(1), self.cell_pixels);
        for y in 0..rows {
            push(self.row(pic, cols, rows, y));
        }
    }

    fn row(self, pic: &Raster, cols: usize, rows: usize, y: usize) -> Line {
        let mut line = Line::default();
        if cols == 0 || y >= rows {
            return line;
        }
        // Kitty paints over these cells. Keep the same text for selection,
        // but skip colour sampling and per-pixel style runs.
        if self.kitty {
            line.push(Tone::Pixels([0; 3], [0; 3]), &"▀".repeat(cols));
        } else {
            for x in 0..cols {
                let (fg, bg) = pic.cell(x, y, cols, rows);
                line.push(Tone::Pixels(fg, bg), "▀");
            }
        }
        line.pictures
            .push(Picture::new(pic.clone(), cols, cols, y, rows));
        line
    }

    pub(super) fn strip(
        self,
        pictures: &[Option<Raster>],
        width: usize,
        available: usize,
    ) -> Vec<Line> {
        if pictures.is_empty() || available < 2 || width < 3 {
            return vec![];
        }
        let count = pictures.len().min((width / 5).max(1));
        let skip = pictures.len() - count;
        let cols = (width.saturating_add(1) / count - 1).min(96);
        let height = (available - 1).min(24);
        let items: Vec<_> = pictures
            .iter()
            .enumerate()
            .skip(skip)
            .map(|(index, image)| {
                let (w, h) = image
                    .as_ref()
                    .map_or((0, 0), |pic| pic.fit_cells(cols, height, self.cell_pixels));
                let label = match image {
                    Some(pic) => {
                        let (x, y) = pic.size();
                        format!("#{} · {x}×{y}", index + 1)
                    }
                    None => format!("#{} · No preview", index + 1),
                };
                let label = if label.width() > cols {
                    format!("#{}", index + 1)
                } else {
                    label
                };
                (image, w, h, label)
            })
            .collect();
        let height = items.iter().map(|item| item.2).max().unwrap_or_default();
        let mut lines = vec![Line::default(); height + 1];
        for (index, (image, w, h, label)) in items.iter().enumerate() {
            let start = index * (cols + 1);
            for (y, line) in lines.iter_mut().enumerate() {
                line.fill(Tone::Text, start);
                if y == height {
                    line.push(Tone::Accent, &truncate_line(label, cols));
                } else if let Some(pic) = image
                    && y >= height - h
                {
                    line.append(&self.row(pic, *w, *h, y - (height - h)));
                }
            }
        }
        lines
    }
}

#[cfg(test)]
pub(super) fn row(pic: &Raster, cols: usize, rows: usize, y: usize) -> Line {
    Layout::default().row(pic, cols, rows, y)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Snapshot;
    use crate::ui::{
        Action, State,
        selection::{Outcome, Selection},
    };
    use crossterm::event::{
        Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use image::ImageEncoder;
    use image::{ExtendedColorType, Rgb, RgbImage, codecs::png::PngEncoder};

    fn raster(w: u32, h: u32) -> Raster {
        let mut out = Vec::new();
        let img = RgbImage::from_fn(w, h, |x, y| {
            Rgb([(x * 37) as u8, (y * 53) as u8, ((x + y) * 11) as u8])
        });
        PngEncoder::new(&mut out)
            .write_image(img.as_raw(), w, h, ExtendedColorType::Rgb8)
            .unwrap();
        Raster::decode(&out).unwrap()
    }

    #[test]
    fn rows_carry_layout_and_strip_offsets_pictures() {
        let pic = raster(40, 30);
        let layout = Layout::default();
        let one = layout.row(&pic, 12, 9, 0);
        assert_eq!(one.pictures.len(), 1);
        assert_eq!((one.pictures[0].x, one.pictures[0].cols), (0, 12));
        assert_eq!((one.pictures[0].y, one.pictures[0].rows), (0, 9));
        assert_eq!(one.width(), 12);

        let strip = layout.strip(&[Some(pic.clone()), Some(pic)], 30, 10);
        assert!(!strip.is_empty() && strip.len() <= 8);
        let with_pic: Vec<_> = strip
            .iter()
            .filter(|line| !line.pictures.is_empty())
            .collect();
        assert!(!with_pic.is_empty());
        assert!(
            strip
                .iter()
                .any(|line| line.pictures.iter().any(|p| p.x > 0))
        );
        for line in &with_pic {
            let p = &line.pictures[0];
            assert!(p.x + p.cols <= line.width());
        }
        let first = &strip[strip.len() - 1].pictures;
        assert!(first.is_empty());
    }

    fn mouse(kind: MouseEventKind, x: usize, y: usize) -> Event {
        Event::Mouse(MouseEvent {
            kind,
            column: x as u16,
            row: y as u16,
            modifiers: KeyModifiers::NONE,
        })
    }

    fn click(frame: &Frame, x: usize, y: usize) -> Outcome {
        let mut selection = Selection::default();
        let mut down = mouse(MouseEventKind::Down(MouseButton::Left), x, y);
        assert!(matches!(
            selection.input(&mut down, frame, None),
            Outcome::Handled
        ));
        let mut up = mouse(MouseEventKind::Up(MouseButton::Left), x, y);
        selection.input(&mut up, frame, None)
    }

    #[test]
    fn clicks_use_visible_cells_and_skip_the_gaps_and_drags() {
        let images = [Some(raster(80, 40)), Some(raster(50, 50))];
        let mut rows = Layout::default().strip(&images, 60, 12);
        let y = rows.len() - 2;
        let row = &mut rows[y];
        row.inset(3);
        let second = row.pictures[1].clone();
        let frame = Frame {
            lines: vec![row.clone()],
            ..Frame::default()
        };
        assert!(matches!(click(&frame, second.x - 1, 0), Outcome::Pass));
        assert!(matches!(click(&frame, second.x, 0), Outcome::Picture(pic) if pic == second.image));
        let mut selection = Selection::default();
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Drag(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            let mut event = mouse(
                kind,
                if matches!(kind, MouseEventKind::Down(_)) {
                    0
                } else {
                    second.x
                },
                0,
            );
            assert!(!matches!(
                selection.input(&mut event, &frame, None),
                Outcome::Picture(_)
            ));
        }
    }

    fn session() -> Snapshot {
        Snapshot {
            choice: None,
            id: "s".into(),
            title: "test".into(),
            seq: 1,
            turns: vec![],
        }
    }

    #[test]
    fn tool_images_reflow_without_collapsing_when_the_viewer_closes() {
        use crate::detail::{Detail, Kind, Preview};
        use crate::protocol::{Status, ToolStatus, ToolStep, Turn};

        let mut session = session();
        session.turns.push(Turn {
            id: "t".into(),
            agent: None,
            prompt: "read".into(),
            output: String::new(),
            status: Status::Completed,
            tools: vec![ToolStep {
                agent: None,
                at: Default::default(),
                index: 0,
                name: "read".into(),
                status: ToolStatus::Done,
            }],
            guidance: vec![],
            boundary: None,
            context_tokens: None,
            choice: None,
            max_requests: None,
            stats: None,
            steering: false,
            error: None,
        });
        let mut state = State::default();
        state.transcript.update(
            true,
            vec![Detail {
                turn: "t".into(),
                kind: Kind::Result(0),
                text: String::new(),
                at: Default::default(),
                started_ms: None,
                elapsed_ms: None,
                preview: Some(Preview::Image {
                    raster: Some(raster(120, 120)),
                    mime: "image/png".into(),
                    bytes: 256,
                }),
            }],
        );
        assert!(state.transcript.toggle(false));
        let geometry = |frame: &Frame| {
            frame
                .lines
                .iter()
                .enumerate()
                .find_map(|(y, line)| line.pictures.first().map(|p| (y, p.clone())))
                .expect("expanded tool must show a picture")
        };
        let first = state.frame(&session, 0, "", 124, 42);
        let (y, pic) = geometry(&first);
        assert_eq!(pic.cols, 2 * pic.rows);
        let Outcome::Picture(image) = click(&first, pic.x + pic.cols - 1, y) else {
            panic!("tool target captured a picture click")
        };
        state.pictures.toggle(image);
        let enlarged = state.frame(&session, 0, "", 124, 42);
        let (y, big) = geometry(&enlarged);
        assert!(big.rows > pic.rows);
        let Outcome::Picture(image) = click(&enlarged, big.x, y) else {
            panic!("enlarged image must still receive clicks")
        };
        state.pictures.toggle(image);
        state.pictures.configure(true, Some((12, 12)));
        let (_, square) = geometry(&state.frame(&session, 0, "", 124, 42));
        assert_eq!(square.cols, square.rows);
        let (_, smaller) = geometry(&state.frame(&session, 0, "", 124, 23));
        assert!(smaller.rows < square.rows);
    }

    #[test]
    fn viewer_reflows_and_consumes_input_without_changing_the_draft() {
        let session = session();
        let mut state = State::default();
        state.editor.restore("still here".into());
        state.editor.thumbnails.push(Some(raster(240, 120)));
        let draft = state.frame(&session, 0, "", 140, 48);
        let (y, preview) = draft
            .lines
            .iter()
            .enumerate()
            .find_map(|(row, line)| line.pictures.first().map(|p| (row, p)))
            .unwrap();
        assert!(preview.cols > 29 && preview.rows > 7);
        let Outcome::Picture(pic) = click(&draft, preview.x, y) else {
            panic!("draft thumbnail must open")
        };
        state.pictures.toggle(pic.clone());
        let viewer = state.frame(&session, 0, "", 140, 48);
        assert!(viewer.cursor.is_none());
        assert!(viewer.lines.last().unwrap().text.contains("Click to close"));
        let enlarged = viewer
            .lines
            .iter()
            .find_map(|line| line.pictures.first())
            .unwrap();
        assert!(enlarged.cols > preview.cols && enlarged.rows > preview.rows);
        assert_eq!(
            state.input(Event::Resize(36, 14), &session),
            Some(Action::Redraw)
        );
        state.pictures.configure(true, Some((9, 18)));
        for (width, height) in [(36, 14), (4, 2), (1, 1)] {
            let frame = state.frame(&session, 0, "", width, height);
            assert_eq!(frame.lines.len(), height);
            assert!(frame.lines.iter().all(|line| line.width() <= width));
            assert!(frame.lines.iter().any(|line| !line.pictures.is_empty()));
        }
        let ctrl = |letter| Event::Key(KeyEvent::new(KeyCode::Char(letter), KeyModifiers::CONTROL));
        for event in [ctrl('v'), Event::Paste("ignored".into()), ctrl('d')] {
            assert_eq!(state.input(event, &session), None);
        }
        for event in [
            ctrl('c'),
            Event::Key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            mouse(MouseEventKind::Down(MouseButton::Left), 0, 0),
        ] {
            assert_eq!(state.input(event, &session), Some(Action::Redraw));
            assert!(!state.pictures.is_open());
            state.pictures.toggle(pic.clone());
        }
        state.pictures.toggle(pic);
        assert!(!state.pictures.is_open());
        assert_eq!(state.editor.text, "still here");
        assert_eq!(state.editor.thumbnails.len(), 1);
    }

    #[test]
    fn clones_share_picture_identity_and_append_shifts_positions() {
        let pic = raster(20, 12);
        let layout = Layout::default();
        let a = layout.row(&pic, 8, 6, 0);
        let b = layout.row(&pic.clone(), 8, 6, 0);
        assert_eq!(a.pictures, b.pictures);
        let mut line = Line::default();
        line.fill(Tone::Text, 3);
        line.append(&a);
        assert_eq!(line.pictures[0].x, 3);
        let different = raster(20, 12);
        assert_ne!(
            layout.row(&pic, 8, 6, 0).pictures,
            layout.row(&different, 8, 6, 0).pictures
        );
    }
}
