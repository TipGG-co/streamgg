//! The text source: text set with CoreText and drawn with CoreGraphics.

use std::path::PathBuf;
use std::ptr::{self, NonNull};

use objc2_core_foundation::{
    CFArray, CFAttributedString, CFBoolean, CFMutableDictionary, CFRange, CFRetained, CFString,
    CFType, CGAffineTransform, CGPoint, CGRect, CGSize,
};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGColorSpace, CGContext, CGGradient,
    CGGradientDrawingOptions, CGImageAlphaInfo, CGPath,
};
use objc2_core_text::{
    CTFont, CTFontSymbolicTraits, CTFrame, CTFramesetter, CTLine, kCTFontAttributeName,
    kCTForegroundColorFromContextAttributeName,
};
use serde_json::Value;

use super::super::MediaError;
use super::super::compose::SourceSpec;
use super::super::text_file;
use super::super::text_look::Look;
use super::gpu::Gpu;
use super::still::{Bitmap, Device, LONGEST_SIDE, Still, srgb};

/// The source type of the scene collection format.
pub(super) const SOURCE: &str = "text_ft2_source";

/// Straight red, green, blue and alpha.
type Color = [f64; 4];

/// What a text source's settings say.
// shortcut: no chat-log mode (`log_mode`): a source that has it shows the whole file.
#[derive(Debug, Clone, PartialEq)]
struct Text {
    text: String,
    face: String,
    /// Pixels on the canvas.
    size: f64,
    bold: bool,
    italic: bool,
    underline: bool,
    strikeout: bool,
    /// The colours at the top and at the bottom; a gradient when they differ.
    top: Color,
    bottom: Color,
    /// The width lines are broken at, when they are.
    wrap: Option<f64>,
    /// The file the text is read from instead of `text`, when it is.
    file: Option<PathBuf>,
    look: Look,
}

impl Text {
    /// Reads the settings; what is absent is Helvetica at 32, white, on one line per line.
    fn of(spec: &SourceSpec) -> Self {
        let settings = &spec.settings;
        let font = settings.get("font").and_then(Value::as_object);
        let font = |key: &str| font.and_then(|font| font.get(key));
        let flags = font("flags").and_then(Value::as_u64).unwrap_or(0);
        // Stored as `0xAABBGGRR`.
        let color = |key: &str| {
            let packed = settings.get(key).and_then(Value::as_u64);
            let packed = packed.unwrap_or(0xFFFF_FFFF);
            [0, 8, 16, 24].map(|shift| ((packed >> shift) & 0xFF) as f64 / 255.0)
        };
        let size = font("size").and_then(Value::as_f64).unwrap_or(32.0);
        let face = font("face").and_then(Value::as_str);
        let wrap = settings.get("word_wrap").and_then(Value::as_bool) == Some(true);
        let width = settings.get("custom_width").and_then(Value::as_f64);
        let width = width.filter(|width| *width >= 1.0);
        let text = settings.get("text").and_then(Value::as_str);
        Self {
            text: text.unwrap_or_default().to_owned(),
            face: face
                .filter(|face| !face.is_empty())
                .unwrap_or("Helvetica")
                .to_owned(),
            size: size.clamp(1.0, 1024.0),
            bold: flags & 1 != 0,
            italic: flags & 2 != 0,
            underline: flags & 4 != 0,
            strikeout: flags & 8 != 0,
            top: color("color1"),
            bottom: color("color2"),
            wrap: wrap
                .then_some(width)
                .flatten()
                .map(|width| width.min(LONGEST_SIDE as f64)),
            file: text_file::path(settings, "from_file", "text_file"),
            // FreeType's outline is black.
            look: Look::read(settings, size.clamp(1.0, 1024.0) as f32, 0),
        }
    }

