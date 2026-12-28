//! Bounded image thumbnails for terminal previews.
mod prepare;
use base64::prelude::{BASE64_STANDARD, Engine as _};
use image::{DynamicImage, ImageFormat, ImageReader, Limits};
pub use prepare::{MAX_ENCODED_BYTES, check_prepared, prepare_preview};
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{self, Visitor},
};
use std::{fmt, io::Cursor, sync::Arc};

// Keep a full RGB preview below the 512 KiB detail buffer even at 16:10.
const MAX_THUMB_WIDTH: usize = 512;
const MAX_THUMB_HEIGHT: usize = 320;
const MAX_RGB_BYTES: usize = MAX_THUMB_WIDTH * MAX_THUMB_HEIGHT * 3;
const MAX_B64_LEN: usize = MAX_RGB_BYTES.div_ceil(3) * 4;
const MAX_SOURCE_WIDTH: usize = 8192;
const MAX_SOURCE_HEIGHT: usize = 8192;
const MAX_SOURCE_PIXELS: usize = 32 * 1024 * 1024;
pub const MAX_SOURCE_BYTES: usize = 64 * 1024 * 1024;
const MAX_DECODE_ALLOC: u64 = 128 * 1024 * 1024;
const CHECKER_SIZE: usize = 8;
const CHECKER: [u8; 2] = [204, 153];

pub fn image_mime(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if data.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RasterWire", into = "RasterWire")]
pub struct Raster {
    width: u32,
    height: u32,
    thumb_width: u16,
    thumb_height: u16,
    rgb: Arc<[u8]>,
}

#[derive(Serialize, Deserialize)]
struct RasterWire {
    width: u32,
    height: u32,
    thumb_width: u16,
    thumb_height: u16,
    #[serde(with = "b64_rgb")]
    rgb: Arc<[u8]>,
}

mod b64_rgb {
    use super::*;

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        if bytes.len() > MAX_RGB_BYTES {
            return Err(serde::ser::Error::custom(
                "RGB data exceeds thumbnail limit",
            ));
        }
        serializer.serialize_str(&BASE64_STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Arc<[u8]>, D::Error> {
        struct Bounded;
        impl Visitor<'_> for Bounded {
            type Value = Vec<u8>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("bounded base64 RGB data")
            }
            fn visit_str<E: de::Error>(self, value: &str) -> Result<Vec<u8>, E> {
                if value.len() > MAX_B64_LEN {
                    return Err(E::invalid_length(value.len(), &"bounded base64 RGB data"));
                }
                let bytes = BASE64_STANDARD
                    .decode(value)
                    .map_err(|_| E::custom("invalid base64 RGB data"))?;
                if bytes.len() > MAX_RGB_BYTES {
                    return Err(E::invalid_length(bytes.len(), &"bounded RGB bytes"));
                }
                Ok(bytes)
            }
        }
        deserializer.deserialize_str(Bounded).map(Into::into)
    }
}

impl TryFrom<RasterWire> for Raster {
    type Error = &'static str;
    fn try_from(wire: RasterWire) -> Result<Self, Self::Error> {
        let (w, h) = (wire.width, wire.height);
        if w == 0 || h == 0 || w as usize > MAX_SOURCE_WIDTH || h as usize > MAX_SOURCE_HEIGHT {
            return Err("source dimensions out of bounds");
        }
        if u64::from(w) * u64::from(h) > MAX_SOURCE_PIXELS as u64 {
            return Err("source pixel limit exceeded");
        }
        let (tw, th) = (wire.thumb_width as usize, wire.thumb_height as usize);
        if tw == 0 || th == 0 || tw > MAX_THUMB_WIDTH || th > MAX_THUMB_HEIGHT {
            return Err("thumbnail dimensions out of bounds");
        }
        tw.checked_mul(th)
            .and_then(|n| n.checked_mul(3))
            .filter(|&n| n <= MAX_RGB_BYTES && wire.rgb.len() == n)
            .ok_or("RGB data length mismatch")?;
        Ok(Self {
            width: w,
            height: h,
            thumb_width: tw as u16,
            thumb_height: th as u16,
            rgb: wire.rgb,
        })
    }
}

