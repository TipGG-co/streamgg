//! The modes of cameras and capture cards (a picture size, a frame rate, a video format), and how
//! a source's settings name the one to open it in.
//!
//! The keys are the scene collection format's: `res_type`, `resolution`, `frame_interval` and
//! `video_format` on Windows, `use_preset`, `resolution`, `frame_rate` and `input_format` on macOS.

use serde_json::{Value, json};

use crate::collection::{new_source_type, stated_size};
use crate::{CanvasSize, Settings, Source, SourceKind};

/// The setting of a camera or capture card that keeps its device open while the source exists,
/// even while no scene that is shown has it: a boolean, StreamGG's own, off when it is missing.
pub const KEEP_ACTIVE: &str = "keep_active";

/// Frames a second, as a fraction. Two rates are equal when they are the same to a hundredth of a
/// frame: a device and a saved setting write the same rate in different fractions.
#[derive(Debug, Clone, Copy)]
pub struct FrameRate {
    pub num: u32,
    pub den: u32,
}

impl FrameRate {
    /// Frames in a hundred seconds: 2997 for 29.97 frames a second.
    pub fn hundredths(self) -> u32 {
        let den = u64::from(self.den.max(1));
        let rate = (u64::from(self.num) * 100 + den / 2) / den;
        u32::try_from(rate).unwrap_or(u32::MAX)
    }
}

impl PartialEq for FrameRate {
    fn eq(&self, other: &Self) -> bool {
        self.hundredths() == other.hundredths()
    }
}

/// One mode a camera or capture card offers.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CameraMode {
    pub size: (u32, u32),
    pub rate: FrameRate,
    /// The video format's name ("NV12", "MJPEG"), the same in every language. `None` for one that
    /// settings cannot name: only a choice without a format opens it.
    pub format: Option<&'static str>,
}

/// The mode a source's settings ask for.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CameraChoice {
    pub size: (u32, u32),
    /// `None` is automatic: the highest the canvas can show.
    pub rate: Option<FrameRate>,
    /// `None` is automatic.
    pub format: Option<&'static str>,
}

/// The source type of cameras and capture cards on Windows.
const DSHOW: &str = "dshow_input";

/// The formats that settings can name, each with its number in the settings of `obs_id`.
fn formats(obs_id: &str) -> &'static [(&'static str, i64)] {
    match obs_id {
        DSHOW => &[
            ("ARGB", 100),
            ("XRGB", 101),
            ("RGB24", 102),
            ("I420", 200),
            ("NV12", 201),
            ("YV12", 202),
            ("Y800", 203),
            ("P010", 204),
            ("YVYU", 300),
            ("YUY2", 301),
            ("UYVY", 302),
            ("HDYC", 303),
            ("MJPEG", 400),
            ("H264", 401),
            ("HEVC", 402),
        ],
        _ => &[
            ("NV12", 2),
            ("YUY2", 4),
            ("UYVY", 5),
            ("BGRA", 7),
            ("P010", 18),
        ],
    }
}

/// The mode `source` is set to; `None` is automatic: up to 1920 × 1080 at the canvas' frame rate.
/// A choice the device does not offer (any more) is automatic too, each part by itself: without
/// its size all of it, without its format any format, and the nearest frame rate there is.
pub fn camera_choice(source: &Source) -> Option<CameraChoice> {
    choice(&source.obs_id, &source.settings)
}

pub(crate) fn choice(obs_id: &str, settings: &Settings) -> Option<CameraChoice> {
    // Nothing else is read without a size: by its preset a device picks the rest itself.
    let size = stated_size(obs_id, settings)?;
    let number = |key: &str| settings.get(key).and_then(Value::as_i64);
    let (rate, format) = if obs_id == DSHOW {
        // In 100 ns. 0 and -1 are "highest" and "as the canvas".
        let interval = number("frame_interval").and_then(|time| u32::try_from(time).ok());
        let rate = interval.map(|time| (10_000_000, time));
        (rate, number("video_format"))
    } else if settings.get("use_preset") == Some(&Value::Bool(false)) {
        // Whole numbers, which a file may write as `30.0`.
        let part = |key: &str| Some(settings.get("frame_rate")?.get(key)?.as_f64()? as u32);
        let rate = part("numerator").zip(part("denominator"));
        (rate, number("input_format"))
    } else {
        (None, None)
    };
    let known = formats(obs_id).iter();
    Some(CameraChoice {
        size,
        rate: rate
            .filter(|(num, den)| *num > 0 && *den > 0)
            .map(|(num, den)| FrameRate { num, den }),
        format: known
            .filter(|(_, number)| Some(*number) == format)
            .map(|(name, _)| *name)
            .next(),
    })
}

