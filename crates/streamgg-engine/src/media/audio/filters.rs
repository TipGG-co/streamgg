//! The built-in audio filters: gain, noise gate, compressor, limiter, three-band EQ and noise
//! suppression, written from DSP fundamentals (the biquads follow the RBJ Audio EQ Cookbook).
//!
//! A source's enabled audio filters run in list order on its block **before** the fader and the
//! meter, like libobs: the fader is the last thing a channel's sound goes through, so moving it
//! changes only the level, never what a gate, compressor or limiter does, and the meter shows what
//! is mixed.
//!
//! [`Params`] are parsed from the scene collection's settings on the main thread ([`Params::parse`],
//! called by `super::spec`). The state of every filter lives in a [`Chain`] on the audio thread and
//! is kept across spec updates while the filter's id and kind stay the same: a settings change
//! moves the coefficients, not the state. A disabled filter is not in the spec; enabling it again
//! starts it fresh. Building a chain allocates; processing a block neither allocates nor locks,
//! but for noise suppression once in its life (see [`Denoise`]).
//!
//! Everything here works on frames of `N` channels: 2, or those of a surround mix. A gate, a
//! compressor and a limiter go by the loudest channel and turn all of them the same, so the picture
//! does not move. A plugin is stereo and gets the front pair ([`FrontInsert`]).
//!
//! Three filters delay the sound of their channel, which the outputs do not make up for (nor for the
//! 30 to 60 ms the capture path holds, see `super`): the limiter by [`LIMITER_LOOKAHEAD`] frames
//! (2 ms), noise suppression by `DENOISE_LATENCY` frames (20 ms) and a plugin by one block (21 ms)
//! and what the plugin itself takes (`super::super::plugin`). The [`MixLimiter`] at the end
//! of every track delays the whole mix by the same 2 ms.

use std::sync::Arc;

use nnnoiseless::DenoiseState;
use serde_json::Value;

use super::super::plugin::{Insert, Plugin};
use super::{BLOCK_FRAMES, BLOCK_SAMPLES, RATE};
use crate::{FilterId, FilterKind, Settings};

/// How long the limiter looks ahead, in frames: 2 ms.
pub(crate) const LIMITER_LOOKAHEAD: usize = 96;
/// RNNoise's frame: 10 ms.
const DENOISE_FRAME: usize = DenoiseState::FRAME_SIZE;
/// What noise suppression delays the sound by, in frames: one frame of buffering to RNNoise's frame
/// size and one inside RNNoise (its overlap-add synthesis). 20 ms; the tests measure it.
#[cfg(test)]
const DENOISE_LATENCY: usize = 2 * DENOISE_FRAME;

/// The EQ's bands: a low shelf, a peak and a high shelf (RBJ cookbook) at these frequencies.
const EQ_LOW_HZ: f64 = 100.0;
const EQ_MID_HZ: f64 = 1000.0;
const EQ_HIGH_HZ: f64 = 10_000.0;
/// The shelves' slope `S = 1` is this Q; the peak's bandwidth is about two octaves.
const EQ_SHELF_Q: f64 = std::f64::consts::FRAC_1_SQRT_2;
const EQ_MID_Q: f64 = 0.7;
/// A changed EQ setting moves there in this many steps across one block, so it does not click.
const EQ_STEPS: usize = 8;

/// How fast the noise gate's level detector falls: a peak hold that decays with this time constant.
const GATE_DETECTOR_MS: f32 = 10.0;
/// The compressor's RMS window (time constant), short against its attack and release.
const COMPRESSOR_RMS_MS: f32 = 2.5;

/// One enabled audio filter as the mixer needs it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FilterSpec {
    pub id: FilterId,
    pub params: Params,
}

/// A filter's settings, parsed and clamped. Levels in dB, times in milliseconds.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Params {
    Gain {
        db: f32,
    },
    NoiseGate {
        open: f32,
        close: f32,
        attack: f32,
        hold: f32,
        release: f32,
    },
    Compressor {
        ratio: f32,
        threshold: f32,
        attack: f32,
        release: f32,
        output: f32,
    },
    Limiter {
        threshold: f32,
        release: f32,
    },
    Eq {
        low: f32,
        mid: f32,
        high: f32,
    },
    /// `dry` is the share of the unsuppressed sound mixed back in: noise is lowered by at most
    /// that much. 0 is RNNoise at full strength.
    NoiseSuppression {
        dry: f32,
    },
    /// A VST3 plugin, which has its settings itself.
    Plugin(Arc<Plugin>),
}

/// libobs' strongest `suppress_level`: at or below it noise suppression runs at full strength.
const SUPPRESS_FULL_DB: f32 = -60.0;
/// libobs' default `suppress_level` for its speex method, which saves no key at the default.
const SPEEX_DEFAULT_DB: f32 = -30.0;

impl Params {
    /// The params of a filter of `kind`. `None` for what the mixer passes through untouched: video
    /// filters, VST2 and Audio Unit slots (nothing hosts them) and unknown types; and for a VST3
    /// plugin, which is no number (`super::spec`). A missing or non-numeric key takes its default;
    /// a value out of range is clamped.
    pub(crate) fn parse(kind: FilterKind, settings: &Settings) -> Option<Self> {
        let get = |key: &str, default: f32, min: f32, max: f32| {
            let value = settings.get(key).and_then(Value::as_f64);
            value.map_or(default, |value| value as f32).clamp(min, max)
        };
        let ms = |key: &str, default: f32| get(key, default, 0.0, 10_000.0);
        Some(match kind {
            FilterKind::Gain => Self::Gain {
                db: get("db", 0.0, -30.0, 30.0),
            },
            FilterKind::NoiseGate => {
                let open = get("open_threshold", -26.0, -96.0, 0.0);
                Self::NoiseGate {
                    open,
                    // Closing above the opening threshold would make it flutter.
                    close: get("close_threshold", -32.0, -96.0, 0.0).min(open),
                    attack: ms("attack_time", 25.0),
                    hold: ms("hold_time", 200.0),
                    release: ms("release_time", 150.0),
                }
            }
            // shortcut: `sidechain_source` is ignored, the channel compresses itself; route another
            // channel's block here when sidechain compression is asked for.
            FilterKind::Compressor => Self::Compressor {
                ratio: get("ratio", 10.0, 1.0, 32.0),
                threshold: get("threshold", -18.0, -60.0, 0.0),
                attack: ms("attack_time", 6.0),
                release: ms("release_time", 60.0),
                output: get("output_gain", 0.0, -32.0, 32.0),
            },
            FilterKind::Limiter => Self::Limiter {
                threshold: get("threshold", -6.0, -60.0, 0.0),
                release: get("release_time", 60.0, 1.0, 1000.0),
            },
            FilterKind::Eq => Self::Eq {
                low: get("low", 0.0, -20.0, 20.0),
                mid: get("mid", 0.0, -20.0, 20.0),
                high: get("high", 0.0, -20.0, 20.0),
            },
            // Every `method` (rnnoise, speex, nvafx) is RNNoise. `suppress_level` caps how far it
            // lowers noise, for any method; without it speex has libobs' default and the others
            // run at full strength.
            FilterKind::NoiseSuppression => {
                let speex = settings.get("method").and_then(Value::as_str) == Some("speex");
                let level = settings.get("suppress_level").and_then(Value::as_f64);
                let level = level.map(|level| level as f32);
                let level = level.or(speex.then_some(SPEEX_DEFAULT_DB));
                let level = level.filter(|level| level.is_finite() && *level > SUPPRESS_FULL_DB);
                Self::NoiseSuppression {
                    dry: level.map_or(0.0, |level| linear(level.min(0.0))),
                }
            }
            _ => return None,
        })
    }
}

fn linear(db: f32) -> f32 {
    10f32.powf(db / 20.0)
}

fn frames(ms: f32) -> f32 {
    ms * RATE as f32 / 1000.0
}

