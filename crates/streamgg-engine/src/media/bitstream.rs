//! Bitstream plumbing shared by the platform encoders, for the codecs the engine encodes. The
//! files and protocols the engine writes want H.264 and HEVC with each NAL unit behind its length
//! and the parameter sets in a configuration record (`avcC`, `hvcC`), and AV1 as the OBUs of a
//! temporal unit without its delimiter, with the sequence header in an `av1C`. Some encoders
//! hand out a start-code stream (Annex B) or a stream with delimiters instead.

// VideoToolbox hands out length-prefixed packets and its own records; only the Windows encoders
// need the Annex B side and the records built here.
#![cfg_attr(target_os = "macos", allow(dead_code))]

use crate::VideoCodec;

/// The H.264 NAL unit types this module tells apart.
const SPS: u8 = 7;
const PPS: u8 = 8;
/// Access unit delimiter: framing a length-prefixed stream does not need.
const AUD: u8 = 9;
/// A slice of an IDR picture: a keyframe.
const IDR: u8 = 5;
/// The HEVC NAL unit types: the parameter sets, the delimiter, and the pictures decoding can
/// start at (IRAP).
const HEVC_VPS: u8 = 32;
const HEVC_SPS: u8 = 33;
const HEVC_PPS: u8 = 34;
const HEVC_AUD: u8 = 35;
const HEVC_IRAP: std::ops::RangeInclusive<u8> = 16..=23;
/// The AV1 OBU types.
const OBU_SEQUENCE_HEADER: u8 = 1;
const OBU_TEMPORAL_DELIMITER: u8 = 2;

/// The NAL units of an Annex B stream, without their start codes (`00 00 01` or `00 00 00 01`).
pub(crate) fn nal_units(stream: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = stream;
    let mut started = false;
    std::iter::from_fn(move || {
        loop {
            if !started {
                let start = rest.windows(3).position(|bytes| bytes == [0, 0, 1])?;
                rest = &rest[start + 3..];
                started = true;
            }
            let end = rest.windows(3).position(|bytes| bytes == [0, 0, 1]);
            let (unit, next) = match end {
                Some(end) => (&rest[..end], &rest[end + 3..]),
                None => (rest, &rest[rest.len()..]),
            };
            started = end.is_some();
            rest = next;
            // What precedes a start code is padding: the zero of a four-byte start code, and
            // `trailing_zero_8bits`.
            let unit = match unit.iter().rposition(|byte| *byte != 0) {
                Some(last) => &unit[..=last],
                None => &[],
            };
            if !unit.is_empty() {
                return Some(unit);
            }
            if !started {
                return None;
            }
        }
    })
}

/// The channels of the AAC an `AudioSpecificConfig` describes (ISO/IEC 14496-3): stereo when it
/// does not say, which none of the engine's encoders does.
pub(crate) fn aac_channels(config: &[u8]) -> u32 {
    // Five bits of object type, four of sampling frequency, four of channel configuration.
    match config.get(1).map(|byte| byte >> 3 & 0xf) {
        Some(channels @ 1..=6) => channels.into(),
        // 7.1, with its two extra channels in front, at the back or above.
        Some(7 | 12 | 14) => 8,
        _ => 2,
    }
}

/// One OBU of an AV1 stream.
struct Obu<'a> {
    kind: u8,
    /// All of it: header, size and payload.
    bytes: &'a [u8],
    payload: &'a [u8],
}

/// The OBUs of an AV1 stream in the low-overhead format: one after the other, each with its
/// size (the last may go without and reaches to the end). Ends at an OBU that is cut off.
fn obus(mut stream: &[u8]) -> impl Iterator<Item = Obu<'_>> {
    std::iter::from_fn(move || {
        let header = *stream.first()?;
        // After the header: a byte of extension when it says so.
        let mut at = 1 + usize::from(header & 0x04 != 0);
        let size = if header & 0x02 == 0 {
            stream.len().checked_sub(at)?
        } else {
            // LEB128, at most four bytes of it: an OBU is far below 256 MB.
            let (mut size, mut shift) = (0, 0);
            loop {
                let byte = *stream.get(at)?;
                at += 1;
                size |= usize::from(byte & 0x7F) << shift;
                if byte & 0x80 == 0 {
                    break size;
                }
                shift += 7;
                if shift > 21 {
                    return None;
                }
            }
        };
        let (bytes, rest) = stream.split_at_checked(at.checked_add(size)?)?;
        stream = rest;
        Some(Obu {
            kind: (header >> 3) & 0x0F,
            bytes,
            payload: &bytes[at..],
        })
    })
}

/// The parameter sets an encoder sent in its stream.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ParameterSets {
    /// HEVC only.
    pub vps: Option<Vec<u8>>,
    /// For AV1: the sequence header OBU.
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
}

/// What a NAL unit is to this module.
#[derive(PartialEq, Eq)]
enum Unit {
    Vps,
    Sps,
    Pps,
    Delimiter,
    /// A slice of a picture decoding can start at.
    Keyframe,
    Other,
}

/// What the NAL unit `unit`, which is not empty, of an H.264 or HEVC stream is.
fn unit_kind(codec: VideoCodec, unit: &[u8]) -> Unit {
    match codec {
        VideoCodec::H264 => match unit[0] & 0x1F {
            SPS => Unit::Sps,
            PPS => Unit::Pps,
            AUD => Unit::Delimiter,
            IDR => Unit::Keyframe,
            _ => Unit::Other,
        },
        _ => match (unit[0] >> 1) & 0x3F {
            HEVC_VPS => Unit::Vps,
            HEVC_SPS => Unit::Sps,
            HEVC_PPS => Unit::Pps,
            HEVC_AUD => Unit::Delimiter,
            kind if HEVC_IRAP.contains(&kind) => Unit::Keyframe,
            _ => Unit::Other,
        },
    }
}

