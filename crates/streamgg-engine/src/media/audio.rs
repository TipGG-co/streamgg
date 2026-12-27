//! The audio engine of the native backend: capture, mixer, meters, monitoring and the taps the
//! outputs listen on. Shared by both platforms.
//!
//! Everything is 48 kHz, `f32`, interleaved, and the mixer works in blocks of 1024 frames, which is
//! one AAC frame. A frame is stereo, or has the channels of the surround layout the outputs encode
//! ([`ChannelLayout::encoded`]); the code for that is compiled once per channel count, so stereo
//! runs what it would without the others.
//!
//! ```text
//! device callback ─ convert, resample ─► ring ─┐                                  ┌─► taps (outputs)
//! device callback ─ convert, resample ─► ring ─┼─► audio thread: delay, mono,    ─┼─► meters
//! platform capture (`Sink::write`) ────► ring ─┘   filters, ducking, fader and    └─► ring ─► monitor output
//!                                                  balance, meter, sum per track,
//!                                                  limit
//! ```
//!
//! - `spec`: which channels sound for a state model, a pure function like `compose::frame_spec`.
//! - `layout`: the speakers of a layout, and how sound for other speakers is put on them.
//! - `ring`: the lock-free queue between a device callback and the mixer, and the resampler.
//! - `filters`: the audio filters, run per channel before the fader. A VST3 plugin is one of them, and
//!   runs in a process of its own (`media/plugin.rs`).
//! - `mixer`: the audio thread.
//! - `device`: the devices `cpal` opens.
//!
//! **Pay only for what is used** (CLAUDE.md, Hard rules): [`Audio`] is only a handle. The audio thread,
//! every capture stream and the monitor output exist while the meters are read
//! ([`Audio::meter_frame`] until [`Audio::stop_meters`]), while a tap is attached (an output
//! runs) or while a channel monitors. Otherwise there is no thread and no device is open.
//!
//! The sound of a block is older than the block's time by what the path holds: the device's own
//! buffer and the ring's cushion (20 ms, see `ring`), together some 30 to 60 ms. A channel's
//! limiter adds 2 ms, its noise suppression 20 ms (see `filters`), each VST3 plugin 21 ms and what
//! the plugin itself holds, and its sync offset what it says; the limiter at the end of every track
//! 2 ms more. A device's clock is not the mixer's: the ring bends the device's rate by up to 0.1 %
//! so that this delay stays what it is (see "Two clocks" in `ring`).

use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, PoisonError};
use std::thread::JoinHandle;
use std::time::Instant;

use super::MediaError;
use super::compose::SourceSpec;
use crate::{ChannelLayout, ChannelLevels, STREAM_MIX, SourceId, encode_meter_frame};

mod device;
mod filters;
pub(crate) mod layout;
mod mixer;
mod ring;
mod spec;

pub(crate) use device::{captures, devices};
pub(crate) use ring::Sink;
/// For the platform capture modules' tests, which hear what their capture delivers.
#[cfg(test)]
pub(crate) use ring::ring;
// Only the macOS capture tests name the reader's type.
#[cfg(all(test, target_os = "macos"))]
pub(crate) use ring::Reader;
pub(crate) use spec::{AudioSpec, ChannelSpec, Duck, audio_spec, frames, lead_ms};

use mixer::{Command, Mixer, Shared};

/// Frames per second of everything the mixer handles.
pub(crate) const RATE: u32 = 48_000;
/// Frames in a block of the mix: one AAC frame.
pub(crate) const BLOCK_FRAMES: usize = 1024;
/// Samples in a stereo block: left and right for every frame.
pub(crate) const BLOCK_SAMPLES: usize = BLOCK_FRAMES * 2;
/// The audio tracks a channel can be mixed into (`crate::ALL_TRACKS`). Track 1 is the stream mix.
pub(crate) const TRACKS: usize = 6;

/// What an audio source's settings name the system's default device by.
pub(crate) const DEFAULT_DEVICE: &str = "default";

/// Receives every block of a track's mix: [`BLOCK_FRAMES`] interleaved frames and the time the block
/// starts. They have the channels of [`ChannelLayout::encoded`], but a mono mix comes in stereo, both
/// sides the same. Consecutive blocks are exactly 1024 frames (64/3 ms) apart; a larger step
/// means that blocks are missing (the machine slept).
///
/// It is called on the audio thread and must not block: no IO, no lock another thread holds for
/// long. Copy the block or encode it, and return.
pub(crate) type Tap = Box<dyn FnMut(&[f32], Instant) + Send>;

/// Names an attached tap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TapId(u64);

/// Where the mixer's sound comes from and where the monitor goes: the machine's devices
/// (`device::System`), or made-up ones in the tests. A device is opened on a thread of the
/// mixer's that does nothing else (opening can take a second), and dropping what was returned,
/// on the audio thread, closes it.
pub(crate) trait Devices: Send + Sync {
    /// Starts capturing `source` into `sink`.
    fn capture(&self, source: &SourceSpec, sink: Sink) -> Result<Box<dyn Send>, MediaError>;