/// The share of a one-pole smoother's old value kept per frame for the time constant `ms`.
fn pole(ms: f32) -> f32 {
    if ms <= 0.0 {
        0.0
    } else {
        (-1.0 / frames(ms)).exp()
    }
}

/// How far a linear ramp moves per frame to cross `ms`.
fn step(ms: f32) -> f32 {
    1.0 / frames(ms).max(1.0)
}

/// The level of the loudest channel of a frame.
fn loudest<const N: usize>(frame: &[f32; N]) -> f32 {
    let others = frame[1..].iter();
    others.fold(frame[0].abs(), |loudest, sample| loudest.max(sample.abs()))
}

/// A gain that glides to a new value across one block instead of jumping, which would click.
/// The filters' gains and the mixer's fader.
/// Every channel glides on its own: the mixer's fader carries the balance.
#[derive(Debug)]
pub(crate) struct Ramp<const N: usize>(pub(super) [f32; N]);

impl<const N: usize> Ramp<N> {
    /// A gain that is `gain` already.
    pub(crate) fn new(gain: f32) -> Self {
        Self([gain; N])
    }

    pub(crate) fn apply(&mut self, block: &mut [f32], target: f32) {
        self.apply_sides(block, [target; N]);
    }

    /// Glides each channel to its own target: the left side to `target[0]`, the right side to
    /// `target[1]`.
    pub(crate) fn apply_sides(&mut self, block: &mut [f32], target: [f32; N]) {
        let frames = block.as_chunks_mut::<N>().0;
        let count = frames.len().max(1) as f32;
        let step: [f32; N] = std::array::from_fn(|side| (target[side] - self.0[side]) / count);
        for frame in frames {
            for side in 0..N {
                self.0[side] += step[side];
                frame[side] *= self.0[side];
            }
        }
        self.0 = target;
    }
}

/// Holds a channel's sound back by a number of frames: its sync offset. A ring of exactly that
/// many frames, where every sample that goes in takes the place of the one that comes out.
#[derive(Debug, Default)]
pub(crate) struct Delay<const N: usize> {
    /// Interleaved, oldest first from `at` on.
    ring: Vec<f32>,
    at: usize,
}

impl<const N: usize> Delay<N> {
    /// Changes the delay to `frames`, keeping the sound that is held: a longer delay plays a
    /// moment of silence first, a shorter one skips the oldest part. Allocates, so it is called
    /// when the spec changes, never per block.
    pub(crate) fn set(&mut self, frames: usize) {
        let samples = frames * N;
        let held = self.ring.len();
        if samples == held {
            return;
        }
        self.ring.rotate_left(self.at);
        self.at = 0;
        if samples < held {
            self.ring.drain(..held - samples);
        } else {
            self.ring
                .splice(0..0, std::iter::repeat_n(0.0, samples - held));
        }
        self.ring.shrink_to_fit();
    }

    /// Delays an interleaved block.
    pub(crate) fn process(&mut self, block: &mut [f32]) {
        if self.ring.is_empty() {
            return;
        }
        for sample in block {
            std::mem::swap(sample, &mut self.ring[self.at]);
            self.at += 1;
            if self.at == self.ring.len() {
                self.at = 0;
            }
        }
    }
}

#[derive(Debug)]
struct Gain<const N: usize> {
    target: f32,
    ramp: Ramp<N>,
}

/// Opens when the level reaches `open` and closes `hold` after it fell below `close`, its gain
/// ramping linearly up over `attack` and down over `release`.
#[derive(Debug)]
struct Gate {
    open: f32,
    close: f32,
    attack: f32,
    release: f32,
    hold: u32,
    /// Peak level, decaying with [`GATE_DETECTOR_MS`].
    level: f32,
    decay: f32,
    is_open: bool,
    hold_left: u32,
    gain: f32,
}

/// A feed-forward compressor, its channels linked, with an RMS detector: the louder channel's mean
/// square over [`COMPRESSOR_RMS_MS`] sets a gain reduction (in dB) from the static curve, which
/// moves with the attack and release time constants.
#[derive(Debug)]
struct Compressor<const N: usize> {
    threshold: f32,
    /// `1 - 1 / ratio`: how much of the level above the threshold is taken away.
    slope: f32,
    attack: f32,
    release: f32,
    output: f32,
    rms: f32,
    square: f32,
    /// dB, 0 or more.
    reduction: f32,
    ramp: Ramp<N>,
}

/// A look-ahead peak limiter, its channels linked. The gain needed to keep each frame at the threshold
/// goes through a sliding minimum over the look-ahead, a release smoother that only ever lowers
/// it, and a moving average over the look-ahead; the sound is delayed by the look-ahead. Every
/// gain the average takes in is at or below the one its delayed frame needs, so no frame goes
/// over (the final clamp only catches rounding).
struct Limiter<const N: usize> {
    threshold: f32,
    release: f32,
    /// The last [`LIMITER_LOOKAHEAD`] input frames.
    delay: Box<[[f32; N]; LIMITER_LOOKAHEAD]>,
    /// Ascending needed gains with their frame numbers, a ring: the sliding minimum.
    minima: Box<[(u64, f32); LIMITER_LOOKAHEAD + 1]>,
    minima_start: usize,
    minima_len: usize,
    /// The smoothed gains the average is over, a ring, and their sum.
    gains: Box<[f32; LIMITER_LOOKAHEAD + 1]>,
    sum: f64,
    smoothed: f32,
    frame: u64,
}

/// Normalised biquad coefficients `[b0, b1, b2, a1, a2]`.
type Coefficients = [f64; 5];

/// Three biquads per channel in series, transposed direct form II, in `f64`: the low shelf's poles
/// sit close to 1 at 48 kHz.
#[derive(Debug)]
struct Eq<const N: usize> {
    /// The settings in dB that the coefficients are for, and the ones to move to.
    current: [f32; 3],
    target: [f32; 3],
    coefficients: [Coefficients; 3],
    /// `[s1, s2]` per band and channel.
    state: [[[f64; 2]; N]; 3],
}

/// RNNoise per channel, fed in its own frames: samples go in at `position` and the ones RNNoise gave
/// for the previous frame come out there.
///
/// A source with one channel (a microphone) has the same sound on both sides, and RNNoise is by
/// far the most expensive filter: while every frame so far had identical sides only the left
/// one is run, and its result is the right side's too. The first frame whose sides differ makes
/// the right side's state a copy of the left's, which is exactly the state it would have had,
/// and from then on both run. That copy is the one allocation a block ever makes, once per
/// filter. A channel past the front pair is not run while all of it was silence, which is the case
/// for every source that is not surround sound.
///
/// A weaker suppression mixes the input back in, delayed by RNNoise's latency so that it lines
/// up with what RNNoise gives: `earlier` holds the input frame before `input`'s, `earliest` the
/// one before that, which is the frame whose result comes out now.
struct Denoise<const N: usize> {
    sides: [Box<DenoiseState<'static>>; N],
    input: [[f32; DENOISE_FRAME]; N],
    earlier: [[f32; DENOISE_FRAME]; N],
    earliest: [[f32; DENOISE_FRAME]; N],
    output: [[f32; DENOISE_FRAME]; N],
    /// The share of the input mixed back in, and the one it glides to across the next block.
    dry: f32,
    target: f32,
    position: usize,
    /// Every frame so far had identical sides: the right side's state is not kept.
    mono: bool,
    /// The channels past the front pair that were silent so far: their states are not used yet.
    silent: [bool; N],
}

/// A plugin in a channel. The plugin takes stereo, so of surround sound it hears and changes the
/// front pair; the other channels go around it, held back by the block it takes.
///
/// shortcut: a plugin that takes 5.1 still gets the front pair. Give the host's protocol a channel
/// count when somebody uses one.
struct FrontInsert<const N: usize> {
    insert: Insert,
    around: Delay<N>,
}

impl<const N: usize> FrontInsert<N> {
    fn new(insert: Insert) -> Self {
        let mut around = Delay::default();
        // The insert holds the front pair back itself; in stereo nothing goes around it.
        around.set(if N == 2 { 0 } else { BLOCK_FRAMES });
        Self { insert, around }
    }

