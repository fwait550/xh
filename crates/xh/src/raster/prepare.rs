//! Keep original image bytes when possible. Only a prepared copy travels
//! through the local socket, SQLite queue, or model request.
use super::{MAX_DECODE_ALLOC, MAX_SOURCE_BYTES, MAX_SOURCE_PIXELS};
use anyhow::{Context, Result, bail, ensure};
use image::{
    DynamicImage, ImageDecoder, ImageEncoder, ImageFormat, ImageReader, Limits,
    codecs::{
        jpeg::JpegEncoder,
        png::{CompressionType, FilterType, PngDecoder},
        webp::WebPDecoder,
    },
};
use std::{
    borrow::Cow,
    io::{self, Cursor, Write},
};

pub(crate) const MAX_ENCODED_BYTES: usize = 5 * 1024 * 1024;
const MAX_RAW_BYTES: usize = MAX_ENCODED_BYTES / 4 * 3;
const MAX_SIDE: u32 = 8000;
const MAX_DECODE_SIDE: u32 = 16_384;

fn limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DECODE_SIDE);
    limits.max_image_height = Some(MAX_DECODE_SIDE);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    limits
}

fn decoder(bytes: &[u8]) -> Result<(ImageFormat, impl ImageDecoder + '_)> {
    ensure!(
        bytes.len() <= MAX_SOURCE_BYTES,
        "Image exceeds 64 MiB · use a smaller image"
    );
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let format = reader.format().context("Unsupported image format")?;
    reader.limits(limits());
    let decoder = reader
        .into_decoder()
        .context("Invalid image or dimensions beyond the decode limit")?;
    let (w, h) = decoder.dimensions();
    ensure!(
        w > 0
            && h > 0
            && u64::from(w) * u64::from(h) <= MAX_SOURCE_PIXELS as u64
            && decoder.total_bytes() <= MAX_DECODE_ALLOC,
        "Image dimensions {w}×{h} exceed the safe decode limit"
    );
    Ok((format, decoder))
}

/// Validate a wire payload without allocating another pixel buffer.
pub(crate) fn check_prepared(bytes: &[u8]) -> Result<()> {
    ensure!(bytes.len() <= MAX_RAW_BYTES, "Encoded image exceeds 5 MiB");
    let (_, decoder) = decoder(bytes)?;
    let (w, h) = decoder.dimensions();
    ensure!(
        w.max(h) <= MAX_SIDE,
        "Image exceeds {MAX_SIDE} pixels per side"
    );
    Ok(())
}

