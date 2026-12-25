//! A source's video filters: their settings in the scene collection format, read into what a
//! shader pass needs. Nothing here touches a GPU; the passes are drawn by the platform's
//! `Gpu::filter` (`mac/filters.rs`, `win/filters.rs`).
//!
//! Every pass reads a premultiplied picture and writes one. Colours are worked on as they are
//! stored (gamma-encoded), with straight alpha in between.
//!
//! Written from the maths: no shader or filter code of another program was used.

use serde_json::Value;

use crate::{CanvasSize, Filter, FilterKind, ScaleFilter, Settings};

/// BT.709 luma weights of red, green and blue.
pub(crate) const LUMA: [f32; 3] = [0.2126, 0.7152, 0.0722];

/// How many rows of four numbers a pass's constants have.
pub(crate) const ROWS: usize = 6;

/// A video filter as the render thread needs it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum VideoFilter {
    Color(ColorCorrection),
    Crop(Crop),
    ChromaKey(ChromaKey),
    Mask(Mask),
    /// 0..=1.
    Sharpen(f32),
    Lut {
        path: String,
        /// 0..=1: how much of the table's colour replaces the picture's.
        amount: f32,
    },
}

/// `color_filter`, as numbers a shader can use.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ColorCorrection {
    /// Each colour channel is raised to this first.
    pub gamma: f32,
    /// Then contrast, brightness, saturation and hue shift, as one affine map: each row is
    /// the weights of red, green and blue and an offset.
    pub matrix: [[f32; 4]; 3],
    /// Then multiplied by this (straight red, green, blue, and alpha times the opacity).
    pub multiply: [f32; 4],
    /// And this added (red, green, blue).
    pub add: [f32; 3],
}

/// `crop_filter`: what it cuts from the source, in source pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Crop {
    pub left: u32,
    pub top: u32,
    /// With `relative: false` the format gives a width and height (`cx`, `cy`) instead of the
    /// right and bottom margins.
    pub right: Edge,
    pub bottom: Edge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Edge {
    Margin(u32),
    /// What stays, from the left or top margin on; 0 keeps everything after the margin.
    Length(u32),
}

/// `chroma_key_filter`. The key works in the chroma plane of BT.709 Y'CbCr: a pixel whose
/// (Cb, Cr) is within `similarity` of the key colour's goes, one within `similarity +
/// smoothness` fades, and one within `similarity + spill` loses that much of its colour.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ChromaKey {
    /// The key colour's Cb and Cr.
    pub key: [f32; 2],
    pub similarity: f32,
    pub smoothness: f32,
    pub spill: f32,
    pub opacity: f32,
    /// As in [`ColorCorrection`]: an exponent, a factor around mid-grey, and an offset.
    pub gamma: f32,
    pub contrast: f32,
    pub brightness: f32,
}

/// `mask_filter`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Mask {
    pub path: String,
    pub mode: MaskMode,
    /// Straight red, green and blue multiplied into the picture, and the opacity.
    pub color: [f32; 4],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MaskMode {
    /// The image's alpha becomes the picture's.
    Alpha = 0,
    /// The image's luminance becomes the picture's alpha.
    Luminance = 1,
    /// The image's colour is added to, multiplied with or taken from the picture's.
    Add = 2,
    Multiply = 3,
    Subtract = 4,
}

/// Which shader a pass runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Effect {
    Color = 0,
    ChromaKey = 1,
    Mask = 2,
    Sharpen = 3,
    Lut = 4,
    /// Scaling the programme to the output size: [`scale`].
    Bilinear = 5,
    Bicubic = 6,
    Lanczos = 7,
    /// The blurred copy behind the vertical canvas: [`blur`].
    Blur = 8,
}

pub(crate) const EFFECTS: usize = 9;

/// A pass that takes the mean of 4 × 4 bilinear taps `step` apart (in texture coordinates)
/// around each point. With a step of two source texels into a target an eighth of the size, it
/// is the mean of the 8 × 8 texels around the point: a shrink that does not alias. Over a
/// picture of the target's size it blurs.
pub(crate) fn blur(step: (f32, f32)) -> Pass<'static> {
    let mut constants = [[0.0; 4]; ROWS];
    constants[0] = [1.0; 4];
    constants[1] = [step.0, step.1, 0.0, 0.0];
    Pass {
        effect: Effect::Blur,
        constants,
        image: None,
    }
}

