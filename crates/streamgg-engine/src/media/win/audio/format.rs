//! What the Windows audio code works out without asking Windows anything: the encoder's bit
//! rates, its decoder configuration, the samples it is given, and which window a source's
//! settings mean.
//!
//! This file names nothing outside itself and the standard library, so that its tests run on
//! any machine as soon as a module there names it with `#[path]`, not only where the Windows
//! layer is built.

/// The bit rates Microsoft's AAC encoder has for mono and stereo, in kbit/s: the 12000, 16000,
/// 20000 and 24000 bytes a second its `MF_MT_AUDIO_AVG_BYTES_PER_SECOND` takes ("AAC Encoder",
/// Microsoft Learn). For 5.1 it has six times each.
pub(super) const KBPS: [u32; 4] = [96, 128, 160, 192];

/// The bit rate the encoder has for this many channels that is nearest to `wanted`; of two as near,
/// the lower.
pub(super) fn nearest_kbps(wanted: u32, channels: usize) -> u32 {
    let rates = KBPS.map(|rate| if channels == 6 { rate * 6 } else { rate });
    let nearest = rates.into_iter().min_by_key(|rate| rate.abs_diff(wanted));
    nearest.unwrap_or(rates[0])
}

/// What the `MF_MT_USER_DATA` of the encoder's output type starts with: the fields of
/// `HEAACWAVEINFO` after its `WAVEFORMATEX`. `wPayloadType`, `wAudioProfileLevelIndication`,
/// `wStructType` and `wReserved1` are two bytes each, `dwReserved2` is four.
const WAVE_INFO: usize = 12;

/// The `AudioSpecificConfig` in the `MF_MT_USER_DATA` of an AAC media type: what follows the
/// fields of `HEAACWAVEINFO`. `None` when the data is something else.
pub(super) fn audio_specific_config(user_data: &[u8]) -> Option<&[u8]> {
    let (info, config) = user_data.split_at_checked(WAVE_INFO)?;
    // `wStructType` 0 says that an AudioSpecificConfig follows, which is two bytes at least.
    (info[4..6] == [0, 0] && config.len() >= 2).then_some(config)
}

/// Writes `block` into `out` as the 16-bit PCM the encoder takes, two little-endian bytes a
/// sample. A sample beyond full scale becomes full scale, and one that is not a number silence.
pub(super) fn write_pcm16(block: &[f32], out: &mut [u8]) {
    for (sample, bytes) in block.iter().zip(out.as_chunks_mut::<2>().0) {
        // `as` stops at the ends of `i16` and makes NaN zero.
        *bytes = ((sample * 32768.0).round() as i16).to_le_bytes();
    }
}

/// The window a `window` setting describes: the same setting, read by the same rules, as a
/// window capture's (`screen.rs`), whose own reader is private to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Wanted {
    /// The setting as it is written: what a process found for it is remembered under.
    pub setting: String,
    pub title: String,
    pub class: String,
    pub executable: String,
    must: Must,
}

/// What of a window has to be the same for it to be the one wanted, besides its program: the
/// `priority` key of the scene collection format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Must {
    /// 0, and no priority: the title.
    Title,
    /// 1: the window class.
    Class,
    /// 2: nothing more; any window of the program will do.
    Program,
}

/// Reads a `window` setting, `title:class:executable` with `:` written as `#3A` and `#` as
/// `#22` in each part, and the `priority` beside it. `None` when it does not have the three
/// parts.
pub(super) fn wanted(window: &str, priority: Option<i64>) -> Option<Wanted> {
    let mut parts = window
        .split(':')
        .map(|part| part.replace("#3A", ":").replace("#22", "#"));
    let (title, class, executable) = (parts.next()?, parts.next()?, parts.next()?);
    Some(Wanted {
        setting: window.to_owned(),
        title,
        class,
        executable,
        must: match priority {
            Some(1) => Must::Class,
            Some(2) => Must::Program,
            _ => Must::Title,
        },
    })
}