/// The settings that set a camera or capture card to `choice` on this system, or with `None` back
/// to automatic: for [`crate::NewSource::settings`] or a patch of
/// [`crate::Engine::update_source_settings`].
pub fn camera_mode_settings(choice: Option<&CameraChoice>) -> Settings {
    let obs_id = new_source_type(SourceKind::Camera).map_or(DSHOW, |(obs_id, _)| obs_id);
    mode_settings(obs_id, choice)
}

fn mode_settings(obs_id: &str, choice: Option<&CameraChoice>) -> Settings {
    let format = choice.and_then(|choice| {
        let known = formats(obs_id).iter();
        let mut known = known.filter(|(name, _)| Some(*name) == choice.format);
        known.next().map(|(_, number)| *number)
    });
    let rate = choice.and_then(|choice| choice.rate);
    let settings = if obs_id == DSHOW {
        let interval =
            rate.map(|rate| 10_000_000 * u64::from(rate.den) / u64::from(rate.num.max(1)));
        json!({
            "res_type": choice.map(|_| 1),
            "resolution": choice.map(|choice| format!("{}x{}", choice.size.0, choice.size.1)),
            "frame_interval": interval,
            "video_format": format,
        })
    } else {
        // shortcut: a newer OBS names the mode in `supported_format`, a fingerprint of all of the
        // device's format, and does not find it from these keys, which it has from before; write
        // the fingerprint if collections are to go back to OBS on macOS with their mode.
        json!({
            "use_preset": choice.map(|_| false),
            "preset": null,
            "supported_format": null,
            "resolution": choice.map(|choice| {
                json!({ "width": choice.size.0, "height": choice.size.1 }).to_string()
            }),
            "frame_rate": rate.map(|rate| json!({ "numerator": rate.num, "denominator": rate.den })),
            "input_format": format,
        })
    };
    settings.as_object().cloned().unwrap_or_default()
}

/// How useful a rate is on a canvas of `fps` frames a second, higher is better: the most frames,
/// but one above the canvas' (59.94 is 60 for this purpose) is the worse the higher it is.
pub(crate) fn usefulness(rate: FrameRate, fps: u32) -> (bool, u32) {
    match rate.hundredths() {
        rate if rate <= fps.saturating_mul(100).saturating_add(50) => (true, rate),
        rate => (false, u32::MAX - rate),
    }
}

/// The frame rate to recommend for pictures of `size` on a canvas of `fps` frames a second: the
/// highest the canvas can show.
pub fn recommended_rate(modes: &[CameraMode], size: (u32, u32), fps: u32) -> Option<FrameRate> {
    let rates = modes.iter().filter(|mode| mode.size == size);
    rates
        .map(|mode| mode.rate)
        .max_by_key(|rate| usefulness(*rate, fps))
}

/// The picture size to recommend for a `canvas` of `fps` frames a second: one that moves smoothly
/// (at least 24 frames a second), is not larger than the canvas, and fills the most of it. A
/// camera's picture lies on its side, so an upright canvas counts as one too.
pub fn recommended_size(modes: &[CameraMode], canvas: CanvasSize, fps: u32) -> Option<(u32, u32)> {
    let long = u64::from(canvas.width.max(canvas.height)).max(1);
    let short = u64::from(canvas.width.min(canvas.height)).max(1);
    let score = |size: (u32, u32)| {
        let (width, height) = (u64::from(size.0), u64::from(size.1));
        let rate = recommended_rate(modes, size, fps).map_or(0, FrameRate::hundredths);
        let fits = width <= long && height <= short;
        // What is left of it in the canvas' proportions; of two alike, the one that cuts less.
        let kept = width.min(height * long / short) * height.min(width * short / long);
        let area = std::cmp::Reverse(width * height);
        (rate >= 2350, fits, if fits { kept } else { 0 }, area)
    };
    modes
        .iter()
        .map(|mode| mode.size)
        .max_by_key(|size| score(*size))
}

#[cfg(media)]
impl CameraMode {
    /// Whether its pictures are as a graphics card reads them: nothing to decode.
    pub(crate) fn raw(&self) -> bool {
        matches!(self.format, Some("NV12" | "YUY2"))
    }
}

