//! Previews: small JPEG pictures of stored photos, for browsing a library
//! without downloading originals. A storage device makes them from the files
//! it holds; originals are never touched.
//!
//! Only formats with pure-Rust decoders are read (JPEG, PNG, GIF, WebP, BMP,
//! TIFF), so every platform builds and behaves the same. Anything else simply
//! has no preview.

use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, ImageDecoder, ImageReader, Limits, RgbImage};
use std::io::BufReader;
use std::path::Path;

/// Longest side of a preview, in pixels (a grid cell on a high-density phone screen).
pub const MAX_SIDE: u32 = 320;
/// JPEG quality of previews.
const QUALITY: u8 = 80;
/// Pictures wider or taller than this aren't decoded (no real photo is).
const MAX_DIMENSION: u32 = 30_000;
/// Most memory a decoder may use: room for a 100-megapixel photo.
const MAX_DECODE_MEMORY: u64 = 512 * 1024 * 1024;
/// Largest preview accepted from another device.
pub const MAX_PREVIEW_BYTES: u64 = 1024 * 1024;

/// Make a preview of the file at `path`. `Ok(None)` means it has none: it isn't
/// a picture this app can read, or the picture is damaged. An error means the
/// file couldn't be read at all (try again later).
pub fn make(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    let file = std::fs::File::open(path)?;
    let mut reader = ImageReader::new(BufReader::new(file)).with_guessed_format()?;
    if reader.format().is_none() {
        return Ok(None);
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_DIMENSION);
    limits.max_image_height = Some(MAX_DIMENSION);
    limits.max_alloc = Some(MAX_DECODE_MEMORY);
    reader.limits(limits);
    let picture = (|| {
        let mut decoder = reader.into_decoder()?;
        // Phones store photos sideways and say how to turn them.
        let orientation = decoder.orientation()?;
        let mut picture = DynamicImage::from_decoder(decoder)?;
        picture.apply_orientation(orientation);
        Ok::<_, image::ImageError>(picture)
    })();
    let Ok(picture) = picture else {
        return Ok(None);
    };
    Ok(Some(encode(&shrink(picture))))
}

/// Scale down to fit within `MAX_SIDE` (never up).
fn shrink(picture: DynamicImage) -> DynamicImage {
    if picture.width() <= MAX_SIDE && picture.height() <= MAX_SIDE {
        picture
    } else {
        picture.thumbnail(MAX_SIDE, MAX_SIDE)
    }
}

/// JPEG has no transparency: transparent parts are shown on white.
fn flatten(picture: &DynamicImage) -> RgbImage {
    if !picture.color().has_alpha() {
        return picture.to_rgb8();
    }
    let rgba = picture.to_rgba8();
    RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
        let [r, g, b, a] = rgba.get_pixel(x, y).0;
        let over_white = |c: u8| ((c as u32 * a as u32 + 255 * (255 - a as u32)) / 255) as u8;
        image::Rgb([over_white(r), over_white(g), over_white(b)])
    })
}