    fn process(&mut self, block: &mut [f32]) {
        if N == 2 {
            return self.insert.process(block);
        }
        let mut front = [0.0; BLOCK_SAMPLES];
        for (pair, frame) in front
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(block.as_chunks::<N>().0)
        {
            pair.copy_from_slice(&frame[..2]);
        }
        self.insert.process(&mut front);
        self.around.process(block);
        for (pair, frame) in front
            .as_chunks::<2>()
            .0
            .iter()
            .zip(block.as_chunks_mut::<N>().0)
        {
            frame[..2].copy_from_slice(pair);
        }
    }
}

enum Filter<const N: usize> {
    Gain(Gain<N>),
    Gate(Gate),
    Compressor(Compressor<N>),
    Limiter(Limiter<N>),
    Eq(Box<Eq<N>>),
    Denoise(Box<Denoise<N>>),
    Plugin(FrontInsert<N>),
}

impl<const N: usize> Filter<N> {
    fn new(params: &Params) -> Self {
        let mut filter = match params {
            Params::Gain { db } => Self::Gain(Gain {
                target: 1.0,
                ramp: Ramp::new(linear(*db)),
            }),
            Params::NoiseGate { .. } => Self::Gate(Gate {
                open: 0.0,
                close: 0.0,
                attack: 0.0,
                release: 0.0,
                hold: 0,
                level: 0.0,
                decay: pole(GATE_DETECTOR_MS),
                is_open: false,
                hold_left: 0,
                gain: 0.0,
            }),
            Params::Compressor { output, .. } => Self::Compressor(Compressor {
                threshold: 0.0,
                slope: 0.0,
                attack: 0.0,
                release: 0.0,
                output: 1.0,
                rms: pole(COMPRESSOR_RMS_MS),
                square: 0.0,
                reduction: 0.0,
                ramp: Ramp::new(linear(*output)),
            }),
            Params::Limiter { threshold, release } => {
                Self::Limiter(Limiter::new(*threshold, *release))
            }
            Params::Eq { low, mid, high } => {
                let current = [*low, *mid, *high];
                Self::Eq(Box::new(Eq {
                    current,
                    target: current,
                    coefficients: eq_coefficients(current),
                    state: [[[0.0; 2]; N]; 3],
                }))
            }
            Params::NoiseSuppression { dry } => Self::Denoise(Box::new(Denoise {
                sides: std::array::from_fn(|_| DenoiseState::new()),
                input: [[0.0; DENOISE_FRAME]; N],
                earlier: [[0.0; DENOISE_FRAME]; N],
                earliest: [[0.0; DENOISE_FRAME]; N],
                output: [[0.0; DENOISE_FRAME]; N],
                dry: *dry,
                target: *dry,
                position: 0,
                mono: true,
                silent: [true; N],
            })),
            Params::Plugin(plugin) => Self::Plugin(FrontInsert::new(Insert::new(plugin))),
        };
        filter.set(params);
        filter
    }

    /// Takes new settings and keeps the state; false when `params` are another kind of filter's.
    fn set(&mut self, params: &Params) -> bool {
        match (self, params.clone()) {
            (Self::Gain(gain), Params::Gain { db }) => gain.target = linear(db),
            (
                Self::Gate(gate),
                Params::NoiseGate {
                    open,
                    close,
                    attack,
                    hold,
                    release,
                },
            ) => {
                gate.open = linear(open);
                gate.close = linear(close);
                gate.attack = step(attack);
                gate.release = step(release);
                gate.hold = frames(hold) as u32;
            }
            (
                Self::Compressor(compressor),
                Params::Compressor {
                    ratio,
                    threshold,
                    attack,
                    release,
                    output,
                },
            ) => {
                compressor.threshold = threshold;
                compressor.slope = 1.0 - 1.0 / ratio;
                compressor.attack = pole(attack);
                compressor.release = pole(release);
                compressor.output = linear(output);
            }
            (Self::Limiter(limiter), Params::Limiter { threshold, release }) => {
                limiter.threshold = linear(threshold);
                limiter.release = pole(release);
            }
            (Self::Eq(eq), Params::Eq { low, mid, high }) => eq.target = [low, mid, high],
            (Self::Denoise(denoise), Params::NoiseSuppression { dry }) => denoise.target = dry,
            (Self::Plugin(insert), Params::Plugin(plugin)) => {
                return insert.insert.is_of(&plugin);
            }
            _ => return false,
        }
        true
    }

    /// Filters an interleaved block in place.
    fn process(&mut self, block: &mut [f32]) {
        match self {
            Self::Gain(gain) => gain.ramp.apply(block, gain.target),
            Self::Gate(gate) => gate.process::<N>(block),
            Self::Compressor(compressor) => compressor.process(block),
            Self::Limiter(limiter) => limiter.process(block),
            Self::Eq(eq) => eq.process(block),
            Self::Denoise(denoise) => denoise.process(block),
            Self::Plugin(insert) => insert.process(block),
        }
    }
}

impl Gate {
    fn process<const N: usize>(&mut self, block: &mut [f32]) {
        for frame in block.as_chunks_mut::<N>().0 {
            let peak = loudest(frame);
            self.level = peak.max(self.level * self.decay);
            if self.level >= self.open {
                self.is_open = true;
            }
            if self.is_open {
                if self.level >= self.close {
                    self.hold_left = self.hold;
                } else if self.hold_left > 0 {
                    self.hold_left -= 1;
                } else {
                    self.is_open = false;
                }
            }
            self.gain = if self.is_open {
                (self.gain + self.attack).min(1.0)
            } else {
                (self.gain - self.release).max(0.0)
            };
            frame.iter_mut().for_each(|sample| *sample *= self.gain);
        }
    }
}

impl<const N: usize> Compressor<N> {
    fn process(&mut self, block: &mut [f32]) {
        for frame in block.as_chunks_mut::<N>().0 {
            let peak = loudest(frame);
            let square = peak * peak;
            self.square = square + (self.square - square) * self.rms;
            let level = 10.0 * (self.square + 1e-20).log10();
            let target = ((level - self.threshold) * self.slope).max(0.0);
            let pole = if target > self.reduction {
                self.attack
            } else {
                self.release
            };
            self.reduction = target + (self.reduction - target) * pole;
            let gain = linear(-self.reduction);
            frame.iter_mut().for_each(|sample| *sample *= gain);
        }
        self.ramp.apply(block, self.output);
    }
}

impl<const N: usize> Limiter<N> {
    fn new(threshold: f32, release: f32) -> Self {
        Self {
            threshold: linear(threshold),
            release: pole(release),
            delay: Box::new([[0.0; N]; LIMITER_LOOKAHEAD]),
            minima: Box::new([(0, 1.0); LIMITER_LOOKAHEAD + 1]),
            minima_start: 0,
            minima_len: 0,
            gains: Box::new([1.0; LIMITER_LOOKAHEAD + 1]),
            sum: (LIMITER_LOOKAHEAD + 1) as f64,
            smoothed: 1.0,
            frame: 0,
        }
    }