    /// Opens the output device `device` names by id, or the system's default output for `None`, for a
    /// mix in the layout `mix`.
    /// What is written to the sink is heard there. A named device that is not there is an
    /// error, never the default output instead.
    fn monitor(
        &self,
        device: Option<&str>,
        mix: ChannelLayout,
    ) -> Result<(Box<dyn Send>, Sink), MediaError>;

    /// Names what [`Devices::capture`] would open for `source` right now, when that can change
    /// while the source stays the same: the system's default device. The mixer asks every two
    /// seconds, on the audio thread, and opens the source again when the answer is another one.
    /// It has to be cheap.
    fn route(&self, _source: &SourceSpec) -> Option<String> {
        None
    }
}

struct Thread {
    commands: Sender<Command>,
    handle: JoinHandle<()>,
}

/// The engine's handle to the audio engine.
pub(crate) struct Audio {
    devices: Arc<dyn Devices>,
    layout: ChannelLayout,
    spec: Arc<AudioSpec>,
    metering: bool,
    /// Attached taps.
    taps: usize,
    next_tap: u64,
    shared: Arc<Shared>,
    /// The levels of the last meter frame, kept for its room: see [`Audio::meter_frame`].
    metered: Vec<(SourceId, mixer::Levels)>,
    /// The audio thread, while something needs it.
    thread: Option<Thread>,
}

impl Audio {
    /// The audio engine for `spec` on the machine's devices. Nothing runs until it is needed.
    pub(crate) fn new(spec: AudioSpec, layout: ChannelLayout) -> Self {
        Self::with_devices(spec, layout, Arc::new(device::System))
    }

    /// The audio engine for `spec` on `devices`: made-up ones in the tests.
    pub(crate) fn with_devices(
        spec: AudioSpec,
        layout: ChannelLayout,
        devices: Arc<dyn Devices>,
    ) -> Self {
        let mut audio = Self {
            devices,
            layout,
            spec: Arc::default(),
            metering: false,
            taps: 0,
            next_tap: 0,
            shared: Arc::default(),
            metered: Vec::new(),
            thread: None,
        };
        audio.set_spec(spec);
        audio
    }

    /// The layout that was chosen for the mix.
    pub(crate) fn layout(&self) -> ChannelLayout {
        self.layout
    }

    /// Whether the audio thread exists.
    #[cfg(test)]
    fn running(&self) -> bool {
        self.thread.is_some()
    }

    fn send(&self, command: Command) {
        if let Some(thread) = &self.thread {
            // The thread is gone only after a panic there; every caller then sees silence.
            let _ = thread.commands.send(command);
        }
    }

    /// Starts the audio thread when something needs it and ends it when nothing does. Ending
    /// waits for the thread, which closes its devices first: a few milliseconds.
    fn sync(&mut self) {
        let needed = self.metering || self.taps > 0 || self.spec.monitors();
        if needed && self.thread.is_none() {
            match layout::count(layout::speakers(self.layout.encoded())) {
                4 => self.start::<4>(),
                6 => self.start::<6>(),
                8 => self.start::<8>(),
                _ => self.start::<2>(),
            }
        } else if !needed && let Some(thread) = self.thread.take() {
            let _ = thread.commands.send(Command::Shutdown);
            let _ = thread.handle.join();
        }
    }

    /// Starts the audio thread, which mixes in `N` channels.
    fn start<const N: usize>(&mut self) {
        let (commands, inbox) = mpsc::channel();
        let (devices, shared) = (Arc::clone(&self.devices), Arc::clone(&self.shared));
        let mixer = Mixer::<N>::new(devices, shared, Arc::clone(&self.spec), self.layout);
        let thread = std::thread::Builder::new().name("audio".into());
        match thread.spawn(move || mixer::run(mixer, &inbox)) {
            Ok(handle) => self.thread = Some(Thread { commands, handle }),
            Err(error) => log::warn!("no audio thread, so no sound: {error}"),
        }
    }

    /// Follows the model: `spec` is what sounds from now on.
    pub(crate) fn set_spec(&mut self, spec: AudioSpec) {
        if *self.spec == spec && !self.levels().is_empty() {
            return;
        }
        self.spec = Arc::new(spec);
        // The meter frame's channels: the stream mix, then every channel that sounds. A channel
        // that stays keeps the level it has.
        let mut levels = self.levels();
        let ids = self.spec.channels.iter().map(|channel| channel.source.id);
        let listed = std::iter::once(STREAM_MIX).chain(ids).map(|id| {
            let known = levels.iter().find(|(known, _)| *known == id);
            (id, known.map_or([0.0; 4], |(_, levels)| *levels))
        });
        *levels = listed.collect();
        drop(levels);
        self.send(Command::Spec(Arc::clone(&self.spec)));
        self.sync();
    }