/// The pass that scales a picture of `from` pixels to the size of its target, with `filter`.
/// Row 1 is the size of one source texel in texture coordinates and the source's size in
/// pixels: bicubic (Catmull-Rom, 4 × 4 texels) and Lanczos (a = 3, 6 × 6 texels) read whole
/// texels around the point.
// shortcut: the kernels stay one source texel wide (as OBS's), so fine detail aliases in
// outputs below half the canvas' size; widen them by the ratio if that is ever seen.
pub(crate) fn scale(filter: ScaleFilter, from: CanvasSize) -> Pass<'static> {
    let (width, height) = (from.width.max(1) as f32, from.height.max(1) as f32);
    let mut constants = [[0.0; 4]; ROWS];
    constants[0] = [1.0; 4];
    constants[1] = [1.0 / width, 1.0 / height, width, height];
    Pass {
        effect: match filter {
            ScaleFilter::Bilinear => Effect::Bilinear,
            ScaleFilter::Bicubic => Effect::Bicubic,
            ScaleFilter::Lanczos => Effect::Lanczos,
        },
        constants,
        image: None,
    }
}

/// One shader pass of a filter chain.
pub(crate) struct Pass<'a> {
    pub effect: Effect,
    /// The shader's constants. Row 0 is the tint the platform multiplies into what it samples
    /// (a colour source's colour, white for a texture); the others are the effect's, as
    /// [`VideoFilter::pass`] lays them out and the shaders read them.
    pub constants: [[f32; 4]; ROWS],
    /// The picture a mask or a colour table reads.
    pub image: Option<&'a super::platform::Frame>,
}

/// A number in `settings`, `default` when it is missing or no number, clamped to `range`.
fn number(settings: &Settings, key: &str, default: f64, range: (f64, f64)) -> f32 {
    let value = settings.get(key).and_then(Value::as_f64);
    let value = value.filter(|value| value.is_finite()).unwrap_or(default);
    value.clamp(range.0, range.1) as f32
}

/// An opacity: the older versions of the format store a percentage (an integer 0..=100), the
/// newer a fraction (0..=1). A value above 1 is a percentage.
fn opacity(settings: &Settings, key: &str) -> f32 {
    let value = number(settings, key, 1.0, (0.0, 100.0));
    if value > 1.0 { value / 100.0 } else { value }
}

/// A colour stored as `0xAABBGGRR` (signed or not) as straight red, green, blue and alpha.
fn packed(settings: &Settings, key: &str, default: u32) -> [f32; 4] {
    let value = settings.get(key).and_then(|value| {
        value
            .as_u64()
            .map(|value| value as u32)
            .or_else(|| value.as_i64().map(|value| value as u32))
    });
    let value = value.unwrap_or(default);
    std::array::from_fn(|channel| ((value >> (channel * 8)) & 0xFF) as f32 / 255.0)
}

fn pixels(settings: &Settings, key: &str) -> u32 {
    let value = settings.get(key).and_then(Value::as_i64).unwrap_or(0);
    value.clamp(0, 16384) as u32
}

fn text(settings: &Settings, key: &str) -> String {
    let value = settings.get(key).and_then(Value::as_str);
    value.unwrap_or_default().to_owned()
}

/// The exponent of a gamma setting: 0 is none, positive values brighten the middle tones and
/// negative ones darken them, as far in either direction.
fn gamma(setting: f32) -> f32 {
    if setting >= 0.0 {
        1.0 / (1.0 + setting)
    } else {
        1.0 - setting
    }
}

/// The factor around mid-grey of a contrast setting, the same way round.
fn contrast(setting: f32) -> f32 {
    if setting >= 0.0 {
        1.0 + setting
    } else {
        1.0 / (1.0 - setting)
    }
}

