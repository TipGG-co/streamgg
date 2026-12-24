//! A text source: laid out by DirectWrite and drawn by Direct2D into a picture as large as the
//! text needs, once per change of its settings.
//!
//! It is drawn in system memory (Direct2D's software target on a WIC bitmap) and uploaded like
//! an image. A text changes when someone types, not sixty times a second, and drawing on the
//! shared graphics device from another thread would put Direct2D's state changes between the
//! compositor's.
//!
//! A text read from a file ([`FileText`]) is drawn again on the file's own thread whenever its text
//! changes; the render thread only picks up the new picture.
//!
//! shortcut: no gradient, vertical text, fixed extents with wrapping or chat-log mode; a source
//! that sets them shows plain text. Add them when the text properties of the UI get them.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};

use serde_json::Value;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT, D2D1_FACTORY_TYPE_SINGLE_THREADED,
    D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_SOFTWARE,
    D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1CreateFactory, ID2D1Factory,
};
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_ITALIC,
    DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_WEIGHT_NORMAL,
    DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING,
    DWRITE_TEXT_METRICS, DWRITE_TEXT_RANGE, DWRITE_WORD_WRAPPING_NO_WRAP, DWriteCreateFactory,
    IDWriteFactory,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Imaging::{GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnLoad};
use windows::core::{HSTRING, w};

use super::capture::Frame;
use super::image::{self, LONGEST_SIDE, Pixels};
use crate::Settings;
use crate::media::MediaError;
use crate::media::text_file;
use crate::media::text_look::{Look, color};

/// The source type of the scene collection format shown here.
pub(super) const TEXT: &str = "text_gdiplus";

/// The bits of `font.flags`.
const BOLD: u64 = 1;
const ITALIC: u64 = 2;
const UNDERLINE: u64 = 4;
const STRIKEOUT: u64 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Align {
    Left,
    Center,
    Right,
}

/// What a text source's settings say to draw.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Text {
    text: String,
    face: String,
    /// The font's size in canvas pixels: a point of the settings is a pixel of the canvas, as
    /// on a display of 72 dots per inch. A canvas has no inches to measure real points by.
    size: f32,
    bold: bool,
    italic: bool,
    underline: bool,
    strikeout: bool,
    /// Straight red, green, blue and alpha in 0..=1.
    color: [f32; 4],
    background: [f32; 4],
    align: Align,
    /// The file the text is read from instead of `text`, when it is.
    pub(super) file: Option<PathBuf>,
    look: Look,
}

impl Text {
    /// Reads a text source's settings; `None` when there is no text to show, and no file to
    /// read one from.
    pub(super) fn read(settings: &Settings) -> Option<Self> {
        let file = text_file::path(settings, "read_from_file", "file");
        let text = settings.get("text").and_then(Value::as_str);
        let text = text.unwrap_or_default();
        if text.is_empty() && file.is_none() {
            return None;
        }
        let number = |key: &str| settings.get(key).and_then(Value::as_f64);
        let whole = |key: &str| settings.get(key).and_then(Value::as_u64);
        let font = settings.get("font");
        let of_font = |key: &str| font.and_then(|font| font.get(key));
        let flags = of_font("flags").and_then(Value::as_u64).unwrap_or(0);
        let face = of_font("face").and_then(Value::as_str);
        let size = of_font("size").and_then(Value::as_f64).unwrap_or(36.0);
        let size = size.clamp(1.0, 4096.0) as f32;
        Some(Self {
            text: text.to_owned(),
            face: face
                .filter(|face| !face.is_empty())
                .unwrap_or("Arial")
                .into(),
            size,
            bold: flags & BOLD != 0,
            italic: flags & ITALIC != 0,
            underline: flags & UNDERLINE != 0,
            strikeout: flags & STRIKEOUT != 0,
            color: color(
                whole("color").unwrap_or(0xFF_FFFF),
                number("opacity").unwrap_or(100.0),
            ),
            background: color(
                whole("bk_color").unwrap_or(0),
                number("bk_opacity").unwrap_or(0.0),
            ),
            align: match settings.get("align").and_then(Value::as_str) {
                Some("center") => Align::Center,
                Some("right") => Align::Right,
                _ => Align::Left,
            },
            file,
            // GDI+'s outline is white unless the settings say otherwise.
            look: Look::read(settings, size, 0xFF_FFFF),
        })
    }