/// Appends one NAL unit of filler data to the packet `out`, `bytes` long with its length: what
/// an H.264 or HEVC decoder skips, for an encoder that has no constant bitrate of its own.
/// Nothing when `bytes` is less than the smallest such unit, or the codec is AV1.
// Only the macOS encoder needs it: Media Foundation's encoders are given a buffer size instead.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn fill(codec: VideoCodec, bytes: usize, out: &mut Vec<u8>) {
    // Filler data: type 12 in H.264, 38 in HEVC (layer 0, temporal id 0).
    let header: &[u8] = match codec {
        VideoCodec::H264 => &[12],
        VideoCodec::Hevc => &[38 << 1, 1],
        VideoCodec::Av1 => return,
    };
    // The length, the header and the bit that ends the unit.
    let Some(ones) = bytes.checked_sub(4 + header.len() + 1) else {
        return;
    };
    let length = (header.len() + ones + 1) as u32;
    out.extend_from_slice(&length.to_be_bytes());
    out.extend_from_slice(header);
    out.resize(out.len() + ones, 0xFF);
    out.push(0x80);
}

/// Appends what an encoder put out for one frame, `stream`, to `out` as a packet of the engine
/// (see `Packet::data`), and returns the parameter sets that were in it, for [`config`].
///
/// H.264 and HEVC come as Annex B: every NAL unit goes behind its length in four big-endian
/// bytes, and parameter sets and delimiters are left out of `out`. AV1 comes as OBUs with their
/// sizes: all of them stay but the temporal delimiters.
pub(crate) fn packet(codec: VideoCodec, stream: &[u8], out: &mut Vec<u8>) -> ParameterSets {
    let mut sets = ParameterSets::default();
    if codec == VideoCodec::Av1 {
        for obu in obus(stream) {
            match obu.kind {
                OBU_TEMPORAL_DELIMITER => continue,
                OBU_SEQUENCE_HEADER => sets.sps = Some(obu.bytes.to_vec()),
                _ => {}
            }
            out.extend_from_slice(obu.bytes);
        }
        return sets;
    }
    for unit in nal_units(stream) {
        match unit_kind(codec, unit) {
            Unit::Vps => sets.vps = Some(unit.to_vec()),
            Unit::Sps => sets.sps = Some(unit.to_vec()),
            Unit::Pps => sets.pps = Some(unit.to_vec()),
            Unit::Delimiter => {}
            Unit::Keyframe | Unit::Other => {
                // A NAL unit is far below 4 GB: an encoder's whole frame is.
                out.extend_from_slice(&(unit.len() as u32).to_be_bytes());
                out.extend_from_slice(unit);
            }
        }
    }
    sets
}

/// [`packet`] for H.264: Annex B to AVCC.
// The Windows encoders call `packet` with their codec; the tests of H.264 are as they were.
#[cfg(test)]
pub(crate) fn annex_b_to_avcc(stream: &[u8], out: &mut Vec<u8>) -> ParameterSets {
    packet(VideoCodec::H264, stream, out)
}

/// Whether decoding can start at the packet `data`, as [`packet`] leaves it: an H.264 access
/// unit with a slice of an IDR picture, an HEVC one with a slice of an IRAP picture, an AV1
/// temporal unit with a sequence header (an encoder sends one with every key frame).
pub(crate) fn is_keyframe(codec: VideoCodec, mut data: &[u8]) -> bool {
    if codec == VideoCodec::Av1 {
        return obus(data).any(|obu| obu.kind == OBU_SEQUENCE_HEADER);
    }
    while let Some((length, rest)) = data.split_first_chunk::<4>() {
        let length = u32::from_be_bytes(*length) as usize;
        // A length that reaches past the end is not followed.
        let Some((unit, rest)) = rest.split_at_checked(length) else {
            return false;
        };
        if !unit.is_empty() && unit_kind(codec, unit) == Unit::Keyframe {
            return true;
        }
        data = rest;
    }
    false
}

/// The decoder configuration record of `codec` for the parameter sets [`packet`] found: what
/// `Encoded::Header` carries. `None` while a set is missing, or when one is not what it says.
pub(crate) fn config(codec: VideoCodec, sets: &ParameterSets) -> Option<Vec<u8>> {
    let sps = sets.sps.as_deref()?;
    match codec {
        VideoCodec::H264 => avc_config(sps, sets.pps.as_deref()?),
        VideoCodec::Hevc => hevc_config(sets.vps.as_deref()?, sps, sets.pps.as_deref()?),
        VideoCodec::Av1 => av1_config(sps),
    }
}

/// The `AVCDecoderConfigurationRecord` (ISO/IEC 14496-15, "avcC") for one SPS and one PPS, with
/// four-byte NAL lengths. `None` when a set is too short or too long to be one.
pub(crate) fn avc_config(sps: &[u8], pps: &[u8]) -> Option<Vec<u8>> {
    let length = |set: &[u8]| u16::try_from(set.len()).ok();
    if sps.len() < 4 || pps.is_empty() {
        return None;
    }
    let mut record = vec![1, sps[1], sps[2], sps[3], 0xFF, 0xE1];
    record.extend_from_slice(&length(sps)?.to_be_bytes());
    record.extend_from_slice(sps);
    record.push(1);
    record.extend_from_slice(&length(pps)?.to_be_bytes());
    record.extend_from_slice(pps);
    // The high profiles carry the chroma format and bit depths: 4:2:0 at 8 bits is all the
    // engine's encoders are asked for.
    if matches!(sps[1], 100 | 110 | 122 | 144) {
        record.extend_from_slice(&[0xFC | 1, 0xF8, 0xF8, 0]);
    }
    Some(record)
}

