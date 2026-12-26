//! Where the channels of a sound are heard, and how a sound made for one set of speakers is put on
//! another.
//!
//! A set of speakers is a WAVE channel mask, and the channels of a frame are in the order of its
//! bits: front left, front right, front centre, LFE, back left, back right, back centre, side left,
//! side right. That is also FFmpeg's order.
//!
//! The mixer works in the layout the outputs encode ([`ChannelLayout::encoded`]), so that nothing
//! after it has to convert. A source is put on the speakers of the layout the user chose first and
//! from there on the encoded one's: with 2.1 chosen, which goes out as 5.1, a 5.1 source loses its
//! centre to the front pair, and the file's centre is silent.
//!
//! A channel whose speaker is there stays on it. One whose speaker is missing goes to its nearest
//! neighbours at equal power, -3 dB on each ([`fold`]), after the downmix equations of ITU-R BS.775.
//! The LFE is left out where there is none, as that recommendation has it.

use crate::ChannelLayout;

/// A WAVE channel mask.
pub(crate) type Speakers = u32;

const FRONT_LEFT: Speakers = 0x1;
const FRONT_RIGHT: Speakers = 0x2;
const FRONT_CENTRE: Speakers = 0x4;
const LFE: Speakers = 0x8;
const BACK_LEFT: Speakers = 0x10;
const BACK_RIGHT: Speakers = 0x20;
const BACK_CENTRE: Speakers = 0x100;
const SIDE_LEFT: Speakers = 0x200;
const SIDE_RIGHT: Speakers = 0x400;

/// Front left and right: stereo.
pub(crate) const PAIR: Speakers = FRONT_LEFT | FRONT_RIGHT;
const BACK: Speakers = BACK_LEFT | BACK_RIGHT;
const FIVE_POINT_ONE: Speakers = PAIR | FRONT_CENTRE | LFE | BACK;
const SEVEN_POINT_ONE: Speakers = FIVE_POINT_ONE | SIDE_LEFT | SIDE_RIGHT;

/// The most channels a frame has here.
pub(crate) const MOST: usize = 8;

/// How loud each channel of one frame is in each channel of another: `[to][from]`.
pub(crate) type Matrix = [[f32; MOST]; MOST];

/// The speakers a mix in `layout` is made for. A mono mix is made in stereo and averaged at its
/// end.
pub(crate) fn speakers(layout: ChannelLayout) -> Speakers {
    match layout {
        ChannelLayout::Mono | ChannelLayout::Stereo => PAIR,
        ChannelLayout::TwoPointOne => PAIR | LFE,
        ChannelLayout::Four => PAIR | FRONT_CENTRE | BACK_CENTRE,
        ChannelLayout::FourPointOne => PAIR | FRONT_CENTRE | LFE | BACK_CENTRE,
        ChannelLayout::FivePointOne => FIVE_POINT_ONE,
        ChannelLayout::SevenPointOne => SEVEN_POINT_ONE,
    }
}

/// The speakers of a device with this many channels, which says no more: the usual ones. One with
/// more than eight is an interface with inputs or outputs of its own kind; its first two count.
pub(crate) fn usual(channels: usize) -> Speakers {
    match channels {
        3 => PAIR | LFE,
        4 => PAIR | BACK,
        5 => PAIR | FRONT_CENTRE | BACK,
        6 => FIVE_POINT_ONE,
        7 => PAIR | FRONT_CENTRE | LFE | BACK_CENTRE | SIDE_LEFT | SIDE_RIGHT,
        8 => SEVEN_POINT_ONE,
        _ => PAIR,
    }
}

pub(crate) fn count(speakers: Speakers) -> usize {
    speakers.count_ones() as usize
}

/// Which channel of a frame for `speakers` is `speaker`'s.
fn channel(speakers: Speakers, speaker: Speakers) -> usize {
    count(speakers & (speaker - 1))
}

/// The speakers of a set, one by one.
fn each(speakers: Speakers) -> impl Iterator<Item = Speakers> {
    (0..Speakers::BITS)
        .map(|bit| 1 << bit)
        .filter(move |speaker| speakers & speaker != 0)
}

/// The channel of a frame for `from` that is heard on channel `index` of a device with `channels`.
pub(crate) fn source_of(from: Speakers, channels: usize, index: usize) -> Option<usize> {
    let speaker = each(usual(channels)).nth(index)?;
    (from & speaker != 0).then(|| channel(from, speaker))
}

/// The side a channel of the mix is on: 0 left, 1 right, `None` for the middle. The same for every
/// layout that is encoded: after the front pair come one or two channels in the middle and then
/// pairs.
pub(crate) fn side(channel: usize) -> Option<usize> {
    (!matches!(channel, 2 | 3)).then_some(channel % 2)
}

