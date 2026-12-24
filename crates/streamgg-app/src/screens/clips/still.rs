//! Stills of a clip for the editor and the library cards: one picture made by the engine when
//! asked for, never a stream of frames (CLAUDE.md, Hard rules), and the reason in words when there is none.

use std::path::Path;
use std::sync::Arc;

use gpui::{App, AppContext as _, Image, ImageFormat, SharedString, Task};

use crate::components::error_text::error_text;
use crate::i18n::{t, t_args};
use crate::services::error::{EngineErrorCode, ServiceError};
use crate::services::library::{self, MediaItem, Still};

/// The still of `item` at `at_nanos`, made on gpui's background threads: one decode of a
/// fraction of a second, which the test scheduler runs in step with the views.
pub fn load(
    item: MediaItem,
    at_nanos: i64,
    max_width: u32,
    cx: &App,
) -> Task<Result<Still, ServiceError>> {
    cx.background_spawn(async move { library::still(&item, at_nanos, max_width) })
}

/// The still as an image gpui draws: a binary PPM, which gpui decodes without another
/// dependency. Video is opaque, so the alpha is dropped.
pub fn image(still: &Still) -> Arc<Image> {
    let mut bytes = format!("P6\n{} {}\n255\n", still.width, still.height).into_bytes();
    bytes.reserve(still.bgra.len() / 4 * 3);
    for [blue, green, red, _] in still.bgra.as_chunks::<4>().0 {
        bytes.extend_from_slice(&[*red, *green, *blue]);
    }
    Arc::new(Image::from_bytes(ImageFormat::Pnm, bytes))
}

/// Why `item` has no still, and what to do about it.
pub fn reason(cx: &App, item: &MediaItem, error: &ServiceError) -> SharedString {
    if !Path::new(&item.path).is_file() {
        return t_args(
            cx,
            "clips.editor.previewError.missing",
            &[("path", &item.path)],
        );
    }
    match error {
        ServiceError::Engine {
            code: EngineErrorCode::InvalidRequest,
            ..
        } => t(cx, "clips.editor.previewError.noVideo"),
        ServiceError::Engine { .. } => t(cx, "clips.editor.previewError.failed"),
        other => error_text(cx, other).into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_still_becomes_an_rgb_ppm() {
        let still = Still {
            width: 2,
            height: 1,
            // BGRA: red, then blue.
            bgra: vec![0, 0, 255, 255, 255, 0, 0, 255],
            duration_nanos: None,
        };
        let image = image(&still);
        assert_eq!(image.format(), ImageFormat::Pnm);
        assert_eq!(image.bytes(), b"P6\n2 1\n255\n\xff\x00\x00\x00\x00\xff");
    }
}
