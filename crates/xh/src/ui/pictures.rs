//! A terminal cell holds two vertically adjacent pixels. Picture rows share the
//! normal layout, viewport, diffing and mouse targets with the rest of chat.
use super::{Line, Tone, truncate_line};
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

pub(super) fn row(pic: &Raster, cols: usize, rows: usize, y: usize) -> Line {
    let mut line = Line::default();
    for x in 0..cols {
        let (fg, bg) = pic.cell(x, y, cols, rows);
        line.push(Tone::Pixels(fg, bg), "▀");
    }
    if cols > 0 && rows > 0 && y < rows {
        line.pictures
            .push(Picture::new(pic.clone(), cols, cols, y, rows));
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

#[cfg(test)]
mod tests {
    use super::*;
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
        let one = row(&pic, 12, 9, 0);
        assert_eq!(one.pictures.len(), 1);
        assert_eq!((one.pictures[0].x, one.pictures[0].cols), (0, 12));
        assert_eq!((one.pictures[0].y, one.pictures[0].rows), (0, 9));
        assert_eq!(one.width(), 12);

        let strip = strip(&[Some(pic.clone()), Some(pic)], 30, 10);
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

    #[test]
    fn clones_share_picture_identity_and_append_shifts_positions() {
        let pic = raster(20, 12);
        let a = row(&pic, 8, 6, 0);
        let b = row(&pic.clone(), 8, 6, 0);
        assert_eq!(a.pictures, b.pictures);
        let mut line = Line::default();
        line.fill(Tone::Text, 3);
        line.append(&a);
        assert_eq!(line.pictures[0].x, 3);
        let different = raster(20, 12);
        assert_ne!(
            row(&pic, 8, 6, 0).pictures,
            row(&different, 8, 6, 0).pictures
        );
    }
}
