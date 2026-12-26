//! The preview: which picture it shows and where the UI reserved its rectangle.
//!
//! The picture is drawn by the media backend into a native view (`media/obs/display.rs`); what is
//! here is the part every build has, and the one definition of where a preview's pixels are.

use serde::{Deserialize, Serialize};
use specta::Type;

use crate::SourceId;

/// Which picture a preview shows. The UI reserves a rectangle per preview and the media backend
/// draws into a native view placed there; at most one preview of each kind exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub enum PreviewKind {
    /// What the outputs get on the horizontal canvas: the programme, transitions included.
    Program,
    /// The scene being edited, on the horizontal canvas: studio mode's preview scene, and
    /// without studio mode the scene on air.
    Horizontal,
    /// The scene being edited, on the vertical canvas. Empty while that canvas is off.
    Vertical,
    /// One source with its filters, whole and in the middle of the view, on black, whether or
    /// not a scene shows it. The view has any shape; the picture has the view's pixels. The
    /// source runs for as long as such a preview, or a picture that is drawn, shows it.
    Source(SourceId),
}

/// Where the UI reserved a preview: the box that stands for the whole canvas, in CSS pixels
/// from the top-left corner of the viewport (`getBoundingClientRect`), and the device pixel
/// ratio it was measured at.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub struct PreviewRect {
    #[specta(type = specta_typescript::Number)]
    pub x: f64,
    #[specta(type = specta_typescript::Number)]
    pub y: f64,
    #[specta(type = specta_typescript::Number)]
    pub width: f64,
    #[specta(type = specta_typescript::Number)]
    pub height: f64,
    /// Device pixels per CSS pixel: `window.devicePixelRatio`.
    #[specta(type = specta_typescript::Number)]
    pub scale: f64,
}

/// A rectangle on the device pixel grid, from the top-left corner of the window content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// No preview is larger than this in either direction: the largest texture a GPU of the
/// supported machines takes.
const MAX_PIXELS: f64 = 16384.0;

impl PreviewRect {
    /// The rectangle on the device pixel grid. Each edge goes to the nearest device pixel by
    /// itself, which is where the WebView paints the edges of the element, so the picture and
    /// the HTML drawn over it (the selection box) meet to the pixel.
    ///
    /// `None` when there is nothing to show: an empty rectangle, or numbers that are no
    /// rectangle on a screen.
    pub fn to_pixels(self) -> Option<PixelRect> {
        let edge = |css: f64| (css * self.scale).round();
        let (left, top) = (edge(self.x), edge(self.y));
        let (right, bottom) = (edge(self.x + self.width), edge(self.y + self.height));
        let (width, height) = (right - left, bottom - top);
        let on_screen = |pixel: f64| pixel.abs() <= f64::from(i32::MAX);
        let shown = self.scale > 0.0
            && on_screen(left)
            && on_screen(top)
            && (1.0..=MAX_PIXELS).contains(&width)
            && (1.0..=MAX_PIXELS).contains(&height);
        // The casts are exact: whole numbers inside the ranges just checked. NaN fails them.
        shown.then_some(PixelRect {
            x: left as i32,
            y: top as i32,
            width: width as u32,
            height: height as u32,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f64, y: f64, width: f64, height: f64, scale: f64) -> PreviewRect {
        PreviewRect {
            x,
            y,
            width,
            height,
            scale,
        }
    }

    fn pixels(x: i32, y: i32, width: u32, height: u32) -> Option<PixelRect> {
        Some(PixelRect {
            x,
            y,
            width,
            height,
        })
    }

    #[test]
    fn a_rectangle_on_whole_pixels_is_scaled_and_nothing_else() {
        assert_eq!(
            rect(88.0, 68.0, 960.0, 540.0, 1.0).to_pixels(),
            pixels(88, 68, 960, 540)
        );
        assert_eq!(
            rect(88.0, 68.0, 960.0, 540.0, 2.0).to_pixels(),
            pixels(176, 136, 1920, 1080)
        );
        assert_eq!(
            rect(88.0, 68.0, 960.0, 540.0, 1.5).to_pixels(),
            pixels(132, 102, 1440, 810)
        );
    }

    #[test]
    fn each_edge_goes_to_the_nearest_device_pixel() {
        // The right edge is at 88.3 + 959.6 = 1047.9: pixel 1048, so the width is 960, not 959.6
        // rounded by itself and then put at 88.
        assert_eq!(
            rect(88.3, 68.7, 959.6, 539.775, 1.0).to_pixels(),
            pixels(88, 69, 960, 539)
        );
        // On a 2x screen the grid is half a CSS pixel.
        assert_eq!(
            rect(88.3, 68.7, 959.6, 539.775, 2.0).to_pixels(),
            pixels(177, 137, 1919, 1080)
        );
    }

    #[test]
    fn neighbours_that_share_an_edge_share_a_pixel() {
        // Studio mode: two previews side by side. Where one ends the next starts.
        let left = rect(88.25, 100.0, 400.4, 225.2, 2.0).to_pixels().unwrap();
        let right = rect(88.25 + 400.4, 100.0, 400.4, 225.2, 2.0)
            .to_pixels()
            .unwrap();
        assert_eq!(left.x + left.width as i32, right.x);
    }

    #[test]
    fn a_rectangle_scrolled_out_of_the_window_keeps_its_size() {
        assert_eq!(
            rect(88.0, -300.0, 960.0, 540.0, 2.0).to_pixels(),
            pixels(176, -600, 1920, 1080)
        );
    }

    #[test]
    fn nothing_is_shown_for_what_is_no_rectangle() {
        for nothing in [
            rect(0.0, 0.0, 0.0, 540.0, 2.0),
            rect(0.0, 0.0, 960.0, 0.2, 2.0),
            rect(0.0, 0.0, -960.0, 540.0, 2.0),
            rect(0.0, 0.0, 960.0, 540.0, 0.0),
            rect(0.0, 0.0, 960.0, 540.0, -2.0),
            rect(f64::NAN, 0.0, 960.0, 540.0, 2.0),
            rect(0.0, 0.0, f64::INFINITY, 540.0, 2.0),
            rect(0.0, 0.0, 960.0, 540.0, f64::NAN),
            rect(1e12, 0.0, 960.0, 540.0, 2.0),
            rect(0.0, 0.0, 20000.0, 540.0, 1.0),
        ] {
            assert_eq!(nothing.to_pixels(), None, "{nothing:?}");
        }
    }
}