    /// The text drawn into a bitmap that is as large as the text needs, and as wide as the
    /// lines are broken at when they are. `None` for text that shows nothing.
    // shortcut: text that needs more than a texture's side is cut off there.
    fn draw(&self, text: &str) -> Option<Bitmap> {
        if text.is_empty() {
            return None;
        }
        // SAFETY: the keys are constants of CoreText, and every object is alive for the call
        // it is passed to; null stands for no transform, no attributes and no fitted range.
        unsafe {
            let font = CTFont::with_name(&CFString::from_str(&self.face), self.size, ptr::null());
            let mut traits = CTFontSymbolicTraits::empty();
            traits.set(CTFontSymbolicTraits::BoldTrait, self.bold);
            traits.set(CTFontSymbolicTraits::ItalicTrait, self.italic);
            // A face without the bold or the slanted cut stays as it is.
            let cut = font.copy_with_symbolic_traits(0.0, ptr::null(), traits, traits);
            let font = cut.filter(|_| !traits.is_empty()).unwrap_or(font);

            let attributes = CFMutableDictionary::<CFString, CFType>::empty();
            attributes.set(kCTFontAttributeName, &font);
            // The colour is the context's fill colour: the text is also drawn as a mask.
            attributes.set(
                kCTForegroundColorFromContextAttributeName,
                CFBoolean::new(true),
            );
            let text = CFString::from_str(text);
            let text = CFAttributedString::new(None, Some(&text), Some(attributes.as_opaque()))?;
            let setter = CTFramesetter::with_attributed_string(&text);

            let everything = CFRange {
                location: 0,
                length: 0,
            };
            let unlimited = f64::from(f32::MAX);
            let limits = CGSize::new(self.wrap.unwrap_or(unlimited), unlimited);
            let needed = setter.suggest_frame_size_with_constraints(
                everything,
                None,
                limits,
                ptr::null_mut(),
            );
            let (before, after) = self.look.margins();
            let (before, after) = (f64::from(before), f64::from(after));
            let laid = CGSize::new(
                self.wrap.unwrap_or(needed.width).ceil(),
                needed.height.ceil(),
            );
            let side = |pixels: f64| (pixels as usize).clamp(1, LONGEST_SIDE);
            let around = before + after;
            let mut bitmap = Bitmap::new(side(laid.width + around), side(laid.height + around))?;
            let bounds = bitmap.bounds();
            let area = CGRect::new(CGPoint::new(0.0, 0.0), laid);
            let frame = setter.frame(everything, &CGPath::with_rect(area, ptr::null()), None);

            // The text in the context's fill colour, with the room for an outline and a shadow
            // around it: the context counts from the bottom, where the room after the text is.
            let fill = |context: &CGContext| {
                CGContext::save_g_state(Some(context));
                CGContext::translate_ctm(Some(context), before, after);
                let upright = CGAffineTransform {
                    a: 1.0,
                    b: 0.0,
                    c: 0.0,
                    d: 1.0,
                    tx: 0.0,
                    ty: 0.0,
                };
                CGContext::set_text_matrix(Some(context), upright);
                frame.draw(context);
                // CoreText draws an underline in a colour of its own and has no strikeout:
                // both are drawn here, as thick as the font says an underline is.
                if self.underline {
                    rule(context, &frame, &font, font.underline_position());
                }
                if self.strikeout {
                    rule(context, &frame, &font, font.x_height() / 2.0);
                }
                CGContext::restore_g_state(Some(context));
            };
            let context = bitmap.context();
            if self.top == self.bottom {
                let [red, green, blue, alpha] = self.top;
                CGContext::set_rgb_fill_color(Some(context), red, green, blue, alpha);
                fill(context);
            } else {
                self.gradient(context, bounds, &fill, (after, after + laid.height))?;
            }
            let size = (bounds.size.width as usize, bounds.size.height as usize);
            let (pixels, bytes_per_row) = bitmap.pixels_mut()?;
            self.look.apply(pixels, bytes_per_row, size, [0.0; 4]);
            Some(bitmap)
        }
    }