/// Puts the sound for `from` on the speakers `to`, which have at least the front pair.
fn fold(from: Speakers, to: Speakers) -> Matrix {
    const HALF_POWER: f32 = std::f32::consts::FRAC_1_SQRT_2;
    let has = |speakers: Speakers| to & speakers == speakers;
    let mut matrix = [[0.0; MOST]; MOST];
    for speaker in each(from) {
        // For a channel at the back or the side: the other one on its side, and the front one.
        let (other, front) = match speaker {
            BACK_LEFT => (SIDE_LEFT, FRONT_LEFT),
            BACK_RIGHT => (SIDE_RIGHT, FRONT_RIGHT),
            SIDE_LEFT => (BACK_LEFT, FRONT_LEFT),
            _ => (BACK_RIGHT, FRONT_RIGHT),
        };
        let (heard, gain) = match speaker {
            _ if has(speaker) => (speaker, 1.0),
            LFE => continue,
            FRONT_CENTRE => (PAIR, HALF_POWER),
            BACK_CENTRE if has(BACK) => (BACK, HALF_POWER),
            // To the back pair and from there to the front.
            BACK_CENTRE => (PAIR, 0.5),
            // The surround channel of a sound that has one per side only: all of it.
            _ if has(other) && from & other == 0 => (other, 1.0),
            _ if has(other) => (other, HALF_POWER),
            _ if has(BACK_CENTRE) => (BACK_CENTRE, HALF_POWER),
            _ => (front, HALF_POWER),
        };
        for target in each(heard) {
            matrix[channel(to, target)][channel(from, speaker)] = gain;
        }
    }
    matrix
}

/// Puts the sound for `from` on the speakers `over`, in the channels of a frame for `to`.
pub(crate) fn route(from: Speakers, over: Speakers, to: Speakers) -> Matrix {
    let (first, then) = (fold(from, over), fold(over, to));
    then.map(|row| {
        std::array::from_fn(|from| (0..MOST).map(|over| row[over] * first[over][from]).sum())
    })
}

/// The average of the sound for `speakers` on its front pair, for a source that is set to mono.
pub(crate) fn mono(speakers: Speakers) -> Matrix {
    let mut matrix = route(speakers, PAIR, speakers);
    let average = std::array::from_fn(|from| (matrix[0][from] + matrix[1][from]) * 0.5);
    matrix[0] = average;
    matrix[1] = average;
    matrix
}

/// One frame through `matrix`.
pub(crate) fn mix(matrix: &Matrix, frame: &[f32; MOST]) -> [f32; MOST] {
    matrix.map(|row| {
        row.iter()
            .zip(frame)
            .map(|(gain, sample)| gain * sample)
            .sum()
    })
}

/// Every frame of `block`, of `N` channels, through `matrix`.
pub(crate) fn apply<const N: usize>(matrix: &Matrix, block: &mut [f32]) {
    for frame in block.as_chunks_mut::<N>().0 {
        *frame = resize(mix(matrix, &resize(*frame)));
    }
}