/// Reads a bitstream's syntax elements: bits, most significant first.
struct Bits<'a> {
    data: &'a [u8],
    /// The next bit, counted from the start of `data`.
    at: usize,
}

impl Bits<'_> {
    /// The next `count` bits (32 at most) as a number. `None` past the end, here and below.
    fn bits(&mut self, count: usize) -> Option<u32> {
        let mut value = 0;
        for _ in 0..count {
            let byte = *self.data.get(self.at / 8)?;
            value = value << 1 | u32::from(byte >> (7 - self.at % 8) & 1);
            self.at += 1;
        }
        Some(value)
    }

    fn flag(&mut self) -> Option<bool> {
        Some(self.bits(1)? == 1)
    }

    fn skip(&mut self, count: usize) -> Option<()> {
        self.at += count;
        (self.at <= self.data.len() * 8).then_some(())
    }

    /// An unsigned Exp-Golomb number: `ue(v)` of H.264 and HEVC, `uvlc()` of AV1.
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
        }
        // More zeros than a number has bits: not one the engine's streams hold.
        (zeros < 32).then_some(())?;
        Some((1 << zeros) - 1 + self.bits(zeros)?)
    }
}

/// The `HEVCDecoderConfigurationRecord` (ISO/IEC 14496-15, "hvcC") for one VPS, one SPS and one
/// PPS, with four-byte NAL lengths. Profile, tier, level, chroma format and bit depths are read
/// from the SPS. `None` when a set is not one.
pub(crate) fn hevc_config(vps: &[u8], sps: &[u8], pps: &[u8]) -> Option<Vec<u8>> {
    if vps.is_empty() || pps.is_empty() {
        return None;
    }
    // The SPS behind its two bytes of NAL header, without the bytes that keep start codes out
    // of a NAL unit (the `03` of `00 00 03`).
    let mut rbsp = Vec::with_capacity(sps.len());
    let mut zeros = 0;
    for byte in sps.get(2..)? {
        if zeros >= 2 && *byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if *byte == 0 { zeros + 1 } else { 0 };
        rbsp.push(*byte);
    }
    // After sps_video_parameter_set_id.
    let mut bits = Bits { data: &rbsp, at: 4 };
    let sub_layers = bits.bits(3)? as usize; // sps_max_sub_layers_minus1
    let nested = bits.bits(1)? as u8; // sps_temporal_id_nesting_flag
    // profile_tier_level starts with the general profile space, tier, profile, compatibility
    // flags, constraint flags and level: twelve whole bytes, which the record has as they are.
    let general = rbsp.get(1..13)?;
    bits.skip(96)?;
    // Then what each sub-layer has of its own (a profile of 88 bits, a level of 8), behind the
    // flags that say so, which come in eights.
    let mut own = 0;
    for _ in 0..sub_layers {
        own += 88 * bits.bits(1)? as usize + 8 * bits.bits(1)? as usize;
    }
    if sub_layers > 0 {
        bits.skip(2 * (8 - sub_layers))?;
    }
    bits.skip(own)?;
    bits.ue()?; // sps_seq_parameter_set_id
    let chroma = bits.ue()?; // chroma_format_idc
    if chroma == 3 {
        bits.skip(1)?; // separate_colour_plane_flag
    }
    bits.ue()?; // pic_width_in_luma_samples
    bits.ue()?; // pic_height_in_luma_samples
    if bits.flag()? {
        // conformance_window_flag: its four offsets.
        for _ in 0..4 {
            bits.ue()?;
        }
    }
    let (luma, chroma_depth) = (bits.ue()?, bits.ue()?); // bit_depth_*_minus8
    if chroma > 3 || luma > 7 || chroma_depth > 7 {
        return None;
    }

    let mut record = vec![1];
    record.extend_from_slice(general);
    record.extend_from_slice(&[
        // min_spatial_segmentation_idc and parallelismType: not known, which 0 says.
        0xF0,
        0,
        0xFC,
        0xFC | chroma as u8,
        0xF8 | luma as u8,
        0xF8 | chroma_depth as u8,
        // avgFrameRate and constantFrameRate: not said.
        0,
        0,
        // The temporal layers, whether they nest, and four-byte NAL lengths.
        (sub_layers as u8 + 1) << 3 | nested << 2 | 3,
        3,
    ]);
    for (kind, set) in [(HEVC_VPS, vps), (HEVC_SPS, sps), (HEVC_PPS, pps)] {
        // An array of one, complete: no set of its kind comes in the stream.
        record.extend_from_slice(&[0x80 | kind, 0, 1]);
        record.extend_from_slice(&u16::try_from(set.len()).ok()?.to_be_bytes());
        record.extend_from_slice(set);
    }
    Some(record)
}

