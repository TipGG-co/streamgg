//! The queue between a device callback and the mixer: a lock-free ring of interleaved `f32`, in
//! stereo or the channels of a surround mix, with one writer ([`Sink`]) and one reader
//! ([`Reader`]).
//!
//! The writer is called from a device's callback thread, so [`Sink::frames`] takes no lock,
//! allocates nothing and never waits. It converts what the device delivers to the ring's frame
//! rate and channels on the way in. The reader gives whole blocks or silence.
//!
//! The ring is bounded. When the reader finds more than it should hold, it skips the oldest
//! sound, so the delay stays bounded. A writer that finds the ring full (the reader stood still
//! for longer than the ring holds) loses its newest samples instead: a lock-free writer cannot
//! move the read position.
//!
//! # Two clocks
//!
//! The writer's clock (a device's) and the reader's (the mixer's, or the monitor device's) are
//! never quite the same, so the ring would slowly fill up or run dry. The reader therefore
//! smooths what is left after each read and, when that leaves a band around its cushion, tells
//! the writer by how much to bend its rate ([`DRIFT_MAX_PPM`] at most): the writer's resampler
//! then makes a little less or more sound out of what the device delivers, and the fill stays
//! at the cushion without a skip or a gap. A writer on the reader's own clock stays inside the
//! band and is copied untouched.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};

use super::layout::{self, MOST, Matrix, PAIR, Speakers};

/// How long a reader keeps ahead of itself when it starts, so that a write that comes a little
/// late does not leave it empty.
const CUSHION_MS: u32 = 20;
/// The longest the cushion grows for a device that delivers in large bursts.
const MAX_CUSHION_MS: u32 = 160;
/// How much may lie in the ring beyond the cushion before the oldest is skipped. More than the
/// largest burst a device delivers at once.
const SLACK_MS: u32 = 170;
/// What the ring holds.
const CAPACITY_MS: u32 = 500;
/// A reader that runs dry within this many reads of its start has a cushion that is too small
/// for its device, and it grows; later the device stalled, and the cushion stays.
const SETTLED_READS: u32 = 100;

/// How far the smoothed fill may be from the cushion, as a share of the cushion, before the
/// writer's rate is bent: what a device's bursts and the phase it started in move it by.
const DRIFT_BAND: f32 = 0.25;
/// The most the writer's rate is bent, in parts per million: 0.1 %, far below what is heard as
/// pitch and several times what two crystal clocks differ by.
const DRIFT_MAX_PPM: f32 = 1000.0;
/// How far beyond the band the smoothed fill is when the rate is bent that much. With the two
/// above this is a proportional loop with a time constant of ten seconds.
const DRIFT_FULL_MS: usize = 10;
/// The time constant of the smoothed fill: long against a device's bursts, short against the
/// loop.
const DRIFT_SMOOTH_MS: usize = 1000;
/// How long a reader runs without running dry before a cushion that grew is tried smaller.
const SHRINK_AFTER_MS: usize = 30_000;

/// A ring that holds stereo sound at `rate` frames per second.
#[cfg(test)]
pub(crate) fn ring(rate: u32) -> (Sink, Reader) {
    ring_for(PAIR, PAIR, rate)
}

/// A ring that holds sound for the speakers `held` at `rate` frames per second. What is written
/// is heard on `heard`, which are some of them.
pub(crate) fn ring_for(heard: Speakers, held: Speakers, rate: u32) -> (Sink, Reader) {
    let channels = layout::count(held);
    let samples = |ms: u32| (rate as usize * ms as usize / 1000) * channels;
    let (producer, consumer) = HeapRb::new(samples(CAPACITY_MS)).split();
    let lost = Arc::new(AtomicBool::new(false));
    let drift = Arc::new(AtomicI32::new(0));
    let sink = Sink {
        producer,
        rate,
        heard,
        held,
        resampler: match held {
            PAIR => Lanes::Pair(Resampler::new(rate, rate)),
            _ => Lanes::Surround(Box::new(Resampler::new(rate, rate))),
        },
        following: false,
        drift: Arc::clone(&drift),
        lost: Arc::clone(&lost),
    };
    let reader = Reader {
        consumer,
        channels,
        second: rate as usize * channels,
        base: samples(CUSHION_MS),
        cushion: samples(CUSHION_MS),
        max_cushion: samples(MAX_CUSHION_MS),
        slack: samples(SLACK_MS),
        primed: false,
        reads: 0,
        mean: 0.0,
        low: 0,
        quiet: 0,
        drift,
        lost,
    };
    (sink, reader)
}