/// The first channels of a frame, with silence for those it does not have.
pub(crate) fn resize<const N: usize, const M: usize>(frame: [f32; N]) -> [f32; M] {
    std::array::from_fn(|channel| frame.get(channel).copied().unwrap_or(0.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ChannelLayout::*;

    const HALF: f32 = std::f32::consts::FRAC_1_SQRT_2;

    /// A frame for `from` as a mix with `layout` chosen has it.
    fn put<const N: usize>(from: Speakers, layout: ChannelLayout, frame: [f32; N]) -> Vec<f32> {
        let mixed = speakers(layout.encoded());
        let matrix = route(from, speakers(layout), mixed);
        mix(&matrix, &resize(frame))[..count(mixed)].to_vec()
    }

    #[track_caller]
    fn close(heard: &[f32], wanted: &[f32]) {
        assert_eq!(heard.len(), wanted.len());
        let near = |(a, b): (&f32, &f32)| (a - b).abs() < 1e-6;
        assert!(
            heard.iter().zip(wanted).all(near),
            "{heard:?}, not {wanted:?}"
        );
    }

    #[test]
    fn a_stereo_source_is_on_the_front_pair_of_every_layout() {
        for layout in ChannelLayout::ALL {
            let heard = put(PAIR, layout, [0.25, -0.5]);
            assert_eq!(heard[..2], [0.25, -0.5], "{layout:?}");
            assert!(heard[2..].iter().all(|other| *other == 0.0), "{layout:?}");
        }
    }

    #[test]
    fn a_source_keeps_the_channels_the_layout_has() {
        let five = [0.1, 0.2, 0.3, 0.4, 0.5, 0.6];
        assert_eq!(put(usual(6), FivePointOne, five), five);
        // The side channels of 7.1 are a file's own only where the encoder takes them.
        if SevenPointOne.encoded() == SevenPointOne {
            let seven = [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8];
            assert_eq!(put(usual(8), SevenPointOne, seven), seven);
            let four = [0.1, 0.2, 0.3, 0.4];
            assert_eq!(put(speakers(Four), Four, four), four);
        }
        // A device with four channels has them in the corners.
        let corners = put(usual(4), FivePointOne, [0.1, 0.2, 0.3, 0.4]);
        assert_eq!(corners, [0.1, 0.2, 0.0, 0.0, 0.3, 0.4]);
    }

    #[test]
    fn a_source_with_more_channels_is_folded_into_the_ones_there_are() {
        let five = [0.1, 0.2, 0.3, 0.4, 0.5, 0.6];
        // To stereo: the centre to both sides and the back to the front, 3 dB down; no LFE.
        let stereo = [0.1 + HALF * (0.3 + 0.5), 0.2 + HALF * (0.3 + 0.6)];
        close(&put(usual(6), Stereo, five), &stereo);
        // To 2.1, in a 5.1 file whose centre and back stay silent.
        let small = [stereo[0], stereo[1], 0.0, 0.4, 0.0, 0.0];
        close(&put(usual(6), TwoPointOne, five), &small);
        // To 4.1: the back pair meets in the middle, which a 5.1 file has in both back channels.
        let back = HALF * HALF * (0.5 + 0.6);
        let large = [0.1, 0.2, 0.3, 0.4, back, back];
        close(&put(usual(6), FourPointOne, five), &large);
        // 7.1 to 5.1: back and side of each side together.
        let seven = [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8];
        let surround = [0.1, 0.2, 0.3, 0.4, 0.5 + HALF * 0.7, 0.6 + HALF * 0.8];
        close(&put(usual(8), FivePointOne, seven), &surround);
        // The one back channel of 4.0, to stereo.
        let four = put(speakers(Four), Stereo, [0.0, 0.0, 0.0, 0.8]);
        close(&four, &[0.4, 0.4]);
    }

    #[test]
    fn a_mix_is_folded_onto_the_speakers_a_monitor_has_and_keeps_its_channels() {
        // 5.1 on headphones: all of it on the pair, the rest of the frame silent.
        let mut block = [0.1, 0.2, 0.3, 0.4, 0.5, 0.6];
        apply::<6>(&route(usual(6), PAIR, usual(6)), &mut block);
        let folded = [0.1 + HALF * 0.8, 0.2 + HALF * 0.9, 0.0, 0.0, 0.0, 0.0];
        close(&block, &folded);
        // 5.1 on a device with 7.1: each channel to its speaker, nothing to the sides.
        let heard: Vec<_> = (0..8).map(|index| source_of(usual(6), 8, index)).collect();
        let wanted = [
            Some(0),
            Some(1),
            Some(2),
            Some(3),
            Some(4),
            Some(5),
            None,
            None,
        ];
        assert_eq!(heard, wanted);
        // And on four corners the back pair is the third and the fourth.
        assert_eq!(source_of(usual(6), 4, 2), Some(4));
        assert_eq!(source_of(usual(6), 4, 4), None);
    }

    #[test]
    fn mono_is_the_average_of_the_pair_and_of_what_is_folded_into_it() {
        let mut block = [0.2, 0.4, 0.5, 0.9, 0.0, 0.0];
        apply::<6>(&mono(usual(6)), &mut block);
        let both = 0.3 + HALF * 0.5;
        close(&block, &[both, both, 0.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn what_the_encoder_takes_is_in_the_mixer_s_order_of_sides() {
        for layout in ChannelLayout::ALL.map(ChannelLayout::encoded) {
            let set = speakers(layout);
            let of = |speaker: &Speakers| match *speaker {
                FRONT_LEFT | BACK_LEFT | SIDE_LEFT => Some(0),
                FRONT_RIGHT | BACK_RIGHT | SIDE_RIGHT => Some(1),
                _ => None,
            };
            let sides: Vec<_> = each(set).map(|speaker| of(&speaker)).collect();
            let known: Vec<_> = (0..count(set)).map(side).collect();
            assert_eq!(sides, known, "{layout:?}");
            // Mono is mixed in stereo.
            assert_eq!(count(set), layout.channels().max(2), "{layout:?}");
        }
    }
}