fn encode(picture: &DynamicImage) -> Vec<u8> {
    let mut out = Vec::new();
    JpegEncoder::new_with_quality(&mut out, QUALITY)
        .encode_image(&flatten(picture))
        .expect("encoding to memory can't fail");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{GenericImageView, ImageFormat, Rgba, RgbaImage};

    fn saved(dir: &Path, name: &str, picture: &DynamicImage, format: ImageFormat) -> std::path::PathBuf {
        let path = dir.join(name);
        picture.save_with_format(&path, format).unwrap();
        path
    }

    fn decode(bytes: &[u8]) -> DynamicImage {
        image::load_from_memory_with_format(bytes, ImageFormat::Jpeg).unwrap()
    }

    /// A picture whose left half is red and right half is blue.
    fn halves(width: u32, height: u32) -> DynamicImage {
        DynamicImage::ImageRgba8(RgbaImage::from_fn(width, height, |x, _| {
            if x < width / 2 {
                Rgba([255, 0, 0, 255])
            } else {
                Rgba([0, 0, 255, 255])
            }
        }))
    }

    #[test]
    fn large_pictures_shrink_keeping_their_shape() {
        let dir = tempfile::tempdir().unwrap();
        for format in [
            ImageFormat::Jpeg,
            ImageFormat::Png,
            ImageFormat::WebP,
            ImageFormat::Bmp,
            ImageFormat::Tiff,
            ImageFormat::Gif,
        ] {
            let picture = if format == ImageFormat::Jpeg {
                DynamicImage::ImageRgb8(halves(1200, 800).to_rgb8())
            } else {
                halves(1200, 800)
            };
            let path = saved(
                dir.path(),
                &format!("photo.{}", format.extensions_str()[0]),
                &picture,
                format,
            );
            let preview = decode(
                &make(&path)
                    .unwrap()
                    .unwrap_or_else(|| panic!("{format:?} has a preview")),
            );
            assert_eq!((preview.width(), preview.height()), (320, 213), "{format:?}");
        }
    }

    #[test]
    fn small_pictures_are_not_enlarged() {
        let dir = tempfile::tempdir().unwrap();
        let path = saved(dir.path(), "icon.png", &halves(40, 30), ImageFormat::Png);
        let preview = decode(&make(&path).unwrap().unwrap());
        assert_eq!((preview.width(), preview.height()), (40, 30));
    }

    #[test]
    fn the_name_does_not_matter_only_the_content() {
        let dir = tempfile::tempdir().unwrap();
        // Storage devices keep files under their ids, without names.
        let path = saved(
            dir.path(),
            "2b0c6f0e-1d1b-4f53-9a51-6f1a8c1b6e4d",
            &halves(100, 100),
            ImageFormat::Png,
        );
        assert!(make(&path).unwrap().is_some());
        let text = dir.path().join("notes.jpg");
        std::fs::write(&text, b"just some words, whatever the name says").unwrap();
        assert!(make(&text).unwrap().is_none());
    }

    #[test]
    fn damaged_pictures_have_no_preview() {
        let dir = tempfile::tempdir().unwrap();
        let path = saved(dir.path(), "photo.png", &halves(300, 300), ImageFormat::Png);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.truncate(bytes.len() / 3);
        std::fs::write(&path, &bytes).unwrap();
        assert!(make(&path).unwrap().is_none());
    }

    #[test]
    fn absurd_sizes_are_refused_without_decoding() {
        // A tiny file claiming to be 60000 x 60000 pixels (10 GB once decoded).
        let dir = tempfile::tempdir().unwrap();
        let path = saved(dir.path(), "bomb.png", &halves(10, 10), ImageFormat::Png);
        let mut bytes = std::fs::read(&path).unwrap();
        // IHDR width and height are bytes 16..24; patch them and fix the CRC.
        bytes[16..20].copy_from_slice(&60_000u32.to_be_bytes());
        bytes[20..24].copy_from_slice(&60_000u32.to_be_bytes());
        let crc = crc32(&bytes[12..29]);
        bytes[29..33].copy_from_slice(&crc.to_be_bytes());
        std::fs::write(&path, &bytes).unwrap();
        assert!(make(&path).unwrap().is_none());
    }

    #[test]
    fn sideways_photos_are_turned_upright() {
        // A 300 x 200 JPEG whose EXIF says "rotate 90° clockwise to view" (orientation 6),
        // as phones save portrait photos.
        let dir = tempfile::tempdir().unwrap();
        let path = saved(
            dir.path(),
            "portrait.jpg",
            &DynamicImage::ImageRgb8(halves(300, 200).to_rgb8()),
            ImageFormat::Jpeg,
        );
        let jpeg = std::fs::read(&path).unwrap();
        let mut with_exif = jpeg[..2].to_vec(); // SOI
        with_exif.extend_from_slice(&exif_orientation(6));
        with_exif.extend_from_slice(&jpeg[2..]);
        std::fs::write(&path, &with_exif).unwrap();
        let preview = decode(&make(&path).unwrap().unwrap());
        assert_eq!((preview.width(), preview.height()), (200, 300));
        // Red was on the left; turned clockwise it is at the top.
        let top = preview.get_pixel(100, 20).0;
        let bottom = preview.get_pixel(100, 280).0;
        assert!(top[0] > 200 && top[2] < 60, "top is red: {top:?}");
        assert!(bottom[2] > 200 && bottom[0] < 60, "bottom is blue: {bottom:?}");
    }

    #[test]
    fn transparency_becomes_white() {
        let dir = tempfile::tempdir().unwrap();
        let clear = DynamicImage::ImageRgba8(RgbaImage::from_pixel(20, 20, Rgba([0, 0, 0, 0])));
        let path = saved(dir.path(), "clear.png", &clear, ImageFormat::Png);
        let preview = decode(&make(&path).unwrap().unwrap());
        assert!(preview.get_pixel(10, 10).0[..3].iter().all(|&c| c > 245));
    }

    /// An EXIF APP1 segment holding just an orientation tag.
    fn exif_orientation(value: u16) -> Vec<u8> {
        let mut tiff = b"MM\0\x2a\0\0\0\x08".to_vec(); // big-endian TIFF header, IFD at 8
        tiff.extend_from_slice(&1u16.to_be_bytes()); // one entry
        tiff.extend_from_slice(&0x0112u16.to_be_bytes()); // Orientation
        tiff.extend_from_slice(&3u16.to_be_bytes()); // SHORT
        tiff.extend_from_slice(&1u32.to_be_bytes()); // count
        tiff.extend_from_slice(&value.to_be_bytes());
        tiff.extend_from_slice(&[0, 0]); // padding
        tiff.extend_from_slice(&0u32.to_be_bytes()); // no next IFD
        let mut segment = vec![0xFF, 0xE1];
        let body_len = 2 + 6 + tiff.len();
        segment.extend_from_slice(&(body_len as u16).to_be_bytes());
        segment.extend_from_slice(b"Exif\0\0");
        segment.extend_from_slice(&tiff);
        segment
    }

    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &byte in data {
            crc ^= byte as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }
}
