//! The fader scale: dB on the screen, linear gain in the engine.

/// The fader range in dB. The engine's gain is linear (`1.0` is 0 dB) and tops out at +26 dB.
pub const MIN_DB: f32 = -60.;
pub const MAX_DB: f32 = 12.;

fn clamp(db: f32) -> f32 {
    db.clamp(MIN_DB, MAX_DB)
}

/// The fader position for an engine gain, to 0.1 dB; silence and anything at or below the floor
/// sit at the floor.
pub fn gain_to_db(gain: f64) -> f32 {
    if gain <= 0. {
        return MIN_DB;
    }
    clamp(((200. * gain.log10()).round() / 10.) as f32)
}

/// The engine gain for a fader position; the floor means silence.
pub fn db_to_gain(db: f32) -> f64 {
    if db <= MIN_DB {
        0.
    } else {
        10f64.powf(f64::from(db) / 20.)
    }
}

/// `−6.0 dB`, `+3.5 dB`, `0.0 dB`; the floor is `−∞ dB` (silence).
pub fn format_volume(db: f32) -> String {
    if db <= MIN_DB {
        return "−∞ dB".into();
    }
    let fixed = format!("{:.1}", db.abs());
    if fixed == "0.0" {
        return "0.0 dB".into();
    }
    format!("{}{fixed} dB", if db < 0. { "−" } else { "+" })
}

/// A typed volume: `-6`, `−6`, `-6.5 dB`, `+3`, `3`, `0`, or `-inf` / `−∞` for silence. Commas
/// count as decimal points. `None` for anything else or a value outside the fader range.
pub fn parse_volume(text: &str) -> Option<f32> {
    let value = text.trim().to_lowercase();
    let value = value.strip_suffix("db").unwrap_or(&value).trim();
    let value = value.replace('−', "-").replace(',', ".");
    if matches!(value.as_str(), "-inf" | "-∞" | "-infinity") {
        return Some(MIN_DB);
    }
    let digits = value.strip_prefix(['+', '-']).unwrap_or(&value);
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, "0"));
    let plain = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    if !plain(whole) || !plain(fraction) {
        return None;
    }
    let db = (value.parse::<f32>().ok()? * 10.).round() / 10.;
    (MIN_DB..=MAX_DB).contains(&db).then_some(db)
}

/// One fader step: `delta` dB from `db`, kept in range and on the 0.1 dB grid.
pub fn step_db(db: f32, delta: f32) -> f32 {
    clamp(((db + delta) * 10.).round() / 10.)
}

/// What a key does to a focused fader, in dB: arrows 1 dB (0.1 dB with Shift), Page Up and Page
/// Down 6 dB; `None` for any other key (Home and End are the slider's).
pub fn key_delta(keystroke: &gpui::Keystroke) -> Option<f32> {
    let m = &keystroke.modifiers;
    if m.alt || m.control || m.platform {
        return None;
    }
    let arrow = if m.shift { 0.1 } else { 1. };
    match (keystroke.key.as_str(), m.shift) {
        ("up" | "right", _) => Some(arrow),
        ("down" | "left", _) => Some(-arrow),
        ("pageup", false) => Some(6.),
        ("pagedown", false) => Some(-6.),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_move_a_fader_a_db_an_arrow_and_six_a_page() {
        let key = |text: &'static str| key_delta(&gpui::Keystroke::parse(text).unwrap());
        assert_eq!(key("up"), Some(1.));
        assert_eq!(key("left"), Some(-1.));
        assert_eq!(key("shift-down"), Some(-0.1));
        assert_eq!(key("pageup"), Some(6.));
        assert_eq!(key("pagedown"), Some(-6.));
        assert_eq!(key("shift-pageup"), None);
        assert_eq!(key("alt-up"), None);
        assert_eq!(key("home"), None);
    }

    #[test]
    fn parses_typed_volumes_and_formats_them_to_a_tenth_of_a_db() {
        let typed = [
            "-6",
            "−6,5 dB",
            "+3",
            "0",
            "-inf",
            "12",
            "-60",
            "13",
            "-61",
            "abc",
            "",
            "1.",
            "--2",
        ];
        assert_eq!(
            typed.map(parse_volume),
            [
                Some(-6.),
                Some(-6.5),
                Some(3.),
                Some(0.),
                Some(-60.),
                Some(12.),
                Some(-60.),
                None,
                None,
                None,
                None,
                None,
                None
            ]
        );
        assert_eq!(
            [
                format_volume(-6.),
                format_volume(3.26),
                format_volume(-0.04),
                format_volume(-60.)
            ],
            ["−6.0 dB", "+3.3 dB", "0.0 dB", "−∞ dB"]
        );
        assert_eq!([gain_to_db(0.5), gain_to_db(0.)], [-6., -60.]);
        assert_eq!(db_to_gain(-60.), 0.);
        assert_eq!(step_db(11.95, 0.1), 12.);
    }
}