/// The `AV1CodecConfigurationRecord` (AV1 in ISOBMFF, "av1C") for a sequence header OBU:
/// profile, level, tier, bit depth and chroma layout as the header says them, and the header
/// itself. `None` when it is not a sequence header.
pub(crate) fn av1_config(sequence_header: &[u8]) -> Option<Vec<u8>> {
    let obu = obus(sequence_header).next()?;
    // With its size, as the low-overhead format has every OBU and the record wants this one.
    (obu.kind == OBU_SEQUENCE_HEADER && obu.bytes[0] & 0x02 != 0).then_some(())?;
    // sequence_header_obu() of the AV1 specification, section 5.5; what is skipped is named.
    let mut bits = Bits {
        data: obu.payload,
        at: 0,
    };
    let profile = bits.bits(3)?; // seq_profile
    bits.skip(1)?; // still_picture
    let reduced = bits.flag()?; // reduced_still_picture_header
    let (mut level, mut tier) = (0, 0);
    if reduced {
        level = bits.bits(5)?;
    } else {
        // The bits of a buffer delay, when the header has a decoder model.
        let mut model = None;
        if bits.flag()? {
            // timing_info: num_units_in_display_tick, time_scale, equal_picture_interval and
            // num_ticks_per_picture_minus_1.
            bits.skip(64)?;
            if bits.flag()? {
                bits.ue()?;
            }
            if bits.flag()? {
                // decoder_model_info: buffer_delay_length_minus_1, num_units_in_decoding_tick,
                // buffer_removal_time_length_minus_1, frame_presentation_time_length_minus_1.
                model = Some(bits.bits(5)? as usize + 1);
                bits.skip(32 + 5 + 5)?;
            }
        }
        let display_delay = bits.flag()?; // initial_display_delay_present_flag
        for point in 0..=bits.bits(5)? {
            bits.skip(12)?; // operating_point_idc
            let its_level = bits.bits(5)?;
            let its_tier = if its_level > 7 { bits.bits(1)? } else { 0 };
            if let Some(delay) = model
                && bits.flag()?
            {
                // decoder_buffer_delay, encoder_buffer_delay, low_delay_mode_flag
                bits.skip(2 * delay + 1)?;
            }
            if display_delay && bits.flag()? {
                bits.skip(4)?; // initial_display_delay_minus_1
            }
            // The record names the first operating point.
            if point == 0 {
                (level, tier) = (its_level, its_tier);
            }
        }
    }
    // frame_width_bits_minus_1, frame_height_bits_minus_1 and the sizes they measure.
    let size_bits = bits.bits(4)? + bits.bits(4)? + 2;
    bits.skip(size_bits as usize)?;
    if !reduced && bits.flag()? {
        bits.skip(4 + 3)?; // delta_frame_id_length_minus_2, additional_frame_id_length_minus_1
    }
    bits.skip(3)?; // use_128x128_superblock, enable_filter_intra, enable_intra_edge_filter
    if !reduced {
        // enable_interintra_compound, enable_masked_compound, enable_warped_motion,
        // enable_dual_filter
        bits.skip(4)?;
        let order_hint = bits.flag()?;
        if order_hint {
            bits.skip(2)?; // enable_jnt_comp, enable_ref_frame_mvs
        }
        // seq_choose_screen_content_tools, or seq_force_screen_content_tools itself
        let screen_content = bits.flag()? || bits.flag()?;
        // seq_choose_integer_mv, or seq_force_integer_mv itself
        if screen_content && !bits.flag()? {
            bits.skip(1)?;
        }
        if order_hint {
            bits.skip(3)?; // order_hint_bits_minus_1
        }
    }
    bits.skip(3)?; // enable_superres, enable_cdef, enable_restoration

    // color_config()
    let high_bitdepth = bits.bits(1)?;
    let twelve_bit = match profile == 2 && high_bitdepth == 1 {
        true => bits.bits(1)?,
        false => 0,
    };
    let monochrome = if profile == 1 { 0 } else { bits.bits(1)? };
    // Unspecified unless the header describes its colours.
    let mut colours = (2, 2, 2);
    if bits.flag()? {
        colours = (bits.bits(8)?, bits.bits(8)?, bits.bits(8)?);
    }
    // subsampling_x, subsampling_y and chroma_sample_position
    let (x, y, position) = if monochrome == 1 {
        (1, 1, 0)
    } else if colours == (1, 13, 0) {
        // sRGB as it is (BT.709 primaries, the sRGB curve, the identity matrix): 4:4:4.
        (0, 0, 0)
    } else {
        bits.skip(1)?; // color_range
        let (x, y) = match profile {
            0 => (1, 1),
            1 => (0, 0),
            _ if twelve_bit == 0 => (1, 0),
            _ => match bits.bits(1)? {
                1 => (1, bits.bits(1)?),
                _ => (0, 0),
            },
        };
        let position = if (x, y) == (1, 1) { bits.bits(2)? } else { 0 };
        (x, y, position)
    };

    let mut record = vec![
        0x81, // The marker and version 1.
        (profile << 5 | level) as u8,
        (tier << 7
            | high_bitdepth << 6
            | twelve_bit << 5
            | monochrome << 4
            | x << 3
            | y << 2
            | position) as u8,
        // No initial presentation delay is given.
        0,
    ];
    // configOBUs: the sequence header.
    record.extend_from_slice(obu.bytes);
    Some(record)
}

/// The parameter sets of an `AVCDecoderConfigurationRecord` as they go in the stream itself:
/// AVCC, each behind its length in four bytes. In front of a keyframe they tell a decoder what
/// the record it was given, of an encoder that ran before, does not. `None` when `record` is
/// not one or has no set.
pub(crate) fn parameter_sets(record: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut rest = record.get(5..)?;
    // The sequence parameter sets, their count in five bits, then the picture parameter sets.
    for mask in [0x1F, 0xFF] {
        let (count, mut sets) = rest.split_first()?;
        for _ in 0..count & mask {
            let (length, after) = sets.split_first_chunk::<2>()?;
            let (set, after) = after.split_at_checked(u16::from_be_bytes(*length).into())?;
            out.extend_from_slice(&(set.len() as u32).to_be_bytes());
            out.extend_from_slice(set);
            sets = after;
        }
        rest = sets;
    }
    (!out.is_empty()).then_some(out)
}