    fn process(&mut self, block: &mut [f32]) {
        const SPAN: usize = LIMITER_LOOKAHEAD + 1;
        for frame in block.as_chunks_mut::<N>().0 {
            let peak = loudest(frame);
            let needed = if peak > self.threshold {
                self.threshold / peak
            } else {
                1.0
            };

            // The sliding minimum of the needed gain over the last `SPAN` frames, this one included.
            if self.minima_len > 0 && self.minima[self.minima_start].0 + SPAN as u64 <= self.frame {
                self.minima_start = (self.minima_start + 1) % SPAN;
                self.minima_len -= 1;
            }
            let start = self.minima_start;
            let at = |index: usize| (start + index) % SPAN;
            while self.minima_len > 0 && self.minima[at(self.minima_len - 1)].1 >= needed {
                self.minima_len -= 1;
            }
            self.minima[at(self.minima_len)] = (self.frame, needed);
            self.minima_len += 1;
            let minimum = self.minima[start].1;

            // Down at once, back up with the release; then the average over the look-ahead.
            self.smoothed = if minimum < self.smoothed {
                minimum
            } else {
                minimum + (self.smoothed - minimum) * self.release
            };
            let slot = (self.frame % SPAN as u64) as usize;
            self.sum += f64::from(self.smoothed) - f64::from(self.gains[slot]);
            self.gains[slot] = self.smoothed;
            let gain = (self.sum / SPAN as f64) as f32;

            let delayed = (self.frame % LIMITER_LOOKAHEAD as u64) as usize;
            let input = std::mem::replace(&mut self.delay[delayed], *frame);
            let limit = self.threshold;
            *frame = input.map(|sample| (sample * gain).clamp(-limit, limit));
            self.frame += 1;
        }
    }
}

/// The coefficients of the three bands for gains in dB.
fn eq_coefficients(db: [f32; 3]) -> [Coefficients; 3] {
    [
        biquad(Band::LowShelf, EQ_LOW_HZ, EQ_SHELF_Q, db[0]),
        biquad(Band::Peak, EQ_MID_HZ, EQ_MID_Q, db[1]),
        biquad(Band::HighShelf, EQ_HIGH_HZ, EQ_SHELF_Q, db[2]),
    ]
}

enum Band {
    LowShelf,
    Peak,
    HighShelf,
}

/// RBJ Audio EQ Cookbook.
fn biquad(band: Band, hz: f64, q: f64, db: f32) -> Coefficients {
    let a = 10f64.powf(f64::from(db) / 40.0);
    let w0 = std::f64::consts::TAU * hz / f64::from(RATE);
    let (sin, cos) = w0.sin_cos();
    let alpha = sin / (2.0 * q);
    let shelf = 2.0 * a.sqrt() * alpha;
    let [b0, b1, b2, a0, a1, a2] = match band {
        Band::Peak => [
            1.0 + alpha * a,
            -2.0 * cos,
            1.0 - alpha * a,
            1.0 + alpha / a,
            -2.0 * cos,
            1.0 - alpha / a,
        ],
        Band::LowShelf => [
            a * ((a + 1.0) - (a - 1.0) * cos + shelf),
            2.0 * a * ((a - 1.0) - (a + 1.0) * cos),
            a * ((a + 1.0) - (a - 1.0) * cos - shelf),
            (a + 1.0) + (a - 1.0) * cos + shelf,
            -2.0 * ((a - 1.0) + (a + 1.0) * cos),
            (a + 1.0) + (a - 1.0) * cos - shelf,
        ],
        Band::HighShelf => [
            a * ((a + 1.0) + (a - 1.0) * cos + shelf),
            -2.0 * a * ((a - 1.0) + (a + 1.0) * cos),
            a * ((a + 1.0) + (a - 1.0) * cos - shelf),
            (a + 1.0) - (a - 1.0) * cos + shelf,
            2.0 * ((a - 1.0) - (a + 1.0) * cos),
            (a + 1.0) - (a - 1.0) * cos - shelf,
        ],
    };
    [b0 / a0, b1 / a0, b2 / a0, a1 / a0, a2 / a0]
}

impl<const N: usize> Eq<N> {
    fn process(&mut self, block: &mut [f32]) {
        if self.current == self.target {
            return self.run(block);
        }
        let from = self.current;
        let len = block.len().div_ceil(N * EQ_STEPS) * N;
        for (index, part) in block.chunks_mut(len).enumerate() {
            let done = (index + 1) as f32 / EQ_STEPS as f32;
            self.current =
                [0, 1, 2].map(|band| from[band] + (self.target[band] - from[band]) * done);
            self.coefficients = eq_coefficients(self.current);
            self.run(part);
        }
        self.current = self.target;
        self.coefficients = eq_coefficients(self.current);
    }

    fn run(&mut self, block: &mut [f32]) {
        for frame in block.as_chunks_mut::<N>().0 {
            for (side, sample) in frame.iter_mut().enumerate() {
                let mut x = f64::from(*sample);
                for (band, [b0, b1, b2, a1, a2]) in self.coefficients.iter().enumerate() {
                    let [s1, s2] = &mut self.state[band][side];
                    let y = b0 * x + *s1;
                    *s1 = b1 * x - a1 * y + *s2;
                    *s2 = b2 * x - a2 * y;
                    x = y;
                }
                *sample = x as f32;
            }
        }
        // After silence the state decays towards zero for ever and reaches the subnormal
        // numbers, which a processor handles many times slower: far below anything heard
        // (-600 dB), it is zero.
        for value in self.state.as_flattened_mut().as_flattened_mut() {
            if value.abs() < 1e-30 {
                *value = 0.0;
            }
        }
    }
}

impl<const N: usize> Denoise<N> {
    fn process(&mut self, block: &mut [f32]) {
        // RNNoise works on 16-bit sample values.
        const SCALE: f32 = 32_768.0;
        let frames = block.as_chunks_mut::<N>().0;
        let (from, step) = (
            self.dry,
            (self.target - self.dry) / frames.len().max(1) as f32,
        );
        for (index, frame) in frames.iter_mut().enumerate() {
            let dry = from + step * (index + 1) as f32;
            for (side, sample) in frame.iter_mut().enumerate() {
                self.input[side][self.position] = *sample * SCALE;
                let wet = self.output[side][self.position];
                let mixed = wet + (self.earliest[side][self.position] - wet) * dry;
                *sample = mixed / SCALE;
            }
            self.position += 1;
            if self.position == DENOISE_FRAME {
                self.position = 0;
                self.earliest = self.earlier;
                self.earlier = self.input;
                let [left, right, others @ ..] = &mut self.sides[..] else {
                    return;
                };
                let [left_out, right_out, others_out @ ..] = &mut self.output[..] else {
                    return;
                };
                if self.mono && self.input[0] != self.input[1] {
                    self.mono = false;
                    **right = (**left).clone();
                }
                left.process_frame(left_out, &self.input[0]);
                if self.mono {
                    *right_out = *left_out;
                } else {
                    right.process_frame(right_out, &self.input[1]);
                }
                for (index, (side, out)) in others.iter_mut().zip(others_out).enumerate() {
                    let (input, silent) = (&self.input[index + 2], &mut self.silent[index + 2]);
                    *silent = *silent && input.iter().all(|sample| *sample == 0.0);
                    if !*silent {
                        side.process_frame(out, input);
                    }
                }
            }
        }
        self.dry = self.target;
    }
}

/// Keeps a summed mix inside full scale: a track's mix or the monitor's. The [`Limiter`] at 0 dBFS,
/// so a sum that stays inside passes untouched (2 ms later) and one that goes over is turned down
/// for a moment instead of being clipped, which is heard as distortion.
pub(crate) struct MixLimiter<const N: usize>(Limiter<N>);

impl<const N: usize> MixLimiter<N> {
    /// How fast the gain comes back after a peak, in ms.
    const RELEASE_MS: f32 = 100.0;

    pub(crate) fn new() -> Self {
        Self(Limiter::new(0.0, Self::RELEASE_MS))
    }

    pub(crate) fn process(&mut self, block: &mut [f32]) {
        // A NaN or infinity from a device would stay in the limiter's state for good.
        for sample in block.iter_mut().filter(|sample| !sample.is_finite()) {
            *sample = 0.0;
        }
        self.0.process(block);
    }
}

/// The filters of one channel, in the order they run.
pub(crate) struct Chain<const N: usize> {
    pub source: crate::SourceId,
    filters: Vec<(FilterId, Filter<N>)>,
    /// The channel's fader, which the mixer applies after the filters, and its sync offset,
    /// before them: kept here because they live as long as the filters do.
    pub fader: Ramp<N>,
    pub delay: Delay<N>,
}

impl<const N: usize> Chain<N> {
    pub(crate) fn new(source: crate::SourceId, specs: &[FilterSpec]) -> Self {
        let mut chain = Self {
            source,
            filters: Vec::new(),
            fader: Ramp::new(1.0),
            delay: Delay::default(),
        };
        chain.update(specs);
        chain
    }