    /// The text the settings hold: empty when a file says it.
    pub(super) fn typed(&self) -> &str {
        &self.text
    }

    /// Draws `shown` into a picture just large enough for it, its outline and its shadow.
    pub(super) fn draw(&self, shown: &str) -> Result<Pixels, MediaError> {
        let text = |call: &'static str| {
            move |error: windows::core::Error| MediaError::Capture(format!("{call}: {error}"))
        };
        let units: Vec<u16> = shown.encode_utf16().collect();
        let whole = DWRITE_TEXT_RANGE {
            startPosition: 0,
            length: units.len() as u32,
        };
        let limit = LONGEST_SIDE as f32;
        let d2d = |[r, g, b, a]: [f32; 4]| D2D1_COLOR_F { r, g, b, a };
        // SAFETY: plain calls into DirectWrite, Direct2D and WIC with live locals; the text is
        // handed over with its length.
        unsafe {
            let dwrite: IDWriteFactory =
                DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).map_err(text("DirectWrite"))?;
            // A face the machine does not have is replaced by the system's default font.
            let format = dwrite
                .CreateTextFormat(
                    &HSTRING::from(self.face.as_str()),
                    None,
                    if self.bold {
                        DWRITE_FONT_WEIGHT_BOLD
                    } else {
                        DWRITE_FONT_WEIGHT_NORMAL
                    },
                    if self.italic {
                        DWRITE_FONT_STYLE_ITALIC
                    } else {
                        DWRITE_FONT_STYLE_NORMAL
                    },
                    DWRITE_FONT_STRETCH_NORMAL,
                    self.size,
                    w!(""),
                )
                .map_err(text("CreateTextFormat"))?;
            // Lines break where the text says so, and nowhere else.
            format
                .SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)
                .map_err(text("SetWordWrapping"))?;
            let layout = dwrite
                .CreateTextLayout(&units, &format, limit, limit)
                .map_err(text("CreateTextLayout"))?;
            if self.underline {
                let _ = layout.SetUnderline(true, whole);
            }
            if self.strikeout {
                let _ = layout.SetStrikethrough(true, whole);
            }
            let mut metrics = DWRITE_TEXT_METRICS::default();
            layout
                .GetMetrics(&mut metrics)
                .map_err(text("GetMetrics"))?;
            // What does not fit a texture is cut off.
            let side = |length: f32| length.ceil().clamp(1.0, limit);
            let width = side(metrics.widthIncludingTrailingWhitespace);
            let height = side(metrics.height);
            // The lines are aligned within the longest one.
            layout.SetMaxWidth(width).map_err(text("SetMaxWidth"))?;
            let _ = layout.SetTextAlignment(match self.align {
                Align::Left => DWRITE_TEXT_ALIGNMENT_LEADING,
                Align::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
                Align::Right => DWRITE_TEXT_ALIGNMENT_TRAILING,
            });

            let imaging = image::imaging()?;
            let bitmap = imaging
                .CreateBitmap(
                    width as u32,
                    height as u32,
                    &GUID_WICPixelFormat32bppPBGRA,
                    WICBitmapCacheOnLoad,
                )
                .map_err(text("CreateBitmap"))?;
            let factory: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)
                .map_err(text("Direct2D"))?;
            let properties = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                // A unit of Direct2D is a pixel.
                dpiX: 96.0,
                dpiY: 96.0,
                ..Default::default()
            };
            let target = factory
                .CreateWicBitmapRenderTarget(&bitmap, &properties)
                .map_err(text("CreateWicBitmapRenderTarget"))?;
            let brush = target
                .CreateSolidColorBrush(&d2d(self.color), None)
                .map_err(text("CreateSolidColorBrush"))?;
            // Sub-pixel (ClearType) edges are wrong on anything but the background they were
            // drawn for.
            target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            target.BeginDraw();
            // The background goes under the outline and the shadow, after them.
            target.Clear(Some(&d2d([0.0; 4])));
            target.DrawTextLayout(
                // The top-left corner.
                Default::default(),
                &layout,
                &brush,
                D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
            );
            target.EndDraw(None, None).map_err(text("EndDraw"))?;
            drop(target);
            let mut pixels = surround(
                image::pixels(&imaging, &bitmap.into())?,
                self.look.margins(),
            );
            let size = (pixels.size.0 as usize, pixels.size.1 as usize);
            self.look
                .apply(&mut pixels.bgra, size.0 * 4, size, self.background);
            Ok(pixels)
        }
    }

    /// The text as a texture on `device`: `None` for no text, which shows nothing.
    pub(super) fn picture(
        &self,
        device: &ID3D11Device,
        shown: &str,
    ) -> Result<Option<Frame>, MediaError> {
        if shown.is_empty() {
            return Ok(None);
        }
        image::upload(device, &self.draw(shown)?).map(Some)
    }
}