impl From<Raster> for RasterWire {
    fn from(raster: Raster) -> Self {
        Self {
            width: raster.width,
            height: raster.height,
            thumb_width: raster.thumb_width,
            thumb_height: raster.thumb_height,
            rgb: raster.rgb,
        }
    }
}

impl fmt::Debug for Raster {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Raster")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("thumb_width", &self.thumb_width)
            .field("thumb_height", &self.thumb_height)
            .field("rgb_bytes", &self.rgb.len())
            .finish()
    }
}

fn fit_pixels(width: usize, height: usize, max_w: usize, max_h: usize) -> Option<(usize, usize)> {
    if width == 0 || height == 0 || max_w == 0 || max_h == 0 {
        return None;
    }
    if width <= max_w && height <= max_h {
        return Some((width, height));
    }
    let (width, height, max_w, max_h) =
        (width as u128, height as u128, max_w as u128, max_h as u128);
    if width * max_h >= height * max_w {
        let h = ((height * max_w + width / 2) / width).max(1).min(max_h);
        Some((max_w as usize, h as usize))
    } else {
        let w = ((width * max_h + height / 2) / height).max(1).min(max_w);
        Some((w as usize, max_h as usize))
    }
}

fn composite_rgba(raw: &[u8], width: usize, height: usize) -> Option<Vec<u8>> {
    let pixels = width.checked_mul(height)?;
    if raw.len() != pixels.checked_mul(4)? {
        return None;
    }
    let mut rgb = Vec::with_capacity(pixels.checked_mul(3)?);
    for (i, px) in raw.as_chunks::<4>().0.iter().enumerate() {
        let a = u32::from(px[3]);
        if a == 255 {
            rgb.extend_from_slice(&px[..3]);
            continue;
        }
        let (x, y) = (i % width, i / width);
        let bg = u32::from(CHECKER[(x / CHECKER_SIZE + y / CHECKER_SIZE) % 2]);
        for &channel in &px[..3] {
            let value = (u32::from(channel) * a + bg * (255 - a) + 127) / 255;
            rgb.push(value as u8);
        }
    }
    Some(rgb)
}

fn thumbnail(image: DynamicImage, tw: usize, th: usize) -> Option<Vec<u8>> {
    let (w, h) = (image.width() as usize, image.height() as usize);
    // Area sampling keeps the thumbnail pass linear in the source pixel count.
    match image {
        DynamicImage::ImageRgb8(img) => {
            let raw = if (w, h) == (tw, th) {
                img.into_raw()
            } else {
                image::imageops::thumbnail(&img, tw as u32, th as u32).into_raw()
            };
            (raw.len() == tw.checked_mul(th)?.checked_mul(3)?).then_some(raw)
        }
        DynamicImage::ImageRgba8(img) => {
            let img = if (w, h) == (tw, th) {
                img
            } else {
                image::imageops::thumbnail(&img, tw as u32, th as u32)
            };
            composite_rgba(img.as_raw(), tw, th)
        }
        other => {
            let img = other.into_rgba8();
            let img = if (w, h) == (tw, th) {
                img
            } else {
                image::imageops::thumbnail(&img, tw as u32, th as u32)
            };
            composite_rgba(img.as_raw(), tw, th)
        }
    }
}

