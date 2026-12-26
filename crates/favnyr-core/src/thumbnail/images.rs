//! Raster image previews and inexpensive header metadata.

use std::path::Path;

use super::Thumbnail;
use super::affinity::{from_affinity_thumbnail, is_affinity_extension};
use super::decode::{decode_limits, ensure_readers, from_reader, oriented_dimensions};
use super::psd::from_psd_thumbnail;

/// Whether an extension has an in-process raster preview reader. This only
/// inspects compiled capabilities; it never opens the file or probes the OS.
///
/// Both reader registries are asked, so the answer stays derived from what was
/// built rather than from a list kept by hand: the formats the imaging crate
/// carries itself, and those registered into it by a separate decoder. An
/// extension served only by an external tool is absent from both, and belongs
/// in neither: the tool may not be installed.
pub fn is_image_preview_extension(extension: &str) -> bool {
    if extension.eq_ignore_ascii_case("psd") || is_affinity_extension(extension) {
        return true;
    }
    if image::ImageFormat::from_extension(extension).is_some_and(|format| format.reading_enabled())
    {
        return true;
    }
    // Registered readers are keyed by the exact extension they were added
    // under, all lowercase, while a listing hands over whatever case the file
    // name carries.
    ensure_readers();
    image::hooks::decoding_hook_registered(std::ffi::OsStr::new(&extension.to_ascii_lowercase()))
}

/// Metadata of an image read from the HEADER only (no pixel decoding):
/// `(width, height, color bits per pixel, alpha present)`. When an
/// alpha channel exists, its depth is subtracted from the third element: an
/// RGBA8 image therefore returns `(width, height, 24, true)`. `None` if the
/// format isn't handled by `image` or the file is unreadable. Fast
/// (a few KB read) → suited to filling columns on the fly.
pub fn image_meta(path: &Path) -> Option<(u32, u32, u16, bool)> {
    use image::ImageDecoder;
    ensure_readers();
    let mut reader = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?;
    // Building a decoder already parses header tables, which a crafted file can
    // declare enormous, so the same ceiling as a full decode applies here even
    // though no pixel is read. A decoder that weighs its own output against
    // that ceiling then reports nothing for an image too large to decode,
    // which is what its thumbnail does as well.
    reader.limits(decode_limits());
    let mut decoder = reader.into_decoder().ok()?;
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let (w, h) = oriented_dimensions(decoder.dimensions(), orientation);
    let color = decoder.color_type();
    let has_alpha = color.has_alpha();
    let total_bits = color.bits_per_pixel();
    // The ColorType variants exposed by `image` have channels of equal depth
    // (RGBA8, RGBA16, RGBA32F, LA8, LA16). Removing one channel therefore gives
    // the correct color depth, without counting alpha twice in the display.
    let color_bits = if has_alpha {
        total_bits - total_bits / u16::from(color.channel_count())
    } else {
        total_bits
    };
    Some((w, h, color_bits, has_alpha))
}

/// Thumbnail of an image file, decoded in process. `None` when no reader
/// handles it, which leaves the entry its icon.
pub fn from_image(path: &Path, max_px: u32) -> Option<Thumbnail> {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default();
    if extension.eq_ignore_ascii_case("psd") {
        return from_psd_thumbnail(path, max_px);
    }
    if is_affinity_extension(extension) {
        return from_affinity_thumbnail(path, max_px);
    }

    ensure_readers();
    let reader = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?;
    from_reader(reader, max_px)
}

#[cfg(test)]
mod tests {
    use super::super::test_support::tempdir;
    use super::*;

    #[test]
    fn preview_extensions_follow_compiled_readers_and_embedded_previews() {
        for extension in [
            "png", "JPG", "jpeg", "gif", "webp", "bmp", "tiff", "tga", "hdr", "ico", "PSD", "af",
            "afphoto", "afdesign", "afpub", "jxl", "heic", "HEIF", "avif",
        ] {
            assert!(is_image_preview_extension(extension), "{extension}");
        }
        // Each of these is classified as an image elsewhere and still has no
        // in-process reader, which is what this predicate reports. They are
        // readers deliberately left out of the build, for reasons the manifest
        // records next to the feature list.
        for extension in [
            "xcf", "dds", "exr", "qoi", "pnm", "ppm", "pgm", "pbm", "pam", "raw", "svg", "txt", "",
        ] {
            assert!(!is_image_preview_extension(extension), "{extension}");
        }
        // AVIF is the one format of the crate that a registered reader serves.
        for format in image::ImageFormat::all().filter(|f| *f != image::ImageFormat::Avif) {
            for extension in format.extensions_str() {
                assert_eq!(
                    is_image_preview_extension(extension),
                    format.reading_enabled(),
                    "{extension}"
                );
            }
        }
    }