/// `pixels` with transparent room around them, `before` (left and top) and `after` (right and
/// bottom) pixels wide, for an outline and a shadow.
fn surround(pixels: Pixels, (before, after): (u32, u32)) -> Pixels {
    if before + after == 0 {
        return pixels;
    }
    let (width, height) = pixels.size;
    let size = (width + before + after, height + before + after);
    let mut bgra = vec![0; size.0 as usize * size.1 as usize * 4];
    let row = width as usize * 4;
    for (y, line) in pixels.bgra.chunks_exact(row).enumerate() {
        let at = ((y + before as usize) * size.0 as usize + before as usize) * 4;
        bgra[at..at + row].copy_from_slice(line);
    }
    Pixels { size, bgra }
}

/// A text source that shows what a file says: a thread of its own looks at the file and draws
/// the text again when it changed ([`text_file::watch`]), and the render thread takes the newest
/// picture, with one look at a channel a frame.
pub(super) struct FileText {
    pictures: Receiver<Result<Option<Frame>, MediaError>>,
    frame: Option<Frame>,
    failure: Option<MediaError>,
    /// The file's thread ends once this is gone.
    _alive: Arc<()>,
}

impl FileText {
    pub(super) fn start(
        device: ID3D11Device,
        text: Text,
        file: PathBuf,
    ) -> Result<Self, MediaError> {
        let (drawn, pictures) = mpsc::channel();
        let alive = Arc::new(());
        let source = Arc::downgrade(&alive);
        let tick = move |shown: Option<String>| match shown {
            _ if source.strong_count() == 0 => false,
            Some(shown) => drawn.send(text.picture(&device, &shown)).is_ok(),
            None => true,
        };
        text_file::watch(file, tick)
            .map_err(|error| MediaError::Capture(format!("the text file's thread: {error}")))?;
        Ok(Self {
            pictures,
            frame: None,
            failure: None,
            _alive: alive,
        })
    }

    /// Takes the newest picture, if there is one.
    pub(super) fn advance(&mut self) {
        while let Ok(picture) = self.pictures.try_recv() {
            match picture {
                Ok(frame) => self.frame = frame,
                Err(error) => self.failure = Some(error),
            }
        }
    }

    pub(super) fn frame(&self) -> Option<&Frame> {
        self.frame.as_ref()
    }