/// Cubic (Catmull-Rom) interpolation between `y[1]` and `y[2]`, `t` in 0..1.
fn hermite(y: [f32; 4], t: f32) -> f32 {
    let c1 = 0.5 * (y[2] - y[0]);
    let c2 = y[0] - 2.5 * y[1] + 2.0 * y[2] - 0.5 * y[3];
    let c3 = 0.5 * (y[3] - y[0]) + 1.5 * (y[1] - y[2]);
    ((c3 * t + c2) * t + c1) * t + y[1]
}

/// Changes the frame rate of a stream of `N` channels, one frame at a time. It is two input frames
/// late.
///
/// shortcut: a four-point cubic interpolator. It has no low-pass filter, so a device above the
/// target rate (96 kHz into 48 kHz) aliases what it has above half the target rate, and the
/// images of an upsampled device (44.1 kHz) are only some 30 dB down near the top of the band.
/// Replace it with a windowed-sinc polyphase resampler when music quality matters.
pub(crate) struct Resampler<const N: usize> {
    from: u32,
    to: u32,
    /// Input frames per output frame.
    step: f64,
    /// Where the next output frame lies between `history[1]` and `history[2]`.
    phase: f64,
    history: [[f32; N]; 4],
}

impl<const N: usize> Resampler<N> {
    pub(crate) fn new(from: u32, to: u32) -> Self {
        let mut resampler = Self {
            from,
            to,
            step: 1.0,
            phase: 0.0,
            history: [[0.0; N]; 4],
        };
        resampler.bend(0);
        resampler
    }

    /// Takes `ppm` parts per million more input for the same output (less, when negative): how
    /// a writer follows a reader on another clock.
    fn bend(&mut self, ppm: i32) {
        let step = f64::from(self.from.max(1)) / f64::from(self.to.max(1));
        self.step = step * (1.0 + f64::from(ppm) * 1e-6);
    }

    /// Remembers a frame that is copied untouched, so that [`Resampler::take_over`] has the
    /// sound before it.
    fn keep(&mut self, frame: [f32; N]) {
        let [_, a, b, c] = self.history;
        self.history = [a, b, c, frame];
    }

    /// Goes on, without a seam, after frames that were copied and kept: the output is two
    /// input frames late, so the next two frames only go into the history.
    fn take_over(&mut self) {
        self.phase = 2.0;
    }

    /// Takes one input frame and hands the output frames that are due to `out`.
    pub(crate) fn push(&mut self, frame: [f32; N], mut out: impl FnMut([f32; N])) {
        let [_, a, b, c] = self.history;
        self.history = [a, b, c, frame];
        while self.phase < 1.0 {
            let t = self.phase as f32;
            let channel = |channel: usize| hermite(self.history.map(|frame| frame[channel]), t);
            out(std::array::from_fn(channel));
            self.phase += self.step;
        }
        self.phase -= 1.0;
    }
}

/// Collects frames on the stack and pushes them into the ring a chunk at a time.
struct Batch<'a> {
    producer: &'a mut HeapProd<f32>,
    /// The channels of the ring's frames.
    channels: usize,
    chunk: [f32; 512],
    used: usize,
}

impl Batch<'_> {
    fn push<const N: usize>(&mut self, frame: [f32; N]) {
        if self.used + self.channels > self.chunk.len() {
            self.flush();
        }
        let end = self.used + self.channels;
        self.chunk[self.used..end].copy_from_slice(&frame[..self.channels]);
        self.used = end;
    }

    fn flush(&mut self) {
        // Whole frames only, or left and right would change places. Only this side fills the
        // ring, so what is vacant now is still vacant in the push.
        let fits = self.producer.vacant_len().min(self.used) / self.channels * self.channels;
        self.producer.push_slice(&self.chunk[..fits]);
        self.used = 0;
    }
}

/// The resampler of a ring, for stereo or for as many channels as a mix has at most: those the
/// ring does not hold are silent.
enum Lanes {
    Pair(Resampler<2>),
    Surround(Box<Resampler<MOST>>),
}

