//! The audio thread: once per block it takes a block from every channel that sounds, delays it by
//! its sync offset, downmixes it when it is mono, runs its filters, turns the game down while an
//! alert sounds, applies the fader and the balance, measures, sums the mix of each track it is in,
//! limits each mix to full scale and hands the mixes on. Track 1 is the stream mix; the other
//! tracks are mixed only while a tap listens to them.
//!
//! It also listens to every muted microphone, after its filters: one that keeps picking up a
//! voice is in [`Shared::talking`], for the app to say that the microphone is muted.
//!
//! A block has `N` channels: 2 for stereo and mono, else those of the layout the outputs encode
//! (`super::layout`). Mono is a stereo mix whose sides are averaged before the limiter.
//!
//! The thread exists only while something needs the sound (`super::Audio` starts and ends it),
//! and it opens a device only for a channel of its spec. It never touches the engine: the main
//! thread sends [`Command`]s, and the levels are read from [`Shared`].
//!
//! A device is looked for and opened on a thread of its own (`audio-devices`), never on the
//! audio thread: listing the devices and opening one can take a second (a Bluetooth headset),
//! and a microphone that is unplugged is tried again every two seconds for as long as it is
//! away. The mix goes on meanwhile, with silence for the channel.

use std::collections::HashMap;
use std::f32::consts::FRAC_PI_2;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SendError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::super::compose::SourceSpec;
use super::super::platform;
use super::filters::{Chain, MixLimiter, Ramp};
use super::layout::{self, Matrix, Speakers};
use super::ring::{Reader, Sink, ring_for};
use super::spec::{AudioSpec, ChannelSpec, Duck};
use super::{BLOCK_FRAMES, Devices, RATE, TRACKS, Tap, TapId};
use crate::{ChannelLayout, STREAM_MIX, SourceId, SourceKind};

/// How long a device that did not open (it is unplugged, the OS has not allowed it) waits before
/// the next try, and how often an open one is asked whether it is still the one its source
/// means.
const RETRY: Duration = Duration::from_secs(2);

/// How long the thread waits, before its first block, for the devices of its spec to open: the
/// first block of a recording then has its microphone. A device that takes longer joins later.
const SETTLE: Duration = Duration::from_secs(2);

/// How far behind its clock the thread may be and still make up every block. Further behind (the
/// machine slept), the blocks in between are not produced and the next block's time says so.
const CATCH_UP: Duration = Duration::from_secs(1);

/// Alert ducking: an alert whose peak, after its fader, reaches this (-40 dBFS) turns the game
/// down to [`DUCKED`] (-12 dB) within one block. The game comes back up over [`DUCK_RELEASE`]
/// once no alert reached it for [`DUCK_HOLD`].
const ALERT_PEAK: f32 = 0.01;
const DUCKED: f32 = 0.25;
const DUCK_HOLD: Duration = Duration::from_millis(500);
const DUCK_RELEASE: Duration = Duration::from_millis(600);

/// A muted microphone is taken to pick up a voice when its peak, after its filters, reaches this
/// (-30 dBFS) for [`TALK_FOR`], pauses of up to [`TALK_GAP`] included. It stays said for
/// [`TALK_HOLD`] after the last of it.
const TALK_PEAK: f32 = 0.0316;
const TALK_FOR: Duration = Duration::from_millis(300);
const TALK_GAP: Duration = Duration::from_millis(400);
const TALK_HOLD: Duration = Duration::from_secs(2);

/// Left and right peak, then left and right RMS: linear, 0 for silence.
pub(crate) type Levels = [f32; 4];

/// When block `index` starts, counted from the thread's first block. A block is 1024 frames at
/// 48 kHz, which is 64/3 ms; computed from the index so that no rounding adds up.
pub(crate) fn block_time(index: u64) -> Duration {
    Duration::from_nanos(index * 64_000_000 / 3)
}

/// The levels of one interleaved block. The two bars of a meter are the two sides: of a surround
/// block each shows its loudest channel, and those in the middle count for both.
pub(crate) fn measure<const N: usize>(block: &[f32]) -> Levels {
    let (mut peak, mut squares) = ([0.0f32; N], [0.0f32; N]);
    for frame in block.as_chunks::<N>().0 {
        for (channel, sample) in frame.iter().enumerate() {
            peak[channel] = peak[channel].max(sample.abs());
            squares[channel] += sample * sample;
        }
    }
    let frames = (block.len() / N).max(1) as f32;
    let rms = squares.map(|sum| (sum / frames).sqrt());
    let side = |levels: &[f32; N], side: usize| {
        let on_it =
            |(channel, _): &(usize, &f32)| layout::side(*channel).is_none_or(|on| on == side);
        let levels = levels.iter().enumerate().filter(on_it);
        levels.fold(0.0f32, |loudest, (_, level)| loudest.max(*level))
    };
    [side(&peak, 0), side(&peak, 1), side(&rms, 0), side(&rms, 1)]
}

/// The loudest sample of a block, linear.
fn peak(block: &[f32]) -> f32 {
    block
        .iter()
        .fold(0.0, |peak, sample| peak.max(sample.abs()))
}

/// The game's gain in alert ducking.
#[derive(Debug)]
struct Ducker {
    gain: f32,
    /// How long ago an alert last sounded.
    quiet: Duration,
}

impl Default for Ducker {
    fn default() -> Self {
        Self {
            gain: 1.0,
            quiet: Duration::MAX,
        }
    }
}

impl Ducker {
    /// The game's gain at the end of the next block, after a block in which an alert `sounded`
    /// or not. A block late, which nobody hears: the channels are mixed in the model's order,
    /// and an alert may come after the game.
    fn next(&mut self, sounded: bool) -> f32 {
        let block = block_time(1);
        self.quiet = if sounded {
            Duration::ZERO
        } else {
            self.quiet.saturating_add(block)
        };
        self.gain = if self.quiet < DUCK_HOLD {
            DUCKED
        } else {
            let step = (1.0 - DUCKED) * block.as_secs_f32() / DUCK_RELEASE.as_secs_f32();
            (self.gain + step).min(1.0)
        };
        self.gain
    }
}

