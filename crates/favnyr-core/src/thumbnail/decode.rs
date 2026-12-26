//! Shared bounded image decoding and RGBA thumbnail resizing.

use super::Thumbnail;
use image::metadata::Orientation;

/// Most pixels an image may declare before its thumbnail is refused.
///
/// A crafted file can announce enormous dimensions in a few hundred bytes; the
/// decoder would then try to materialise them. This is checked against the
/// HEADER, so such a file costs nothing beyond the header read. The crate's own
/// allocation ceiling is documented as non-strict , some decoders ignore it ,
/// which is why the real bound is enforced here rather than delegated.
///
/// Eighty megapixels sits well above the largest consumer sensor of the day
/// (61 Mpx) and above most scans, and caps one decode near 320 MB. Above it the
/// entry falls back to its type icon, exactly as a format the crate cannot
/// decode already does. The thumbnail workers run in parallel, so the figure is
/// paid several times over , that is what makes the ceiling worth having.
const MAX_DECODE_PIXELS: u64 = 80_000_000;

/// Allocation ceiling handed to the decoder, aligned with the pixel budget
/// above (80 Mpx in RGBA8 needs ~320 MB, plus room for the decoder's own
/// scratch). Best-effort by design, hence the strict check beside it.
const MAX_DECODE_ALLOC: u64 = 384 * 1024 * 1024;
/// Adds the readers that do not ship inside `image` to its own registry, once
/// per process.
///
/// JPEG XL arrives this way: registering it teaches the ordinary reader path
/// both its extension and its two signatures, bare codestream and container.
/// Every decode then goes through the same funnel as any other format and
/// inherits the ceilings below, which is why no format-specific branch exists
/// for it. HEIC, HEIF and AVIF arrive the same way.
///
/// Called before any format detection, since that is what the signatures are
/// for. Registration is idempotent and the call is nearly free once done.
pub(super) fn ensure_readers() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        jxl_image_rs_integration::register_image_decoding_hook();
        // The thumbnail workers already run in parallel, so each decode keeps to one thread.
        heifer::image_crate::register_image_decoder_hooks_with_options(
            heifer::Options::new().with_max_threads(1),
        );
    });
}

/// Limits handed to every decoder reading untrusted bytes.
pub(super) fn decode_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    limits
}

/// Decodes what `reader` holds, refusing anything past [`MAX_DECODE_PIXELS`].
///
/// The dimensions come from the header, so an oversized image is turned away
/// before a single pixel is allocated for it.
pub(super) fn from_reader<R: std::io::BufRead + std::io::Seek>(
    reader: image::ImageReader<R>,
    max_px: u32,
) -> Option<Thumbnail> {
    from_reader_bounded(reader, max_px, MAX_DECODE_PIXELS)
}

fn from_reader_bounded<R: std::io::BufRead + std::io::Seek>(
    mut reader: image::ImageReader<R>,
    max_px: u32,
    max_pixels: u64,
) -> Option<Thumbnail> {
    use image::ImageDecoder;
    reader.limits(decode_limits());
    let mut decoder = reader.into_decoder().ok()?;
    let (width, height) = decoder.dimensions();
    if u64::from(width) * u64::from(height) > max_pixels {
        return None;
    }
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    Some(downscale_oriented(
        image::DynamicImage::from_decoder(decoder).ok()?,
        max_px,
        orientation,
    ))
}

/// Display dimensions include mirrored quarter-turn orientations as well.
pub(super) fn oriented_dimensions(
    (width, height): (u32, u32),
    orientation: Orientation,
) -> (u32, u32) {
    match orientation {
        Orientation::Rotate90
        | Orientation::Rotate270
        | Orientation::Rotate90FlipH
        | Orientation::Rotate270FlipH => (height, width),
        _ => (width, height),
    }
}

/// Decodes ENCODED image bytes (PNG/BMP/JPEG…) into a thumbnail bounded to
/// `max_px`. Used for renders produced outside `image` , e.g. a PDF page rendered
/// by the WinRT API on Windows (cf. `favnyr-gui/src/winthumb.rs`).
pub fn from_encoded(bytes: &[u8], max_px: u32) -> Option<Thumbnail> {
    from_encoded_bounded(bytes, max_px, MAX_DECODE_PIXELS)
}

pub(super) fn from_encoded_bounded(
    bytes: &[u8],
    max_px: u32,
    max_pixels: u64,
) -> Option<Thumbnail> {
    ensure_readers();
    let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    from_reader_bounded(reader, max_px, max_pixels)
}

/// Shrinks `img` to fit within `max_px × max_px` (aspect preserved) and produces
/// RGBA8. `DynamicImage::thumbnail` is fast (suited to generating many
/// thumbnails).
pub(super) fn downscale(img: image::DynamicImage, max_px: u32) -> Thumbnail {
    downscale_oriented(img, max_px, Orientation::NoTransforms)
}