    /// Paints the gradient from the top colour to the bottom colour through the text that
    /// `fill` draws, from `top` to `bottom` counted from the bitmap's bottom, which is `bounds`.
    fn gradient(
        &self,
        context: &CGContext,
        bounds: CGRect,
        fill: &dyn Fn(&CGContext),
        (bottom, top): (f64, f64),
    ) -> Option<()> {
        // SAFETY: no pixels are passed to the mask's context, so CoreGraphics makes and owns
        // them; the gradient is handed as many colours as it is told.
        unsafe {
            // A gradient through the text: the text is drawn white on black, and that picture
            // says where the gradient is painted.
            // shortcut: glyphs with colours of their own (emoji) take the gradient too.
            let (width, height) = (bounds.size.width as usize, bounds.size.height as usize);
            let mask = CGBitmapContextCreate(
                ptr::null_mut(),
                width,
                height,
                8,
                0,
                CGColorSpace::new_device_gray().as_deref(),
                CGImageAlphaInfo::None.0,
            )?;
            CGContext::set_gray_fill_color(Some(&mask), 0.0, 1.0);
            CGContext::fill_rect(Some(&mask), bounds);
            CGContext::set_gray_fill_color(Some(&mask), 1.0, 1.0);
            fill(&mask);
            let mask = CGBitmapContextCreateImage(Some(&mask))?;
            CGContext::clip_to_mask(Some(context), bounds, Some(&mask));
            let colors = [self.top, self.bottom];
            let gradient = CGGradient::with_color_components(
                srgb().as_deref(),
                colors.as_ptr().cast(),
                ptr::null(),
                colors.len(),
            )?;
            // The context counts from the bottom: the first colour is at the top.
            let (top, bottom) = (CGPoint::new(0.0, top), CGPoint::new(0.0, bottom));
            let options = CGGradientDrawingOptions::empty();
            CGContext::draw_linear_gradient(Some(context), Some(&gradient), top, bottom, options);
            Some(())
        }
    }
}

