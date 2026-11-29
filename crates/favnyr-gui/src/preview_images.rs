//! Thumbnail eligibility and UI conversion shared by file views.

use favnyr_core::{
    fs::FileKind,
    thumbnail::{self, Thumbnail},
};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

pub(crate) fn reserves_preview_space(kind: i32, ext: &str) -> bool {
    match thumbnail_kind_for_row(kind, ext) {
        Some((FileKind::Image, svg)) => svg || thumbnail::is_image_preview_extension(ext),
        Some(_) => true,
        None => false,
    }
}

/// Builds a `slint::Image` from a decoded thumbnail (RGBA8).
pub(crate) fn image_from_thumb(t: &Thumbnail) -> Image {
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(t.width, t.height);
    buf.make_mut_bytes().copy_from_slice(&t.rgba);
    Image::from_rgba8(buf)
}

/// Candidates include image formats that an optional native provider may handle.
/// Eligibility does not reserve space until a reader is known or a preview exists.
pub(crate) fn thumbnail_kind_for_row(kind: i32, ext: &str) -> Option<(FileKind, bool)> {
    let svg = kind == 6 && ext.eq_ignore_ascii_case("svg");
    let file_kind = match kind {
        4 if ext.eq_ignore_ascii_case("mp3") || ext.eq_ignore_ascii_case("flac") => FileKind::Audio,
        6 => FileKind::Image,
        7 => FileKind::Video,
        5 if ext.eq_ignore_ascii_case("pdf") => FileKind::Document,
        1 if thumbnail::is_model_preview_extension(ext) => FileKind::File,
        _ => return None,
    };
    Some((file_kind, svg))
}