    #[test]
    fn exif_orientations_agree_for_pixels_metadata_and_encoded_previews() {
        use super::super::{from_encoded, test_support::oriented_image};
        let dir = tempdir();
        // Pixel indices for all eight EXIF transforms, independently specified.
        let orders = [
            [0, 1, 2, 3, 4, 5],
            [2, 1, 0, 5, 4, 3],
            [5, 4, 3, 2, 1, 0],
            [3, 4, 5, 0, 1, 2],
            [0, 3, 1, 4, 2, 5],
            [3, 0, 4, 1, 5, 2],
            [5, 2, 4, 1, 3, 0],
            [2, 5, 1, 4, 0, 3],
        ];
        for format in [image::ImageFormat::Png, image::ImageFormat::Jpeg] {
            let baseline = from_encoded(&oriented_image(format, 1), 3).unwrap();
            for orientation in 1..=8 {
                let bytes = oriented_image(format, orientation);
                let path = dir.join("my_file.bin");
                std::fs::write(&path, &bytes).unwrap();
                let expected_dimensions = if orientation >= 5 { (2, 3) } else { (3, 2) };
                let meta = image_meta(&path).unwrap();
                assert_eq!(
                    (meta.0, meta.1),
                    expected_dimensions,
                    "{format:?} {orientation}"
                );
                let thumb = from_image(&path, 3).unwrap();
                assert_eq!((thumb.width, thumb.height), expected_dimensions);
                let expected: Vec<u8> = orders[usize::from(orientation - 1)]
                    .iter()
                    .flat_map(|index| baseline.rgba[index * 4..index * 4 + 4].iter().copied())
                    .collect();
                assert_eq!(thumb.rgba, expected, "{format:?} {orientation}");
                assert_eq!(from_encoded(&bytes, 3).unwrap(), thumb);
                let reduced = from_encoded(&bytes, 2).unwrap();
                assert_eq!(
                    (reduced.width, reduced.height),
                    if orientation >= 5 { (1, 2) } else { (2, 1) }
                );
                assert_eq!(std::fs::read(&path).unwrap(), bytes);
            }
            for orientation in [0, 9, 255] {
                assert_eq!(
                    from_encoded(&oriented_image(format, orientation), 3).unwrap(),
                    baseline
                );
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn image_thumbnail_preserves_aspect_and_bounds() {
        let dir = tempdir();
        let path = dir.join("red.png");
        // 100×50 opaque red, encoded as PNG via `image`.
        let buf = image::RgbaImage::from_pixel(100, 50, image::Rgba([255, 0, 0, 255]));
        buf.save(&path).unwrap();

        let thumb = from_image(&path, 32).expect("decode");
        // 2:1 aspect preserved, bounded to 32 → 32×16.
        assert!(thumb.width <= 32 && thumb.height <= 32);
        assert_eq!(thumb.width, 32);
        assert_eq!(thumb.height, 16);
        assert_eq!(thumb.rgba.len() as u32, thumb.width * thumb.height * 4);
        // Red pixel preserved.
        assert_eq!(&thumb.rgba[0..4], &[255, 0, 0, 255]);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn image_meta_reads_dimensions_and_depth() {
        let dir = tempdir();
        let path = dir.join("rgba.png");
        // 64×32 RGBA8: 24 color bits + one separate alpha channel.
        image::RgbaImage::from_pixel(64, 32, image::Rgba([1, 2, 3, 4]))
            .save(&path)
            .unwrap();
        let (w, h, bits, alpha) = image_meta(&path).expect("metadata readable");
        assert_eq!((w, h), (64, 32));
        assert_eq!(bits, 24);
        assert!(alpha);
        // A non-image file → None.
        let txt = dir.join("x.txt");
        std::fs::write(&txt, b"nope").unwrap();
        assert!(image_meta(&txt).is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// The files hold a 128x64 image, red on the left and blue on the right, to
    /// be shown turned a quarter clockwise. Phones write that rotation in the
    /// container and in the EXIF data: applying both would turn it twice.
    #[test]
    fn heic_and_avif_are_read_in_process_and_turned_once() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/thumbnail/testdata");
        for name in ["rotated.heic", "rotated.avif"] {
            let path = dir.join(name);
            assert_eq!(image_meta(&path), Some((64, 128, 24, false)), "{name}");
            let thumb = from_image(&path, 128).expect(name);
            assert_eq!((thumb.width, thumb.height), (64, 128), "{name}");
            let pixel = |y: usize| &thumb.rgba[(y * 64 + 32) * 4..][..3];
            assert!(pixel(16)[0] > 200 && pixel(16)[2] < 50, "{name}");
            assert!(pixel(112)[2] > 200 && pixel(112)[0] < 50, "{name}");
        }
    }

    #[test]
    fn unsupported_path_returns_none() {
        let dir = tempdir();
        let path = dir.join("not-an-image.txt");
        std::fs::write(&path, b"hello").unwrap();
        assert!(from_image(&path, 32).is_none());
        std::fs::remove_dir_all(&dir).ok();
    }
}