/// Listens to one muted microphone for a voice: the user forgot to unmute.
#[derive(Debug, Default)]
struct Talk {
    since: Option<Instant>,
    loud: Option<Instant>,
    until: Option<Instant>,
}

impl Talk {
    /// Takes the block that starts `at` with its `peak`; whether a voice is heard now.
    fn hear(&mut self, peak: f32, at: Instant) -> bool {
        if peak >= TALK_PEAK {
            self.since.get_or_insert(at);
            self.loud = Some(at);
        } else if self
            .loud
            .is_none_or(|loud| at.duration_since(loud) > TALK_GAP)
        {
            self.since = None;
        }
        if let (Some(since), Some(loud)) = (self.since, self.loud)
            && loud.duration_since(since) >= TALK_FOR
        {
            self.until = Some(loud + TALK_HOLD);
        }
        self.until.is_some_and(|until| at < until)
    }
}

/// A linear level in dBFS; silence is `-inf`.
pub(crate) fn db(linear: f32) -> f32 {
    20.0 * linear.log10()
}

/// The gains of the left and the right side for a balance (`-1.0` left, `0.0` centre, `1.0`
/// right): the side it moves away from fades out on a quarter cosine, the other stays at unity,
/// so the centre is exactly what came in and a full turn leaves one side silent.
pub(crate) fn balance(balance: f32) -> [f32; 2] {
    let away = |amount: f32| (amount.clamp(0.0, 1.0) * FRAC_PI_2).cos().max(0.0);
    [away(balance), away(-balance)]
}

/// The gain of every channel for a balance and a fader. What is in the middle is on neither side, and
/// the balance leaves it alone.
fn gains<const N: usize>(channel: &ChannelSpec) -> [f32; N] {
    let sides = balance(channel.balance).map(|side| side * channel.gain);
    std::array::from_fn(|index| layout::side(index).map_or(channel.gain, |side| sides[side]))
}

/// Gives both sides of an interleaved stereo block the average of the two.
pub(crate) fn downmix(block: &mut [f32]) {
    for frame in block.as_chunks_mut::<2>().0 {
        let mono = (frame[0] + frame[1]) * 0.5;
        *frame = [mono; 2];
    }
}

/// Applies the channel's fader and balance to `block`, which is what its meter shows from then
/// on, and adds it to the mix of every track it is in that is being `mixed` (bit 0 is track 1,
/// `tracks[0]`) and to the monitor output, as the channel says. A fader or a balance that moved,
/// or a mute, glides there across the block (`fader` is where it was): a jump is heard as a
/// click.
pub(crate) fn route<const N: usize>(
    channel: &ChannelSpec,
    fader: &mut Ramp<N>,
    block: &mut [f32],
    tracks: &mut [impl AsMut<[f32]>],
    mixed: u8,
    monitor: &mut [f32],
) {
    fader.apply_sides(block, gains(channel));
    let add = |sum: &mut [f32]| {
        sum.iter_mut()
            .zip(&*block)
            .for_each(|(sum, sample)| *sum += sample);
    };
    if channel.in_mix {
        let routed = channel.tracks & mixed;
        for (track, sum) in tracks.iter_mut().enumerate() {
            if routed & 1 << track != 0 {
                add(sum.as_mut());
            }
        }
    }
    if channel.monitor {
        add(monitor);
    }
}

/// What the audio thread shares with the engine's side.
#[derive(Default)]
pub(crate) struct Shared {
    /// Whether the levels are being read; nothing is measured otherwise.
    pub metering: AtomicBool,
    /// The stream mix and every channel that sounds, with the highest levels since the last
    /// meter frame. `super::Audio` keeps the list; the thread only raises the levels in it. Held
    /// for a few comparisons at a time, and never by a device callback.
    pub levels: Mutex<Vec<(SourceId, Levels)>>,
    /// Blocks mixed since the engine started.
    pub blocks: AtomicU64,
    /// Device streams that are open right now: captures and the monitor output.
    pub streams: AtomicU64,
    /// The muted microphones that pick up a voice now. Written only when it changes.
    pub talking: Mutex<Vec<SourceId>>,
}

pub(crate) enum Command {
    Spec(Arc<AudioSpec>),
    /// A tap of a track: 0 is track 1.
    Attach(TapId, u8, Tap),
    /// The tap is sent back once the thread no longer calls it.
    Detach(TapId, Sender<Option<Tap>>),
    Shutdown,
}

/// A device stream, counted in [`Shared::streams`] while it is open.
struct Stream {
    _device: Box<dyn Send>,
    shared: Arc<Shared>,
}