    /// Follows the spec: a filter with the same id and kind keeps its state and takes the new
    /// settings, others start fresh, and those no longer listed are dropped.
    pub(crate) fn update(&mut self, specs: &[FilterSpec]) {
        let mut old = std::mem::take(&mut self.filters);
        self.filters = specs
            .iter()
            .map(|spec| {
                let known = old.iter().position(|(id, _)| *id == spec.id);
                let kept = known.map(|index| old.swap_remove(index));
                let kept = kept
                    .and_then(|(id, mut filter)| filter.set(&spec.params).then_some((id, filter)));
                kept.unwrap_or_else(|| (spec.id, Filter::new(&spec.params)))
            })
            .collect();
    }

    /// Runs every filter on an interleaved block, in order.
    pub(crate) fn process(&mut self, block: &mut [f32]) {
        if self.filters.is_empty() {
            return;
        }
        // A NaN or infinity from a device would stay in a filter's state for good.
        for sample in block.iter_mut().filter(|sample| !sample.is_finite()) {
            *sample = 0.0;
        }
        for (_, filter) in &mut self.filters {
            filter.process(block);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;

    use serde_json::json;

    use super::super::mixer::db;
    use super::*;
    use crate::SourceId;

    // Stereo, what nearly every mix is; the surround tests name their channels.
    type Chain = super::Chain<2>;
    type Delay = super::Delay<2>;
    type Filter = super::Filter<2>;

    fn params(kind: FilterKind, settings: Value) -> Params {
        Params::parse(kind, settings.as_object().unwrap()).unwrap()
    }

    fn filter(kind: FilterKind, settings: Value) -> Filter {
        Filter::new(&params(kind, settings))
    }

    /// `seconds` of a sine at `hz` and `dbfs` peak, the same on both sides.
    fn tone(hz: f32, dbfs: f32, seconds: f32) -> Vec<f32> {
        let amplitude = linear(dbfs);
        let frames = (seconds * RATE as f32) as usize;
        (0..frames)
            .flat_map(|n| {
                let sample = amplitude * (TAU * hz * n as f32 / RATE as f32).sin();
                [sample, sample]
            })
            .collect()
    }

    /// Deterministic white noise at `dbfs` RMS.
    fn noise(dbfs: f32, seconds: f32) -> Vec<f32> {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let amplitude = linear(dbfs) * 3f32.sqrt();
        let frames = (seconds * RATE as f32) as usize;
        (0..frames)
            .flat_map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let sample = amplitude * ((seed >> 40) as f32 / (1u64 << 23) as f32 - 1.0);
                [sample, sample]
            })
            .collect()
    }

    /// Runs `signal` through `filter` a block at a time.
    fn run(filter: &mut Filter, signal: &mut [f32]) {
        for block in signal.chunks_mut(BLOCK_SAMPLES) {
            filter.process(block);
        }
    }

    /// RMS of the left side in dBFS.
    fn rms(signal: &[f32]) -> f32 {
        let left = signal.iter().step_by(2);
        let squares: f32 = left.clone().map(|sample| sample * sample).sum();
        db((squares / left.count() as f32).sqrt())
    }

    fn peak(signal: &[f32]) -> f32 {
        signal
            .iter()
            .fold(0.0f32, |peak, sample| peak.max(sample.abs()))
    }

    /// The left side's RMS in dBFS for each window of `ms`.
    fn envelope(signal: &[f32], ms: f32) -> Vec<f32> {
        let window = frames(ms) as usize * 2;
        signal.chunks(window).map(rms).collect()
    }

    #[test]
    fn a_delay_holds_the_sound_back_by_its_frames_and_keeps_what_it_holds_when_it_changes() {
        // Four frames from `first` on: n on the left, -n on the right.
        let frames = |first: i16| -> Vec<f32> {
            let frame = |n: i16| [f32::from(n), -f32::from(n)];
            (first..first + 4).flat_map(frame).collect()
        };
        let delayed = |delay: &mut Delay, first| {
            let mut block = frames(first);
            delay.process(&mut block);
            block.iter().step_by(2).copied().collect::<Vec<_>>()
        };
        let mut delay = Delay::default();
        assert_eq!(
            delayed(&mut delay, 1),
            [1.0, 2.0, 3.0, 4.0],
            "none: as it came"
        );
        delay.set(2);
        assert_eq!(delayed(&mut delay, 1), [0.0, 0.0, 1.0, 2.0]);
        // A frame longer: one frame of silence, then on from where it was.
        delay.set(3);
        assert_eq!(delayed(&mut delay, 5), [0.0, 3.0, 4.0, 5.0]);
        // Two frames shorter: the two oldest are skipped.
        delay.set(1);
        assert_eq!(delayed(&mut delay, 9), [8.0, 9.0, 10.0, 11.0]);
        delay.set(0);
        assert_eq!(delayed(&mut delay, 13), [13.0, 14.0, 15.0, 16.0]);
        // Left and right stay apart.
        delay.set(1);
        let mut block = frames(1);
        delay.process(&mut block);
        assert_eq!(block, [0.0, 0.0, 1.0, -1.0, 2.0, -2.0, 3.0, -3.0]);
    }

    #[test]
    fn settings_take_defaults_when_missing_and_are_clamped_when_out_of_range() {
        assert_eq!(
            params(FilterKind::NoiseGate, json!({})),
            Params::NoiseGate {
                open: -26.0,
                close: -32.0,
                attack: 25.0,
                hold: 200.0,
                release: 150.0
            }
        );
        assert_eq!(
            params(FilterKind::Compressor, json!({ "sidechain_source": "Mic" })),
            Params::Compressor {
                ratio: 10.0,
                threshold: -18.0,
                attack: 6.0,
                release: 60.0,
                output: 0.0
            }
        );
        assert_eq!(
            params(FilterKind::Limiter, json!({})),
            Params::Limiter {
                threshold: -6.0,
                release: 60.0
            }
        );
        assert_eq!(
            params(FilterKind::Gain, json!({ "db": 99 })),
            Params::Gain { db: 30.0 }
        );
        assert_eq!(
            params(FilterKind::Gain, json!({ "db": "loud" })),
            Params::Gain { db: 0.0 }
        );
        assert_eq!(
            params(
                FilterKind::Eq,
                json!({ "low": -50, "mid": 3.5, "high": 21 })
            ),
            Params::Eq {
                low: -20.0,
                mid: 3.5,
                high: 20.0
            }
        );
        let Params::Compressor { ratio, attack, .. } = params(
            FilterKind::Compressor,
            json!({ "ratio": 0.5, "attack_time": -3 }),
        ) else {
            unreachable!()
        };
        assert_eq!((ratio, attack), (1.0, 0.0));
        // A close threshold above the open one is lowered to it.
        let Params::NoiseGate { open, close, .. } = params(
            FilterKind::NoiseGate,
            json!({ "open_threshold": -40, "close_threshold": -10 }),
        ) else {
            unreachable!()
        };
        assert_eq!((open, close), (-40.0, -40.0));
        // Noise suppression's strength: speex's level, or its default; full strength for RNNoise
        // without a level and at libobs' strongest level or below.
        let dry = |settings| match params(FilterKind::NoiseSuppression, settings) {
            Params::NoiseSuppression { dry } => dry,
            _ => unreachable!(),
        };
        let level = |dry: f32| (20.0 * dry.log10() * 10.0).round() / 10.0;
        assert_eq!(
            level(dry(json!({ "method": "speex", "suppress_level": -20 }))),
            -20.0
        );
        assert_eq!(level(dry(json!({ "method": "speex" }))), -30.0);
        assert_eq!(level(dry(json!({ "suppress_level": -12 }))), -12.0);
        assert_eq!(dry(json!({ "method": "rnnoise" })), 0.0);
        assert_eq!(dry(json!({})), 0.0);
        assert_eq!(
            dry(json!({ "method": "speex", "suppress_level": -70 })),
            0.0
        );
        assert_eq!(dry(json!({ "suppress_level": 5 })), 1.0);
        // Passed through: plugin slots, unknown types and video filters.
        for kind in [
            FilterKind::Vst2,
            FilterKind::Vst3,
            FilterKind::AudioUnit,
            FilterKind::Unknown,
            FilterKind::Crop,
        ] {
            assert_eq!(Params::parse(kind, &Settings::new()), None);
        }
    }