/// The writing end of a ring. One thread at a time: a device's callback, or the mixer for the
/// monitor output.
pub(crate) struct Sink {
    producer: HeapProd<f32>,
    /// Frames per second of what the ring holds.
    rate: u32,
    /// The speakers what is written is heard on, and those the ring's frames are for.
    heard: Speakers,
    held: Speakers,
    resampler: Lanes,
    /// Sound at the ring's own rate goes through the resampler too, since the reader first
    /// asked for a bent rate. It stays that way: going back would be a seam.
    following: bool,
    /// By how many parts per million the reader wants more (or, negative, less) input taken for
    /// the same output; see "Two clocks" in the module's doc.
    drift: Arc<AtomicI32>,
    lost: Arc<AtomicBool>,
}

/// [`Sink::frames`] for a ring whose resampler has `N` channels.
fn feed<const N: usize>(
    resampler: &mut Resampler<N>,
    following: &mut bool,
    ppm: i32,
    mut batch: Batch<'_>,
    frames: impl Iterator<Item = [f32; N]>,
    (from, to): (u32, u32),
) {
    if (resampler.from, resampler.to) != (from, to) {
        *resampler = Resampler::new(from, to);
        *following = false;
    }
    if from == to && ppm != 0 && !*following {
        *following = true;
        resampler.take_over();
    }
    if from == to && !*following {
        for frame in frames {
            resampler.keep(frame);
            batch.push(frame);
        }
    } else {
        resampler.bend(ppm);
        for frame in frames {
            resampler.push(frame, |frame| batch.push(frame));
        }
    }
    batch.flush();
}

impl Sink {
    /// Writes frames that were sampled at `rate` frames per second, whose channels are the ring's
    /// first ones: a stereo frame is the front pair of every ring. No lock, no allocation, no
    /// waiting: what does not fit is dropped.
    pub(crate) fn frames<const N: usize>(
        &mut self,
        frames: impl Iterator<Item = [f32; N]>,
        rate: u32,
    ) {
        let ppm = self.drift.load(Ordering::Relaxed);
        let rates = (rate, self.rate);
        let batch = Batch {
            producer: &mut self.producer,
            channels: layout::count(self.held),
            chunk: [0.0; 512],
            used: 0,
        };
        let following = &mut self.following;
        match &mut self.resampler {
            Lanes::Pair(resampler) => {
                let frames = frames.map(layout::resize);
                feed(resampler, following, ppm, batch, frames, rates);
            }
            Lanes::Surround(resampler) => {
                let frames = frames.map(layout::resize);
                feed(resampler, following, ppm, batch, frames, rates);
            }
        }
    }

    /// [`Sink::frames`] for frames made for `speakers`, which are put on the ones this is heard on.
    pub(crate) fn frames_for<const N: usize>(
        &mut self,
        speakers: Speakers,
        frames: impl Iterator<Item = [f32; N]>,
        rate: u32,
    ) {
        if speakers == PAIR {
            return self.frames(frames, rate);
        }
        let matrix = self.matrix(speakers);
        let placed = frames.map(|frame| layout::mix(&matrix, &layout::resize(frame)));
        self.frames(placed, rate);
    }

    /// Writes interleaved samples of `channels` channels. One channel goes to both sides, and one
    /// or two are the front pair of a surround ring. More than two are put on the ring's speakers;
    /// of a stereo ring they are the first two (front left and right).
    pub(crate) fn write(&mut self, samples: &[f32], channels: usize, rate: u32) {
        self.write_as(samples, channels, rate, |sample| sample);
    }

    /// [`Sink::write`] for samples of another type.
    pub(crate) fn write_as<T: Copy>(
        &mut self,
        samples: &[T],
        channels: usize,
        rate: u32,
        convert: impl Fn(T) -> f32,
    ) {
        let channels = channels.max(1);
        let frames = samples.chunks_exact(channels);
        let speakers = layout::usual(channels);
        if self.held == PAIR || speakers == PAIR {
            let second = channels.min(2) - 1;
            let pairs = frames.map(|frame| [convert(frame[0]), convert(frame[second])]);
            return self.frames(pairs, rate);
        }
        let frames = frames.map(|samples| {
            let mut frame = [0.0; MOST];
            for (to, sample) in frame.iter_mut().zip(samples) {
                *to = convert(*sample);
            }
            frame
        });
        self.frames_for(speakers, frames, rate);
    }

    /// Writes one buffer per side, for a device that does not interleave.
    // The platform capture modules write through this; nothing here does yet.
    #[allow(dead_code)]
    pub(crate) fn write_planar(&mut self, left: &[f32], right: &[f32], rate: u32) {
        let frames = left.iter().zip(right);
        self.frames(frames.map(|(left, right)| [*left, *right]), rate);
    }

