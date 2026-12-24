//! The audio meter frame: one message with the levels of every mixer channel.
//!
//! The media backend produces one frame about 30 times a second and the shell forwards it as the
//! `audio-meters` event. The mixer draws all of it on one `<canvas>`; levels never go through UI
//! state or one DOM node per channel (CLAUDE.md, Hard rules). Nothing produces frames in a build without a
//! media backend, and nothing may fake them.
//!
//! # Layout
//!
//! ```text
//! byte 0        format version, currently 1
//! byte 1        channel count N (0 to 255)
//! then N records of 8 bytes each:
//!   bytes 0..4  source id, u32 little-endian; 0 is the stream mix (what viewers hear)
//!   byte  4     peak, left
//!   byte  5     peak, right
//!   byte  6     RMS, left
//!   byte  7     RMS, right
//! ```
//!
//! A level byte `v` means `-v / 2` dBFS: `0` is full scale (clipping), `254` is -127 dBFS, and
//! `255` is silence. Mono sources repeat the same value left and right. A channel that is missing
//! from a frame has no signal to show.

use crate::SourceId;

pub const METER_FRAME_VERSION: u8 = 1;

/// The id the stream mix uses in a meter frame.
pub const STREAM_MIX: SourceId = SourceId(0);

/// The levels of one mixer channel, in dBFS. Use `f32::NEG_INFINITY` for silence.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ChannelLevels {
    pub source: SourceId,
    /// Left and right peak.
    pub peak: [f32; 2],
    /// Left and right RMS.
    pub rms: [f32; 2],
}

/// Encodes one meter frame. Channels beyond the 255th do not fit in a frame and are left out.
pub fn encode_meter_frame(channels: &[ChannelLevels]) -> Vec<u8> {
    let channels = &channels[..channels.len().min(usize::from(u8::MAX))];
    let mut frame = Vec::with_capacity(2 + channels.len() * 8);
    frame.push(METER_FRAME_VERSION);
    frame.push(channels.len() as u8);
    for channel in channels {
        frame.extend_from_slice(&channel.source.0.to_le_bytes());
        frame.extend(channel.peak.iter().chain(&channel.rms).map(|db| level(*db)));
    }
    frame
}

fn level(db: f32) -> u8 {
    if db.is_nan() || db <= -127.25 {
        return 255;
    }
    (-db * 2.0).round().clamp(0.0, 254.0) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_is_a_header_and_eight_bytes_per_channel() {
        let frame = encode_meter_frame(&[
            ChannelLevels {
                source: STREAM_MIX,
                peak: [0.0, -6.0],
                rms: [-12.5, f32::NEG_INFINITY],
            },
            ChannelLevels {
                source: SourceId(0x0102_0304),
                peak: [3.0, -127.0],
                rms: [-200.0, f32::NAN],
            },
        ]);

        // The same bytes are decoded in `src/state/meters.test.ts`.
        assert_eq!(
            frame,
            [
                1, 2, // version, channel count
                0, 0, 0, 0, 0, 12, 25, 255, // stream mix
                4, 3, 2, 1, 0, 254, 255, 255, // above full scale clamps to 0
            ]
        );
    }

    #[test]
    fn an_empty_mixer_is_a_two_byte_frame() {
        assert_eq!(encode_meter_frame(&[]), [1, 0]);
    }
}