/// `a` after `b`, both affine maps as rows of weights and an offset.
fn then(a: [[f32; 4]; 3], b: [[f32; 4]; 3]) -> [[f32; 4]; 3] {
    std::array::from_fn(|row| {
        let mut out = [0.0; 4];
        for (column, value) in out.iter_mut().enumerate() {
            let carried: f32 = (0..3).map(|k| a[row][k] * b[k][column]).sum();
            *value = carried + if column == 3 { a[row][3] } else { 0.0 };
        }
        out
    })
}

fn diagonal(scale: f32, offset: f32) -> [[f32; 4]; 3] {
    std::array::from_fn(|row| {
        let mut out = [0.0, 0.0, 0.0, offset];
        out[row] = scale;
        out
    })
}

impl ColorCorrection {
    pub(crate) fn read(settings: &Settings) -> Self {
        let contrast = contrast(number(settings, "contrast", 0.0, (-4.0, 4.0)));
        let brightness = number(settings, "brightness", 0.0, (-1.0, 1.0));
        let saturation = 1.0 + number(settings, "saturation", 0.0, (-1.0, 5.0));
        let hue = number(settings, "hue_shift", 0.0, (-180.0, 180.0)).to_radians();

        let contrast = diagonal(contrast, 0.5 * (1.0 - contrast));
        let brightness = diagonal(1.0, brightness);
        // Towards or away from the pixel's luma.
        let saturation = std::array::from_fn(|row| {
            let mut out = [0.0; 4];
            for (column, value) in out.iter_mut().take(3).enumerate() {
                *value = LUMA[column] * (1.0 - saturation);
            }
            out[row] += saturation;
            out
        });
        // A turn around the grey axis (Rodrigues' formula with the axis (1, 1, 1) / √3).
        let (sin, cos) = hue.sin_cos();
        let (a, b) = ((1.0 - cos) / 3.0, sin / 3.0_f32.sqrt());
        let hue = [
            [cos + a, a - b, a + b, 0.0],
            [a + b, cos + a, a - b, 0.0],
            [a - b, a + b, cos + a, 0.0],
        ];
        let matrix = then(hue, then(saturation, then(brightness, contrast)));

        // The older format has one `color`; the newer splits it into multiply and add.
        let multiply = match settings.get("color_multiply") {
            Some(_) => packed(settings, "color_multiply", 0xFFFF_FFFF),
            None => packed(settings, "color", 0xFFFF_FFFF),
        };
        let [red, green, blue, _] = packed(settings, "color_add", 0);
        let opacity = opacity(settings, "opacity");
        Self {
            gamma: gamma(number(settings, "gamma", 0.0, (-3.0, 3.0))),
            matrix,
            multiply: [multiply[0], multiply[1], multiply[2], multiply[3] * opacity],
            add: [red, green, blue],
        }
    }

    /// What the shader does to one straight colour, for the tests.
    #[cfg(test)]
    pub(crate) fn apply(&self, [rgb @ .., alpha]: [f32; 4]) -> [f32; 4] {
        let rgb = rgb.map(|channel| channel.max(0.0).powf(self.gamma));
        let row = |row: [f32; 4]| row[0] * rgb[0] + row[1] * rgb[1] + row[2] * rgb[2] + row[3];
        let mapped = self.matrix.map(row);
        let out: [f32; 3] =
            std::array::from_fn(|i| (mapped[i] * self.multiply[i] + self.add[i]).clamp(0.0, 1.0));
        [
            out[0],
            out[1],
            out[2],
            (alpha * self.multiply[3]).clamp(0.0, 1.0),
        ]
    }
}

/// Cb and Cr of a straight colour (BT.709).
pub(crate) fn chroma([red, green, blue]: [f32; 3]) -> [f32; 2] {
    let luma = LUMA[0] * red + LUMA[1] * green + LUMA[2] * blue;
    [(blue - luma) / 1.8556, (red - luma) / 1.5748]
}