/// Which of `modes` is `choice` on a canvas of `fps` frames a second; `None` when the device does
/// not have the size, and is to be opened as if nothing was chosen. See [`camera_choice`].
#[cfg(media)]
pub(crate) fn chosen(modes: &[CameraMode], choice: &CameraChoice, fps: u32) -> Option<usize> {
    let sized = || {
        let modes = modes.iter().enumerate();
        modes.filter(|(_, mode)| mode.size == choice.size)
    };
    let wanted = |mode: &CameraMode| choice.format.is_some() && mode.format == choice.format;
    let has_format = sized().any(|(_, mode)| wanted(mode));
    let fitting = sized().filter(|(_, mode)| !has_format || wanted(mode));
    let best = match choice.rate {
        Some(rate) => fitting.min_by_key(|(_, mode)| {
            let off = mode.rate.hundredths().abs_diff(rate.hundredths());
            (off, !mode.raw())
        }),
        None => fitting.max_by_key(|(_, mode)| (usefulness(mode.rate, fps), mode.raw())),
    };
    best.map(|(index, _)| index)
}

/// `modes` as they are offered: each once, the largest and fastest first.
#[cfg(media)]
pub(crate) fn offered(mut modes: Vec<CameraMode>) -> Vec<CameraMode> {
    use std::cmp::Reverse;

    modes.retain(|mode| mode.size.0 > 0 && mode.size.1 > 0 && mode.rate.hundredths() > 0);
    modes.sort_by_key(|mode| {
        let area = u64::from(mode.size.0) * u64::from(mode.size.1);
        let rate = mode.rate.hundredths();
        (Reverse((area, mode.size.0, rate)), mode.format)
    });
    modes.dedup();
    modes
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC: &str = "macos-avcapture";

    #[test]
    fn the_recommended_mode_fills_the_canvas_smoothly_and_no_more() {
        let mode = |size, num| CameraMode {
            size,
            rate: rate(num, 1),
            format: None,
        };
        let modes = [
            mode((3840, 2160), 30),
            mode((1920, 1440), 30),
            mode((1920, 1080), 5),
            mode((1280, 960), 30),
            mode((1280, 720), 60),
            mode((1280, 720), 30),
            mode((640, 360), 60),
        ];
        let canvas = |width, height| CanvasSize { width, height };
        // Full HD is there, but at 5 frames a second.
        let full_hd = canvas(1920, 1080);
        assert_eq!(recommended_size(&modes, full_hd, 60), Some((1280, 720)));
        assert_eq!(
            recommended_size(&modes[..2], full_hd, 60),
            Some((1920, 1440))
        );
        assert_eq!(
            recommended_size(&modes, canvas(1080, 1920), 60),
            Some((1280, 720))
        );
        assert_eq!(
            recommended_size(&modes, canvas(3840, 2160), 30),
            Some((3840, 2160))
        );
        assert_eq!(recommended_size(&[], full_hd, 60), None);

        assert_eq!(recommended_rate(&modes, (1280, 720), 60), Some(rate(60, 1)));
        assert_eq!(recommended_rate(&modes, (1280, 720), 30), Some(rate(30, 1)));
        assert_eq!(recommended_rate(&modes, (640, 360), 30), Some(rate(60, 1)));
    }

    fn rate(num: u32, den: u32) -> FrameRate {
        FrameRate { num, den }
    }

    fn read(obs_id: &str, settings: Value) -> Option<CameraChoice> {
        choice(obs_id, settings.as_object().unwrap())
    }

    #[test]
    fn a_mode_goes_into_the_settings_and_comes_back_and_automatic_clears_it() {
        for obs_id in [DSHOW, MAC] {
            for rate in [None, Some(rate(30, 1)), Some(rate(60000, 1001))] {
                for format in [None, Some("NV12"), Some("YUY2")] {
                    let size = (1280, 720);
                    let choice = CameraChoice { size, rate, format };
                    let mut settings = mode_settings(obs_id, Some(&choice));
                    settings.retain(|_, value| !value.is_null());
                    assert_eq!(super::choice(obs_id, &settings), Some(choice));
                    // Every key that was set is reset.
                    let automatic = mode_settings(obs_id, None);
                    assert!(automatic.values().all(Value::is_null));
                    assert!(settings.keys().all(|key| automatic.contains_key(key)));
                }
            }
        }
        assert_eq!(read(DSHOW, json!({})), None);
        assert_eq!(read(MAC, json!({})), None);
    }

    #[test]
    fn the_settings_of_the_scene_collection_format_are_read() {
        let by_hand = |res_type: i64, interval: i64| {
            json!({
                "res_type": res_type,
                "resolution": "1280x720",
                "frame_interval": interval,
                "video_format": 400,
            })
        };
        let choice = |rate, format| {
            let size = (1280, 720);
            Some(CameraChoice { size, rate, format })
        };
        // "Device Default" ignores what else is set.
        assert_eq!(read(DSHOW, by_hand(0, 333_333)), None);
        let at_30 = choice(Some(rate(30, 1)), Some("MJPEG"));
        assert_eq!(read(DSHOW, by_hand(1, 333_333)), at_30);
        // "Match output" and "highest".
        assert_eq!(read(DSHOW, by_hand(1, -1)), choice(None, Some("MJPEG")));
        assert_eq!(read(DSHOW, by_hand(1, 0)), choice(None, Some("MJPEG")));

        let mac = |use_preset: bool| {
            json!({
                "use_preset": use_preset,
                "preset": "AVCaptureSessionPreset1280x720",
                "resolution": "{\"width\":1280,\"height\":720}",
                "frame_rate": { "numerator": 30.0, "denominator": 1.0 },
                "input_format": 2,
            })
        };
        assert_eq!(
            read(MAC, mac(false)),
            choice(Some(rate(30, 1)), Some("NV12"))
        );
        // A preset names a size and nothing more.
        assert_eq!(read(MAC, mac(true)), choice(None, None));
    }

    #[cfg(media)]
    #[test]
    fn a_choice_is_the_mode_it_names_or_the_nearest_the_device_still_has() {
        let mode = |size, num, format| CameraMode {
            size,
            rate: rate(num, 1),
            format: Some(format),
        };
        let (hd, full) = ((1280, 720), (1920, 1080));
        let modes = [
            mode(full, 5, "YUY2"),
            mode(full, 30, "MJPEG"),
            mode(full, 60, "MJPEG"),
            mode(hd, 30, "YUY2"),
            mode(hd, 30, "MJPEG"),
        ];
        let pick = |size, rate: Option<u32>, format, fps| {
            let rate = rate.map(|num| self::rate(num, 1));
            chosen(&modes, &CameraChoice { size, rate, format }, fps)
        };
        assert_eq!(pick(full, Some(30), Some("MJPEG"), 60), Some(1));
        assert_eq!(pick(full, Some(5), Some("YUY2"), 60), Some(0));
        // Automatic parts: as fast as the canvas; of two alike, the one with nothing to decode.
        assert_eq!(pick(full, None, None, 60), Some(2));
        assert_eq!(pick(full, None, None, 30), Some(1));
        assert_eq!(pick(full, None, Some("YUY2"), 60), Some(0));
        assert_eq!(pick(hd, Some(30), None, 60), Some(3));
        // Parts the device does not have: another format, the nearest rate.
        assert_eq!(pick(hd, Some(30), Some("NV12"), 60), Some(3));
        assert_eq!(pick(hd, Some(60), Some("MJPEG"), 60), Some(4));
        // No such size: automatic.
        assert_eq!(pick((3840, 2160), Some(30), Some("MJPEG"), 60), None);
        assert_eq!(pick((0, 0), None, None, 60), None);
    }

    #[cfg(media)]
    #[test]
    fn modes_are_offered_once_and_the_largest_first() {
        let mode = |size, num, den, format| CameraMode {
            size,
            rate: rate(num, den),
            format,
        };
        let native = vec![
            mode((640, 480), 30, 1, Some("YUY2")),
            mode((1920, 1080), 30, 1, Some("NV12")),
            mode((0, 0), 30, 1, Some("NV12")),
            mode((1920, 1080), 10_000_000, 166_667, Some("NV12")),
            mode((1920, 1080), 10_000_000, 333_333, Some("NV12")),
            mode((1920, 1080), 30000, 1001, Some("NV12")),
            mode((640, 480), 0, 0, Some("YUY2")),
        ];
        let expected = [
            mode((1920, 1080), 60, 1, Some("NV12")),
            mode((1920, 1080), 30, 1, Some("NV12")),
            mode((1920, 1080), 2997, 100, Some("NV12")),
            mode((640, 480), 30, 1, Some("YUY2")),
        ];
        assert_eq!(offered(native), expected);
    }
}