    /// The speakers what is written is heard on.
    pub(crate) fn speakers(&self) -> Speakers {
        self.heard
    }

    /// Puts frames made for `speakers` on the ones this is heard on, in the ring's channels.
    pub(crate) fn matrix(&self, speakers: Speakers) -> Matrix {
        layout::route(speakers, self.heard, self.held)
    }

    /// Samples in the ring that nobody has read yet.
    #[cfg(test)]
    pub(crate) fn held(&self) -> usize {
        self.producer.occupied_len()
    }

    /// Set (by anyone, a device's error callback for one) when the stream behind this ring is
    /// over; the reading end sees it.
    pub(crate) fn lost_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.lost)
    }

    pub(crate) fn lost(&self) -> bool {
        self.lost.load(Ordering::Relaxed)
    }
}

/// The reading end of a ring.
pub(crate) struct Reader {
    consumer: HeapCons<f32>,
    /// The channels of a frame.
    channels: usize,
    /// Samples in a second of the ring's sound.
    second: usize,
    /// The cushion a reader starts with, and the smallest it has.
    base: usize,
    /// Samples kept ahead of a read when reading starts, and what the fill is held at.
    cushion: usize,
    max_cushion: usize,
    slack: usize,
    /// Whether reading runs: the ring held a read and the cushion once, and has not run dry
    /// since.
    primed: bool,
    /// Reads since it was primed.
    reads: u32,
    /// What was left after the reads of the last second or so, smoothed.
    mean: f32,
    /// The least that was left after a read, and the samples read, since the cushion was last
    /// looked at.
    low: usize,
    quiet: usize,
    /// What the writer is asked to bend its rate by; see [`Sink::frames`].
    drift: Arc<AtomicI32>,
    lost: Arc<AtomicBool>,
}

impl Reader {
    pub(crate) fn channels(&self) -> usize {
        self.channels
    }

    /// Fills `out` (whole frames) with the oldest sound in the ring and says whether there was
    /// any. Silence while the ring is filling up to its cushion, and when it ran dry.
    ///
    /// A writer on another clock is kept at the cushion by bending its rate (see "Two clocks"
    /// in the module's doc), so neither of the two happens from drift: the ring runs dry when
    /// its device stalls, and over when the reader stood still.
    pub(crate) fn read(&mut self, out: &mut [f32]) -> bool {
        let held = self.consumer.occupied_len() / self.channels * self.channels;
        let wanted = out.len() + self.cushion;
        let mut left = held.saturating_sub(out.len());
        if !self.primed || held > wanted + self.slack {
            if held < wanted {
                out.fill(0.0);
                return false;
            }
            if !self.primed {
                self.primed = true;
                self.reads = 0;
            }
            self.consumer.skip(held - wanted);
            // The fill is the cushion again: what was measured before says nothing about it.
            left = self.cushion;
            (self.mean, self.low, self.quiet) = (left as f32, left, 0);
        } else if held < out.len() {
            out.fill(0.0);
            self.primed = false;
            if self.reads < SETTLED_READS {
                self.cushion = (self.cushion * 2).min(self.max_cushion);
            }
            self.drift.store(0, Ordering::Relaxed);
            return false;
        }
        self.consumer.pop_slice(out);
        self.reads = self.reads.saturating_add(1);
        self.follow(left, out.len());
        true
    }

    /// After a read of `read` samples that left `left` in the ring: tells the writer how to
    /// bend its rate so that the fill comes back to the cushion, and tries a smaller cushion
    /// when a grown one has been enough for long.
    fn follow(&mut self, left: usize, read: usize) {
        let ms = |ms: usize| (self.second * ms / 1000) as f32;
        self.mean += (left as f32 - self.mean) * (read as f32 / ms(DRIFT_SMOOTH_MS)).min(1.0);
        let cushion = self.cushion as f32;
        let error = self.mean - cushion;
        let band = cushion * DRIFT_BAND;
        let beyond = error - error.clamp(-band, band);
        let ppm = beyond / ms(DRIFT_FULL_MS) * DRIFT_MAX_PPM;
        let ppm = ppm.clamp(-DRIFT_MAX_PPM, DRIFT_MAX_PPM);
        self.drift.store(ppm as i32, Ordering::Relaxed);

        self.low = self.low.min(left);
        self.quiet += read;
        if self.quiet < self.second * SHRINK_AFTER_MS / 1000 {
            return;
        }
        // A cushion that grew (the device delivers in bursts, or the machine was busy when the
        // reader started) is halved when the lowest fill of this time says that half is enough:
        // the fill then settles as low as the band's lower edge, with the same dips below its
        // mean, and that has to leave a quarter of the smallest cushion. The fill follows
        // through the writer's rate, so nothing is skipped.
        let half = (self.cushion / 2).max(self.base);
        let dip = (self.mean - self.low as f32).max(0.0);
        if half < self.cushion && half as f32 * (1.0 - DRIFT_BAND) - dip >= self.base as f32 / 4.0 {
            self.cushion = half;
        }
        (self.low, self.quiet) = (left, 0);
    }

