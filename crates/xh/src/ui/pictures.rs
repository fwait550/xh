//! A terminal cell holds two vertically adjacent pixels. Picture rows share the
//! normal layout, viewport, diffing and mouse targets with the rest of chat.
use super::{Line, Tone, truncate_line};
use crate::raster::Raster;
use unicode_width::UnicodeWidthStr;

pub(super) fn row(pic: &Raster, cols: usize, rows: usize, y: usize) -> Line {
    let mut line = Line::default();
    for x in 0..cols {
        let (fg, bg) = pic.cell(x, y, cols, rows);
        line.push(Tone::Pixels(fg, bg), "▀");
    }
    line
}

pub(super) fn strip(pictures: &[Option<Raster>], width: usize, available: usize) -> Vec<Line> {
    if pictures.is_empty() || available < 2 || width < 3 {
        return vec![];
    }
    let count = pictures.len().min((width / 5).max(1));
    let skip = pictures.len() - count;
    let cols = ((width + 1) / count - 1).min(29);
    let height = (available - 1).min(7);
    let items: Vec<_> = pictures
        .iter()
        .enumerate()
        .skip(skip)
        .map(|(index, image)| {
            let (w, h) = image.as_ref().map_or((0, 0), |pic| pic.fit(cols, height));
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
                line.append(&row(pic, *w, *h, y - (height - h)));
            }
        }
    }
    lines
}