    fn levels(&self) -> std::sync::MutexGuard<'_, Vec<(SourceId, mixer::Levels)>> {
        let levels = self.shared.levels.lock();
        levels.unwrap_or_else(PoisonError::into_inner)
    }

    /// One meter frame (see [`crate::meters`]): the stream mix, then every channel that sounds,
    /// with the highest levels since the previous call. The first call starts the metering, and
    /// with it the audio thread and the captures, until [`Audio::stop_meters`].
    pub(crate) fn meter_frame(&mut self) -> Vec<u8> {
        if !self.metering {
            self.metering = true;
            self.shared.metering.store(true, Ordering::Relaxed);
            self.sync();
        }
        // The mixer takes this lock for every block: the levels are only copied out under it,
        // into room that is already there, and the frame is made after it is let go.
        let mut metered = std::mem::take(&mut self.metered);
        metered.clear();
        {
            let mut levels = self.levels();
            let taken = levels.iter_mut();
            metered.extend(taken.map(|(source, levels)| (*source, std::mem::take(levels))));
        }
        let channels = metered.iter().map(|(source, levels)| {
            let [left, right, rms_left, rms_right] = levels.map(mixer::db);
            ChannelLevels {
                source: *source,
                peak: [left, right],
                rms: [rms_left, rms_right],
            }
        });
        let frame = encode_meter_frame(&channels.collect::<Vec<_>>());
        self.metered = metered;
        frame
    }

    /// Ends the metering [`Audio::meter_frame`] started.
    pub(crate) fn stop_meters(&mut self) {
        if !self.metering {
            return;
        }
        self.metering = false;
        self.shared.metering.store(false, Ordering::Relaxed);
        self.sync();
        // After the thread stopped raising them: the next metering starts from silence.
        self.levels()
            .iter_mut()
            .for_each(|(_, levels)| *levels = [0.0; 4]);
    }

    /// The muted microphones that pick up a voice now. Only heard while the audio thread runs:
    /// while an output runs, the meters are read or a channel monitors.
    pub(crate) fn talking_while_muted(&self) -> Vec<SourceId> {
        let talking = self.shared.talking.lock();
        talking.unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Hands every block of the mix of `track` (0 is track 1, the stream mix) to `tap` from the
    /// next block on, until [`Audio::detach`]. The mix runs for as long as a tap is attached, so
    /// one tap per output: a recording and a stream start and stop independently.
    pub(crate) fn attach(&mut self, track: u8, tap: Tap) -> TapId {
        let id = TapId(self.next_tap);
        self.next_tap += 1;
        self.taps += 1;
        self.sync();
        self.send(Command::Attach(id, track, tap));
        id
    }

    /// Stops calling the tap `id`. It is not called again once this returns, and it is dropped
    /// here, on the caller's thread.
    pub(crate) fn detach(&mut self, id: TapId) {
        let (done, tap) = mpsc::channel();
        self.send(Command::Detach(id, done));
        // An error is the thread having gone, with the tap.
        if !matches!(tap.recv(), Ok(None)) {
            self.taps = self.taps.saturating_sub(1);
        }
        self.sync();
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = thread.commands.send(Command::Shutdown);
            let _ = thread.handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64};
    use std::thread::sleep;
    use std::time::Duration;

    use serde_json::json;

    use super::spec::ChannelSpec;
    use super::*;
    use crate::SourceKind;

    /// Devices that exist only here: every capture delivers a constant, `amplitude` on the left
    /// and minus half of it on the right, 480 frames every 10 ms like a real device; the
    /// monitor output remembers the loudest sample it was given.
    #[derive(Default)]
    struct Synthetic {
        captures: AtomicU64,
        /// How often a capture was asked for, opened or not.
        asked: AtomicU64,
        /// The bits of an `f32`.
        monitored: Arc<AtomicU32>,
        /// The device every monitor open asked for.
        monitor_devices: Mutex<Vec<Option<String>>>,
        /// The system's default input, for the sources whose settings say `"device_id":
        /// "default"`.
        default: Mutex<Option<String>>,
    }

    /// A device thread; dropping it ends the thread.
    struct Running(Arc<AtomicBool>, Option<JoinHandle<()>>);

    impl Running {
        fn every_10_ms(mut work: impl FnMut() + Send + 'static) -> Self {
            let stop = Arc::new(AtomicBool::new(false));
            let stopped = Arc::clone(&stop);
            let thread = std::thread::spawn(move || {
                let mut next = Instant::now();
                while !stopped.load(Ordering::Relaxed) {
                    work();
                    next += Duration::from_millis(10);
                    sleep(next.saturating_duration_since(Instant::now()));
                }
            });
            Self(stop, Some(thread))
        }
    }

    impl Drop for Running {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
            let _ = self.1.take().map(JoinHandle::join);
        }
    }

    impl Devices for Synthetic {
        fn capture(
            &self,
            source: &SourceSpec,
            mut sink: Sink,
        ) -> Result<Box<dyn Send>, MediaError> {
            self.asked.fetch_add(1, Ordering::Relaxed);
            // A device that takes its time, as a Bluetooth headset does.
            let slow = source
                .settings
                .get("slow_ms")
                .and_then(|slow| slow.as_u64());
            sleep(Duration::from_millis(slow.unwrap_or(0)));
            let Some(amplitude) = source.settings.get("amplitude").and_then(|a| a.as_f64()) else {
                return Err(MediaError::Capture("no such device".into()));
            };
            self.captures.fetch_add(1, Ordering::Relaxed);
            let frame = [amplitude as f32, amplitude as f32 / -2.0];
            Ok(Box::new(Running::every_10_ms(move || {
                sink.frames(std::iter::repeat_n(frame, 480), RATE);
            })))
        }

        fn monitor(
            &self,
            device: Option<&str>,
            _: ChannelLayout,
        ) -> Result<(Box<dyn Send>, Sink), MediaError> {
            self.monitor_devices
                .lock()
                .unwrap()
                .push(device.map(str::to_owned));
            let (sink, mut reader) = ring::ring(RATE);
            let monitored = Arc::clone(&self.monitored);
            let play = move || {
                let mut frames = [0.0f32; 960];
                reader.read(&mut frames);
                let loudest = frames
                    .iter()
                    .fold(0.0f32, |loudest, s| loudest.max(s.abs()));
                monitored.fetch_max(loudest.to_bits(), Ordering::Relaxed);
            };
            Ok((Box::new(Running::every_10_ms(play)), sink))
        }

        fn route(&self, source: &SourceSpec) -> Option<String> {
            let device = source.settings.get("device_id")?.as_str()?;
            (device == DEFAULT_DEVICE).then(|| self.default.lock().unwrap().clone())?
        }
    }

    fn channel(
        id: u32,
        amplitude: Option<f64>,
        gain: f32,
        in_mix: bool,
        monitor: bool,
    ) -> ChannelSpec {
        let settings = match amplitude {
            Some(amplitude) => json!({ "amplitude": amplitude }),
            None => json!({}),
        };
        ChannelSpec {
            source: SourceSpec {
                id: SourceId(id),
                kind: SourceKind::AudioInput,
                obs_id: "synthetic".into(),
                settings: settings.as_object().cloned().unwrap(),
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

    /// Reads meter frames, 30 a second, until one is `wanted`; panics after three seconds.
    fn wait_for_levels(audio: &mut Audio, wanted: &[(u32, [u8; 4])]) {
        let wanted = wanted.iter().flat_map(|(id, levels)| {
            let mut record = id.to_le_bytes().to_vec();
            record.extend(levels);
            record
        });
        let wanted: Vec<u8> = [1, 0].into_iter().chain(wanted).collect();
        let mut frame = Vec::new();
        for _ in 0..90 {
            sleep(Duration::from_millis(33));
            frame = audio.meter_frame();
            // The frame always lists the mix and every channel, whatever their levels.
            assert_eq!(frame.len(), wanted.len());
            if frame[2..] == wanted[2..] {
                return;
            }
        }
        panic!("the meters never showed {wanted:?}; the last frame was {frame:?}");
    }

    fn idle(audio: &Audio, devices: &Synthetic) -> bool {
        let streams = audio.shared.streams.load(Ordering::Relaxed);
        let before = audio.shared.blocks.load(Ordering::Relaxed);
        sleep(Duration::from_millis(70));
        let mixed = audio.shared.blocks.load(Ordering::Relaxed) - before;
        eprintln!(
            "running: {}, open streams: {streams}, blocks in 70 ms: {mixed}, captures opened so far: {}",
            audio.running(),
            devices.captures.load(Ordering::Relaxed)
        );
        !audio.running() && streams == 0 && mixed == 0
    }

    #[test]
    fn a_source_on_the_default_device_is_opened_again_when_the_default_changes() {
        let devices = Arc::new(Synthetic::default());
        *devices.default.lock().unwrap() = Some("built-in".into());
        let captures = || devices.captures.load(Ordering::Relaxed);
        let mut follows = channel(1, Some(0.5), 1.0, true, false);
        let default = json!(DEFAULT_DEVICE);
        follows.source.settings.insert("device_id".into(), default);
        // One that names its device, and one whose device does not open.
        let spec = AudioSpec {
            channels: vec![
                follows,
                channel(2, Some(0.5), 1.0, true, false),
                channel(3, None, 1.0, true, false),
            ],
            monitor_device: None,
        };
        let shared = Arc::<Shared>::default();
        let mut mixer = Mixer::<2>::new(
            Arc::clone(&devices) as Arc<dyn Devices>,
            Arc::clone(&shared),
            Arc::new(spec),
            ChannelLayout::Stereo,
        );
        // The mixer's clock is made up here: a block every 21 ms.
        let start = Instant::now();
        let mut blocks = (0..).map(|block| start + Duration::from_millis(21 * block));
        let mut run = |seconds: usize| {
            blocks
                .by_ref()
                .take(seconds * 48)
                .for_each(|now| mixer.sync_devices(now));
            // The devices open on a thread of their own; this clock does not wait for it.
            mixer.settle(Instant::now() + Duration::from_secs(3));
        };
        run(5);
        // Nothing changed: each device was opened once, however often it was asked about.
        assert_eq!(captures(), 2);
        *devices.default.lock().unwrap() = Some("usb".into());
        run(3);
        // Only the source on the default was opened again, once.
        assert_eq!(captures(), 3);
        assert_eq!(shared.streams.load(Ordering::Relaxed), 2);
        run(3);
        assert_eq!(captures(), 3);
    }

    #[test]
    fn the_monitor_plays_on_the_chosen_device_and_moves_when_it_changes() {
        let devices = Arc::new(Synthetic::default());
        let asked = || devices.monitor_devices.lock().unwrap().clone();
        let spec = |gain, monitor_device: Option<&str>| AudioSpec {
            channels: vec![channel(1, Some(0.5), gain, true, true)],
            monitor_device: monitor_device.map(str::to_owned),
        };
        let shared = Arc::<Shared>::default();
        let mut mixer = Mixer::<2>::new(
            Arc::clone(&devices) as Arc<dyn Devices>,
            Arc::clone(&shared),
            Arc::new(spec(1.0, Some("headphones"))),
            ChannelLayout::Stereo,
        );
        let sync = |mixer: &mut Mixer<2>| {
            mixer.sync_devices(Instant::now());
            mixer.settle(Instant::now() + Duration::from_secs(3));
        };
        sync(&mut mixer);
        assert_eq!(asked(), [Some("headphones".to_owned())]);

        // A fader move keeps the output open.
        mixer.handle(Command::Spec(Arc::new(spec(0.5, Some("headphones")))));
        sync(&mut mixer);
        assert_eq!(asked().len(), 1);

        // Another device closes the output and opens the new one: the system's default here.
        mixer.handle(Command::Spec(Arc::new(spec(0.5, None))));
        sync(&mut mixer);
        assert_eq!(asked(), [Some("headphones".to_owned()), None]);
        // The capture and the one output.
        assert_eq!(shared.streams.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn a_device_that_is_slow_or_missing_does_not_hold_up_the_mix() {
        let devices = Arc::new(Synthetic::default());
        let asked = || devices.asked.load(Ordering::Relaxed);
        // An unplugged microphone that takes 300 ms to say so, and one that is there.
        let mut missing = channel(1, None, 1.0, true, false);
        missing.source.settings.insert("slow_ms".into(), json!(300));
        let spec = AudioSpec {
            channels: vec![missing, channel(2, Some(0.5), 1.0, true, false)],
            monitor_device: None,
        };
        let shared = Arc::<Shared>::default();
        let mut mixer = Mixer::<2>::new(
            Arc::clone(&devices) as Arc<dyn Devices>,
            Arc::clone(&shared),
            Arc::new(spec),
            ChannelLayout::Stereo,
        );
        // 100 blocks while the first device is still being looked for: none of them waits, and
        // it is asked for once, not once per block.
        let started = Instant::now();
        (0..100).for_each(|_| mixer.sync_devices(Instant::now()));
        let took = started.elapsed();
        assert!(took < Duration::from_millis(100), "{took:?}");
        mixer.settle(Instant::now() + Duration::from_secs(3));
        assert_eq!((asked(), shared.streams.load(Ordering::Relaxed)), (2, 1));

        // Not again before two seconds are over, and then once, again without a wait.
        let soon = Instant::now() + Duration::from_secs(1);
        mixer.sync_devices(soon);
        assert_eq!(asked(), 2);
        let later = Instant::now() + Duration::from_secs(3);
        let started = Instant::now();
        (0..100).for_each(|_| mixer.sync_devices(later));
        let took = started.elapsed();
        assert!(took < Duration::from_millis(100), "{took:?}");
        mixer.settle(Instant::now() + Duration::from_secs(3));
        assert_eq!((asked(), shared.streams.load(Ordering::Relaxed)), (3, 1));
    }

    #[test]
    fn a_channel_s_filters_run_before_its_fader() {
        let devices = Arc::new(Synthetic::default());
        let limiter = filters::FilterSpec {
            id: crate::FilterId(1),
            params: filters::Params::Limiter {
                threshold: -12.0,
                release: 60.0,
            },
        };
        let mut limited = channel(5, Some(0.5), 2.0, true, false);
        limited.filters = vec![limiter];
        let spec = AudioSpec {
            channels: vec![limited],
            monitor_device: None,
        };
        let mut audio =
            Audio::with_devices(spec, ChannelLayout::Stereo, devices as Arc<dyn Devices>);
        // 0.5 limited to -12 dB, then the fader's +6 dB: -6 dBFS (12) on the left, the right
        // side 6 dB below it. A fader before the limiter would leave -12 dBFS (24).
        let levels = [12, 24, 12, 24];
        wait_for_levels(&mut audio, &[(0, levels), (5, levels)]);
    }

    #[test]
    fn a_mix_over_full_scale_is_turned_down_instead_of_clipped() {
        let devices = Arc::new(Synthetic::default());
        let spec = AudioSpec {
            channels: vec![
                channel(5, Some(0.75), 1.0, true, false),
                channel(6, Some(0.75), 1.0, true, false),
            ],
            monitor_device: None,
        };
        let mut audio =
            Audio::with_devices(spec, ChannelLayout::Stereo, devices as Arc<dyn Devices>);
        // 1.5 and -0.75 summed, turned down by a third: full scale on the left and -6 dBFS (12) on
        // the right. A clip would have left the right side alone at -2.5 dBFS (5).
        let channel = [5, 17, 5, 17];
        wait_for_levels(
            &mut audio,
            &[(0, [0, 12, 0, 12]), (5, channel), (6, channel)],
        );
    }

    #[test]
    fn the_game_is_turned_down_while_an_alert_sounds() {
        let devices = Arc::new(Synthetic::default());
        let mut alert = channel(5, Some(0.5), 1.0, true, false);
        alert.duck = Duck::Alert;
        let mut game = channel(6, Some(0.5), 1.0, true, false);
        game.duck = Duck::Game;
        let spec = AudioSpec {
            channels: vec![game, alert],
            monitor_device: None,
        };
        let mut audio =
            Audio::with_devices(spec, ChannelLayout::Stereo, devices as Arc<dyn Devices>);
        // The game 12 dB down (24 half decibels), the alert as it is; the mix is their sum,
        // 0.625 and -0.3125.
        let mix = [8, 20, 8, 20];
        wait_for_levels(
            &mut audio,
            &[(0, mix), (6, [36, 48, 36, 48]), (5, [12, 24, 12, 24])],
        );
    }

    #[test]
    fn a_muted_microphone_that_picks_up_a_voice_is_said_until_it_is_unmuted() {
        let devices = Arc::new(Synthetic::default());
        let mut mic = channel(5, Some(0.1), 0.0, true, false);
        mic.muted = true;
        let mut quiet = channel(6, Some(0.01), 0.0, true, false);
        quiet.muted = true;
        let spec = |mic: &ChannelSpec| AudioSpec {
            channels: vec![mic.clone(), quiet.clone()],
            monitor_device: None,
        };
        let mut audio = Audio::with_devices(
            spec(&mic),
            ChannelLayout::Stereo,
            devices as Arc<dyn Devices>,
        );
        let heard = |audio: &mut Audio, wanted: &[SourceId]| {
            for _ in 0..60 {
                audio.meter_frame();
                if audio.talking_while_muted() == wanted {
                    return;
                }
                sleep(Duration::from_millis(50));
            }
            panic!("never heard {wanted:?}: {:?}", audio.talking_while_muted());
        };
        // -20 dBFS is a voice, -40 dBFS is not.
        heard(&mut audio, &[SourceId(5)]);
        mic.muted = false;
        mic.gain = 1.0;
        audio.set_spec(spec(&mic));
        heard(&mut audio, &[]);
    }

    #[test]
    fn every_layout_hands_on_blocks_with_its_channels() {
        let last = Arc::new(Mutex::new(Vec::new()));
        let mixed = |layout: ChannelLayout, mono: bool, front: [f32; 2]| {
            let devices = Arc::new(Synthetic::default());
            // 0.5 on the left and -0.25 on the right, monitored too.
            let mut source = channel(1, Some(0.5), 1.0, true, true);
            source.mono = mono;
            let spec = AudioSpec {
                channels: vec![source],
                monitor_device: None,
            };
            let mut audio =
                Audio::with_devices(spec, layout, Arc::clone(&devices) as Arc<dyn Devices>);
            let heard = Arc::clone(&last);
            let tap = move |block: &[f32], _: Instant| *heard.lock().unwrap() = block.to_vec();
            let id = audio.attach(0, Box::new(tap));
            // A machine that stalls hands on silence for a while, so wait for the sound.
            let mut got = (Vec::new(), 0.0);
            for _ in 0..60 {
                sleep(Duration::from_millis(50));
                let block = last.lock().unwrap().clone();
                let channels = block.len() / BLOCK_FRAMES;
                // The made-up output is stereo: it got the whole mix.
                let monitored = f32::from_bits(devices.monitored.load(Ordering::Relaxed));
                got = (block[block.len() - channels..].to_vec(), monitored);
                if got.0.starts_with(&front) && monitored == front[0] {
                    break;
                }
            }
            audio.detach(id);
            last.lock().unwrap().clear();
            got
        };
        for layout in ChannelLayout::ALL {
            // A mono mix is the average on both sides, which the encoder takes one of.
            let front = match layout {
                ChannelLayout::Mono => [0.125, 0.125],
                _ => [0.5, -0.25],
            };
            let (frame, monitored) = mixed(layout, false, front);
            let channels = layout.encoded().channels().max(2);
            assert_eq!(frame.len(), channels, "{layout:?}");
            assert_eq!(frame[..2], front, "{layout:?}");
            assert_eq!(frame[2..], vec![0.0; channels - 2], "{layout:?}");
            assert_eq!(monitored, front[0], "{layout:?}");
        }
        // A source that is set to mono is its average in front.
        let (frame, _) = mixed(ChannelLayout::FivePointOne, true, [0.125, 0.125]);
        assert_eq!(frame, [0.125, 0.125, 0.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn the_audio_thread_runs_only_while_something_needs_it() {
        let devices = Arc::new(Synthetic::default());
        let spec = AudioSpec {
            channels: vec![
                channel(1, Some(0.5), 1.0, true, false),
                channel(2, Some(0.25), 0.5, true, false),
                // Muted.
                channel(3, Some(0.5), 0.0, true, false),
                // Its device does not open: a channel without a signal.
                channel(4, None, 1.0, true, false),
            ],
            monitor_device: None,
        };
        let mut audio = Audio::with_devices(
            spec,
            ChannelLayout::Stereo,
            Arc::clone(&devices) as Arc<dyn Devices>,
        );

        // Nothing runs and no device was opened until someone wants the sound.
        assert!(idle(&audio, &devices));
        assert_eq!(devices.captures.load(Ordering::Relaxed), 0);

        // Reading the meters starts it. A level byte is half decibels below full scale: 0.5 is
        // -6.02 dBFS, which is 12, and a constant has its peak as its RMS.
        let first = audio.meter_frame();
        assert_eq!(first.len(), 2 + 5 * 8);
        assert!(audio.running());
        let levels = [
            // The mix: 0.5 + 0.125 on the left, -(0.25 + 0.0625) on the right.
            (0, [8, 20, 8, 20]),
            (1, [12, 24, 12, 24]),
            // 0.25 at half gain: 0.125 is -18.06 dBFS.
            (2, [36, 48, 36, 48]),
            (3, [255; 4]),
            (4, [255; 4]),
        ];
        wait_for_levels(&mut audio, &levels);
        assert_eq!(audio.shared.streams.load(Ordering::Relaxed), 3);
        assert_eq!(devices.captures.load(Ordering::Relaxed), 3);

        // A tap keeps it running after the meters stop, and gets every block of the mix.
        let seen = Arc::new(Mutex::new(Vec::new()));
        let tap = {
            let seen = Arc::clone(&seen);
            move |block: &[f32], start: Instant| {
                let mut seen = seen.lock().unwrap();
                seen.push((start, block.len(), block[0], block[1]));
            }
        };
        let id = audio.attach(0, Box::new(tap));
        audio.stop_meters();
        assert!(audio.running());
        let attached = Instant::now();
        sleep(Duration::from_secs(1));
        audio.detach(id);
        let attached = attached.elapsed();

        // Everything stops again, and the captures were opened once each.
        assert!(idle(&audio, &devices));
        assert_eq!(devices.captures.load(Ordering::Relaxed), 3);

        let seen = seen.lock().unwrap();
        let expected = attached.as_secs_f64() * f64::from(RATE) / BLOCK_FRAMES as f64;
        eprintln!(
            "{} blocks in {attached:?}; {expected:.1} at 48 kHz",
            seen.len()
        );
        // Never ahead of the wall clock. Behind it only by scheduling: a loaded runner wakes the mix
        // late and the blocks it owes come after the detach (they are contiguous, checked below).
        let count = seen.len() as f64;
        assert!(count <= expected + 3.0 && count >= expected * 0.75);
        assert!(seen.iter().all(|block| block.1 == BLOCK_SAMPLES));
        // Contiguous: each block starts 1024 frames after the one before, to the nanosecond.
        let steps = seen
            .windows(2)
            .map(|pair| (pair[1].0 - pair[0].0).as_nanos());
        assert!(
            steps
                .clone()
                .all(|step| step == 21_333_333 || step == 21_333_334)
        );
        // And they carry the mix. Blocks are silent where the synthetic device thread was starved
        // (a loaded or napping machine), which is scheduling, not the mixer: most must still be mixed.
        let mixed = seen
            .iter()
            .filter(|block| (block.2, block.3) == (0.625, -0.3125))
            .count();
        assert!(
            mixed * 2 > seen.len(),
            "{mixed} of {} blocks carry the mix",
            seen.len()
        );
    }

    #[test]
    fn a_monitored_channel_opens_the_output_and_monitor_only_stays_out_of_the_mix() {
        let devices = Arc::new(Synthetic::default());
        let monitored = || f32::from_bits(devices.monitored.load(Ordering::Relaxed));
        let spec = |in_mix, monitor| AudioSpec {
            channels: vec![channel(7, Some(0.5), 1.0, in_mix, monitor)],
            monitor_device: None,
        };
        let mut audio = Audio::with_devices(
            spec(true, false),
            ChannelLayout::Stereo,
            Arc::clone(&devices) as Arc<dyn Devices>,
        );
        assert!(idle(&audio, &devices));

        // Monitor only: the thread runs without meters or taps, the output plays the channel,
        // and the stream mix is silent.
        audio.set_spec(spec(false, true));
        assert!(audio.running());
        wait_for_levels(&mut audio, &[(0, [255; 4]), (7, [12, 24, 12, 24])]);
        // The output plays a little later than the meter shows: its ring fills its cushion first.
        let heard = Instant::now();
        while monitored() != 0.5 && heard.elapsed() < Duration::from_secs(3) {
            sleep(Duration::from_millis(10));
        }
        assert_eq!(monitored(), 0.5);
        // The capture and the output.
        assert_eq!(audio.shared.streams.load(Ordering::Relaxed), 2);

        // Monitor and output: in the mix too.
        audio.set_spec(spec(true, true));
        wait_for_levels(&mut audio, &[(0, [12, 24, 12, 24]), (7, [12, 24, 12, 24])]);
        // The fader changed nothing about the device: it was not opened again.
        assert_eq!(devices.captures.load(Ordering::Relaxed), 1);

        // Monitoring off closes the output; the meters still keep the thread.
        audio.set_spec(spec(true, false));
        wait_for_levels(&mut audio, &[(0, [12, 24, 12, 24]), (7, [12, 24, 12, 24])]);
        assert_eq!(audio.shared.streams.load(Ordering::Relaxed), 1);
        audio.stop_meters();
        assert!(idle(&audio, &devices));
    }

    #[test]
    fn the_monitored_stream_mix_is_what_viewers_hear_and_nothing_twice() {
        let devices = Arc::new(Synthetic::default());
        let monitored = || f32::from_bits(devices.monitored.load(Ordering::Relaxed));
        // Monitor and output, monitor only, in the mix only, and in another track only.
        let mut track_2 = channel(4, Some(0.0625), 1.0, true, false);
        track_2.tracks = 0b10;
        let mut spec = AudioSpec {
            channels: vec![
                channel(1, Some(0.5), 1.0, true, true),
                channel(2, Some(0.25), 1.0, false, true),
                channel(3, Some(0.125), 1.0, true, false),
                track_2,
            ],
            monitor_device: None,
        };
        spec.route_monitor(true, None);
        let heard: Vec<_> = spec.channels.iter().map(|c| c.monitor).collect();
        assert_eq!(heard, [true, false, true, false]);

        let mut audio = Audio::with_devices(
            spec,
            ChannelLayout::Stereo,
            Arc::clone(&devices) as Arc<dyn Devices>,
        );
        assert!(audio.running());
        // The mix is 0.5 + 0.125 on the left. The monitor-only channel or a second copy of the
        // monitored one would make it louder.
        let mix = [8, 20, 8, 20];
        let channels = [(1, [12, 24, 12, 24]), (2, [24, 36, 24, 36])];
        let channels = channels
            .into_iter()
            .chain([(3, [36, 48, 36, 48]), (4, [48, 60, 48, 60])]);
        let wanted: Vec<_> = std::iter::once((0, mix)).chain(channels).collect();
        wait_for_levels(&mut audio, &wanted);
        let heard = Instant::now();
        while monitored() != 0.625 && heard.elapsed() < Duration::from_secs(3) {
            sleep(Duration::from_millis(10));
        }
        sleep(Duration::from_millis(100));
        assert_eq!(monitored(), 0.625);
        audio.stop_meters();

        // Nothing in the stream mix: nothing to hear, so no output and no thread.
        let mut silent = AudioSpec {
            channels: vec![channel(2, Some(0.25), 1.0, false, true)],
            monitor_device: None,
        };
        silent.route_monitor(true, None);
        audio.set_spec(silent);
        assert!(idle(&audio, &devices));
    }

    /// Windows' desktop audio records an output device, the monitor's own as well: it never goes
    /// to the monitor there, or the monitor would hear itself again and again.
    #[test]
    fn a_loopback_of_the_monitor_s_device_is_never_monitored() {
        let desktop = |device: &str| {
            let mut desktop = channel(1, Some(0.5), 1.0, true, true);
            desktop.source.kind = SourceKind::AudioOutput;
            desktop
                .source
                .settings
                .insert("device_id".into(), json!(device));
            desktop
        };
        let monitored = |device: &str, monitor: Option<&str>, stream_mix: bool| {
            let mut spec = AudioSpec {
                channels: vec![desktop(device)],
                monitor_device: monitor.map(str::to_owned),
            };
            spec.route_monitor(stream_mix, None);
            spec.channels[0].monitor
        };
        for stream_mix in [false, true] {
            // macOS' desktop audio leaves StreamGG's own sound out: nothing comes back there.
            assert_eq!(monitored(DEFAULT_DEVICE, None, stream_mix), !cfg!(windows));
            assert_eq!(monitored("usb", Some("usb"), stream_mix), !cfg!(windows));
            // Another device than the monitor's is heard.
            assert!(monitored("speakers", Some("usb"), stream_mix));
            assert!(monitored(DEFAULT_DEVICE, Some("usb"), stream_mix));
        }
    }
}