    /// Whether the stream that fills this ring is over.
    pub(crate) fn lost(&self) -> bool {
        self.lost.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;

    use super::*;

    const RATE: u32 = 48_000;

    fn constant(value: f32, frames: usize) -> impl Iterator<Item = [f32; 2]> {
        std::iter::repeat_n([value, -value], frames)
    }

    #[test]
    fn a_reader_is_silent_until_the_ring_holds_a_read_and_the_cushion() {
        let (mut sink, mut reader) = ring(RATE);
        let mut block = [1.0; 2048];
        assert!(!reader.read(&mut block));
        assert_eq!(block, [0.0; 2048]);

        // 20 ms of cushion is 960 frames: 1024 + 959 frames are one short.
        sink.frames(constant(0.5, 1983), RATE);
        assert!(!reader.read(&mut block));
        sink.frames(constant(0.5, 1), RATE);
        assert!(reader.read(&mut block));
        assert_eq!(&block[..4], &[0.5, -0.5, 0.5, -0.5]);
        assert_eq!(sink.held(), 960 * 2);
    }

    #[test]
    fn an_underrun_is_silence_and_reading_starts_again_with_a_longer_cushion() {
        let (mut sink, mut reader) = ring(RATE);
        let mut block = [0.0; 2048];
        sink.frames(constant(0.5, 1984), RATE);
        assert!(reader.read(&mut block));
        // 960 frames are left: not a block.
        block.fill(1.0);
        assert!(!reader.read(&mut block));
        assert_eq!(block, [0.0; 2048]);
        // It ran dry right after it started, so the cushion is 40 ms now: 1920 frames.
        sink.frames(constant(0.25, 1024), RATE);
        assert!(!reader.read(&mut block));
        sink.frames(constant(0.25, 960), RATE);
        assert!(reader.read(&mut block));
        // The oldest sound first: what was left before the underrun.
        assert_eq!(block[0], 0.5);
    }

    #[test]
    fn a_reader_that_fell_behind_skips_the_oldest_sound() {
        let (mut sink, mut reader) = ring(RATE);
        let mut block = [0.0; 2048];
        sink.frames(constant(0.5, 1984), RATE);
        assert!(reader.read(&mut block));
        // The reader stands still for 400 ms while the device goes on.
        sink.frames(constant(0.5, 9600), RATE);
        sink.frames(constant(0.25, 9600), RATE);
        assert!(reader.read(&mut block));
        // What is left is the cushion again, and it is the newest sound.
        assert_eq!(sink.held(), 960 * 2);
        assert_eq!(block[2046], 0.25);
        assert!(reader.read(&mut [0.0; 1920]));
    }

    #[test]
    fn a_surround_ring_puts_every_source_on_the_speakers_of_the_layout() {
        let five = layout::usual(6);
        let heard = |heard, write: &dyn Fn(&mut Sink)| {
            let (mut sink, mut reader) = ring_for(heard, five, RATE);
            write(&mut sink);
            let mut frame = [1.0; 6];
            assert!(reader.read(&mut frame));
            // Whole frames only: what is left is all of the same.
            assert_eq!(sink.held() % 6, 0);
            frame
        };
        let mono = heard(five, &|sink| sink.write(&[0.5; 2000], 1, RATE));
        assert_eq!(mono, [0.5, 0.5, 0.0, 0.0, 0.0, 0.0]);
        let stereo = heard(five, &|sink| sink.frames(constant(0.5, 2000), RATE));
        assert_eq!(stereo, [0.5, -0.5, 0.0, 0.0, 0.0, 0.0]);
        let source = [0.1, 0.2, 0.3, 0.4, 0.5, 0.6].repeat(2000);
        let kept = heard(five, &|sink| sink.write(&source, 6, RATE));
        assert_eq!(kept, [0.1, 0.2, 0.3, 0.4, 0.5, 0.6]);
        // Four corners, from a device with samples of another type.
        let corners = [1i16, 2, 3, 4].repeat(2000);
        let corners = heard(five, &|sink| sink.write_as(&corners, 4, RATE, f32::from));
        assert_eq!(corners, [1.0, 2.0, 0.0, 0.0, 3.0, 4.0]);
        // 2.1 in a ring of 5.1: the centre and the back are heard in front.
        let small = heard(layout::usual(3), &|sink| sink.write(&source, 6, RATE));
        assert_eq!((small[2], small[4], small[5]), (0.0, 0.0, 0.0));
        assert!((small[0] - 0.1 - 0.8 * 0.5f32.sqrt()).abs() < 1e-6);
        assert_eq!(small[3], 0.4);

        // More than half a second, in odd-sized pieces and resampled: the channels stay apart.
        let (mut sink, mut reader) = ring_for(five, five, RATE);
        for _ in 0..360 {
            sink.write(&source[..600], 6, 44_100);
        }
        let mut block = vec![0.0; 1024 * 6];
        assert!(reader.read(&mut block));
        for frame in block.as_chunks::<6>().0 {
            for (sample, wanted) in frame.iter().zip(&source) {
                assert!((sample - wanted).abs() < 1e-5, "{frame:?}");
            }
        }
    }

    #[test]
    fn a_full_ring_drops_what_is_written_and_keeps_left_and_right_apart() {
        let (mut sink, mut reader) = ring(RATE);
        // Half a second fits; this is 0.75 s, written in odd-sized pieces.
        for _ in 0..360 {
            sink.frames(constant(0.5, 100), RATE);
        }
        assert_eq!(sink.held(), 48_000);
        let mut block = [0.0; 2048];
        assert!(reader.read(&mut block));
        assert!(
            block
                .as_chunks::<2>()
                .0
                .iter()
                .all(|frame| *frame == [0.5, -0.5])
        );
    }

    #[test]
    fn mono_goes_to_both_sides_and_surround_keeps_its_front_pair() {
        let (mut sink, mut reader) = ring(RATE);
        let mono = vec![0.5; 2000];
        sink.write(&mono, 1, RATE);
        let mut block = [0.0; 2];
        assert!(reader.read(&mut block));
        assert_eq!(block, [0.5, 0.5]);

        let (mut sink, mut reader) = ring(RATE);
        let surround: Vec<f32> = (0..2000)
            .flat_map(|_| [0.1, 0.2, 0.3, 0.4, 0.5, 0.6])
            .collect();
        sink.write(&surround, 6, RATE);
        assert!(reader.read(&mut block));
        assert_eq!(block, [0.1, 0.2]);

        let (mut sink, mut reader) = ring(RATE);
        sink.write_planar(&[0.25; 2000], &[0.75; 2000], RATE);
        assert!(reader.read(&mut block));
        assert_eq!(block, [0.25, 0.75]);
    }

    /// One second of a 1 kHz sine at `from` frames per second, resampled to `to`.
    fn resampled(from: u32, to: u32) -> Vec<[f32; 2]> {
        let mut resampler = Resampler::new(from, to);
        let mut out = Vec::new();
        for n in 0..from {
            let sample = (TAU * 1000.0 * n as f32 / from as f32).sin();
            resampler.push([sample, -sample], |frame| out.push(frame));
        }
        out
    }

    #[test]
    fn the_resampler_keeps_the_ratio_of_the_two_rates() {
        for (from, to) in [(44_100, 48_000), (96_000, 48_000), (16_000, 48_000)] {
            let frames = resampled(from, to).len() as i64;
            assert!(
                (frames - i64::from(to)).abs() <= 1,
                "{from} to {to}: {frames}"
            );
        }
    }

    #[test]
    fn the_resampler_keeps_a_sine_a_sine() {
        for from in [44_100, 96_000] {
            let out = resampled(from, 48_000);
            // Output frame `n` is the input at `n * from / 48000 - 2` input frames: the sine it
            // would be, two input frames late. The first frames come out of the empty history.
            for (n, frame) in out.iter().enumerate().skip(16) {
                let seconds = n as f32 / 48_000.0 - 2.0 / from as f32;
                let ideal = (TAU * 1000.0 * seconds).sin();
                assert!((frame[0] - ideal).abs() < 2e-3, "{from}: frame {n}");
                assert_eq!(frame[1], -frame[0]);
            }
            // No step between neighbours beyond what a 1 kHz sine has at 48 kHz.
            let steps = out.windows(2).map(|pair| (pair[1][0] - pair[0][0]).abs());
            assert!(steps.fold(0.0, f32::max) < 0.14);
        }
    }

    /// What a reader saw of a simulated device.
    struct Heard {
        /// Reads that found nothing, after the first `settle_ms`.
        holes: u32,
        /// The least and the most that was left after a read from then on, in milliseconds.
        fill: (f32, f32),
        /// The largest step between two samples of the left side from then on.
        step: f32,
        /// The cushion at the end, in milliseconds.
        cushion: usize,
    }

    /// Reads a block every 1024 frames for `seconds` from a device that delivers `burst` frames
    /// of a 440 Hz sine at a time and whose clock runs `ppm` parts per million fast. It stalls
    /// for `stall_ms` at 100 ms. Nothing sleeps: the two clocks are counted.
    fn simulate(ppm: f64, burst: usize, seconds: u64, stall_ms: f64, settle_ms: f64) -> Heard {
        let (mut sink, mut reader) = ring(RATE);
        let mut block = [0.0f32; 2048];
        let sine = |n: u64| 0.5 * (TAU * 440.0 * (n % 48_000) as f32 / 48_000.0).sin();
        let ms = |samples: usize| samples as f32 / 96.0;
        let mut heard = Heard {
            holes: 0,
            fill: (f32::MAX, 0.0),
            step: 0.0,
            cushion: 0,
        };
        // In frames of the reader's clock; the device is 7 frames out of step with it.
        let (mut written, mut next_write, mut last) = (0u64, 7.0f64, None::<f32>);
        for read in 1..=seconds * 48_000 / 1024 {
            let now = (read * 1024) as f64;
            while next_write <= now {
                let stalled = (4800.0..4800.0 + stall_ms * 48.0).contains(&next_write);
                if !stalled {
                    let frames = (written..written + burst as u64).map(|n| [sine(n), -sine(n)]);
                    sink.frames(frames, RATE);
                }
                written += burst as u64;
                next_write += burst as f64 / (1.0 + ppm * 1e-6);
            }
            let read = reader.read(&mut block);
            if now < settle_ms * 48.0 {
                continue;
            }
            if !read {
                heard.holes += 1;
                last = None;
                continue;
            }
            let left = ms(sink.held());
            heard.fill = (heard.fill.0.min(left), heard.fill.1.max(left));
            for frame in block.as_chunks::<2>().0 {
                let step = last.map_or(0.0, |last| (frame[0] - last).abs());
                heard.step = heard.step.max(step);
                last = Some(frame[0]);
            }
        }
        heard.cushion = reader.cushion / 96;
        heard
    }

    /// The largest step a 440 Hz sine of amplitude 0.5 has at 48 kHz, with the 0.1 % its rate
    /// may be bent by and a little for the interpolation.
    const SINE_STEP: f32 = 0.5 * TAU * 440.0 / 48_000.0 * 1.01;

    #[test]
    fn a_device_on_a_faster_or_slower_clock_is_followed_without_a_skip_or_a_gap() {
        for ppm in [200.0, -200.0] {
            // Three minutes: unfollowed, 36 ms more or less than the 20 ms the ring starts with.
            let heard = simulate(ppm, 480, 180, 0.0, 1000.0);
            eprintln!(
                "{ppm} ppm: between {:.1} and {:.1} ms were left, the largest step was {:.4}",
                heard.fill.0, heard.fill.1, heard.step
            );
            assert_eq!(heard.holes, 0, "{ppm} ppm");
            assert_eq!(heard.cushion, 20, "{ppm} ppm");
            // Near the cushion, which also says that nothing was skipped: that takes 170 ms more.
            assert!(heard.fill.0 >= 5.0 && heard.fill.1 <= 35.0, "{ppm} ppm");
            // Neither a skip nor a gap nor taking over from the copying is a jump in the sine.
            assert!(heard.step <= SINE_STEP, "{ppm} ppm: {}", heard.step);
        }
    }

    #[test]
    fn a_writer_that_starts_to_follow_goes_on_without_a_seam() {
        let (mut sink, mut reader) = ring(RATE);
        // A ramp, a frame at a time and in bursts: copied, then bent by 500 ppm either way, then
        // unbent, which stays with the resampler.
        let ramp = |frames: std::ops::Range<u32>| frames.map(|n| [n as f32, -(n as f32)]);
        sink.frames(ramp(0..1000), RATE);
        sink.drift.store(500, Ordering::Relaxed);
        (1000..1100).for_each(|n| sink.frames(ramp(n..n + 1), RATE));
        sink.frames(ramp(1100..2000), RATE);
        sink.drift.store(-500, Ordering::Relaxed);
        sink.frames(ramp(2000..3000), RATE);
        sink.drift.store(0, Ordering::Relaxed);
        sink.frames(ramp(3000..4000), RATE);
        assert!(sink.following);

        let mut heard = vec![0.0f32; sink.held()];
        assert_eq!(reader.consumer.pop_slice(&mut heard), heard.len());
        let left: Vec<f32> = heard.iter().step_by(2).copied().collect();
        // The first thousand are the ramp itself.
        assert!(
            left[..1000]
                .iter()
                .enumerate()
                .all(|(n, sample)| *sample == n as f32)
        );
        // Every frame after it is one further, give or take the bend: none twice, none left out.
        for pair in left.windows(2) {
            assert!((pair[1] - pair[0] - 1.0).abs() < 0.01, "{pair:?}");
        }
        // Two frames are still in the resampler, and the bends cancel out.
        assert!((left.len() as i64 - 3998).abs() <= 1, "{}", left.len());
    }

    #[test]
    fn a_device_on_the_reader_s_clock_is_copied_untouched() {
        let (mut sink, mut reader) = ring(RATE);
        let mut block = [0.0f32; 2048];
        // 1024 frames every read for a minute, each sample its own value.
        let mut next = 0u32;
        let mut expected = None;
        for _ in 0..60 * 48_000 / 1024 {
            sink.frames((next..next + 1024).map(|n| [n as f32, -(n as f32)]), RATE);
            next = (next + 1024) % (1 << 20);
            if reader.read(&mut block) {
                let first = *expected.get_or_insert(block[0]);
                assert_eq!(block[0], first);
                assert_eq!(block[2046], (first + 1023.0) % (1 << 20) as f32);
                expected = Some((first + 1024.0) % (1 << 20) as f32);
            }
        }
        assert!(expected.is_some());
        assert!(!sink.following);
    }

    #[test]
    fn a_cushion_that_grew_shrinks_again_when_less_is_enough() {
        // The device stalls for 40 ms right after the start: the ring runs dry and the cushion
        // doubles. From two seconds on nothing is missing, and after two minutes the cushion and
        // the fill are back where they started.
        let grown = simulate(0.0, 480, 2, 40.0, 0.0);
        assert_eq!(grown.cushion, 40);
        let heard = simulate(0.0, 480, 120, 40.0, 2000.0);
        assert_eq!(heard.holes, 0);
        assert_eq!(heard.cushion, 20);
        assert!(heard.step <= SINE_STEP, "{}", heard.step);
        let end = simulate(0.0, 480, 121, 40.0, 120_000.0);
        eprintln!(
            "between {:.1} and {:.1} ms are left at the end",
            end.fill.0, end.fill.1
        );
        assert!(end.fill.1 <= 35.0);
    }

    #[test]
    fn a_cushion_stays_as_long_as_a_device_that_delivers_in_bursts_needs_it() {
        // 40 ms at a time is more than the 20 ms a ring starts with: the cushion grows in the
        // first reads, and no later try to shrink it leaves the ring dry.
        let heard = simulate(0.0, 1920, 180, 0.0, 2000.0);
        eprintln!(
            "a cushion of {} ms, between {:.1} and {:.1} ms were left",
            heard.cushion, heard.fill.0, heard.fill.1
        );
        assert_eq!(heard.holes, 0);
        assert!(heard.cushion >= 40);
        assert!(heard.step <= SINE_STEP, "{}", heard.step);
    }

    #[test]
    fn a_sink_resamples_what_a_device_at_another_rate_delivers() {
        let (mut sink, _reader) = ring(RATE);
        sink.frames(constant(0.5, 4410), 44_100);
        let frames = sink.held() as i64 / 2;
        assert!((frames - 4800).abs() <= 1, "{frames}");
    }
}