impl ChromaKey {
    pub(crate) fn read(settings: &Settings) -> Self {
        let key = match settings.get("key_color_type").and_then(Value::as_str) {
            Some("blue") => [0.0, 0.0, 1.0],
            Some("magenta") => [1.0, 0.0, 1.0],
            Some("custom") => {
                let [red, green, blue, _] = packed(settings, "key_color", 0xFF00_FF00);
                [red, green, blue]
            }
            _ => [0.0, 1.0, 0.0],
        };
        let thousandths =
            |key: &str, default: f64| number(settings, key, default, (1.0, 1000.0)) / 1000.0;
        Self {
            key: chroma(key),
            similarity: thousandths("similarity", 400.0),
            smoothness: thousandths("smoothness", 80.0),
            spill: thousandths("spill", 100.0),
            opacity: opacity(settings, "opacity"),
            gamma: gamma(number(settings, "gamma", 0.0, (-3.0, 3.0))),
            contrast: contrast(number(settings, "contrast", 0.0, (-4.0, 4.0))),
            brightness: number(settings, "brightness", 0.0, (-1.0, 1.0)),
        }
    }
}

impl Mask {
    pub(crate) fn read(settings: &Settings) -> Self {
        // The format names the effect file, for example `mask_alpha_filter.effect`.
        let kind = text(settings, "type");
        let mode = if kind.contains("blend_add") {
            MaskMode::Add
        } else if kind.contains("blend_mul") {
            MaskMode::Multiply
        } else if kind.contains("blend_sub") {
            MaskMode::Subtract
        } else if kind.contains("mask_color") {
            MaskMode::Luminance
        } else {
            MaskMode::Alpha
        };
        let [red, green, blue, _] = packed(settings, "color", 0x00FF_FFFF);
        Self {
            path: text(settings, "image_path"),
            mode,
            color: [red, green, blue, opacity(settings, "opacity")],
        }
    }
}

impl Crop {
    pub(crate) fn read(settings: &Settings) -> Self {
        let relative = settings.get("relative").and_then(Value::as_bool) != Some(false);
        let edge = |margin: &str, length: &str| match relative {
            true => Edge::Margin(pixels(settings, margin)),
            false => Edge::Length(pixels(settings, length)),
        };
        Self {
            left: pixels(settings, "left"),
            top: pixels(settings, "top"),
            right: edge("right", "cx"),
            bottom: edge("bottom", "cy"),
        }
    }

    /// The margins this cuts from a picture of `size`: left, top, right, bottom.
    fn margins(&self, (width, height): (u32, u32)) -> [u32; 4] {
        let far = |near: u32, edge: Edge, side: u32| {
            let near = near.min(side);
            match edge {
                Edge::Margin(margin) => margin.min(side - near),
                Edge::Length(0) => 0,
                Edge::Length(length) => side - near - length.min(side - near),
            }
        };
        [
            self.left.min(width),
            self.top.min(height),
            far(self.left, self.right, width),
            far(self.top, self.bottom, height),
        ]
    }
}

/// The enabled video filters of a source, in order. Audio filters, plugin slots and filter
/// types this engine does not know are left out.
// shortcut: a video delay (`FilterKind::VideoDelay`) is left out too, so the source is drawn
// without delay; build it as a ring of textures per source once its memory limit is decided
// (5 s of 1080p at 60 fps is about 2.5 GB).
pub(crate) fn video_filters(filters: &[Filter]) -> Vec<VideoFilter> {
    let video = filters
        .iter()
        .filter(|filter| filter.enabled && filter.kind.is_audio() == Some(false));
    video
        .filter_map(|filter| {
            let settings = &filter.settings;
            Some(match filter.kind {
                FilterKind::ColorCorrection => VideoFilter::Color(ColorCorrection::read(settings)),
                FilterKind::Crop => VideoFilter::Crop(Crop::read(settings)),
                FilterKind::ChromaKey => VideoFilter::ChromaKey(ChromaKey::read(settings)),
                FilterKind::Mask => VideoFilter::Mask(Mask::read(settings)),
                FilterKind::Sharpen => {
                    VideoFilter::Sharpen(number(settings, "sharpness", 0.08, (0.0, 1.0)))
                }
                FilterKind::Lut => VideoFilter::Lut {
                    path: text(settings, "image_path"),
                    amount: number(settings, "clut_amount", 1.0, (0.0, 1.0)),
                },
                _ => return None,
            })
        })
        .collect()
}