fn downscale_oriented(
    img: image::DynamicImage,
    max_px: u32,
    orientation: Orientation,
) -> Thumbnail {
    // A square bound is invariant under rotation. Transform the reduced image
    // to avoid allocating a second full-resolution camera image for quarter turns.
    let mut small = img.thumbnail(max_px, max_px);
    small.apply_orientation(orientation);
    let small = small.to_rgba8();
    Thumbnail {
        width: small.width(),
        height: small.height(),
        rgba: small.into_raw(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xde, 0x00, 0x00, 0x00, 0x0c, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x60,
        0x60, 0x60, 0x00, 0x00, 0x00, 0x04, 0x00, 0x01, 0xf6, 0x17, 0x38, 0x55, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];
    const OVERSIZED_PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0xea, 0x60, 0x00, 0x00, 0xea, 0x60, 0x08, 0x02, 0x00, 0x00, 0x00, 0x0f,
        0xb0, 0xe2, 0x15, 0x00, 0x00, 0x00, 0x0c, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x60,
        0x60, 0x60, 0x00, 0x00, 0x00, 0x04, 0x00, 0x01, 0xf6, 0x17, 0x38, 0x55, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];

    /// A four by two image, lossless, as a bare JPEG XL codestream: it opens
    /// on the two signature bytes rather than on a container, so decoding it
    /// proves the registered signature is consulted and not just the file
    /// extension.
    const TINY_JXL: &[u8] = &[
        0xff, 0x0a, 0x08, 0x70, 0x10, 0x09, 0x08, 0x02, 0x01, 0x00, 0x9c, 0x02, 0x4b, 0x18, 0x9b,
        0x9c, 0x71, 0x84, 0x03, 0x38, 0x80, 0x03, 0x38, 0x20, 0x4a, 0xc0, 0x39, 0x05, 0x01, 0x00,
        0x20, 0x44, 0x80, 0x08, 0x10, 0x01, 0x22, 0x40, 0xe4, 0xff, 0x91, 0x7b, 0xfa, 0x1e, 0x5a,
        0x67, 0x57, 0x55, 0x55, 0x55, 0x25, 0x49, 0x92, 0x10, 0x50, 0x77, 0x77, 0x77, 0x77, 0x77,
        0xff, 0xff, 0xff, 0xbf, 0x55, 0x6f, 0x66, 0x66, 0x66, 0x06, 0xfe, 0xdf, 0xbf, 0xe7, 0xbf,
        0x87, 0xc6, 0x9c, 0x73, 0xae, 0xb5, 0xcf, 0xbd, 0x49, 0x92, 0x24, 0x04, 0x54, 0x55, 0x55,
        0x55, 0x55, 0x55, 0xff, 0xff, 0xff, 0xcf, 0xbd, 0xaf, 0xbb, 0xbb, 0xbb, 0x1b, 0xfe, 0xdf,
        0xbf, 0xe7, 0xbf, 0x87, 0xc6, 0x9c, 0x73, 0xae, 0xb5, 0xcf, 0xbd, 0x49, 0x92, 0x24, 0x04,
        0x54, 0x55, 0x55, 0x55, 0x55, 0x55, 0xff, 0xff, 0xff, 0xcf, 0xbd, 0xaf, 0xbb, 0xbb, 0xbb,
        0x1b, 0xfe, 0xdf, 0xbf, 0xe7, 0xbf, 0x87, 0xc6, 0x9c, 0x73, 0xae, 0xb5, 0xcf, 0xbd, 0x49,
        0x92, 0x24, 0x04, 0x54, 0x55, 0x55, 0x55, 0x55, 0x55, 0xff, 0xff, 0xff, 0xcf, 0xbd, 0xaf,
        0xbb, 0xbb, 0xbb, 0xfb, 0x02, 0x21, 0x00, 0x78, 0xe8, 0x7b, 0xe4, 0x63, 0x00, 0x00,
    ];

    #[test]
    fn an_ordinary_image_still_decodes() {
        assert!(from_encoded(TINY_PNG, 256).is_some());
    }

    #[test]
    fn a_reader_added_to_the_registry_serves_the_ordinary_decode_path() {
        // Bounded to the image's own larger side, so the assertion reads the
        // decoded dimensions rather than the result of a rescale.
        let thumb = from_encoded(TINY_JXL, 4).expect("registered reader decodes");
        assert_eq!((thumb.width, thumb.height), (4, 2));
        // The pixel ceiling is checked on this reader as on any other: it is
        // read from the header the decoder reports, not delegated to the
        // decoder's own idea of a reasonable size.
        assert!(from_encoded_bounded(TINY_JXL, 4, 1).is_none());
        // The same registration is what makes the format previewable, so the
        // extension list and the decoder cannot drift apart.
        assert!(super::super::images::is_image_preview_extension("jxl"));
        assert!(super::super::images::is_image_preview_extension("JXL"));
    }

    #[test]
    fn an_image_declaring_absurd_dimensions_is_refused() {
        // Sixty-nine bytes announcing 3.6 gigapixels. The refusal comes from
        // the header, so nothing is ever allocated for it , which is the whole
        // point: a decompression bomb costs the reader, not the memory.
        assert_eq!(OVERSIZED_PNG.len(), TINY_PNG.len());
        assert!(from_encoded(OVERSIZED_PNG, 256).is_none());
    }
}