/// [`parameter_sets`] for the configuration record of any codec: what goes in front of a
/// keyframe's packet so that a decoder that was given another encoder's record decodes it. For
/// HEVC the sets of the record's arrays, each behind its length in four bytes; for AV1 the
/// record's sequence header OBU.
pub(crate) fn in_band(codec: VideoCodec, record: &[u8]) -> Option<Vec<u8>> {
    match codec {
        VideoCodec::H264 => parameter_sets(record),
        VideoCodec::Av1 => {
            let obus = record.get(4..).filter(|obus| !obus.is_empty());
            obus.map(<[u8]>::to_vec)
        }
        VideoCodec::Hevc => {
            let mut out = Vec::new();
            // Behind the 22 bytes of profile, level and the like: the number of arrays.
            let (arrays, mut rest) = record.get(22..)?.split_first()?;
            for _ in 0..*arrays {
                // The array's NAL unit type, and how many it has.
                let ([_, high, low], mut sets) = rest.split_first_chunk::<3>()?;
                for _ in 0..u16::from_be_bytes([*high, *low]) {
                    let (length, after) = sets.split_first_chunk::<2>()?;
                    let (set, after) =
                        after.split_at_checked(u16::from_be_bytes(*length).into())?;
                    out.extend_from_slice(&(set.len() as u32).to_be_bytes());
                    out.extend_from_slice(set);
                    sets = after;
                }
                rest = sets;
            }
            (!out.is_empty()).then_some(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_audio_specific_config_says_how_many_channels_there_are() {
        // As AudioToolbox and Media Foundation write them for 48 kHz.
        for (config, channels) in [
            ([0x11, 0x88], 1),
            ([0x11, 0x90], 2),
            ([0x11, 0xa0], 4),
            ([0x11, 0xb0], 6),
            ([0x11, 0xb8], 8),
            ([0x11, 0xe0], 8),
        ] {
            assert_eq!(aac_channels(&config), channels, "{config:02x?}");
        }
        assert_eq!(aac_channels(&[]), 2);
    }

    #[test]
    fn filler_is_one_unit_of_the_length_asked_for_and_no_keyframe() {
        for (codec, header) in [(VideoCodec::H264, &[12][..]), (VideoCodec::Hevc, &[76, 1])] {
            let mut packet = vec![0, 0, 0, 1, 0x41];
            fill(codec, 20, &mut packet);
            assert_eq!(packet.len(), 25, "{codec:?}");
            assert_eq!(packet[5..9], [0, 0, 0, 16], "the unit's length");
            assert!(packet[9..].starts_with(header) && packet.ends_with(&[0xFF, 0x80]));
            assert!(!is_keyframe(codec, &packet));
            fill(codec, 5, &mut packet);
            assert_eq!(packet.len(), 25, "too short to be a unit");
        }
    }

    #[test]
    fn start_codes_of_both_lengths_split_the_stream() {
        let stream = [
            0, 0, 0, 1, 0x67, 1, 2, 3, 0, 0, 1, 0x68, 9, 0, 0, 0, 1, 0x65, 7, 7, 0, 0,
        ];
        let units: Vec<_> = nal_units(&stream).collect();
        assert_eq!(units, [&[0x67, 1, 2, 3][..], &[0x68, 9], &[0x65, 7, 7]]);
        assert_eq!(nal_units(&[]).count(), 0);
        assert_eq!(nal_units(&[1, 2, 3]).count(), 0, "no start code, no unit");
    }

    #[test]
    fn avcc_keeps_the_slices_and_hands_back_the_parameter_sets() {
        let stream = [
            0, 0, 0, 1, 0x09, 0xF0, // delimiter
            0, 0, 0, 1, 0x67, 100, 0, 31, 0xAA, // SPS
            0, 0, 0, 1, 0x68, 0xEE, // PPS
            0, 0, 1, 0x65, 1, 2, 3, // IDR slice
            0, 0, 1, 0x41, 4, // non-IDR slice
        ];
        let mut out = Vec::new();
        let sets = annex_b_to_avcc(&stream, &mut out);
        assert_eq!(out, [0, 0, 0, 4, 0x65, 1, 2, 3, 0, 0, 0, 2, 0x41, 4]);
        assert_eq!(sets.sps.as_deref(), Some(&[0x67, 100, 0, 31, 0xAA][..]));
        assert_eq!(sets.pps.as_deref(), Some(&[0x68, 0xEE][..]));
    }

    #[test]
    fn the_configuration_record_names_profile_level_and_both_sets() {
        let (sps, pps) = ([0x67, 100, 0, 42, 0xAA], [0x68, 0xEE]);
        let record = avc_config(&sps, &pps).unwrap();
        assert_eq!(
            record,
            [
                1, 100, 0, 42, 0xFF, 0xE1, 0, 5, 0x67, 100, 0, 42, 0xAA, 1, 0, 2, 0x68, 0xEE, 0xFD,
                0xF8, 0xF8, 0
            ]
        );
        // Main profile has no trailer.
        let main = avc_config(&[0x67, 77, 0, 40], &pps).unwrap();
        assert_eq!(main.len(), 6 + 2 + 4 + 1 + 2 + 2);
        assert_eq!(avc_config(&[0x67], &pps), None);
        assert_eq!(avc_config(&sps, &[]), None);
    }

    #[test]
    fn the_parameter_sets_of_a_configuration_record_go_in_the_stream_behind_their_lengths() {
        let (sps, pps) = ([0x67, 100, 0, 42, 0xAA], [0x68, 0xEE]);
        let record = avc_config(&sps, &pps).unwrap();
        let sets = parameter_sets(&record).unwrap();
        assert_eq!(
            sets,
            [0, 0, 0, 5, 0x67, 100, 0, 42, 0xAA, 0, 0, 0, 2, 0x68, 0xEE]
        );
        // A record that ends in the middle of a set, and one without any.
        assert_eq!(parameter_sets(&record[..10]), None);
        assert_eq!(parameter_sets(&[1, 100, 0, 42, 0xFF, 0xE0, 0]), None);
        assert_eq!(parameter_sets(&[]), None);
    }

    /// An x265 stream of 1280x720, Main profile, level 3.1: its parameter sets, with the bytes
    /// that keep start codes out of them.
    const HEVC_VPS_UNIT: [u8; 24] = [
        0x40, 0x01, 0x0C, 0x01, 0xFF, 0xFF, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00,
        0x03, 0x00, 0x00, 0x03, 0x00, 0x5D, 0x95, 0x98, 0x09,
    ];
    const HEVC_SPS_UNIT: [u8; 41] = [
        0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00,
        0x03, 0x00, 0x5D, 0xA0, 0x02, 0x80, 0x80, 0x2D, 0x16, 0x59, 0x59, 0xA4, 0x93, 0x2B, 0xC0,
        0x5A, 0x70, 0x80, 0x00, 0x01, 0xF4, 0x80, 0x00, 0x3A, 0x98, 0x04,
    ];
    const HEVC_PPS_UNIT: [u8; 7] = [0x44, 0x01, 0xC1, 0x72, 0xB4, 0x62, 0x40];

    #[test]
    fn hevc_goes_behind_lengths_without_its_parameter_sets_and_irap_slices_are_keyframes() {
        let codec = VideoCodec::Hevc;
        let start = [0, 0, 0, 1];
        let stream = [
            &start[..],
            &[0x46, 0x01, 0x50], // delimiter (35)
            &start,
            &HEVC_VPS_UNIT,
            &start,
            &HEVC_SPS_UNIT,
            &start,
            &HEVC_PPS_UNIT,
            &[0, 0, 1, 0x4E, 0x01, 5],    // prefix SEI (39)
            &[0, 0, 1, 0x26, 0x01, 1, 2], // IDR_W_RADL slice (19)
            &[0, 0, 1, 0x02, 0x01, 3],    // TRAIL_R slice (1)
        ]
        .concat();
        let mut out = Vec::new();
        let sets = packet(codec, &stream, &mut out);
        let slices = [
            0, 0, 0, 3, 0x4E, 0x01, 5, 0, 0, 0, 4, 0x26, 0x01, 1, 2, 0, 0, 0, 3, 0x02, 0x01, 3,
        ];
        assert_eq!(out, slices);
        assert_eq!(sets.vps.as_deref(), Some(&HEVC_VPS_UNIT[..]));
        assert_eq!(sets.sps.as_deref(), Some(&HEVC_SPS_UNIT[..]));
        assert_eq!(sets.pps.as_deref(), Some(&HEVC_PPS_UNIT[..]));

        assert!(is_keyframe(codec, &out));
        // Every IRAP type is one: BLA (16 to 18), IDR (19, 20), CRA (21) and the reserved two.
        for kind in 0..64_u8 {
            let unit = [0, 0, 0, 2, kind << 1, 1];
            assert_eq!(
                is_keyframe(codec, &unit),
                (16..=23).contains(&kind),
                "{kind}"
            );
        }
        // A length that reaches past the end is not followed.
        assert!(!is_keyframe(codec, &[0, 0, 0, 9, 0x26, 1]));
        assert!(!is_keyframe(codec, &[]));
        // The header byte of an H.264 IDR slice is no IRAP slice's, and an HEVC one's no IDR's.
        assert!(!is_keyframe(codec, &[0, 0, 0, 2, 0x65, 1]));
        assert!(!is_keyframe(VideoCodec::H264, &[0, 0, 0, 2, 0x26, 1]));
    }

    #[test]
    fn an_h264_keyframe_is_an_access_unit_with_an_idr_slice() {
        let codec = VideoCodec::H264;
        let unit = |header: u8| [0, 0, 0, 2, header, 0xAA];
        let supplemental_then = |header: u8| [unit(0x06), unit(header)].concat();
        assert!(is_keyframe(codec, &supplemental_then(0x65)));
        assert!(!is_keyframe(codec, &supplemental_then(0x41)));
        // A length that reaches past the end is not followed.
        assert!(!is_keyframe(codec, &[0, 0, 0, 9, 0x65]));
        assert!(!is_keyframe(codec, &[]));
    }

    #[test]
    fn the_hevc_record_has_the_profile_tier_and_level_of_the_sps_and_the_three_sets() {
        let record = hevc_config(&HEVC_VPS_UNIT, &HEVC_SPS_UNIT, &HEVC_PPS_UNIT).unwrap();
        // The record FFmpeg writes into an `hvc1` sample entry for this stream.
        let head = [
            1,    // version
            0x01, // profile space 0, main tier, Main profile
            0x60, 0, 0, 0, // compatible with Main and Main 10
            0x90, 0, 0, 0, 0, 0,  // progressive, frames only
            93, // level 3.1
            0xF0, 0,    // min_spatial_segmentation_idc
            0xFC, // parallelismType
            0xFD, // 4:2:0
            0xF8, 0xF8, // 8 bits
            0, 0,    // avgFrameRate
            0x0F, // one temporal layer, nested, four-byte lengths
            3,
        ];
        let expected = [
            &head[..],
            &[0xA0, 0, 1, 0, 24],
            &HEVC_VPS_UNIT,
            &[0xA1, 0, 1, 0, 41],
            &HEVC_SPS_UNIT,
            &[0xA2, 0, 1, 0, 7],
            &HEVC_PPS_UNIT,
        ]
        .concat();
        assert_eq!(record, expected);
        let sets = ParameterSets {
            vps: Some(HEVC_VPS_UNIT.to_vec()),
            sps: Some(HEVC_SPS_UNIT.to_vec()),
            pps: Some(HEVC_PPS_UNIT.to_vec()),
        };
        assert_eq!(config(VideoCodec::Hevc, &sets), Some(record.clone()));
        let without_vps = ParameterSets { vps: None, ..sets };
        assert_eq!(config(VideoCodec::Hevc, &without_vps), None);
        // An SPS that ends before its bit depths, and sets that are none.
        assert_eq!(
            hevc_config(&HEVC_VPS_UNIT, &HEVC_SPS_UNIT[..20], &HEVC_PPS_UNIT),
            None
        );
        assert_eq!(hevc_config(&[], &HEVC_SPS_UNIT, &HEVC_PPS_UNIT), None);
        assert_eq!(hevc_config(&HEVC_VPS_UNIT, &HEVC_SPS_UNIT, &[]), None);

        // In the stream: each set behind its length in four bytes.
        let in_stream = [
            &[0, 0, 0, 24][..],
            &HEVC_VPS_UNIT,
            &[0, 0, 0, 41],
            &HEVC_SPS_UNIT,
            &[0, 0, 0, 7],
            &HEVC_PPS_UNIT,
        ]
        .concat();
        assert_eq!(in_band(VideoCodec::Hevc, &record), Some(in_stream));
        assert_eq!(in_band(VideoCodec::Hevc, &record[..40]), None);
        assert_eq!(in_band(VideoCodec::Hevc, &record[..22]), None);
    }

    /// Writes syntax elements, most significant bit first.
    #[derive(Default)]
    struct Written(Vec<u8>, usize);

    impl Written {
        fn put(&mut self, count: usize, value: u32) -> &mut Self {
            for bit in (0..count).rev() {
                if self.1.is_multiple_of(8) {
                    self.0.push(0);
                }
                *self.0.last_mut().unwrap() |= ((value >> bit & 1) as u8) << (7 - self.1 % 8);
                self.1 += 1;
            }
            self
        }
    }

    #[test]
    fn the_hevc_record_skips_what_sub_layers_and_a_conformance_window_put_before_the_depths() {
        // An SPS of three temporal layers, 4:2:2 at 10 bits, Main 4:2:2 10 at level 5.1 in the
        // high tier, cropped: sub_layer 0 has a profile and a level of its own, sub_layer 1 a
        // level.
        let mut sps = Written::default();
        sps.put(8, 0x42).put(8, 0x01); // the NAL header
        sps.put(4, 0).put(3, 2).put(1, 0); // VPS 0, max_sub_layers_minus1, not nested
        sps.put(2, 0).put(1, 1).put(5, 4); // general: space, high tier, profile 4
        sps.put(32, 0x0800_0000)
            .put(32, 0xB000_0000)
            .put(16, 0)
            .put(8, 153);
        sps.put(2, 0b11).put(2, 0b01).put(12, 0); // the layers' flags, in eights
        sps.put(32, 0xFFFF_FFFF)
            .put(32, 0xFFFF_FFFF)
            .put(24, 0xFF_FFFF); // layer 0's profile
        sps.put(8, 120).put(8, 150); // the layers' levels
        sps.put(1, 1); // sps_seq_parameter_set_id 0
        sps.put(3, 0b011); // chroma_format_idc 2
        sps.put(5, 0b00101).put(5, 0b00111); // width 4, height 6
        sps.put(1, 1).put(1, 1).put(3, 0b010).put(1, 1).put(1, 1); // conformance window
        sps.put(3, 0b011).put(3, 0b011); // 10 bits, luma and chroma
        sps.put(8, 0x80);
        let record = hevc_config(&[0x40, 1], &sps.0, &[0x44, 1]).unwrap();
        assert_eq!(
            record[..23],
            [
                1, 0x24, 0x08, 0, 0, 0, 0xB0, 0, 0, 0, 0, 0, 153, 0xF0, 0, 0xFC, 0xFE, 0xFA, 0xFA,
                0, 0, 0x1B, 3
            ]
        );
    }

    /// The sequence header OBU of a 960x540 stream of the Main profile, level 3.0, 4:2:0 at 8
    /// bits, with its size.
    const AV1_SEQUENCE_HEADER: [u8; 13] = [
        0x0A, 0x0B, 0x00, 0x00, 0x00, 0x24, 0xCF, 0x7F, 0x0D, 0xBF, 0xFF, 0x30, 0x08,
    ];

    #[test]
    fn the_av1_record_names_profile_level_and_chroma_of_the_sequence_header_it_carries() {
        let record = av1_config(&AV1_SEQUENCE_HEADER).unwrap();
        assert_eq!(record[..4], [0x81, 0x04, 0x0C, 0x00]);
        assert_eq!(record[4..], AV1_SEQUENCE_HEADER);
        assert_eq!(
            in_band(VideoCodec::Av1, &record),
            Some(AV1_SEQUENCE_HEADER.to_vec())
        );
        assert_eq!(in_band(VideoCodec::Av1, &record[..4]), None);
        // Not a sequence header, one without its size, and one that is cut off.
        assert_eq!(av1_config(&[0x12, 0x00]), None);
        assert_eq!(av1_config(&[0x08, 0x00, 0x00, 0x00, 0x24]), None);
        assert_eq!(av1_config(&AV1_SEQUENCE_HEADER[..8]), None);
        assert_eq!(av1_config(&[0x0A, 0x03, 0x00, 0x00, 0x00]), None);
    }

    #[test]
    fn the_av1_record_follows_a_header_with_timing_a_decoder_model_and_other_chroma_layouts() {
        // High tier at level 5.1 (13), Professional profile, 4:2:2 at 10 bits, with timing
        // info, a decoder model and two operating points: the first is the one that counts.
        let mut header = Written::default();
        header.put(3, 2).put(1, 0).put(1, 0); // seq_profile, still_picture, reduced
        header.put(1, 1).put(32, 1).put(32, 30).put(1, 1).put(1, 1); // timing: one tick a frame
        header.put(1, 1).put(5, 9).put(32, 1).put(5, 0).put(5, 0); // decoder model, 10-bit delays
        header.put(1, 1).put(5, 1); // display delays, two operating points
        header.put(12, 0x101).put(5, 13).put(1, 1); // the first: level 13, high tier
        header.put(1, 1).put(10, 5).put(10, 6).put(1, 0); // its model
        header.put(1, 1).put(4, 3); // its display delay
        header.put(12, 0x001).put(5, 4).put(1, 0).put(1, 0); // the second: level 4, no more
        header.put(4, 3).put(4, 3).put(4, 9).put(4, 9); // 10 by 10 pixels
        header.put(1, 1).put(4, 0).put(3, 0); // frame ids
        header.put(3, 0b111).put(4, 0b1111); // tools
        header.put(1, 0); // no order hint
        header.put(1, 0).put(1, 1); // screen content tools forced on
        header.put(1, 0).put(1, 1); // integer motion vectors forced on
        header.put(3, 0b011); // superres, cdef, restoration
        header.put(1, 1).put(1, 0); // high bit depth, not twelve
        header.put(1, 0); // not monochrome
        header.put(1, 1).put(8, 1).put(8, 1).put(8, 1); // BT.709
        header.put(1, 0); // limited range; 4:2:2 has no sample position
        header.put(1, 0).put(1, 0).put(1, 1); // separate_uv_delta_q, film grain, the trailing bit
        let obu = [&[0x0A, header.0.len() as u8][..], &header.0].concat();
        let record = av1_config(&obu).unwrap();
        assert_eq!(record[..4], [0x81, 0x4D, 0xC8, 0x00]);
        assert_eq!(record[4..], obu);

        // sRGB as it is: 4:4:4, in the High profile. And monochrome in the Main profile.
        let colours = |profile: u32, monochrome: Option<u32>, matrix: u32| {
            let mut header = Written::default();
            header.put(3, profile).put(1, 0).put(1, 1).put(5, 8); // reduced: level only
            header.put(4, 0).put(4, 0).put(1, 0).put(1, 0); // one pixel
            header.put(3, 0).put(3, 0); // tools
            header.put(1, 0); // 8 bits
            if let Some(monochrome) = monochrome {
                header.put(1, monochrome);
            }
            header.put(1, 1).put(8, 1).put(8, 13).put(8, matrix);
            header.put(8, 0x80);
            let obu = [&[0x0A, header.0.len() as u8][..], &header.0].concat();
            av1_config(&obu).unwrap()[..4].to_vec()
        };
        assert_eq!(colours(1, None, 0), [0x81, 0x28, 0x00, 0x00]);
        assert_eq!(colours(0, Some(1), 1), [0x81, 0x08, 0x1C, 0x00]);
    }

    #[test]
    fn an_av1_packet_is_the_temporal_unit_without_its_delimiter() {
        let codec = VideoCodec::Av1;
        let frame = [0x32, 0x03, 7, 8, 9]; // a frame OBU
        let padding = [0x7A, 0x81, 0x00]; // a size in two bytes
        let delimiter = [0x12, 0x00];
        let key = [&delimiter[..], &AV1_SEQUENCE_HEADER, &frame].concat();
        let mut out = Vec::new();
        let sets = packet(codec, &key, &mut out);
        assert_eq!(out, [&AV1_SEQUENCE_HEADER[..], &frame].concat());
        assert_eq!(sets.sps.as_deref(), Some(&AV1_SEQUENCE_HEADER[..]));
        assert!(is_keyframe(codec, &out));
        assert_eq!(config(codec, &sets), av1_config(&AV1_SEQUENCE_HEADER));

        let mut padded = [&padding[..], &[0; 129]].concat();
        padded[1..3].copy_from_slice(&[0x81, 0x01]);
        let inter = [&delimiter[..], &frame, &padded].concat();
        let mut out = Vec::new();
        let sets = packet(codec, &inter, &mut out);
        assert_eq!(out, [&frame[..], &padded].concat());
        assert_eq!(sets, ParameterSets::default());
        assert!(!is_keyframe(codec, &out));
        // An OBU that is cut off ends the unit.
        let mut out = Vec::new();
        packet(codec, &[&frame[..], &[0x32, 0x09, 1]].concat(), &mut out);
        assert_eq!(out, frame);
    }
}