/// Count the compressed output even if it won't fit. Never keep more than
/// the model's byte budget, including for noisy high-resolution screenshots.
#[derive(Default)]
struct Encoded {
    bytes: Vec<u8>,
    size: usize,
}
impl Write for Encoded {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.size = self.size.saturating_add(buf.len());
        if self.size <= MAX_RAW_BYTES {
            self.bytes.extend_from_slice(buf);
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
fn encode(image: &DynamicImage, format: ImageFormat) -> Result<Encoded> {
    let mut out = Encoded::default();
    let pixels = image.as_bytes();
    let (w, h, color) = (image.width(), image.height(), image.color().into());
    match format {
        ImageFormat::Png => image::codecs::png::PngEncoder::new_with_quality(
            &mut out,
            CompressionType::Fast,
            FilterType::Adaptive,
        )
        .write_image(pixels, w, h, color)?,
        ImageFormat::Jpeg => {
            JpegEncoder::new_with_quality(&mut out, 90).write_image(pixels, w, h, color)?
        }
        ImageFormat::WebP => image::codecs::webp::WebPEncoder::new_lossless(&mut out)
            .write_image(pixels, w, h, color)?,
        _ => bail!("Use a smaller copy of this image"),
    }
    Ok(out)
}

#[cfg(test)]
fn prepare(bytes: &[u8]) -> Result<Cow<'_, [u8]>> {
    prepare_preview(bytes).map(|(data, _)| data)
}

pub(crate) fn prepare_preview(bytes: &[u8]) -> Result<(Cow<'_, [u8]>, Option<super::Raster>)> {
    let (format, mut decoder) = decoder(bytes)?;
    let (w, h) = decoder.dimensions();
    if bytes.len() <= MAX_RAW_BYTES && w.max(h) <= MAX_SIDE {
        let preview = DynamicImage::from_decoder(decoder)
            .ok()
            .and_then(super::Raster::from_image);
        return Ok((Cow::Borrowed(bytes), preview));
    }
    // Never silently replace an animation with its first frame.
    let still = match format {
        ImageFormat::Png => !PngDecoder::with_limits(Cursor::new(bytes), limits())?.is_apng()?,
        ImageFormat::WebP => !WebPDecoder::new(Cursor::new(bytes))?.has_animation(),
        ImageFormat::Jpeg => true,
        _ => false,
    };
    ensure!(still, "Large GIF or animated image · use a smaller copy");
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder).context("Cannot decode this image")?;
    image.apply_orientation(orientation);
    let mut side = image.width().max(image.height()).min(MAX_SIDE);
    // Re-encode at source resolution first, unless dimensions already require
    // scaling. Fit subsequent attempts from the original to avoid compounding blur.
    for _ in 0..8 {
        let scaled =
            (side < image.width().max(image.height())).then(|| image.thumbnail(side, side));
        let encoded = encode(scaled.as_ref().unwrap_or(&image), format)?;
        if encoded.size <= MAX_RAW_BYTES {
            let preview = super::Raster::from_image(scaled.unwrap_or(image));
            return Ok((Cow::Owned(encoded.bytes), preview));
        }
        let ratio = (MAX_RAW_BYTES as f64 / encoded.size as f64).sqrt() * 0.97;
        side = ((f64::from(side) * ratio) as u32).max(1);
    }
    bail!("Could not fit the image in 5 MiB encoded · use a smaller copy")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserves_fitting_images_and_recompresses_large_png_before_resizing() {
        let mut bytes = crate::raster::test_png();
        bytes.resize(MAX_RAW_BYTES, 0);
        assert!(matches!(prepare(&bytes).unwrap(), Cow::Borrowed(_)));
        bytes.push(0);
        assert!(check_prepared(&bytes).is_err());
        let copy = prepare(&bytes).unwrap();
        assert!(matches!(copy, Cow::Owned(_)));
        check_prepared(&copy).unwrap();
        assert_eq!(
            image::load_from_memory(&copy).unwrap().to_rgba8(),
            image::load_from_memory(&bytes).unwrap().to_rgba8()
        );
        assert!(prepare(b"\x89PNG\r\n\x1a\ninvalid").is_err());
    }
    #[test]
    fn dense_transparent_image_fits_without_dropping_alpha() {
        let mut seed = 19u32;
        let mut pixels = vec![0u8; 1024 * 1024 * 4];
        for byte in &mut pixels {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            *byte = (seed >> 24) as u8;
        }
        let mut source = Vec::new();
        image::codecs::png::PngEncoder::new(&mut source)
            .write_image(&pixels, 1024, 1024, image::ExtendedColorType::Rgba8)
            .unwrap();
        assert!(source.len() > MAX_RAW_BYTES);
        let (result, preview) = prepare_preview(&source).unwrap();
        check_prepared(&result).unwrap();
        let out = image::load_from_memory(&result).unwrap();
        assert_eq!(
            preview.unwrap().size(),
            (out.width() as usize, out.height() as usize)
        );
        assert_eq!(out.width(), out.height());
        assert!(out.width() < 1024 && out.width() > 640 && out.color().has_alpha());
    }

    #[test]
    fn large_jpeg_and_webp_keep_their_formats_and_animations_are_not_flattened() {
        for format in [ImageFormat::Jpeg, ImageFormat::WebP, ImageFormat::Gif] {
            let mut writer = Cursor::new(Vec::new());
            DynamicImage::new_rgb8(24, 12)
                .write_to(&mut writer, format)
                .unwrap();
            let mut raw = writer.into_inner();
            assert!(matches!(prepare(&raw).unwrap(), Cow::Borrowed(_)));
            raw.resize(MAX_RAW_BYTES + 1, 0);
            if format == ImageFormat::Gif {
                assert!(prepare(&raw).is_err());
                continue;
            }
            let result = prepare(&raw).unwrap();
            assert_eq!(image::guess_format(&result).unwrap(), format);
            assert_eq!(decoder(&result).unwrap().1.dimensions(), (24, 12));
        }
    }

    #[test]
    fn limits_long_side_and_rejects_oversized_sources() {
        for (w, h) in [(8000, 10), (9600, 12), (12, 9600), (16385, 1)] {
            let mut out = Cursor::new(Vec::new());
            DynamicImage::new_rgb8(w, h)
                .write_to(&mut out, ImageFormat::Png)
                .unwrap();
            let input = out.into_inner();
            if w > MAX_DECODE_SIDE {
                assert!(prepare(&input).is_err());
                continue;
            }
            let result = prepare(&input).unwrap();
            check_prepared(&result).unwrap();
            assert_eq!(
                decoder(&result).unwrap().1.dimensions(),
                if w < h { (10, 8000) } else { (8000, 10) }
            );
        }
    }
}