    #[test]
    fn gain_moves_the_level_by_exactly_its_db() {
        for db_value in [-30.0, -6.0, 0.0, 12.0, 30.0] {
            let mut gain = filter(FilterKind::Gain, json!({ "db": db_value }));
            let mut signal = tone(1000.0, -40.0, 0.5);
            let before = rms(&signal);
            run(&mut gain, &mut signal);
            let moved = rms(&signal) - before;
            assert!((moved - db_value).abs() < 0.01, "{db_value}: {moved}");
        }
    }

    #[test]
    fn the_gate_silences_below_close_opens_above_open_and_follows_its_times() {
        let mut gate = filter(FilterKind::NoiseGate, json!({}));
        // 0.5 s at -40 dB (below close), 0.5 s at -20 dB (above open), then silence.
        let mut signal = tone(1000.0, -40.0, 0.5);
        signal.extend(tone(1000.0, -20.0, 0.5));
        signal.extend(vec![0.0; RATE as usize]);
        let input = envelope(&signal, 1.0);
        run(&mut gate, &mut signal);
        let output = envelope(&signal, 1.0);

        assert!(
            output[..500]
                .iter()
                .all(|level| *level == f32::NEG_INFINITY)
        );
        // Attack: a linear ramp over 25 ms; half the gain (-6 dB) after 12.5 ms.
        let opened = |ms: usize| output[500 + ms] - input[500 + ms];
        assert!(opened(0) < -20.0, "{}", opened(0));
        assert!((opened(12) + 6.0).abs() < 1.5, "{}", opened(12));
        assert!(opened(26).abs() < 0.1, "{}", opened(26));
        // Release: the level falls below close within some 20 ms of the tone stopping (the
        // detector), the gate holds 200 ms and then ramps down over 150 ms. The signal is silent
        // by then, so look at the gain instead.
        let mut gate = filter(FilterKind::NoiseGate, json!({}));
        let mut loud = tone(1000.0, -20.0, 0.5);
        run(&mut gate, &mut loud);
        let Filter::Gate(state) = &mut gate else {
            unreachable!()
        };
        let mut gains = Vec::new();
        for _ in 0..RATE / 2 {
            state.process::<2>(&mut [0.0, 0.0]);
            gains.push(state.gain);
        }
        let closing = gains.iter().position(|gain| *gain < 1.0).unwrap() as f32;
        let closed = gains.iter().position(|gain| *gain == 0.0).unwrap() as f32;
        let (closing, closed) = (closing / 48.0, closed / 48.0);
        // 10 ms decay from -20 dB to -32 dB is 14 ms, then 200 ms of hold.
        assert!((210.0..230.0).contains(&closing), "{closing} ms");
        assert!((closed - closing - 150.0).abs() < 2.0, "{closed} ms");
    }

    #[test]
    fn the_compressor_follows_its_static_curve_and_time_constants() {
        // RMS level in, RMS level out: threshold -18 dB, ratio 4, makeup 3 dB.
        let settings = json!({ "ratio": 4, "threshold": -18, "output_gain": 3 });
        for peak_db in [-30.0, -18.0, -12.0, -6.0, 0.0] {
            let mut compressor = filter(FilterKind::Compressor, settings.clone());
            let mut signal = tone(1000.0, peak_db, 1.0);
            let level = rms(&signal);
            run(&mut compressor, &mut signal);
            let over = (level + 18.0).max(0.0);
            let wanted = level - over * 0.75 + 3.0;
            let got = rms(&signal[signal.len() / 2..]);
            assert!((got - wanted).abs() < 0.5, "{peak_db}: {got} vs {wanted}");
        }

        // The gain reduction after a step between two levels above the threshold: 63% of the
        // way there after about one time constant.
        let time_constant = |from: f32, to: f32| {
            let mut compressor = filter(FilterKind::Compressor, json!({}));
            run(&mut compressor, &mut tone(1000.0, from, 0.5));
            let Filter::Compressor(state) = &mut compressor else {
                unreachable!()
            };
            let start = state.reduction;
            let mut step = tone(1000.0, to, 0.5);
            let reductions: Vec<f32> = step
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .map(|frame| {
                    state.process(frame);
                    state.reduction
                })
                .collect();
            let end = *reductions.last().unwrap();
            let mark = start + (end - start) * (1.0 - (-1.0f32).exp());
            let crossed = reductions
                .iter()
                .position(|reduction| (reduction - mark) * (end - start).signum() >= 0.0);
            crossed.unwrap() as f32 / 48.0
        };
        let attack = time_constant(-12.0, 0.0);
        let release = time_constant(0.0, -12.0);
        eprintln!("compressor: attack {attack:.1} ms (6), release {release:.1} ms (60)");
        assert!((5.0..10.0).contains(&attack), "{attack} ms");
        assert!((55.0..66.0).contains(&release), "{release} ms");
    }

    #[test]
    fn the_limiter_keeps_peaks_at_the_threshold_and_delays_by_its_look_ahead() {
        let mut limiter = filter(FilterKind::Limiter, json!({ "threshold": -6 }));
        let threshold = linear(-6.0);
        // Quiet, a loud burst of sine and noise with sudden edges, quiet again.
        let mut signal = tone(440.0, -20.0, 0.2);
        let burst = tone(3000.0, 6.0, 0.1).into_iter().zip(noise(0.0, 0.1));
        signal.extend(burst.map(|(tone, noise)| tone + noise));
        signal.extend(tone(440.0, -20.0, 0.5));
        let input = signal.clone();
        run(&mut limiter, &mut signal);
        let peak_out = peak(&signal);
        eprintln!(
            "limiter: input peak {:.1} dBFS, output peak {:.2} dBFS (threshold -6)",
            db(peak(&input)),
            db(peak_out)
        );
        assert!(peak_out <= threshold, "{}", db(peak_out));
        // Below the threshold it only delays, once the release has let go.
        let lookahead = LIMITER_LOOKAHEAD * 2;
        let quiet = &signal[signal.len() - 4800..];
        let quiet_in = &input[input.len() - 4800 - lookahead..input.len() - lookahead];
        let worst = quiet
            .iter()
            .zip(quiet_in)
            .fold(0.0f32, |worst, (out, input)| worst.max((out - input).abs()));
        assert!(worst < 1e-4, "{worst}");
    }

    /// The gain of `filter` for a sine at `hz` in dB, after it settled.
    fn response(filter: &mut Filter, hz: f32) -> f32 {
        let mut signal = tone(hz, -20.0, 1.0);
        run(filter, &mut signal);
        rms(&signal[signal.len() / 2..]) - rms(&tone(hz, -20.0, 1.0))
    }

    #[test]
    fn the_eq_bands_reach_their_settings_and_are_flat_at_zero() {
        let eq = |low: f32, mid: f32, high: f32| {
            filter(
                FilterKind::Eq,
                json!({ "low": low, "mid": mid, "high": high }),
            )
        };
        // The shelves reach their full gain far from their 100 Hz and 10 kHz corners.
        for setting in [-20.0, -6.0, 6.0, 20.0] {
            let low = response(&mut eq(setting, 0.0, 0.0), 20.0);
            let mid = response(&mut eq(0.0, setting, 0.0), 1000.0);
            let high = response(&mut eq(0.0, 0.0, setting), 23_000.0);
            for (band, got) in [("low", low), ("mid", mid), ("high", high)] {
                assert!((got - setting).abs() < 0.5, "{band} {setting}: {got}");
            }
        }
        for hz in [20.0, 100.0, 1000.0, 5000.0, 15_000.0] {
            let flat = response(&mut eq(0.0, 0.0, 0.0), hz);
            assert!(flat.abs() < 0.01, "{hz}: {flat}");
        }
    }