impl Wanted {
    /// How well a window with this title and class fits, once its program is the wanted one;
    /// `None` when it is not the window meant. A window that shares only the program is never
    /// meant unless the settings ask for exactly that.
    pub(super) fn fit(&self, title: &str, class: &str) -> Option<u32> {
        let (same_title, same_class) = (title == self.title, class == self.class);
        let meant = match self.must {
            Must::Title => same_title,
            Must::Class => same_class,
            // Windows whose program the system does not name all look alike here.
            Must::Program => !self.executable.is_empty() || same_class,
        };
        meant.then_some(u32::from(same_class) * 2 + u32::from(same_title))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bit_rate_the_encoder_does_not_have_becomes_the_nearest_it_has() {
        for (wanted, used) in [
            (0, 96),
            (64, 96),
            (96, 96),
            (111, 96),
            (112, 96),
            (113, 128),
            (128, 128),
            (150, 160),
            (160, 160),
            (177, 192),
            (320, 192),
            (u32::MAX, 192),
        ] {
            assert_eq!(nearest_kbps(wanted, 2), used, "{wanted} kbit/s");
            assert_eq!(nearest_kbps(wanted, 1), used, "{wanted} kbit/s");
        }
        // 5.1 starts at 576.
        for (wanted, used) in [(160, 576), (320, 576), (700, 768), (u32::MAX, 1152)] {
            assert_eq!(nearest_kbps(wanted, 6), used, "{wanted} kbit/s");
        }
    }

    #[test]
    fn the_audio_specific_config_follows_the_wave_info_in_the_user_data() {
        // Microsoft's own example ("AAC Encoder"): raw AAC, profile 0x29, then AAC-LC at
        // 44.1 kHz in stereo.
        let example = [
            0x00, 0x00, 0x29, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x12, 0x10,
        ];
        assert_eq!(audio_specific_config(&example), Some(&[0x12, 0x10][..]));
        // What the engine encodes: AAC-LC (2), 48 kHz (index 3), two channels.
        let mut ours = example;
        ours[12..].copy_from_slice(&[0x11, 0x90]);
        assert_eq!(audio_specific_config(&ours), Some(&[0x11, 0x90][..]));
        // A longer configuration (HE-AAC signals its extension) is kept whole.
        let longer = [&example[..12], &[0x13, 0x10, 0x56, 0xe5, 0x98]].concat();
        assert_eq!(audio_specific_config(&longer), Some(&longer[12..]));

        // Cut short, the bare configuration, and a StreamMuxConfig (`wStructType` 1).
        assert_eq!(audio_specific_config(&example[..13]), None);
        assert_eq!(audio_specific_config(&example[..12]), None);
        assert_eq!(audio_specific_config(&[0x11, 0x90]), None);
        assert_eq!(audio_specific_config(&[]), None);
        let mut mux = example;
        mux[4] = 1;
        assert_eq!(audio_specific_config(&mux), None);
    }

    #[test]
    fn samples_become_16_bit_pcm_and_stop_at_full_scale() {
        let block = [
            0.0,
            0.5,
            -0.5,
            1.0,
            -1.0,
            1.5,
            -7.0,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::NAN,
            1.0 / 32768.0,
            0.4 / 32768.0,
        ];
        let mut bytes = [0xaa_u8; 24];
        write_pcm16(&block, &mut bytes);
        let written = bytes.as_chunks::<2>().0.iter().copied();
        let samples: Vec<i16> = written.map(i16::from_le_bytes).collect();
        assert_eq!(
            samples,
            [
                0, 16384, -16384, 32767, -32768, 32767, -32768, 32767, -32768, 0, 1, 0
            ]
        );

        // Little-endian, and nothing is written past either end.
        let mut bytes = [0xaa_u8; 5];
        write_pcm16(&[0.25, 0.25, 0.25, 0.25], &mut bytes);
        assert_eq!(bytes, [0x00, 0x20, 0x00, 0x20, 0xaa]);
        let mut bytes = [0xaa_u8; 4];
        write_pcm16(&[-1.0], &mut bytes);
        assert_eq!(bytes, [0x00, 0x80, 0xaa, 0xaa]);
    }

    #[test]
    fn a_window_setting_keeps_colons_and_hashes_of_its_parts() {
        let setting = "C#3A\\notes #223A.txt - Editor:Editor#22Class:editor.exe";
        let read = wanted(setting, None).unwrap();
        assert_eq!(read.setting, setting);
        assert_eq!(read.title, "C:\\notes #3A.txt - Editor");
        assert_eq!(read.class, "Editor#Class");
        assert_eq!(read.executable, "editor.exe");
        assert_eq!(wanted("only:two", None), None);
        assert_eq!(wanted("", Some(2)), None);
    }

    #[test]
    fn another_window_of_the_program_is_taken_only_when_the_settings_say_so() {
        let setting = "Inbox:Mail:mail.exe";
        // Without a priority, and with priority 0, the title decides.
        for by_title in [wanted(setting, None), wanted(setting, Some(0))] {
            let by_title = by_title.unwrap();
            assert_eq!(by_title.fit("Inbox", "Mail"), Some(3));
            assert_eq!(by_title.fit("Inbox", "Dialog"), Some(1));
            assert_eq!(by_title.fit("Sent", "Mail"), None);
            assert_eq!(by_title.fit("Sent", "Dialog"), None);
        }
        let by_class = wanted(setting, Some(1)).unwrap();
        assert_eq!(by_class.fit("Inbox", "Mail"), Some(3));
        assert_eq!(by_class.fit("Sent", "Mail"), Some(2));
        assert_eq!(by_class.fit("Inbox", "Dialog"), None);
        // Priority 2 asks for any window of the program, and prefers the same one.
        let by_program = wanted(setting, Some(2)).unwrap();
        assert_eq!(by_program.fit("Inbox", "Mail"), Some(3));
        assert_eq!(by_program.fit("Sent", "Dialog"), Some(0));
        // Not when the program has no name: that would be any window whose program is hidden.
        let nameless = wanted("Inbox:Mail:", Some(2)).unwrap();
        assert_eq!(nameless.fit("Sent", "Dialog"), None);
        assert_eq!(nameless.fit("Sent", "Mail"), Some(2));
    }
}