impl Stream {
    fn new(device: Box<dyn Send>, shared: &Arc<Shared>) -> Self {
        shared.streams.fetch_add(1, Ordering::Relaxed);
        Self {
            _device: device,
            shared: Arc::clone(shared),
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.shared.streams.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A device while a channel or the monitor output needs it.
enum Device<End> {
    /// The mixer's end of the device's ring, and the stream that is open for as long as this is.
    Open(End, #[allow(dead_code)] Stream),
    /// Being opened on the devices' thread, as the open with this number.
    Opening(u64),
    /// It did not open, or its stream ended; tried again at this time.
    Waiting(Instant),
}

/// What the devices' thread answers: the open with this number is over, with the mixer's end of
/// the device's ring and its stream, or why there is none.
enum Opened {
    Input(SourceId, u64, Result<(Reader, Box<dyn Send>), String>),
    Monitor(u64, Result<(Sink, Box<dyn Send>), String>),
}

type Open = Box<dyn FnOnce() -> Opened + Send>;

/// Starts the thread that opens devices, one after the other. It ends when the mixer is gone,
/// after the open it is in; a device that opened for nobody is closed there.
fn opener() -> (Sender<Open>, Receiver<Opened>) {
    let (opens, inbox) = mpsc::channel::<Open>();
    let (answers, opened) = mpsc::channel();
    let work = move || {
        for open in inbox {
            if answers.send(open()).is_err() {
                break;
            }
        }
    };
    let thread = std::thread::Builder::new().name("audio-devices".into());
    if let Err(error) = thread.spawn(work) {
        // Its inbox went with it, so every open runs on the audio thread instead.
        log::warn!("no thread to open audio devices on: {error}");
    }
    (opens, opened)
}

impl<End> Device<End> {
    /// Whether to open the device now. A stream that ended (`lost`) is let go and waits like
    /// one that did not open, so that a device that keeps failing is not opened every block.
    fn due(&mut self, lost: impl Fn(&End) -> bool, now: Instant) -> bool {
        if matches!(self, Device::Open(end, _) if lost(end)) {
            *self = Device::Waiting(now + RETRY);
        }
        matches!(self, Device::Waiting(at) if now >= *at)
    }

    /// Whether it waits for the answer to the open with this number.
    fn opening(&self, number: u64) -> bool {
        matches!(self, Device::Opening(asked) if *asked == number)
    }
}

struct Input {
    source: SourceSpec,
    device: Device<Reader>,
    /// What [`Devices::route`] said when the device was opened, and when it is asked again.
    route: Option<String>,
    check: Instant,
    /// Why the device did not open, once it was said: the retries say only what is new.
    said: Option<String>,
}

impl Input {
    /// Whether an open device is no longer the one its source means (the system's default
    /// device changed). Asked once per [`RETRY`], not per block.
    fn moved(&mut self, devices: &dyn Devices, now: Instant) -> bool {
        if now < self.check || !matches!(self.device, Device::Open(..)) {
            return false;
        }
        self.check = now + RETRY;
        devices.route(&self.source) != self.route
    }
}

pub(crate) struct Mixer<const N: usize> {
    devices: Arc<dyn Devices>,
    /// The layout the user chose, the speakers a block is for ([`ChannelLayout::encoded`]'s), and
    /// what makes a surround channel that is set to mono.
    layout: ChannelLayout,
    speakers: Speakers,
    mono: Matrix,
    /// The devices' thread: what it is to open, and what it opened.
    opens: Sender<Open>,
    opened: Receiver<Opened>,
    /// Opens asked for so far.
    asked: u64,
    shared: Arc<Shared>,
    spec: Arc<AudioSpec>,
    /// A spec arrived that the devices were not compared with yet.
    changed: bool,
    inputs: HashMap<SourceId, Input>,
    /// The filters of every channel of the spec, in the same order.
    chains: Vec<Chain<N>>,
    /// The monitor output, while some channel monitors.
    monitor: Option<Device<Sink>>,
    /// The device the monitor output was opened on: the spec's `monitor_device` then.
    monitor_device: Option<String>,
    /// Why the monitor output did not open, once it was said.
    monitor_said: Option<String>,
    /// And the track each one listens to.
    taps: Vec<(TapId, u8, Tap)>,
    /// One channel's block and the monitor's sum.
    blocks: Box<[[[f32; N]; BLOCK_FRAMES]; 2]>,
    /// The mix of every track; the first is the stream mix. Only the tracks a tap listens to
    /// are mixed, and track 1, which the meters show.
    mixes: Box<[Vec<f32>; TRACKS]>,
    /// The limiter of every track's mix, and the tracks that were mixed in the last block: a
    /// track that starts being mixed starts with a fresh one.
    limiters: Box<[MixLimiter<N>; TRACKS]>,
    limited: u8,
    monitor_limiter: MixLimiter<N>,
    measured: Vec<(SourceId, Levels)>,
    ducker: Ducker,
    /// Whether an alert sounded in the last block.
    alerted: bool,
    /// The muted microphones listened to, and those that picked up a voice in the last block.
    talks: HashMap<SourceId, Talk>,
    talking: Vec<SourceId>,
}

impl<const N: usize> Mixer<N> {
    /// A mixer for `layout`, which is mixed in `N` channels.
    pub(crate) fn new(
        devices: Arc<dyn Devices>,
        shared: Arc<Shared>,
        spec: Arc<AudioSpec>,
        layout: ChannelLayout,
    ) -> Self {
        let speakers = layout::speakers(layout.encoded());
        debug_assert_eq!(layout::count(speakers), N, "{layout:?}");
        let (opens, opened) = opener();
        let mut mixer = Self {
            devices,
            layout,
            speakers,
            mono: layout::mono(speakers),
            opens,
            opened,
            asked: 0,
            shared,
            spec,
            changed: true,
            inputs: HashMap::new(),
            chains: Vec::new(),
            monitor: None,
            monitor_device: None,
            monitor_said: None,
            taps: Vec::new(),
            blocks: Box::new([[[0.0; N]; BLOCK_FRAMES]; 2]),
            mixes: Box::new(std::array::from_fn(|_| vec![0.0; BLOCK_FRAMES * N])),
            limiters: Box::new(std::array::from_fn(|_| MixLimiter::new())),
            limited: 0,
            monitor_limiter: MixLimiter::new(),
            measured: Vec::new(),
            ducker: Ducker::default(),
            alerted: false,
            talks: HashMap::new(),
            talking: Vec::new(),
        };
        mixer.sync_chains();
        mixer
    }

    pub(super) fn handle(&mut self, command: Command) {
        match command {
            Command::Spec(spec) => {
                self.spec = spec;
                self.changed = true;
                self.sync_chains();
            }
            Command::Attach(id, track, tap) => self.taps.push((id, track, tap)),
            Command::Detach(id, done) => {
                let index = self.taps.iter().position(|(known, ..)| *known == id);
                let _ = done.send(index.map(|index| self.taps.remove(index).2));
            }
            Command::Shutdown => {}
        }
    }

    /// Gives every channel of the spec its filters and its delay. A channel that stays keeps
    /// their state.
    fn sync_chains(&mut self) {
        let mut old = std::mem::take(&mut self.chains);
        let chains = self.spec.channels.iter().map(|channel| {
            let id = channel.source.id;
            let mut chain = match old.iter().position(|chain| chain.source == id) {
                Some(index) => {
                    let mut chain = old.swap_remove(index);
                    chain.update(&channel.filters);
                    chain
                }
                None => {
                    let mut chain = Chain::new(id, &channel.filters);
                    // A channel starts at its fader, not on the way there.
                    chain.fader = Ramp(gains(channel));
                    chain
                }
            };
            chain.delay.set(channel.delay);
            chain
        });
        self.chains = chains.collect();
        let spec = &self.spec;
        self.talks
            .retain(|id, _| spec.channels.iter().any(|channel| channel.source.id == *id));
    }

    /// The number of the next open: what waits for it says so, and takes only its answer.
    fn number(&mut self) -> u64 {
        self.asked += 1;
        self.asked
    }

    /// Has `open` run on the devices' thread. Without that thread it runs here, and its answer
    /// is taken at once.
    fn ask(&mut self, open: impl FnOnce() -> Opened + Send + 'static, now: Instant) {
        if let Err(SendError(open)) = self.opens.send(Box::new(open)) {
            self.take(open(), now);
        }
    }

    /// Takes an answer of the devices' thread. One that nobody waits for any more (its source is
    /// gone or changed, monitoring is off) is let go, which closes the device.
    fn take(&mut self, opened: Opened, now: Instant) {
        match opened {
            Opened::Input(id, number, opened) => {
                let waiting = self.inputs.get_mut(&id);
                let Some(input) = waiting.filter(|input| input.device.opening(number)) else {
                    return;
                };
                match opened {
                    Ok((reader, stream)) => {
                        input.device = Device::Open(reader, Stream::new(stream, &self.shared));
                        input.said = None;
                    }
                    Err(error) => {
                        if input.said.as_deref() != Some(&error) {
                            log::warn!("source {} is not heard yet: {error}", id.0);
                        }
                        input.device = Device::Waiting(now + RETRY);
                        input.said = Some(error);
                    }
                }
            }
            Opened::Monitor(number, opened) => {
                let waiting = self.monitor.as_mut();
                let Some(monitor) = waiting.filter(|device| device.opening(number)) else {
                    return;
                };
                match opened {
                    Ok((sink, stream)) => {
                        *monitor = Device::Open(sink, Stream::new(stream, &self.shared));
                        self.monitor_said = None;
                    }
                    Err(error) => {
                        if self.monitor_said.as_deref() != Some(&error) {
                            log::warn!("nothing to monitor on yet: {error}");
                        }
                        *monitor = Device::Waiting(now + RETRY);
                        self.monitor_said = Some(error);
                    }
                }
            }
        }
    }

    /// Waits for the devices that are being opened, until `deadline` at the latest.
    pub(super) fn settle(&mut self, deadline: Instant) {
        let opening = |mixer: &Self| {
            let mut inputs = mixer.inputs.values().map(|input| &input.device);
            inputs.any(|device| matches!(device, Device::Opening(_)))
                || matches!(mixer.monitor, Some(Device::Opening(_)))
        };
        while opening(self) {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.opened.recv_timeout(left) {
                Ok(opened) => self.take(opened, Instant::now()),
                Err(_) => break,
            }
        }
    }

    /// Opens, reopens and closes the devices so that they are the spec's. Called for every
    /// block, so it does little then: a source is compared with what is open only after a spec
    /// arrived, a device is asked about only when a retry is due, and a device is opened on
    /// the devices' thread, whose answers are taken here.
    pub(super) fn sync_devices(&mut self, now: Instant) {
        while let Ok(opened) = self.opened.try_recv() {
            self.take(opened, now);
        }
        let spec = Arc::clone(&self.spec);
        let changed = std::mem::take(&mut self.changed);
        if changed {
            let sounds =
                |id: &SourceId| spec.channels.iter().any(|channel| channel.source.id == *id);
            self.inputs.retain(|id, _| sounds(id));
        }
        for channel in &spec.channels {
            let source = &channel.source;
            let open = match self.inputs.get_mut(&source.id) {
                None => true,
                Some(input) => {
                    (changed && input.source != *source)
                        || input.device.due(Reader::lost, now)
                        || input.moved(&*self.devices, now)
                }
            };
            if !open {
                continue;
            }
            // The old stream ends before the new one starts: both may want the same device.
            let old = self.inputs.remove(&source.id);
            let said = old.and_then(|old| old.said.filter(|_| old.source == *source));
            // Asked before it opens: a default that changes in between is opened once more
            // instead of being missed.
            let route = self.devices.route(source);
            let number = self.number();
            let input = Input {
                source: source.clone(),
                device: Device::Opening(number),
                route,
                check: now + RETRY,
                said,
            };
            self.inputs.insert(source.id, input);
            let (devices, wanted) = (Arc::clone(&self.devices), source.clone());
            let (heard, held) = (layout::speakers(self.layout), self.speakers);
            let open = move || {
                let (sink, reader) = ring_for(heard, held, RATE);
                let opened = devices.capture(&wanted, sink);
                let opened = opened.map(|stream| (reader, stream));
                Opened::Input(wanted.id, number, opened.map_err(|error| error.to_string()))
            };
            self.ask(open, now);
        }

        if !spec.monitors() {
            self.monitor = None;
            return;
        }
        let open = match &mut self.monitor {
            None => true,
            Some(device) => {
                (changed && self.monitor_device != spec.monitor_device)
                    || device.due(Sink::lost, now)
            }
        };
        if open {
            let number = self.number();
            // The old stream ends here, before the new one starts.
            self.monitor = Some(Device::Opening(number));
            self.monitor_device.clone_from(&spec.monitor_device);
            let (devices, wanted) = (Arc::clone(&self.devices), spec.monitor_device.clone());
            let layout = self.layout;
            let open = move || {
                let opened = devices.monitor(wanted.as_deref(), layout);
                let opened = opened.map(|(stream, sink)| (sink, stream));
                Opened::Monitor(number, opened.map_err(|error| error.to_string()))
            };
            self.ask(open, now);
        }
    }

    /// Mixes the block that starts at `start`.
    fn block(&mut self, start: Instant) {
        self.sync_devices(Instant::now());
        let metering = self.shared.metering.load(Ordering::Relaxed);
        let [block, monitor] = &mut *self.blocks;
        let (block, monitor) = (block.as_flattened_mut(), monitor.as_flattened_mut());
        let mixes = &mut *self.mixes;
        let mixed = self.taps.iter().fold(1u8, |mixed, tap| mixed | 1 << tap.1);
        let is_mixed = |track: &usize| mixed & 1 << track != 0;
        (0..TRACKS)
            .filter(is_mixed)
            .for_each(|track| mixes[track].fill(0.0));
        monitor.fill(0.0);
        self.measured.clear();
        let (duck_from, duck_to) = (self.ducker.gain, self.ducker.next(self.alerted));
        self.alerted = false;
        let talking = self.talking.len();
        self.talking.clear();
        for (channel, chain) in self.spec.channels.iter().zip(&mut self.chains) {
            let id = channel.source.id;
            match self.inputs.get_mut(&id).map(|input| &mut input.device) {
                Some(Device::Open(reader, _)) => {
                    reader.read(block);
                }
                _ => block.fill(0.0),
            }
            chain.delay.process(block);
            // Like libobs: mono before the filters; and the filters before the fader and the
            // balance, which change the level, not what a filter does.
            if channel.mono && N == 2 {
                downmix(block);
            } else if channel.mono {
                layout::apply::<N>(&self.mono, block);
            }
            chain.process(block);
            if channel.muted && channel.source.kind == SourceKind::AudioInput {
                let talk = self.talks.entry(id).or_default();
                if talk.hear(peak(block), start) {
                    self.talking.push(id);
                }
            } else {
                self.talks.remove(&id);
            }
            if channel.duck == Duck::Game && (duck_from < 1.0 || duck_to < 1.0) {
                Ramp::<N>::new(duck_from).apply(block, duck_to);
            }
            route(channel, &mut chain.fader, block, mixes, mixed, monitor);
            if channel.duck == Duck::Alert && peak(block) >= ALERT_PEAK {
                self.alerted = true;
            }
            if metering {
                self.measured.push((id, measure::<N>(block)));
            }
        }
        let fresh = mixed & !self.limited;
        self.limited = mixed;
        for track in (0..TRACKS).filter(is_mixed) {
            if fresh & 1 << track != 0 {
                self.limiters[track] = MixLimiter::new();
            }
            if self.layout == ChannelLayout::Mono {
                downmix(&mut mixes[track]);
            }
            self.limiters[track].process(&mut mixes[track]);
        }
        if talking != self.talking.len() || talking > 0 {
            let said = self.shared.talking.lock();
            let mut said = said.unwrap_or_else(PoisonError::into_inner);
            if *said != self.talking {
                said.clone_from(&self.talking);
            }
        }
        if metering {
            self.measured.push((STREAM_MIX, measure::<N>(&mixes[0])));
            let levels = self.shared.levels.lock();
            let mut levels = levels.unwrap_or_else(PoisonError::into_inner);
            for (id, new) in &self.measured {
                if let Some((_, highest)) = levels.iter_mut().find(|(known, _)| known == id) {
                    *highest = [0, 1, 2, 3].map(|level| highest[level].max(new[level]));
                }
            }
        }
        for (_, track, tap) in &mut self.taps {
            tap(&mixes[usize::from(*track)], start);
        }
        if let Some(Device::Open(sink, _)) = &mut self.monitor {
            // What viewers hear, on the speakers there are here.
            if self.layout == ChannelLayout::Mono {
                downmix(monitor);
            } else if N > 2 {
                layout::apply::<N>(&sink.matrix(self.speakers), monitor);
            }
            self.monitor_limiter.process(monitor);
            sink.frames(monitor.as_chunks::<N>().0.iter().copied(), RATE);
        }
        self.shared.blocks.fetch_add(1, Ordering::Relaxed);
    }
}

/// The thread's loop, until [`Command::Shutdown`] or until its `Audio` is gone.
pub(crate) fn run<const N: usize>(mut mixer: Mixer<N>, commands: &Receiver<Command>) {
    // The same priority and timer resolution as the thread that produces the frames: a block
    // that is late is a gap in what a device plays or an output sends.
    platform::render_thread_started();
    platform::render_thread_active(true);
    // The devices open before the clock starts, so that the first block has their sound.
    mixer.sync_devices(Instant::now());
    mixer.settle(Instant::now() + SETTLE);
    let epoch = Instant::now();
    let mut index = 0u64;
    loop {
        // A block is mixed when it is over: its sound has arrived by then.
        let due = epoch + block_time(index + 1);
        match commands.recv_timeout(due.saturating_duration_since(Instant::now())) {
            Ok(Command::Shutdown) | Err(RecvTimeoutError::Disconnected) => break,
            Ok(command) => {
                mixer.handle(command);
                continue;
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
        mixer.block(epoch + block_time(index));
        index += 1;
        let behind = Instant::now().saturating_duration_since(epoch + block_time(index + 1));
        if behind > CATCH_UP {
            index += (behind.as_nanos() * 3 / 64_000_000) as u64;
        }
    }
    // Nothing is listened to any more.
    let talking = mixer.shared.talking.lock();
    talking.unwrap_or_else(PoisonError::into_inner).clear();
    // The devices close here, before the thread says that it no longer produces anything.
    drop(mixer);
    platform::render_thread_active(false);
}

const _: () = assert!(
    BLOCK_FRAMES == 1024 && RATE == 48_000,
    "block_time assumes 64/3 ms"
);

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;

    use super::super::BLOCK_SAMPLES;
    use super::*;
    use crate::{SourceKind, encode_meter_frame};

    // Stereo, what nearly every mix is; the surround tests name their channels.
    type MixLimiter = super::MixLimiter<2>;
    type Ramp = super::Ramp<2>;

    fn measure(block: &[f32]) -> Levels {
        super::measure::<2>(block)
    }

    fn channel(gain: f32, in_mix: bool, monitor: bool) -> ChannelSpec {
        ChannelSpec {
            source: SourceSpec {
                id: SourceId(1),
                kind: SourceKind::AudioInput,
                obs_id: String::new(),
                settings: Default::default(),
            },
            filters: Vec::new(),
            gain,
            muted: false,
            duck: Duck::None,
            widget: None,
            in_mix,
            monitor,
            delay: 0,
            balance: 0.0,
            mono: false,
            tracks: crate::ALL_TRACKS,
        }
    }

    fn sine(amplitude: f32) -> Vec<f32> {
        let frame = |n: usize| amplitude * (TAU * 1000.0 * n as f32 / RATE as f32).sin();
        (0..BLOCK_FRAMES)
            .flat_map(|n| [frame(n), frame(n) / 2.0])
            .collect()
    }

    #[test]
    fn a_full_scale_sine_peaks_at_0_dbfs_and_has_an_rms_3_db_below() {
        let [peak, peak_right, rms, rms_right] = measure(&sine(1.0)).map(db);
        assert!(peak.abs() < 0.01, "{peak}");
        assert!((rms + 3.01).abs() < 0.1, "{rms}");
        // Half the amplitude on the right is 6.02 dB less.
        assert!((peak_right + 6.02).abs() < 0.01, "{peak_right}");
        assert!((rms_right + 9.03).abs() < 0.1, "{rms_right}");
    }

    #[test]
    fn levels_come_out_in_the_meter_frame_s_half_decibels() {
        let levels = |block: &[f32]| {
            let [left, right, rms_left, rms_right] = measure(block).map(db);
            let levels = crate::ChannelLevels {
                source: STREAM_MIX,
                peak: [left, right],
                rms: [rms_left, rms_right],
            };
            encode_meter_frame(&[levels])[6..].to_vec()
        };
        // -6.02 dBFS is 12 half decibels; a constant has its peak as its RMS.
        let constant: Vec<f32> = [0.5, -0.25].repeat(BLOCK_FRAMES);
        assert_eq!(levels(&constant), [12, 24, 12, 24]);
        assert_eq!(levels(&[0.0; BLOCK_SAMPLES]), [255; 4]);
        assert_eq!(levels(&sine(0.1)), [40, 52, 46, 58]);
    }

    #[test]
    fn a_surround_mix_has_two_bars_and_a_balance_that_leaves_the_middle_alone() {
        // Front, centre, LFE, back: each bar is its side's loudest, and the middle is on both.
        let block = [0.1, 0.2, 0.3, 0.0, 0.5, 0.1].repeat(BLOCK_FRAMES);
        let levels = super::measure::<6>(&block);
        for (level, wanted) in levels.iter().zip([0.5, 0.3, 0.5, 0.3]) {
            assert!((level - wanted).abs() < 1e-3, "{levels:?}");
        }
        let left = ChannelSpec {
            balance: -1.0,
            ..channel(0.5, true, false)
        };
        assert_eq!(gains::<6>(&left), [0.5, 0.0, 0.5, 0.5, 0.5, 0.0]);
    }

    #[test]
    fn the_fader_scales_a_channel_before_its_meter_and_the_mix() {
        let (mut mix, mut monitor) = ([0.0; 4], [0.0; 4]);
        let mut block = [0.5, -0.5, 0.25, 0.0];
        route(
            &channel(2.0, true, false),
            &mut Ramp::new(2.0),
            &mut block,
            std::slice::from_mut(&mut mix),
            1,
            &mut monitor,
        );
        assert_eq!(block, [1.0, -1.0, 0.5, 0.0]);
        assert_eq!(mix, block);
        assert_eq!(monitor, [0.0; 4]);

        // A muted channel has a gain of 0: silent in its meter, the mix and the monitor.
        let mut block = [0.5; 4];
        route(
            &channel(0.0, true, true),
            &mut Ramp::new(0.0),
            &mut block,
            std::slice::from_mut(&mut mix),
            1,
            &mut monitor,
        );
        assert_eq!(block, [0.0; 4]);
        assert_eq!(mix, [1.0, -1.0, 0.5, 0.0]);
        assert_eq!(monitor, [0.0; 4]);
    }

    #[test]
    fn a_mute_and_a_fader_move_glide_across_a_block_in_the_mix_and_the_monitor() {
        // A full-scale 1 kHz sine never steps by more than 0.131 at 48 kHz.
        let largest_step = |block: &[f32]| {
            let left: Vec<f32> = block.iter().step_by(2).copied().collect();
            let steps = left.windows(2).map(|pair| (pair[1] - pair[0]).abs());
            steps.fold(0.0, f32::max)
        };
        let mut fader = Ramp::new(1.0);
        let mut heard = Vec::new();
        let mut monitored = Vec::new();
        // On, muted (the block ends at 0.87 of full scale, where a jump would be), muted, on
        // again at half.
        for gain in [1.0, 0.0, 0.0, 0.5] {
            let (mut mix, mut monitor) = ([0.0; BLOCK_SAMPLES], [0.0; BLOCK_SAMPLES]);
            let mut block: Vec<f32> = (heard.len() / 2..)
                .take(BLOCK_FRAMES)
                .flat_map(|n| [(TAU * 1000.0 * n as f32 / RATE as f32).sin(); 2])
                .collect();
            route(
                &channel(gain, true, true),
                &mut fader,
                &mut block,
                std::slice::from_mut(&mut mix),
                1,
                &mut monitor,
            );
            // The meter's block, the mix and the monitor are the same sound.
            assert_eq!(block, mix);
            heard.extend(mix);
            monitored.extend(monitor);
        }
        assert_eq!(heard, monitored);
        assert!(largest_step(&heard) < 0.14, "{}", largest_step(&heard));
        // It gets there within the block: silent at its end and all through the next one.
        assert_eq!(
            heard[2 * BLOCK_SAMPLES - 2..3 * BLOCK_SAMPLES],
            [0.0; BLOCK_SAMPLES + 2]
        );
        let last = (TAU * 1000.0 * (4 * BLOCK_FRAMES - 1) as f32 / RATE as f32).sin();
        assert!((heard[4 * BLOCK_SAMPLES - 2] - 0.5 * last).abs() < 1e-4);
    }

    #[test]
    fn monitoring_decides_where_a_channel_goes() {
        let routed = |in_mix, monitored| {
            let (mut mix, mut monitor) = ([0.25; 2], [0.0; 2]);
            route(
                &channel(1.0, in_mix, monitored),
                &mut Ramp::new(1.0),
                &mut [0.5; 2],
                std::slice::from_mut(&mut mix),
                1,
                &mut monitor,
            );
            (mix[0], monitor[0])
        };
        // Off, monitor only, monitor and output.
        assert_eq!(routed(true, false), (0.75, 0.0));
        assert_eq!(routed(false, true), (0.25, 0.5));
        assert_eq!(routed(true, true), (0.75, 0.5));
    }

    #[test]
    fn the_balance_fades_the_far_side_on_a_quarter_cosine_and_leaves_the_centre_alone() {
        assert_eq!(balance(0.0), [1.0, 1.0]);
        assert_eq!(balance(1.0), [0.0, 1.0]);
        assert_eq!(balance(-1.0), [1.0, 0.0]);
        // Halfway the far side is 3 dB down; past the end is the end.
        let [left, right] = balance(0.5);
        assert!((db(left) + 3.01).abs() < 0.01 && right == 1.0, "{left}");
        assert_eq!(balance(-2.0), [1.0, 0.0]);
    }

    #[test]
    fn mono_gives_both_sides_their_average_and_the_balance_then_takes_one_away() {
        let mut block = [1.0, 0.0, 0.5, -0.5];
        downmix(&mut block);
        assert_eq!(block, [0.5, 0.5, 0.0, 0.0]);

        // Hard left after the downmix: what was on the right is heard on the left, at half.
        let left = ChannelSpec {
            balance: -1.0,
            ..channel(1.0, true, false)
        };
        let mut block = [0.0, 1.0];
        downmix(&mut block);
        let mut mix = [0.0; 2];
        let mut fader = super::Ramp(balance(-1.0));
        let tracks = std::slice::from_mut(&mut mix);
        route(&left, &mut fader, &mut block, tracks, 1, &mut [0.0; 2]);
        assert_eq!((block, mix), ([0.5, 0.0], [0.5, 0.0]));
    }

    #[test]
    fn a_balance_that_moved_glides_across_the_block_on_its_side_only() {
        let mut fader = Ramp::new(1.0);
        let mut block = [1.0f32; 8];
        fader.apply_sides(&mut block, [0.0, 1.0]);
        assert_eq!(block, [0.75, 1.0, 0.5, 1.0, 0.25, 1.0, 0.0, 1.0]);
    }

    #[test]
    fn a_channel_goes_into_the_tracks_it_is_in_that_are_being_mixed() {
        let mut tracks = [[0.0f32; 2]; TRACKS];
        let mut monitor = [0.0; 2];
        // In tracks 1, 3 and 6, of which only 1 to 3 are mixed.
        let routed = ChannelSpec {
            tracks: 0b10_0101,
            ..channel(1.0, true, false)
        };
        let mut fader = Ramp::new(1.0);
        route(
            &routed,
            &mut fader,
            &mut [0.5; 2],
            &mut tracks,
            0b111,
            &mut monitor,
        );
        assert_eq!(tracks.map(|track| track[0]), [0.5, 0.0, 0.5, 0.0, 0.0, 0.0]);
        // Monitor only: in no track, whatever its tracks say.
        let only = channel(1.0, false, true);
        let mut fader = Ramp::new(1.0);
        route(
            &only,
            &mut fader,
            &mut [0.25; 2],
            &mut tracks,
            0b11_1111,
            &mut monitor,
        );
        assert_eq!(tracks.map(|track| track[0]), [0.5, 0.0, 0.5, 0.0, 0.0, 0.0]);
        assert_eq!(monitor, [0.25; 2]);
    }

    #[test]
    fn a_sum_over_full_scale_keeps_its_shape_inside_full_scale() {
        let mut limiter = MixLimiter::new();
        // Twice full scale for half a second. A clip would hold two thirds of every period at
        // full scale; the limiter turns the sine down, so only its crests come near it.
        let tone = |n: usize| 2.0 * (TAU * 1000.0 * n as f32 / RATE as f32).sin();
        let mut heard = Vec::new();
        for block in 0..24 {
            let mut samples: Vec<f32> = (block * BLOCK_FRAMES..(block + 1) * BLOCK_FRAMES)
                .flat_map(|n| [tone(n); 2])
                .collect();
            limiter.process(&mut samples);
            heard.extend(samples);
        }
        assert!(heard.iter().all(|sample| sample.abs() <= 1.0));
        let settled = &heard[heard.len() / 2..];
        let near_full = settled.iter().filter(|sample| sample.abs() > 0.99).count();
        assert!(
            near_full * 5 < settled.len(),
            "{near_full} of {}",
            settled.len()
        );
        assert!(peak(settled) > 0.95, "{}", peak(settled));

        // What a device should never deliver becomes silence, not a stuck limiter.
        let mut block = [f32::NAN, f32::INFINITY, 0.5, -0.5].repeat(BLOCK_FRAMES / 2);
        limiter.process(&mut block);
        assert!(
            block
                .iter()
                .all(|sample| sample.is_finite() && sample.abs() <= 1.0)
        );
    }

    #[test]
    fn the_game_ducks_a_block_after_an_alert_and_comes_back_after_the_hold() {
        let mut ducker = Ducker::default();
        assert_eq!(ducker.next(false), 1.0);
        assert_eq!(ducker.next(true), DUCKED);
        let blocks = |duration: Duration| duration.as_secs_f32() / block_time(1).as_secs_f32();
        // Held down for 500 ms, back up within 600 ms more.
        let held = (0..).take_while(|_| ducker.next(false) == DUCKED).count();
        assert_eq!(held, blocks(DUCK_HOLD).ceil() as usize - 1);
        // The blocks it takes to be back at 1, the one that left `DUCKED` and the last included.
        let rising = 2 + (0..).take_while(|_| ducker.next(false) < 1.0).count();
        assert_eq!(rising, blocks(DUCK_RELEASE).ceil() as usize);
        // An alert while it rises takes it down again at once.
        ducker.next(true);
        assert_eq!(ducker.gain, DUCKED);
    }

    #[test]
    fn a_muted_microphone_is_heard_talking_after_300_ms_of_voice_and_for_2_s_after() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let voice = 0.1;

        // A cough is not talking.
        let mut talk = Talk::default();
        assert!(!talk.hear(voice, at(0)));
        assert!(!talk.hear(voice, at(100)));
        assert!(!talk.hear(0.0, at(600)));
        assert!(!talk.hear(voice, at(700)));

        // Words with short pauses are, from 300 ms on, and for 2 s after the last of them.
        let mut talk = Talk::default();
        assert!(!talk.hear(voice, at(0)));
        assert!(!talk.hear(0.0, at(150)));
        assert!(talk.hear(voice, at(300)));
        assert!(talk.hear(0.0, at(2_000)));
        assert!(talk.hear(0.001, at(2_299)));
        assert!(!talk.hear(0.0, at(2_300)));
    }

    /// Stereo is what it was before the mixer knew other layouts, to the bit: the digest of a
    /// channel with every built-in filter, resampled, balanced, summed and limited, was taken from
    /// the code of that time. Only here, where the maths library is the one it was taken with.
    #[test]
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn stereo_sounds_as_it_did_before_there_were_other_layouts() {
        use super::super::filters::{FilterSpec, Params};
        use crate::{FilterId, FilterKind};

        let kinds = [
            (
                FilterKind::NoiseSuppression,
                serde_json::json!({ "suppress_level": -20 }),
            ),
            (
                FilterKind::Eq,
                serde_json::json!({ "low": 3, "mid": -2, "high": 4 }),
            ),
            (
                FilterKind::NoiseGate,
                serde_json::json!({ "open_threshold": -40 }),
            ),
            (
                FilterKind::Compressor,
                serde_json::json!({ "output_gain": 12 }),
            ),
            (FilterKind::Limiter, serde_json::json!({})),
            (FilterKind::Gain, serde_json::json!({ "db": 9 })),
        ];
        let filters = kinds
            .into_iter()
            .enumerate()
            .map(|(id, (kind, settings))| FilterSpec {
                id: FilterId(id as u32),
                params: Params::parse(kind, settings.as_object().unwrap()).unwrap(),
            });
        let mut chain = Chain::<2>::new(SourceId(1), &filters.collect::<Vec<_>>());
        chain.delay.set(100);
        let mut spec = channel(1.5, true, true);
        let mut limiter = MixLimiter::new();
        let (mut sink, mut reader) = super::super::ring::ring(RATE);
        let mut digest = 0xcbf2_9ce4_8422_2325u64;
        let mut seed = 1u32;
        for index in 0..100usize {
            let frames = (index * 941..(index + 1) * 941).map(|n| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = (seed >> 16) as f32 / 65_536.0 - 0.5;
                let tone = (TAU * 440.0 * n as f32 / 44_100.0).sin();
                [0.6 * tone + 0.1 * noise, 0.3 * tone - 0.2 * noise]
            });
            sink.frames(frames, 44_100);
            let mut block = [0.0; BLOCK_SAMPLES];
            let (mut mix, mut monitor) = ([0.0; BLOCK_SAMPLES], [0.0; BLOCK_SAMPLES]);
            reader.read(&mut block);
            chain.delay.process(&mut block);
            chain.process(&mut block);
            spec.balance = index as f32 / 200.0;
            let tracks = std::slice::from_mut(&mut mix);
            route(&spec, &mut chain.fader, &mut block, tracks, 1, &mut monitor);
            limiter.process(&mut mix);
            let levels = measure(&mix);
            for sample in mix.iter().chain(&monitor).chain(&levels) {
                digest = (digest ^ u64::from(sample.to_bits())).wrapping_mul(0x100_0000_01b3);
            }
        }
        assert_eq!(digest, 0xa31e_a155_a65c_5412, "{digest:#x}");
    }

    #[test]
    fn blocks_follow_each_other_without_a_gap() {
        assert_eq!(block_time(0), Duration::ZERO);
        assert_eq!(block_time(3), Duration::from_millis(64));
        assert_eq!(block_time(46_875), Duration::from_secs(1000));
    }
}