    #[test]
    fn the_eq_s_state_is_exactly_zero_after_silence() {
        for db in [6.0, 20.0, -20.0] {
            let mut eq = filter(FilterKind::Eq, json!({ "low": db, "mid": db, "high": db }));
            let largest = |eq: &Filter| {
                let Filter::Eq(eq) = eq else { unreachable!() };
                let state = eq.state.as_flattened().as_flattened();
                state
                    .iter()
                    .fold(0.0f64, |largest, value| largest.max(value.abs()))
            };
            run(&mut eq, &mut tone(100.0, -6.0, 0.5));
            assert!(largest(&eq) > 1e-3, "{db}");
            // Unflushed, the state is a subnormal 1.6e-322 after these silences at 6 dB.
            run(&mut eq, &mut vec![0.0; 2 * RATE as usize / 4]);
            eprintln!("eq at {db} dB: {:e} after 250 ms of silence", largest(&eq));
            run(&mut eq, &mut vec![0.0; 2 * 2 * RATE as usize]);
            assert_eq!(largest(&eq), 0.0, "{db}");
        }
    }

    #[test]
    fn noise_suppression_runs_once_for_identical_sides_and_is_the_same_when_they_differ() {
        // Two seconds with the same sound on both sides, then two with another on the right.
        let mut signal = noise(-30.0, 4.0);
        let voice = voice_burst();
        for (index, frame) in signal.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let said = voice[index % (voice.len() / 2) * 2];
            *frame = [frame[0] + said, frame[1] + said];
            if index >= 2 * RATE as usize {
                frame[1] *= -0.5;
            }
        }
        let mut both = signal.clone();
        let mut reference = filter(FilterKind::NoiseSuppression, json!({}));
        let Filter::Denoise(denoise) = &mut reference else {
            unreachable!()
        };
        // What it did before: both sides, always.
        denoise.mono = false;
        run(&mut reference, &mut both);

        let mut linked = filter(FilterKind::NoiseSuppression, json!({}));
        let (same, different) = signal.split_at_mut(2 * 2 * RATE as usize);
        run(&mut linked, same);
        assert!(matches!(&linked, Filter::Denoise(denoise) if denoise.mono));
        run(&mut linked, different);
        assert!(matches!(&linked, Filter::Denoise(denoise) if !denoise.mono));
        // Bit for bit, before and after the sides part.
        assert!(signal == both);
        assert!(peak(&signal) > 0.01);
    }

    /// The level change, in dB, that noise suppression makes to `signal` over its last 2 seconds.
    fn suppressed(signal: Vec<f32>) -> f32 {
        suppressed_with(signal, json!({}))
    }

    fn suppressed_with(mut signal: Vec<f32>, settings: serde_json::Value) -> f32 {
        let before = rms(&signal[signal.len() - 4 * RATE as usize..]);
        run(
            &mut filter(FilterKind::NoiseSuppression, settings),
            &mut signal,
        );
        rms(&signal[signal.len() - 4 * RATE as usize..]) - before
    }

    #[test]
    fn a_surround_channel_is_filtered_as_one_and_silent_channels_cost_no_suppression() {
        // A peak on one back channel turns all six down together: the limiter keeps the picture.
        let mut limiter = super::MixLimiter::<6>::new();
        let mut signal = [0.5, 0.5, 0.25, 0.0, 2.0, 0.5].repeat(4 * BLOCK_FRAMES);
        limiter.process(&mut signal);
        let last = signal.last_chunk::<6>().unwrap();
        for (sample, wanted) in last.iter().zip([0.25, 0.25, 0.125, 0.0, 1.0, 0.25]) {
            assert!((sample - wanted).abs() < 1e-3, "{last:?}");
        }

        // Noise suppression runs for the front pair and for the channels that have had a sound.
        let params = params(FilterKind::NoiseSuppression, json!({}));
        let mut filter = super::Filter::<6>::new(&params);
        let quiet = noise(-30.0, 0.5);
        let mut signal: Vec<f32> = quiet
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|[left, right]| [*left, *right, 0.0, 0.0, *left, 0.0])
            .collect();
        filter.process(&mut signal);
        let super::Filter::Denoise(denoise) = &filter else {
            panic!("noise suppression");
        };
        assert_eq!(denoise.silent[2..], [true, true, false, true]);
        for frame in signal.as_chunks::<6>().0 {
            assert_eq!([frame[2], frame[3], frame[5]], [0.0; 3]);
            // The same sound through the same filter, wherever it is.
            assert_eq!(frame[0], frame[4]);
        }