impl Raster {
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.is_empty() || bytes.len() > MAX_SOURCE_BYTES {
            return None;
        }
        let mut reader = ImageReader::new(Cursor::new(bytes));
        let mut limits = Limits::default();
        limits.max_image_width = Some(MAX_SOURCE_WIDTH as u32);
        limits.max_image_height = Some(MAX_SOURCE_HEIGHT as u32);
        limits.max_alloc = Some(MAX_DECODE_ALLOC);
        reader.limits(limits);
        let reader = reader.with_guessed_format().ok()?;
        if !matches!(
            reader.format()?,
            ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Gif | ImageFormat::WebP
        ) {
            return None;
        }
        use image::ImageDecoder;
        let decoder = reader.into_decoder().ok()?;
        let (width, height) = decoder.dimensions();
        if width == 0
            || height == 0
            || width as usize > MAX_SOURCE_WIDTH
            || height as usize > MAX_SOURCE_HEIGHT
            || u64::from(width) * u64::from(height) > MAX_SOURCE_PIXELS as u64
        {
            return None;
        }
        let image = DynamicImage::from_decoder(decoder).ok()?;
        Self::from_image(image)
    }

    fn from_image(image: DynamicImage) -> Option<Self> {
        let (width, height) = (image.width(), image.height());
        let (tw, th) = fit_pixels(
            width as usize,
            height as usize,
            MAX_THUMB_WIDTH,
            MAX_THUMB_HEIGHT,
        )?;
        let rgb = thumbnail(image, tw, th)?;
        if rgb.len() != tw.checked_mul(th)?.checked_mul(3)? {
            return None;
        }
        Some(Self {
            width,
            height,
            thumb_width: tw as u16,
            thumb_height: th as u16,
            rgb: rgb.into(),
        })
    }

    pub fn pixels(&self) -> (usize, usize, &[u8]) {
        (
            self.thumb_width as usize,
            self.thumb_height as usize,
            &self.rgb,
        )
    }

    pub fn bytes(&self) -> usize {
        self.rgb.len()
    }
    pub fn size(&self) -> (usize, usize) {
        (self.width as usize, self.height as usize)
    }

    pub fn fit(&self, max_columns: usize, max_rows: usize) -> (usize, usize) {
        self.fit_cells(
            max_columns.min(self.thumb_width as usize),
            max_rows.min((self.thumb_height as usize).div_ceil(2)),
            None,
        )
    }

    /// Fit the original aspect ratio to a terminal rectangle, including when
    /// enlarging a preview. Without pixel metrics assume two square half cells.
    pub fn fit_cells(
        &self,
        max_columns: usize,
        max_rows: usize,
        cell_pixels: Option<(u16, u16)>,
    ) -> (usize, usize) {
        if max_columns == 0 || max_rows == 0 {
            return (0, 0);
        }
        let (cw, ch) = cell_pixels
            .filter(|&(w, h)| w > 0 && h > 0)
            .unwrap_or((1, 2));
        let w = u128::from(self.width) * u128::from(ch);
        let h = u128::from(self.height) * u128::from(cw);
        let cols = max_columns as u128;
        let rows = max_rows as u128;
        if cols * h <= rows * w {
            (max_columns, ((cols * h + w / 2) / w).max(1) as usize)
        } else {
            (((rows * w + h / 2) / h).max(1) as usize, max_rows)
        }
    }

    pub fn cell(&self, x: usize, y: usize, columns: usize, rows: usize) -> ([u8; 3], [u8; 3]) {
        let (tw, th) = (self.thumb_width as usize, self.thumb_height as usize);
        if tw == 0 || th == 0 || columns == 0 || rows == 0 || x >= columns || y >= rows {
            return ([0; 3], [0; 3]);
        }
        // Sample the centre of each half cell. On reduction, average a small
        // grid so thin lines are visible without rescanning the entire raster.
        let cols = columns as u128;
        let grid_h = rows as u128 * 2;
        let nx = (tw as u128 / cols).clamp(1, 3);
        let ny = (th as u128 / grid_h).clamp(1, 3);
        let sample = |y: u128| {
            let mut rgb = [0u16; 3];
            for dy in 0..ny {
                let sy = ((2 * (y * ny + dy) + 1) * th as u128 / (2 * grid_h * ny)) as usize;
                for dx in 0..nx {
                    let sx =
                        ((2 * (x as u128 * nx + dx) + 1) * tw as u128 / (2 * cols * nx)) as usize;
                    let at = (sy * tw + sx) * 3;
                    for (sum, &byte) in rgb.iter_mut().zip(&self.rgb[at..at + 3]) {
                        *sum += u16::from(byte);
                    }
                }
            }
            let n = (nx * ny) as u16;
            rgb.map(|sum| ((sum + n / 2) / n) as u8)
        };
        (sample(y as u128 * 2), sample(y as u128 * 2 + 1))
    }
}