    /// Why the text could not be drawn, when it could not: the render thread then starts the
    /// source again in a while.
    pub(super) fn failure(&self) -> Option<&MediaError> {
        self.failure.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::media::win::gpu::Apartment;

    fn read(settings: serde_json::Value) -> Option<Text> {
        Text::read(settings.as_object().unwrap())
    }

    #[test]
    fn a_colour_is_blue_green_red_with_its_opacity_in_percent() {
        assert_eq!(color(0x00_00FF, 100.0), [1.0, 0.0, 0.0, 1.0]);
        assert_eq!(color(0xFF_0000, 50.0), [0.0, 0.0, 1.0, 0.5]);
        assert_eq!(color(0x00_FF00, 250.0), [0.0, 1.0, 0.0, 1.0]);
        // Bits above the colour, as some collections have them, do not count.
        assert_eq!(color(0xFF00_0000, 0.0), [0.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn text_settings_have_the_defaults_of_the_format() {
        assert_eq!(read(json!({})), None);
        assert_eq!(read(json!({ "text": "" })), None);
        let plain = read(json!({ "text": "Live" })).unwrap();
        assert_eq!((plain.face.as_str(), plain.size), ("Arial", 36.0));
        assert_eq!(plain.color, [1.0; 4]);
        assert_eq!(plain.background[3], 0.0);
        assert_eq!(plain.align, Align::Left);
        assert!(!(plain.bold || plain.italic || plain.underline || plain.strikeout));

        let styled = read(json!({
            "text": "Live",
            "font": { "face": "Consolas", "size": 72, "flags": 1 | 4 },
            "color": 0x00_00FF,
            "opacity": 50,
            "align": "center",
            "bk_color": 0xFF_0000,
            "bk_opacity": 100,
        }))
        .unwrap();
        assert_eq!((styled.face.as_str(), styled.size), ("Consolas", 72.0));
        assert!(styled.bold && styled.underline && !styled.italic && !styled.strikeout);
        assert_eq!(styled.color, [1.0, 0.0, 0.0, 0.5]);
        assert_eq!(styled.background, [0.0, 0.0, 1.0, 1.0]);
        assert_eq!(styled.align, Align::Center);
    }

    #[test]
    fn text_is_drawn_in_its_colour_on_its_background_as_large_as_it_needs() {
        let _apartment = Apartment::enter().unwrap();
        let draw = |settings: serde_json::Value| {
            let text = read(settings).unwrap();
            text.draw(text.typed()).unwrap()
        };
        let red = draw(json!({ "text": "Hi", "color": 0x00_00FF }));
        let (width, height) = red.size;
        // One line of 36 pixel type: taller than the letters, far less than two lines.
        assert!((36..72).contains(&height), "{width}x{height}");
        assert!((20..120).contains(&width), "{width}x{height}");
        let pixels = || red.bgra.as_chunks::<4>().0.iter();
        // Without a background the corners are clear, and the letters are red: the ink has
        // no blue or green, and somewhere it is solid.
        assert_eq!(red.bgra[..4], [0, 0, 0, 0]);
        assert!(pixels().all(|pixel| pixel[0] == 0 && pixel[1] == 0));
        assert!(pixels().any(|pixel| pixel[2] == 255 && pixel[3] == 255));

        // Twice the size is twice the picture, and a second line is another line's height.
        let large = draw(json!({ "text": "Hi", "font": { "size": 72 } }));
        assert!(large.size.1.abs_diff(height * 2) <= 2, "{:?}", large.size);
        let two = draw(json!({ "text": "Hi\nHi" }));
        assert!(two.size.1.abs_diff(height * 2) <= 2, "{:?}", two.size);

        // A background fills the picture.
        let boxed = draw(json!({ "text": "Hi", "bk_color": 0xFF_0000, "bk_opacity": 100 }));
        assert_eq!(boxed.bgra[..4], [255, 0, 0, 255]);
    }

    #[test]
    fn an_outline_and_a_shadow_get_room_around_the_text() {
        let _apartment = Apartment::enter().unwrap();
        let draw = |settings: serde_json::Value| {
            let text = read(settings).unwrap();
            text.draw(text.typed()).unwrap()
        };
        let plain = draw(json!({ "text": "Hi" }));
        let (width, height) = plain.size;
        // A red outline four pixels wide, and a shadow of two at 36 pixels.
        let styled = draw(json!({
            "text": "Hi",
            "outline": true,
            "outline_size": 4,
            "outline_color": 0x00_00FF,
            "drop_shadow": true,
        }));
        assert_eq!(styled.size, (width + 4 + 4 + 2, height + 4 + 4 + 2));
        let pixels = || styled.bgra.as_chunks::<4>().0.iter();
        assert!(
            pixels().any(|pixel| *pixel == [0, 0, 255, 255]),
            "red outline"
        );
        assert!(pixels().any(|pixel| *pixel == [255; 4]), "white letters");
        assert!(
            pixels().any(|pixel| *pixel == [0, 0, 0, 255]),
            "black shadow"
        );
    }

    #[test]
    fn the_text_may_come_from_a_file() {
        let file = read(json!({ "read_from_file": true, "file": "C:\\now.txt" })).unwrap();
        assert_eq!(file.file, Some(PathBuf::from("C:\\now.txt")));
        assert_eq!(file.typed(), "");
        assert_eq!(
            read(json!({ "read_from_file": false, "file": "C:\\now.txt" })),
            None
        );
    }
}