        // Every channel has its own state in the equaliser: a silent one stays silent.
        let params = self::params(FilterKind::Eq, json!({ "low": 6.0, "high": -6.0 }));
        let mut filter = super::Filter::<6>::new(&params);
        let mut signal = [0.5, 0.0, 0.5, 0.0, 0.0, 0.5].repeat(BLOCK_FRAMES);
        filter.process(&mut signal);
        for frame in signal.as_chunks::<6>().0 {
            assert_eq!([frame[1], frame[3], frame[4]], [0.0; 3]);
            assert_eq!((frame[0], frame[0]), (frame[2], frame[5]));
        }
    }

    #[test]
    fn noise_suppression_lowers_noise_and_keeps_a_voice_like_tone() {
        // RNNoise learns a steady noise over a few seconds. How far it then lowers white noise
        // depends on its level; coloured noise (a fan, a hum) it takes out almost entirely.
        let white: Vec<String> = [-30.0, -35.0, -40.0, -45.0]
            .map(|level| format!("{level} dBFS: {:.1} dB", suppressed(noise(level, 8.0))))
            .into();
        let coloured = |level: f32| {
            let mut low = 0.0;
            let mut signal: Vec<f32> = noise(0.0, 8.0)
                .iter()
                .step_by(2)
                .flat_map(|sample| {
                    low = 0.95 * low + 0.05 * sample;
                    [low, low]
                })
                .collect();
            let gain = linear(level - rms(&signal));
            signal.iter_mut().for_each(|sample| *sample *= gain);
            signal
        };
        let coloured_lowered = suppressed(coloured(-40.0));
        // A level caps how far: the input mixed back in is all that is left of the noise.
        let capped = suppressed_with(coloured(-40.0), json!({ "suppress_level": -12 }));
        eprintln!("noise suppression at -12 dB: low-passed noise at -40 dBFS {capped:.1} dB");
        assert!((-13.0..=-10.0).contains(&capped), "{capped}");
        let white_lowered = suppressed(noise(-35.0, 8.0));
        eprintln!("noise suppression: white noise {}", white.join(", "));
        eprintln!("noise suppression: low-passed noise at -40 dBFS {coloured_lowered:.1} dB");
        assert!(coloured_lowered < -30.0, "{coloured_lowered}");
        assert!(white_lowered < -20.0, "{white_lowered}");

        // A vowel-like sound: 150 Hz with harmonics, a syllable rhythm of 4 Hz, over the noise.
        let voice = |n: usize| {
            let t = n as f32 / RATE as f32;
            let partials: f32 = (1..=8)
                .map(|k| (TAU * 150.0 * k as f32 * t).sin() / k as f32)
                .sum();
            0.1 * partials * (0.6 + 0.4 * (TAU * 4.0 * t).sin())
        };
        let mut denoise = filter(FilterKind::NoiseSuppression, json!({}));
        let noisy = noise(-40.0, 3.0);
        let mut signal: Vec<f32> = noisy
            .iter()
            .enumerate()
            .map(|(index, noise)| voice(index / 2) + noise)
            .collect();
        let clean: Vec<f32> = (0..signal.len()).map(|index| voice(index / 2)).collect();
        run(&mut denoise, &mut signal);
        let kept = rms(&signal[signal.len() / 2..]) - rms(&clean[clean.len() / 2..]);
        eprintln!("noise suppression: voice-like tone {kept:.1} dB");
        assert!(kept.abs() < 3.0, "{kept}");

        // The delay: the tone comes out DENOISE_LATENCY frames later.
        let mut denoise = filter(FilterKind::NoiseSuppression, json!({}));
        let mut signal = voice_burst();
        let input = signal.clone();
        run(&mut denoise, &mut signal);
        let lag = best_lag(&input, &signal, 2 * DENOISE_LATENCY);
        eprintln!("noise suppression: measured delay {lag} frames");
        // Within a frame or two: the filtering shifts the phase a little.
        assert!(lag.abs_diff(DENOISE_LATENCY) <= 2, "{lag}");
    }

    #[test]
    fn the_input_mixed_back_in_lines_up_with_what_noise_suppression_gives() {
        // At 0 dB nothing is suppressed: the input comes out whole, exactly as late as RNNoise's.
        let mut signal = voice_burst();
        let input = signal.clone();
        run(
            &mut filter(FilterKind::NoiseSuppression, json!({ "suppress_level": 0 })),
            &mut signal,
        );
        let late = 2 * DENOISE_LATENCY;
        let gap = signal[late..]
            .iter()
            .zip(&input)
            .map(|(out, input)| (out - input).abs())
            .fold(0.0, f32::max);
        assert!(gap < 1e-6, "{gap}");
        assert!(signal[..late].iter().all(|sample| *sample == 0.0));
    }

    /// A second of a harmonic tone that starts and stops, for finding a delay.
    fn voice_burst() -> Vec<f32> {
        (0..RATE as usize)
            .flat_map(|n| {
                let t = n as f32 / RATE as f32;
                let on = (0.3..0.7).contains(&t);
                let sample: f32 = (1..=6)
                    .map(|k| (TAU * 210.0 * k as f32 * t).sin() / k as f32)
                    .sum();
                let sample = if on { 0.2 * sample } else { 0.0 };
                [sample, sample]
            })
            .collect()
    }

    /// The delay in frames, up to `most`, at which `output` matches `input` best.
    fn best_lag(input: &[f32], output: &[f32], most: usize) -> usize {
        let correlation = |lag: usize| -> f32 {
            let left = |signal: &[f32]| signal.iter().step_by(2).copied().collect::<Vec<_>>();
            let (input, output) = (left(input), left(output));
            input.iter().zip(&output[lag..]).map(|(a, b)| a * b).sum()
        };
        (0..=most)
            .max_by(|a, b| correlation(*a).total_cmp(&correlation(*b)))
            .unwrap()
    }

    fn spec(id: u32, kind: FilterKind, settings: Value) -> FilterSpec {
        FilterSpec {
            id: FilterId(id),
            params: params(kind, settings),
        }
    }

    #[test]
    fn the_chain_runs_in_order_and_follows_enabling() {
        let gain = spec(1, FilterKind::Gain, json!({ "db": 12 }));
        let limiter = spec(2, FilterKind::Limiter, json!({ "threshold": -6 }));
        let loud = || tone(1000.0, -6.0, 0.5);
        let peak_after = |specs: &[FilterSpec]| {
            let mut chain = Chain::new(SourceId(1), specs);
            let mut signal = loud();
            for block in signal.chunks_mut(BLOCK_SAMPLES) {
                chain.process(block);
            }
            db(peak(&signal[signal.len() / 2..]))
        };
        // Gain then limiter: held at -6 dB. Limiter then gain: -6 + 12.
        assert!((peak_after(&[gain.clone(), limiter.clone()]) + 6.0).abs() < 0.1);
        assert!((peak_after(&[limiter, gain.clone()]) - 6.0).abs() < 0.1);
        // Disabled filters are left out of the spec: the chain passes the block through.
        assert!((peak_after(&[]) + 6.0).abs() < 0.01);
        assert!((peak_after(std::slice::from_ref(&gain)) - 6.0).abs() < 0.01);

        // A device's NaN does not poison the state.
        let mut chain = Chain::new(SourceId(1), &[gain]);
        let mut block = [f32::NAN, f32::INFINITY, 0.5, 0.5];
        chain.process(&mut block);
        assert!(block.iter().all(|sample| sample.is_finite()));
    }

    #[test]
    fn a_settings_change_keeps_the_state_and_does_not_click() {
        let all = |db: f32| {
            [
                spec(1, FilterKind::NoiseSuppression, json!({})),
                spec(
                    2,
                    FilterKind::NoiseGate,
                    json!({ "open_threshold": -40, "close_threshold": -50 }),
                ),
                spec(
                    3,
                    FilterKind::Eq,
                    json!({ "low": db, "mid": db, "high": -db }),
                ),
                spec(
                    4,
                    FilterKind::Compressor,
                    json!({ "threshold": -20.0 + db }),
                ),
                spec(5, FilterKind::Gain, json!({ "db": db })),
                spec(6, FilterKind::Limiter, json!({ "threshold": -3 })),
            ]
        };
        let mut chain = Chain::new(SourceId(1), &all(0.0));
        let mut signal = tone(220.0, -12.0, 2.0);
        // The largest step between neighbouring samples of the steady output, then across the
        // change of every setting by 6 dB.
        let largest_step = |signal: &[f32]| {
            let left: Vec<f32> = signal.iter().step_by(2).copied().collect();
            left.windows(2)
                .fold(0.0f32, |most, pair| most.max((pair[1] - pair[0]).abs()))
        };
        let blocks: Vec<&mut [f32]> = signal.chunks_mut(BLOCK_SAMPLES).collect();
        let changed_at = blocks.len() / 2;
        for (index, block) in blocks.into_iter().enumerate() {
            if index == changed_at {
                chain.update(&all(6.0));
            }
            chain.process(block);
        }
        let split = changed_at * BLOCK_SAMPLES;
        let before = largest_step(&signal[split / 2..split]);
        let after = largest_step(&signal[signal.len() * 3 / 4..]);
        let across = largest_step(&signal[split - BLOCK_SAMPLES..split + 4 * BLOCK_SAMPLES]);
        eprintln!("settings change: largest step {across:.4}; steady {before:.4}, then {after:.4}");
        // The tone gets louder, so its steps get larger, but none is larger than those of the
        // louder tone: no click. A reset noise suppressor would also fall silent for its latency.
        assert!(across <= 1.1 * before.max(after), "{across}");
        let after = &signal[split + DENOISE_LATENCY * 2..split + 2 * BLOCK_SAMPLES];
        assert!(peak(after) > 0.1, "{}", peak(after));
    }

    /// cargo test -p streamgg-engine --release --lib filters::tests::cost -- --ignored --nocapture
    #[test]
    #[ignore = "a measurement; run in release mode"]
    fn cost() {
        let specs = [
            spec(1, FilterKind::NoiseSuppression, json!({})),
            spec(2, FilterKind::NoiseGate, json!({})),
            spec(3, FilterKind::Eq, json!({ "low": 3, "mid": -2, "high": 4 })),
            spec(4, FilterKind::Compressor, json!({})),
            spec(5, FilterKind::Gain, json!({ "db": 3 })),
            spec(6, FilterKind::Limiter, json!({})),
        ];
        let mut signal = noise(-20.0, 1000.0 * 1024.0 / RATE as f32);
        let mut time = |specs: &[FilterSpec]| {
            let mut chain = Chain::new(SourceId(1), specs);
            let mut warm = [0.0; BLOCK_SAMPLES];
            chain.process(&mut warm);
            let start = std::time::Instant::now();
            for block in signal.chunks_mut(BLOCK_SAMPLES) {
                chain.process(block);
            }
            start.elapsed().as_secs_f64() * 1e6 / 1000.0
        };
        eprintln!("all six filters: {:.1} µs per block", time(&specs));
        for spec in &specs {
            eprintln!(
                "{:?}: {:.1} µs per block",
                spec.params,
                time(std::slice::from_ref(spec))
            );
        }
    }
}