/// What the crop filters of `filters` cut from a source of `size`, as left, top, right and
/// bottom source pixels: each cuts what the ones before it left.
// shortcut: cropping is done where the picture is placed (its texture rectangle), so a crop
// filter acts as if it were the last of the chain. Only a mask, whose image is stretched over
// the uncropped picture, and the edge pixels of a sharpen see the difference; move the crop
// into the chain if a collection needs the exact order.
pub(crate) fn crop(filters: &[VideoFilter], size: (u32, u32)) -> [u32; 4] {
    let mut cut = [0; 4];
    for filter in filters {
        if let VideoFilter::Crop(crop) = filter {
            let left = (size.0 - cut[0] - cut[2], size.1 - cut[1] - cut[3]);
            let margins = crop.margins(left);
            for (total, margin) in cut.iter_mut().zip(margins) {
                *total += margin;
            }
        }
    }
    cut
}

impl VideoFilter {
    /// The image file the filter reads, if any.
    pub(crate) fn image(&self) -> Option<&str> {
        match self {
            Self::Mask(Mask { path, .. }) | Self::Lut { path, .. } => Some(path),
            _ => None,
        }
    }

    /// The shader pass of this filter over a picture of `size` pixels; `None` for a filter that
    /// is not a pass (a crop) or has nothing to do. `image` is the filter's [`Self::image`],
    /// loaded; a mask or colour table without it is left out.
    pub(crate) fn pass<'a>(
        &self,
        size: (u32, u32),
        image: Option<&'a super::platform::Frame>,
    ) -> Option<Pass<'a>> {
        let mut constants = [[0.0; 4]; ROWS];
        constants[0] = [1.0; 4];
        let effect = match self {
            Self::Crop(_) => return None,
            Self::Color(color) => {
                constants[1..4].copy_from_slice(&color.matrix);
                constants[4] = color.multiply;
                let [red, green, blue] = color.add;
                constants[5] = [red, green, blue, color.gamma];
                Effect::Color
            }
            Self::ChromaKey(key) => {
                constants[1] = [key.key[0], key.key[1], key.similarity, key.smoothness];
                constants[2] = [key.spill, key.opacity, key.contrast, key.brightness];
                constants[3] = [key.gamma, 0.0, 0.0, 0.0];
                Effect::ChromaKey
            }
            Self::Mask(mask) => {
                image?;
                constants[1] = mask.color;
                constants[2] = [mask.mode as u32 as f32, 0.0, 0.0, 0.0];
                Effect::Mask
            }
            Self::Sharpen(amount) => {
                if *amount <= 0.0 {
                    return None;
                }
                let (width, height) = (size.0.max(1) as f32, size.1.max(1) as f32);
                constants[1] = [*amount, 1.0 / width, 1.0 / height, 0.0];
                Effect::Sharpen
            }
            Self::Lut { amount, .. } => {
                if *amount <= 0.0 {
                    return None;
                }
                image?;
                constants[1] = [*amount, 0.0, 0.0, 0.0];
                Effect::Lut
            }
        };
        Some(Pass {
            effect,
            constants,
            image,
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::FilterId;

    fn settings(value: Value) -> Settings {
        value.as_object().cloned().unwrap()
    }

    fn filter(kind: FilterKind, enabled: bool, value: Value) -> Filter {
        Filter {
            id: FilterId(1),
            name: "filter".into(),
            kind,
            obs_id: String::new(),
            enabled,
            settings: settings(value),
            raw: Settings::new(),
            plugin: None,
        }
    }

    fn near(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-4
    }

    #[test]
    fn only_enabled_video_filters_are_kept_in_order() {
        let filters = [
            filter(FilterKind::Sharpen, true, json!({ "sharpness": 0.5 })),
            filter(FilterKind::Gain, true, json!({})),
            filter(FilterKind::Crop, false, json!({ "left": 4 })),
            filter(FilterKind::Vst3, true, json!({})),
            filter(FilterKind::Unknown, true, json!({})),
            // Not built yet: see the shortcut on `video_filters`.
            filter(FilterKind::VideoDelay, true, json!({ "delay_ms": 300 })),
            filter(FilterKind::Lut, true, json!({ "image_path": "/lut.png" })),
        ];
        let kept = video_filters(&filters);
        assert_eq!(
            kept,
            [
                VideoFilter::Sharpen(0.5),
                VideoFilter::Lut {
                    path: "/lut.png".into(),
                    amount: 1.0
                }
            ]
        );
    }

    #[test]
    fn colour_correction_without_settings_changes_nothing() {
        let color = ColorCorrection::read(&Settings::new());
        assert!(near(color.gamma, 1.0));
        for (row, values) in color.matrix.iter().enumerate() {
            for (column, value) in values.iter().enumerate() {
                assert!(
                    near(*value, f32::from(u8::from(row == column))),
                    "{color:?}"
                );
            }
        }
        assert_eq!(color.multiply, [1.0; 4]);
        assert_eq!(color.add, [0.0; 3]);
        let some = [0.2, 0.5, 0.9, 0.7];
        let applied = color.apply(some);
        assert!(applied.iter().zip(some).all(|(a, b)| near(*a, b)));
    }

    #[test]
    fn colour_correction_settings_are_clamped_and_each_moves_its_way() {
        let read = |value: Value| ColorCorrection::read(&settings(value));
        let grey = [0.5, 0.5, 0.5, 1.0];
        // Out of range: clamped to the format's limits.
        assert_eq!(
            read(json!({ "brightness": 7.0 })),
            read(json!({ "brightness": 1.0 }))
        );
        assert_eq!(read(json!({ "gamma": -9 })), read(json!({ "gamma": -3 })));
        assert_eq!(
            read(json!({ "saturation": "much" })),
            read(json!({})),
            "not a number is the default"
        );
        assert!(read(json!({ "brightness": 0.2 })).apply(grey)[0] > 0.69);
        assert!(read(json!({ "gamma": 1.0 })).apply(grey)[1] > 0.6);
        assert!(read(json!({ "gamma": -1.0 })).apply(grey)[1] < 0.4);
        let dark = [0.25, 0.25, 0.25, 1.0];
        assert!(read(json!({ "contrast": 1.0 })).apply(dark)[2] < 0.1);
        assert!(read(json!({ "contrast": -1.0 })).apply(dark)[2] > 0.3);
        // No colour, no saturation; hue turns red towards green by a third of a turn.
        let red = [1.0, 0.0, 0.0, 1.0];
        let grey_red = read(json!({ "saturation": -1.0 })).apply(red);
        assert!(near(grey_red[0], LUMA[0]) && near(grey_red[1], LUMA[0]));
        let turned = read(json!({ "hue_shift": 120.0 })).apply(red);
        assert!(turned[1] > 0.99 && turned[0] < 0.01 && turned[2] < 0.01);
        // 0xAABBGGRR: half red, and blue added.
        let tinted = read(json!({ "color_multiply": 0xFF00_0080_u32, "color_add": 0x00FF_0000 }));
        let white = tinted.apply([1.0; 4]);
        assert!(near(white[0], 128.0 / 255.0) && near(white[1], 0.0) && near(white[2], 1.0));
    }

    #[test]
    fn an_opacity_is_a_fraction_or_a_percentage() {
        let alpha = |value: Value| ColorCorrection::read(&settings(value)).multiply[3];
        assert!(near(alpha(json!({ "opacity": 0.25 })), 0.25));
        assert!(near(alpha(json!({ "opacity": 25 })), 0.25));
        assert!(near(alpha(json!({ "opacity": 100 })), 1.0));
        assert!(near(alpha(json!({ "opacity": 1 })), 1.0));
        assert!(near(alpha(json!({ "opacity": 250 })), 1.0));
        assert!(near(alpha(json!({ "opacity": -3 })), 0.0));
        // A signed colour is the same colour.
        let signed = json!({ "color_multiply": -1 });
        assert_eq!(alpha(signed), 1.0);
    }

    #[test]
    fn chroma_key_settings_name_the_key_colour_and_its_ranges() {
        let read = |value: Value| ChromaKey::read(&settings(value));
        let green = read(json!({}));
        assert_eq!(green.key, chroma([0.0, 1.0, 0.0]));
        assert!(near(green.similarity, 0.4) && near(green.smoothness, 0.08));
        assert!(near(green.spill, 0.1) && near(green.opacity, 1.0));
        assert_eq!(
            read(json!({ "key_color_type": "blue" })).key,
            chroma([0.0, 0.0, 1.0])
        );
        assert_eq!(
            read(json!({ "key_color_type": "magenta" })).key,
            chroma([1.0, 0.0, 1.0])
        );
        let custom = read(json!({ "key_color_type": "custom", "key_color": 0xFF00_00FF_u32 }));
        assert_eq!(custom.key, chroma([1.0, 0.0, 0.0]));
        let clamped = read(json!({ "similarity": 5000, "smoothness": 0, "opacity": 50 }));
        assert!(near(clamped.similarity, 1.0) && near(clamped.smoothness, 0.001));
        assert!(near(clamped.opacity, 0.5));
    }

    #[test]
    fn mask_settings_name_the_image_and_what_it_does() {
        let read = |value: Value| Mask::read(&settings(value));
        let plain = read(json!({}));
        assert_eq!(plain.mode, MaskMode::Alpha);
        assert_eq!(plain.color, [1.0; 4]);
        assert_eq!(plain.path, "");
        let luminance = read(json!({
            "type": "mask_color_filter.effect",
            "image_path": "/mask.png",
            "color": 0x0000_00FF,
            "opacity": 50,
        }));
        assert_eq!(luminance.mode, MaskMode::Luminance);
        assert_eq!(luminance.path, "/mask.png");
        assert_eq!(luminance.color, [1.0, 0.0, 0.0, 0.5]);
        let modes = [
            ("blend_add_filter.effect", MaskMode::Add),
            ("blend_multiply_filter.effect", MaskMode::Multiply),
            ("blend_subtract_filter.effect", MaskMode::Subtract),
            ("mask_alpha_filter.effect", MaskMode::Alpha),
        ];
        for (kind, mode) in modes {
            assert_eq!(read(json!({ "type": kind })).mode, mode);
        }
    }

    #[test]
    fn sharpen_and_lut_settings_are_clamped() {
        let one = |kind, value: Value| video_filters(&[filter(kind, true, value)]);
        assert_eq!(
            one(FilterKind::Sharpen, json!({})),
            [VideoFilter::Sharpen(0.08)]
        );
        assert_eq!(
            one(FilterKind::Sharpen, json!({ "sharpness": 3 })),
            [VideoFilter::Sharpen(1.0)]
        );
        assert_eq!(
            one(FilterKind::Lut, json!({ "clut_amount": -1 })),
            [VideoFilter::Lut {
                path: String::new(),
                amount: 0.0
            }]
        );
        // Nothing to do, no pass.
        assert!(VideoFilter::Sharpen(0.0).pass((8, 8), None).is_none());
        let lut = VideoFilter::Lut {
            path: "/lut.png".into(),
            amount: 1.0,
        };
        assert!(
            lut.pass((8, 8), None).is_none(),
            "a table that did not load"
        );
    }

    #[test]
    fn crops_take_margins_or_a_size_and_add_up() {
        let read = |value: Value| VideoFilter::Crop(Crop::read(&settings(value)));
        let margins = read(json!({ "left": 10, "top": 20, "right": 30, "bottom": 40 }));
        assert_eq!(
            crop(std::slice::from_ref(&margins), (200, 100)),
            [10, 20, 30, 40]
        );
        // A width and height from the margin on.
        let sized = read(json!({ "relative": false, "left": 10, "top": 20, "cx": 50, "cy": 0 }));
        assert_eq!(
            crop(std::slice::from_ref(&sized), (200, 100)),
            [10, 20, 140, 0]
        );
        // The second cuts from what the first left: 160 × 40.
        assert_eq!(crop(&[margins, sized], (200, 100)), [20, 40, 30 + 100, 40]);
        // Never more than there is, and no negative margins.
        let all = read(json!({ "left": 500, "right": -4, "top": 60, "bottom": 60 }));
        assert_eq!(crop(&[all], (200, 100)), [200, 60, 0, 40]);
        assert_eq!(crop(&[], (200, 100)), [0; 4]);
    }
}