/// Draws a line along every line of text in `frame`, in the context's fill colour, `above`
/// the baseline: under the letters for an underline, through the middle of the lower-case ones
/// for a strikeout.
///
/// # Safety
/// `frame` was made for a path that starts at the context's origin.
unsafe fn rule(context: &CGContext, frame: &CTFrame, font: &CTFont, above: f64) {
    // SAFETY: a frame's lines are `CTLine`s, and `origins` has room for one point per line.
    unsafe {
        let lines: CFRetained<CFArray<CTLine>> = CFRetained::cast_unchecked(frame.lines());
        let mut origins = vec![CGPoint::new(0.0, 0.0); lines.len()];
        let Some(first) = NonNull::new(origins.as_mut_ptr()) else {
            return;
        };
        let every = CFRange {
            location: 0,
            length: 0,
        };
        frame.line_origins(every, first);
        let thickness = font.underline_thickness().max(1.0);
        for (line, origin) in lines.iter().zip(&origins) {
            let width = line.typographic_bounds(ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
            let bottom = CGPoint::new(origin.x, origin.y + above - thickness / 2.0);
            let along = CGRect::new(bottom, CGSize::new(width, thickness));
            CGContext::fill_rect(Some(context), along);
        }
    }
}

/// Shows the text the settings say.
pub(super) fn start(gpu: &Gpu, spec: &SourceSpec) -> Result<Still, MediaError> {
    let text = Text::of(spec);
    let (file, typed) = (text.file.clone(), text.text.clone());
    let picture = move |device: &Device, shown: &str| {
        let Some(bitmap) = text.draw(shown) else {
            // No text is not a failure: the source shows nothing until it has some.
            return match shown.is_empty() {
                true => Ok(None),
                false => Err("the text cannot be drawn".to_owned()),
            };
        };
        let bounds = bitmap.bounds().size;
        let frame = bitmap.frame(device, (bounds.width as u32, bounds.height as u32));
        frame.map(Some).ok_or("no texture for the text".to_owned())
    };
    match file {
        Some(file) => Still::watch(gpu, file, picture),
        None => Ok(Still::start(gpu, move |device| picture(device, &typed))),
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use serde_json::json;

    use super::super::gpu::Frame;
    use super::super::gpu::tests::shown;
    use super::*;
    use crate::{SourceId, SourceKind};

    fn spec(settings: Value) -> SourceSpec {
        SourceSpec {
            id: SourceId(1),
            kind: SourceKind::Text,
            obs_id: SOURCE.into(),
            settings: settings.as_object().cloned().unwrap_or_default(),
        }
    }

    /// Starts the text source and waits for its picture: `None` when it shows nothing.
    fn picture(gpu: &Gpu, settings: Value) -> Option<Frame> {
        let mut still = start(gpu, &spec(settings)).expect("the source starts");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !still.settled() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        still.advance();
        assert!(!still.ended(), "text is always drawn");
        still.frame().cloned()
    }

    /// The pixels that are drawn at all, of the rows `rows` of a picture `width` wide.
    fn inked(pixels: &[[u8; 4]], width: usize, rows: std::ops::Range<usize>) -> Vec<[u8; 4]> {
        let rows = pixels.chunks(width).skip(rows.start).take(rows.len());
        let ink = |pixel: &&[u8; 4]| pixel[..3].iter().any(|channel| *channel > 200);
        rows.flatten().filter(ink).copied().collect()
    }

    #[test]
    fn the_settings_say_the_text_its_font_and_its_colours() {
        let plain = Text::of(&spec(json!({})));
        let expected = Text {
            text: String::new(),
            face: "Helvetica".into(),
            size: 32.0,
            bold: false,
            italic: false,
            underline: false,
            strikeout: false,
            top: [1.0; 4],
            bottom: [1.0; 4],
            wrap: None,
            file: None,
            look: Look::default(),
        };
        assert_eq!(plain, expected);

        let settings = json!({
            "text": "Live",
            "font": { "face": "Menlo", "size": 48, "flags": 1 | 4 },
            // Opaque red above, half-transparent blue below.
            "color1": 0xFF00_00FF_u32,
            "color2": 0x80FF_0000_u32,
            "word_wrap": true,
            "custom_width": 300,
        });
        let styled = Text::of(&spec(settings));
        let expected = Text {
            text: "Live".into(),
            face: "Menlo".into(),
            size: 48.0,
            bold: true,
            italic: false,
            underline: true,
            strikeout: false,
            top: [1.0, 0.0, 0.0, 1.0],
            bottom: [0.0, 0.0, 1.0, 128.0 / 255.0],
            wrap: Some(300.0),
            file: None,
            look: Look::default(),
        };
        assert_eq!(styled, expected);
        let slanted = Text::of(&spec(json!({ "font": { "flags": 2 | 8 } })));
        assert!(slanted.italic && slanted.strikeout && !slanted.bold && !slanted.underline);
        // A width alone does not break lines.
        assert_eq!(Text::of(&spec(json!({ "custom_width": 300 }))).wrap, None);
    }

    #[test]
    fn text_is_drawn_in_its_colour_as_large_as_it_needs() {
        let gpu = Gpu::new().expect("a Metal device");
        assert!(picture(&gpu, json!({})).is_none(), "no text shows nothing");
        assert!(picture(&gpu, json!({ "text": "" })).is_none());

        // The default: white, 32 pixels high letters and what is above and below them.
        let frame = picture(&gpu, json!({ "text": "HHHH" })).expect("a picture");
        let (width, height) = frame.size();
        assert!(
            (60..200).contains(&width) && (30..60).contains(&height),
            "{width} × {height}"
        );
        let pixels = shown(&gpu, &frame);
        let ink = inked(&pixels, width as usize, 0..height as usize);
        assert!(
            ink.len() > 400,
            "the letters are drawn: {} pixels",
            ink.len()
        );
        assert!(
            ink.iter()
                .all(|pixel| pixel[..3].iter().all(|channel| *channel > 200))
        );
        // Nothing but the letters: most of the picture is left transparent, black here.
        let empty = pixels
            .iter()
            .filter(|pixel| pixel[..3] == [0, 0, 0])
            .count();
        assert!(
            empty > pixels.len() / 3,
            "{empty} of {} pixels are empty",
            pixels.len()
        );

        // A colour is stored as 0xAABBGGRR: this is orange, more red than green, no blue.
        let orange =
            json!({ "text": "HHHH", "color1": 0xFF00_80FF_u32, "color2": 0xFF00_80FF_u32 });
        let colored = picture(&gpu, orange).expect("a picture");
        assert_eq!(colored.size(), (width, height), "a colour changes no size");
        let pixels = shown(&gpu, &colored);
        let ink = inked(&pixels, width as usize, 0..height as usize);
        assert!(ink.len() > 400);
        for [blue, green, red, _] in ink {
            assert!(
                red > 200 && (100..160).contains(&green) && blue < 30,
                "{red} {green} {blue}"
            );
        }

        // Larger letters and more lines need more room.
        let larger = json!({ "text": "HHHH", "font": { "size": 64 } });
        let larger = picture(&gpu, larger).expect("a picture").size();
        assert!(
            larger.0 > width * 3 / 2 && larger.1 > height * 3 / 2,
            "{larger:?}"
        );
        let lines = picture(&gpu, json!({ "text": "HHHH\nHHHH" }))
            .expect("a picture")
            .size();
        assert!(lines.0 == width && lines.1 > height * 3 / 2, "{lines:?}");
        let bold = json!({ "text": "HHHH", "font": { "flags": 1 } });
        let bold = picture(&gpu, bold).expect("a picture");
        let bold_ink = inked(
            &shown(&gpu, &bold),
            bold.size().0 as usize,
            0..height as usize,
        );
        let plain_ink = inked(&shown(&gpu, &frame), width as usize, 0..height as usize);
        assert!(
            bold_ink.len() > plain_ink.len(),
            "bold letters have more ink"
        );
    }

    #[test]
    fn a_gradient_runs_from_the_top_colour_to_the_bottom_colour() {
        let gpu = Gpu::new().expect("a Metal device");
        // Red at the top, blue at the bottom, in letters that fill their height.
        let settings = json!({
            "text": "HHHH",
            "font": { "size": 96 },
            "color1": 0xFF00_00FF_u32,
            "color2": 0xFFFF_0000_u32,
        });
        let frame = picture(&gpu, settings).expect("a picture");
        let (width, height) = (frame.size().0 as usize, frame.size().1 as usize);
        let pixels = shown(&gpu, &frame);
        let mean = |rows: std::ops::Range<usize>| {
            let rows = pixels.chunks(width).skip(rows.start).take(rows.len());
            let ink: Vec<_> = rows
                .flatten()
                .filter(|pixel| pixel[0].max(pixel[2]) > 60)
                .collect();
            assert!(ink.len() > 50, "the letters reach these rows");
            let sum = |channel: usize| {
                ink.iter()
                    .map(|pixel| pixel[channel] as usize)
                    .sum::<usize>()
            };
            (sum(2) / ink.len(), sum(1) / ink.len(), sum(0) / ink.len())
        };
        // The letters stand between the ascent and the baseline: a third in, and two thirds.
        let (upper_red, upper_green, upper_blue) = mean(height * 3 / 10..height * 4 / 10);
        let (lower_red, lower_green, lower_blue) = mean(height * 6 / 10..height * 7 / 10);
        assert!(
            upper_red > upper_blue + 40,
            "red above: {upper_red} {upper_blue}"
        );
        assert!(
            lower_blue > lower_red + 40,
            "blue below: {lower_red} {lower_blue}"
        );
        assert!(upper_green < 20 && lower_green < 20);
    }

    #[test]
    fn lines_are_broken_at_the_width_and_struck_out_or_underlined() {
        let gpu = Gpu::new().expect("a Metal device");
        let words = "one two three four five six seven eight nine ten";
        let line = picture(&gpu, json!({ "text": words }))
            .expect("a picture")
            .size();
        let wrapped = json!({ "text": words, "word_wrap": true, "custom_width": 200 });
        let wrapped = picture(&gpu, wrapped).expect("a picture").size();
        assert_eq!(wrapped.0, 200, "as wide as the lines may be");
        assert!(
            line.0 > 400 && wrapped.1 > line.1 * 2,
            "{line:?} became {wrapped:?}"
        );

        // A line through or under letters that have gaps between them fills the gaps.
        let width = |flags: u32| {
            let settings = json!({ "text": "i i i i", "font": { "flags": flags, "size": 64 } });
            let frame = picture(&gpu, settings).expect("a picture");
            let (wide, high) = (frame.size().0 as usize, frame.size().1 as usize);
            let pixels = shown(&gpu, &frame);
            // The longest run of drawn pixels in any row.
            let run = |row: &[[u8; 4]]| {
                let drawn = row.split(|pixel| pixel[1] < 128).map(<[_]>::len);
                drawn.max().unwrap_or(0)
            };
            let longest = pixels.chunks(wide).take(high).map(run).max().unwrap_or(0);
            (longest, wide)
        };
        let (plain, wide) = width(0);
        assert!(
            plain < wide / 4,
            "the letters alone are narrow: {plain} of {wide}"
        );
        for (flags, what) in [(4, "underlined"), (8, "struck out")] {
            let (lined, wide) = width(flags);
            assert!(lined > wide * 3 / 4, "{what}: {lined} of {wide}");
        }
    }

    #[test]
    fn an_outline_rings_the_letters_and_a_shadow_needs_room() {
        let gpu = Gpu::new().expect("a Metal device");
        let plain = picture(&gpu, json!({ "text": "HHHH" })).expect("a picture");
        let (width, height) = plain.size();
        // Red, `0xBBGGRR`, four pixels wide around white letters.
        let settings = json!({
            "text": "HHHH",
            "outline": true,
            "outline_size": 4,
            "outline_color": 0x00_00FF_u32,
        });
        let ringed = picture(&gpu, settings).expect("a picture");
        assert_eq!(
            ringed.size(),
            (width + 8, height + 8),
            "room for the outline"
        );
        let wide = ringed.size().0 as usize;
        let pixels = shown(&gpu, &ringed);
        let red = |pixel: &[u8; 4]| pixel[2] > 200 && pixel[1] < 30 && pixel[0] < 30;
        let white = |pixel: &[u8; 4]| pixel[..3].iter().all(|channel| *channel > 200);
        assert!(pixels.iter().filter(|pixel| red(pixel)).count() > 400);
        assert!(pixels.iter().filter(|pixel| white(pixel)).count() > 400);
        // Along every row, the first and the last drawn pixel are the outline's.
        for row in pixels.chunks(wide) {
            let drawn = |pixel: &&[u8; 4]| pixel[..3].iter().any(|channel| *channel > 60);
            if let (Some(first), Some(last)) = (row.iter().find(drawn), row.iter().rfind(drawn)) {
                assert!(!white(first) && !white(last), "{first:?} … {last:?}");
            }
        }

        // The shadow falls a sixteenth of the letters' size right and down: two pixels at 32.
        let shadowed = json!({ "text": "HHHH", "drop_shadow": true });
        let shadowed = picture(&gpu, shadowed).expect("a picture");
        assert_eq!(shadowed.size(), (width + 2, height + 2));
    }

    #[test]
    fn text_from_a_file_follows_the_file() {
        let gpu = Gpu::new().expect("a Metal device");
        let name = format!("streamgg-text-source-{}.txt", std::process::id());
        let file = std::env::temp_dir().join(name);
        std::fs::write(&file, "HH").unwrap();
        let settings = json!({
            "text": "the typed text is not shown",
            "from_file": true,
            "text_file": file.to_str().unwrap(),
        });
        let mut still = start(&gpu, &spec(settings)).expect("the source starts");
        // Waits for the picture to be as `wanted` says, for a few seconds at most.
        let mut until = |wanted: &dyn Fn(Option<(u32, u32)>) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                still.advance();
                let size = still.frame().map(Frame::size);
                if wanted(size) || Instant::now() > deadline {
                    return size;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let short = until(&|size| size.is_some()).expect("the file's text is shown");
        assert!(short.0 < 100, "two letters, not the typed text: {short:?}");
        std::fs::write(&file, "HHHHHHHH").unwrap();
        let long = until(&|size| size.is_some_and(|size| size.0 > short.0 * 2));
        assert!(long.is_some_and(|long| long.0 > short.0 * 2), "{long:?}");
        std::fs::remove_file(&file).unwrap();
        assert_eq!(
            until(&|size| size.is_none()),
            None,
            "a missing file shows nothing"
        );
        assert!(!still.ended(), "and is not a failure");
    }
}