#[doc(hidden)]
pub fn test_png() -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
        2,
        1,
        image::Rgba([3, 14, 107, 128]),
    ))
    .write_to(&mut cursor, ImageFormat::Png)
    .unwrap();
    cursor.into_inner()
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{
        ExtendedColorType, ImageEncoder, Rgb, RgbImage, Rgba, RgbaImage, codecs::png::PngEncoder,
    };

    fn png(img: &RgbaImage) -> Vec<u8> {
        let mut out = Vec::new();
        PngEncoder::new(&mut out)
            .write_image(
                img.as_raw(),
                img.width(),
                img.height(),
                ExtendedColorType::Rgba8,
            )
            .unwrap();
        out
    }

    fn png_rgb(img: &RgbImage) -> Vec<u8> {
        let mut out = Vec::new();
        PngEncoder::new(&mut out)
            .write_image(
                img.as_raw(),
                img.width(),
                img.height(),
                ExtendedColorType::Rgb8,
            )
            .unwrap();
        out
    }

    fn crc32(bytes: &[u8]) -> u32 {
        let mut c = 0xffff_ffffu32;
        for &b in bytes {
            c ^= u32::from(b);
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    (c >> 1) ^ 0xedb8_8320
                } else {
                    c >> 1
                };
            }
        }
        !c
    }

    fn png_header(width: u32, height: u32) -> Vec<u8> {
        let mut ihdr = b"IHDR".to_vec();
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        out.extend_from_slice(&13u32.to_be_bytes());
        out.extend_from_slice(&ihdr);
        out.extend_from_slice(&crc32(&ihdr).to_be_bytes());
        out
    }

    #[test]
    fn decodes_pixels_fit_and_cells() {
        let img = RgbaImage::from_fn(2, 2, |x, y| match (x, y) {
            (0, 0) => Rgba([255, 0, 0, 255]),
            (1, 0) => Rgba([0, 255, 0, 255]),
            (0, 1) => Rgba([0, 0, 255, 255]),
            _ => Rgba([255, 255, 255, 255]),
        });
        let raster = Raster::decode(&png(&img)).unwrap();
        assert_eq!(raster.size(), (2, 2));
        assert_eq!(raster.fit(80, 24), (2, 1));
        assert_eq!(raster.fit(0, 10), (0, 0));
        assert_eq!(raster.fit(10, 0), (0, 0));
        assert_eq!(raster.cell(0, 0, 2, 1), ([255, 0, 0], [0, 0, 255]));
        assert_eq!(raster.cell(1, 0, 2, 1), ([0, 255, 0], [255, 255, 255]));
        assert_eq!(raster.cell(2, 0, 2, 1), ([0; 3], [0; 3]));
        let large =
            Raster::decode(&png_rgb(&RgbImage::from_pixel(400, 200, Rgb([10, 20, 30])))).unwrap();
        assert_eq!(large.size(), (400, 200));
        assert_eq!((large.thumb_width, large.thumb_height), (400, 200));
        assert_eq!(large.fit(80, 24), (80, 20));
        assert_eq!(large.fit(1000, 1000), (400, 100));
        let (cols, rows) = large.fit(80, 24);
        assert!((cols as f64 / (rows as f64 * 2.0) - 2.0).abs() < 0.02);
        let (top, bottom) = large.cell(0, 0, cols, rows);
        assert_eq!(top, [10, 20, 30]);
        assert_eq!(bottom, [10, 20, 30]);
    }

    #[test]
    fn composites_transparency_on_neutral_checker_and_blends_alpha() {
        let img = RgbaImage::from_fn(16, 16, |x, y| {
            if x == 0 && y == 0 {
                Rgba([255, 255, 255, 128])
            } else {
                Rgba([200, 0, 0, 0])
            }
        });
        let raster = Raster::decode(&png(&img)).unwrap();
        assert_eq!(raster.fit(16, 8), (16, 8));
        let (top, bottom) = raster.cell(0, 0, 16, 8);
        assert_eq!(top, [230, 230, 230]);
        assert_eq!(bottom, [204, 204, 204]);
        let (dark, _) = raster.cell(8, 0, 16, 8);
        assert_eq!(dark, [153, 153, 153]);
        let (_, light_again) = raster.cell(0, 7, 16, 8);
        assert_eq!(light_again, [153, 153, 153]);
    }

    #[test]
    fn fit_cells_uses_pixel_metrics_and_handles_degenerate_viewports() {
        let pic = Raster::decode(&png(&RgbaImage::new(30, 20))).unwrap();
        assert_eq!(pic.fit_cells(240, 60, None), (180, 60));
        assert_eq!(pic.fit_cells(240, 60, Some((9, 15))), (150, 60));
        assert_eq!(pic.fit_cells(100, 90, Some((10, 10))), (100, 67));
        assert_eq!(pic.fit_cells(1, 1, Some((1, u16::MAX))), (1, 1));
        assert_eq!(pic.fit_cells(60, 30, Some((0, 0))), (60, 20));
        assert_eq!(pic.fit_cells(0, 90, None), (0, 0));
        assert_eq!(pic.fit_cells(90, 0, None), (0, 0));
        assert_eq!(pic.fit_cells(usize::MAX, 5, None), (15, 5));
    }

    #[test]
    fn fallback_samples_both_sides_of_thin_stripes() {
        let img = RgbaImage::from_fn(8, 8, |x, y| {
            Rgba([
                if x % 2 == 0 { 0 } else { 200 },
                if y < 4 { 60 } else { 90 },
                0,
                255,
            ])
        });
        let pic = Raster::decode(&png(&img)).unwrap();
        assert_eq!(pic.cell(0, 0, 4, 2), ([100, 60, 0], [100, 60, 0]));
        assert_eq!(pic.cell(3, 1, 4, 2), ([100, 90, 0], [100, 90, 0]));
        assert_eq!(
            pic.cell(usize::MAX - 1, usize::MAX - 1, usize::MAX, usize::MAX),
            ([200, 90, 0], [200, 90, 0])
        );
    }

    #[test]
    fn serde_uses_bounded_base64_and_rejects_malformed_input() {
        let img = RgbaImage::from_pixel(2, 2, Rgba([1, 2, 3, 255]));
        let raster = Raster::decode(&png(&img)).unwrap();
        let json = serde_json::to_string(&raster).unwrap();
        assert!(json.contains("\"rgb\":\""));
        assert!(json.len() <= MAX_B64_LEN + 512);
        let decoded: Raster = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, raster);
        assert_eq!(decoded.clone(), raster);
        let encoded = serde_json::from_str::<serde_json::Value>(&json).unwrap();
        let encoded = encoded["rgb"].as_str().unwrap();
        let debug = format!("{raster:?}");
        assert!(debug.contains("rgb_bytes: 12") && !debug.contains(encoded));
        let valid = BASE64_STANDARD.encode([0u8; 12]);
        let bad = [
            serde_json::json!({"width":2,"height":2,"thumb_width":2,"thumb_height":2,"rgb":"***"}),
            serde_json::json!({"width":2,"height":2,"thumb_width":2,"thumb_height":2,"rgb":BASE64_STANDARD.encode([0u8; 11])}),
            serde_json::json!({"width":2,"height":2,"thumb_width":2,"thumb_height":2,"rgb":format!("{valid}AAAA")}),
            serde_json::json!({"width":2,"height":2,"thumb_width":2,"thumb_height":2,"rgb":12}),
            serde_json::json!({"width":0,"height":2,"thumb_width":2,"thumb_height":2,"rgb":valid}),
            serde_json::json!({"width":8192,"height":4097,"thumb_width":2,"thumb_height":2,"rgb":valid}),
            serde_json::json!({"width":8193,"height":2,"thumb_width":2,"thumb_height":2,"rgb":valid}),
            serde_json::json!({"width":2,"height":2,"thumb_width":0,"thumb_height":2,"rgb":valid}),
            serde_json::json!({"width":2,"height":2,"thumb_width":193,"thumb_height":2,"rgb":valid}),
            serde_json::json!({"width":2,"height":2,"thumb_width":2,"thumb_height":2,"rgb":"A".repeat(MAX_B64_LEN + 4)}),
        ];
        for case in bad {
            assert!(serde_json::from_str::<Raster>(&case.to_string()).is_err());
        }
    }

    #[test]
    fn rejects_unknown_corrupt_and_oversized_images() {
        assert!(Raster::decode(&[]).is_none());
        assert!(Raster::decode(b"not an image").is_none());
        for sig in [
            b"\x89PNG\r\n\x1a\n".as_slice(),
            b"\xff\xd8\xff\xe0",
            b"GIF89a",
            b"RIFFxxxxWEBP",
        ] {
            let mut bytes = sig.to_vec();
            bytes.extend_from_slice(&[0; 32]);
            assert!(Raster::decode(&bytes).is_none());
        }
        let valid = png(&RgbaImage::from_pixel(8, 8, Rgba([1, 2, 3, 255])));
        assert!(Raster::decode(&valid[..valid.len() / 2]).is_none());
        assert!(Raster::decode(&png_header(9000, 100)).is_none());
        assert!(Raster::decode(&png_header(8192, 4097)).is_none());
    }

    #[test]
    fn decodes_jpeg_gif_and_webp_synthetic_images() {
        use image::codecs::{gif::GifEncoder, jpeg::JpegEncoder, webp::WebPEncoder};
        let rgba = RgbaImage::from_pixel(16, 8, Rgba([10, 20, 30, 255]));
        let rgb = RgbImage::from_pixel(16, 8, Rgb([10, 20, 30]));
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, 90)
            .write_image(rgb.as_raw(), 16, 8, ExtendedColorType::Rgb8)
            .unwrap();
        assert_eq!(Raster::decode(&jpeg).unwrap().size(), (16, 8));
        let mut gif = Vec::new();
        GifEncoder::new(&mut gif)
            .write_image(rgba.as_raw(), 16, 8, ExtendedColorType::Rgba8)
            .unwrap();
        let decoded = Raster::decode(&gif).unwrap();
        assert_eq!(decoded.size(), (16, 8));
        assert_eq!(decoded.cell(0, 0, 16, 4).0, [10, 20, 30]);
        let mut webp = Vec::new();
        WebPEncoder::new_lossless(&mut webp)
            .write_image(rgba.as_raw(), 16, 8, ExtendedColorType::Rgba8)
            .unwrap();
        let decoded = Raster::decode(&webp).unwrap();
        assert_eq!(decoded.size(), (16, 8));
        assert_eq!(decoded.cell(0, 0, 16, 4).0, [10, 20, 30]);
    }

    #[test]
    fn four_k_screenshot_is_supported() {
        let img = RgbImage::from_pixel(3840, 2160, Rgb([12, 34, 56]));
        let raster = Raster::decode(&png_rgb(&img)).unwrap();
        assert_eq!(raster.size(), (3840, 2160));
        assert_eq!((raster.thumb_width, raster.thumb_height), (512, 288));
        assert!(raster.bytes() < 512 * 1024);
        assert!(Arc::ptr_eq(&raster.rgb, &raster.clone().rgb));
        let (cols, rows) = raster.fit(80, 24);
        assert_eq!(cols, 80);
        assert!((22..=24).contains(&rows));
        let (top, bottom) = raster.cell(cols - 1, rows - 1, cols, rows);
        assert_eq!(top, [12, 34, 56]);
        assert_eq!(bottom, [12, 34, 56]);
    }
}
