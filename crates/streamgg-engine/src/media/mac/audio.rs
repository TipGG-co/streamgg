//! The macOS side of the audio engine: what `cpal` does not do. See "Audio" in the contract at
//! the top of `media.rs`.
//!
//! - Desktop audio (`coreaudio_output_capture`) and the audio of one application
//!   (`sck_audio_capture`, and the application a window or game capture shows, while its
//!   `capture_audio` setting is on): ScreenCaptureKit.
//! - The AAC encoder: AudioToolbox, in `aac`.
//!
//! # Why ScreenCaptureKit and not a Core Audio process tap
//!
//! Both hear what the system plays. ScreenCaptureKit works from macOS 13, the product's floor;
//! process taps need macOS 14.2. ScreenCaptureKit needs the Screen Recording permission, which
//! the app already asks for to capture displays and windows and which can be checked without a
//! prompt (`CGPreflightScreenCaptureAccess`). A tap needs the audio capture permission, which has
//! no public way to check it: the first tap shows a prompt, and on the audio thread nobody may
//! wait for one. A tap could pick one output device; ScreenCaptureKit hears all of them together,
//! so the `device_id` of a desktop audio source is not followed (see [`Target::of`]). What
//! ScreenCaptureKit costs beyond the sound is a video stream it does not run without: here a 2×2
//! picture once a second, which it delivers and this module lets go.
//!
//! Desktop audio is a display filter that excludes nothing; application audio a display filter
//! that includes the application's windows, which is what selects its sound. Both exclude
//! StreamGG's own sound (`excludesCurrentProcessAudio`): the monitor output must not come back
//! into the mix.

use std::ptr::{self, NonNull};
use std::slice;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use block2::RcBlock;
use dispatch2::{
    _dispatch_source_type_proc, DispatchObject, DispatchQoS, DispatchQueue, DispatchQueueAttr,
    DispatchRetained, DispatchSource, GlobalQueueIdentifier, dispatch_source_proc_flags_t,
};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send};
use objc2_core_audio_types::{AudioBuffer, kAudioFormatFlagIsFloat, kAudioFormatLinearPCM};
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::CGPreflightScreenCaptureAccess;
use objc2_core_media::{CMAudioFormatDescriptionGetStreamBasicDescription, CMSampleBuffer, CMTime};
use objc2_foundation::{NSArray, NSError, NSString};
use objc2_screen_capture_kit::{
    SCContentFilter, SCRunningApplication, SCShareableContent, SCStream, SCStreamConfiguration,
    SCStreamDelegate, SCStreamOutput, SCStreamOutputType, SCWindow,
};
use serde_json::Value;

use super::super::MediaError;
use super::super::audio::{DEFAULT_DEVICE, RATE, Sink};
use super::super::compose::SourceSpec;
use super::screen::{
    self, LIST_TIMEOUT, find_window, named_application, permitted, shareable_content,
};
use crate::{CaptureDevice, SourceId, SourceKind};

mod aac;

pub(crate) use aac::AacEncoder;

/// The source types of the scene collection format captured here.
const OUTPUT_CAPTURE: &str = "coreaudio_output_capture";
const APPLICATION_CAPTURE: &str = "sck_audio_capture";

/// Whether audio sources of the type `obs_id` are captured by this module: desktop and
/// application audio, and the application of a screen capture (a display capture never has a
/// mixer channel).
pub(crate) fn audio_captures(obs_id: &str) -> bool {
    matches!(obs_id, OUTPUT_CAPTURE | APPLICATION_CAPTURE) || screen::handles(obs_id)
}

/// What a new audio source of `kind` could capture here: for desktop audio only the default,
/// which is every output device (see the module's doc); for application audio the applications
/// that show a window, by bundle id. Empty while the app may not record the screen.
pub(crate) fn audio_devices(kind: SourceKind) -> Vec<CaptureDevice> {
    match kind {
        SourceKind::AudioOutput => vec![CaptureDevice {
            game: false,
            id: DEFAULT_DEVICE.to_owned(),
            // shortcut: English, like the default device `cpal` lists; give the UI a label for
            // this id in its catalogue when the device picker shows it.
            name: "Default".to_owned(),
        }],
        SourceKind::AppAudio if CGPreflightScreenCaptureAccess() => autoreleasepool(|_| {
            let (found, listed) = mpsc::channel();
            shareable_content(true, move |content| {
                let _ = found.send(content.map(applications).unwrap_or_default());
            });
            listed.recv_timeout(LIST_TIMEOUT).unwrap_or_default()
        }),
        _ => Vec::new(),
    }
}

/// The applications that have a window where applications have theirs, each once, by name.
fn applications(content: &SCShareableContent) -> Vec<CaptureDevice> {
    let mut listed: Vec<CaptureDevice> = Vec::new();
    // SAFETY: plain property reads of objects ScreenCaptureKit handed out.
    let windows = unsafe { content.windows() };
    for window in windows {
        // SAFETY: as above.
        let (layer, owner) = unsafe { (window.windowLayer(), window.owningApplication()) };
        let named = owner.as_deref().and_then(named_application);
        if let (0, Some((id, name))) = (layer, named)
            && !listed.iter().any(|known| known.id == id)
        {
            listed.push(CaptureDevice {
                id,
                name,
                game: false,
            });
        }
    }
    listed.sort_by(|a, b| a.name.cmp(&b.name));
    listed
}

/// Whose sound a source captures.
#[derive(Debug, PartialEq, Eq)]
enum Target {
    /// Everything the system plays but StreamGG's own sound.
    Desktop,
    /// The application with this bundle id.
    Application(String),
    /// The application this window belongs to, found when the capture starts.
    Window(screen::Window),
}

impl Target {
    fn of(spec: &SourceSpec) -> Result<Self, MediaError> {
        match spec.obs_id.as_str() {
            // shortcut: `device_id` is not followed; ScreenCaptureKit hears every output device
            // at once. A Core Audio process tap on one device can, once taps are worth their
            // permission prompt (see the module's doc).
            OUTPUT_CAPTURE => Ok(Self::Desktop),
            APPLICATION_CAPTURE => {
                let bundle = spec.settings.get("application").and_then(Value::as_str);
                let bundle = bundle.filter(|bundle| !bundle.is_empty());
                let nothing = || MediaError::Capture("the source names no application".into());
                Ok(Self::Application(bundle.ok_or_else(nothing)?.to_owned()))
            }
            // A window or game capture is heard as the application it shows.
            obs_id if screen::handles(obs_id) => match screen::Target::of(spec)? {
                screen::Target::Application(bundle) => Ok(Self::Application(bundle)),
                screen::Target::Window(window) => Ok(Self::Window(window)),
                screen::Target::Display(_) => Err(MediaError::Unsupported("a display's sound")),
            },
            _ => Err(MediaError::Unsupported("this kind of audio capture")),
        }
    }
}

/// How long an application that was not running is left alone before it is looked for again,
/// at first and at most. The mixer starts the capture again every two seconds, and looking
/// means asking ScreenCaptureKit for every window and application there is.
const LOOK_AGAIN: Duration = Duration::from_secs(2);
const LOOK_AGAIN_MOST: Duration = Duration::from_secs(30);

/// An application a source looked for in vain.
struct Absent {
    source: SourceId,
    bundle: String,
    /// How long it is left alone now: twice as long after every look, up to the most.
    wait: Duration,
    until: Instant,
}

static ABSENT: Mutex<Vec<Absent>> = Mutex::new(Vec::new());

/// Whether `source` looks for the application `bundle` now, or has done so too recently.
fn looks(absent: &mut Vec<Absent>, source: SourceId, bundle: &str, now: Instant) -> bool {
    // Another application for the same source: its settings changed, which starts afresh.
    absent.retain(|known| known.source != source || known.bundle == bundle);
    !absent
        .iter()
        .any(|known| known.source == source && now < known.until)
}

/// Remembers whether `source` found the application `bundle`.
fn looked(absent: &mut Vec<Absent>, source: SourceId, bundle: &str, found: bool, now: Instant) {
    let known = absent.iter().position(|known| known.source == source);
    match (known, found) {
        (Some(index), true) => drop(absent.swap_remove(index)),
        (Some(index), false) => {
            let known = &mut absent[index];
            known.wait = (known.wait * 2).min(LOOK_AGAIN_MOST);
            known.until = now + known.wait;
        }
        (None, false) => absent.push(Absent {
            source,
            bundle: bundle.to_owned(),
            wait: LOOK_AGAIN,
            until: now + LOOK_AGAIN,
        }),
        (None, true) => {}
    }
}

/// A running stream, what it delivers to and the queue it delivers on.
struct Running {
    stream: Retained<SCStream>,
    output: Retained<Output>,
    queue: DispatchRetained<DispatchQueue>,
    /// For an application: what tells that it quit, which the stream does not.
    exit: Option<DispatchRetained<DispatchSource>>,
}

#[derive(Default)]
struct Session {
    /// The capture was dropped: a stream that is not running yet must not start.
    cancelled: bool,
    running: Option<Running>,
}

/// What a capture shares with the queues ScreenCaptureKit calls back on.
struct Shared {
    /// Only the stream's serial queue writes, one sample at a time, so taking it never waits;
    /// see [`Output`].
    sink: Mutex<Sink>,
    /// The capture was dropped: what still comes in is let go.
    stopped: AtomicBool,
    /// The sink's: the stream is over for good.
    lost: Arc<AtomicBool>,
    session: Mutex<Session>,
}

// SAFETY: the stream, its output and its queue are only started and stopped, which
// ScreenCaptureKit and Dispatch allow from any thread, under the mutex.
unsafe impl Send for Shared {}
// SAFETY: as above.
unsafe impl Sync for Shared {}

impl Shared {
    fn session(&self) -> std::sync::MutexGuard<'_, Session> {
        self.session.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn end(&self) {
        self.lost.store(true, Ordering::Relaxed);
    }
}

/// An `AudioBufferList` with room for the two buffers of planar stereo.
#[repr(C)]
struct StereoBufferList {
    count: u32,
    buffers: [AudioBuffer; 2],
}

/// Writes the sound in `sample` into `sink`, in the format the stream delivers it: `f32`, planar
/// or interleaved, at its own rate.
fn deliver(sample: &CMSampleBuffer, sink: &mut Sink) {
    // SAFETY: a valid sample buffer of the audio output.
    let Some(format) = (unsafe { sample.format_description() }) else {
        return;
    };
    // SAFETY: an audio format description; what it returns lives as long as the description.
    let Some(format) =
        (unsafe { CMAudioFormatDescriptionGetStreamBasicDescription(&format).as_ref() })
    else {
        return;
    };
    let float = format.mFormatFlags & kAudioFormatFlagIsFloat != 0;
    if format.mFormatID != kAudioFormatLinearPCM || !float || format.mBitsPerChannel != 32 {
        return;
    }
    let rate = format.mSampleRate as u32;
    let empty = AudioBuffer {
        mNumberChannels: 0,
        mDataByteSize: 0,
        mData: ptr::null_mut(),
    };
    let mut list = StereoBufferList {
        count: 0,
        buffers: [empty; 2],
    };
    let mut block = ptr::null_mut();
    // SAFETY: the list has the size given, and the block buffer that holds the data is returned
    // retained. More than two buffers do not fit; such a sample is an error and is let go.
    let status = unsafe {
        sample.audio_buffer_list_with_retained_block_buffer(
            ptr::null_mut(),
            (&raw mut list).cast(),
            size_of::<StereoBufferList>(),
            None,
            None,
            0,
            &mut block,
        )
    };
    let Some(block) = NonNull::new(block).filter(|_| status == 0) else {
        return;
    };
    // SAFETY: the block buffer was returned retained; releasing it frees the data, after use.
    let _block = unsafe { CFRetained::from_raw(block) };
    let samples = |buffer: &AudioBuffer| {
        let count = buffer.mDataByteSize as usize / size_of::<f32>();
        let data = buffer.mData.cast::<f32>();
        // The call above did not ask for aligned buffers (its flags are 0). ScreenCaptureKit's
        // are; one that is not is let go, which is 10 ms of silence.
        if data.is_null() || !data.is_aligned() {
            return &[][..];
        }
        // SAFETY: the buffer holds `count` `f32`, aligned as was just checked, that live as long
        // as the block buffer.
        unsafe { slice::from_raw_parts(data, count) }
    };
    match &list.buffers[..list.count.min(2) as usize] {
        [left, right] => sink.write_planar(samples(left), samples(right), rate),
        [all] => sink.write(samples(all), all.mNumberChannels as usize, rate),
        _ => {}
    }
}

define_class!(
    // SAFETY: `NSObject` has no subclassing requirements, and `Output` has no `Drop`.
    #[unsafe(super(NSObject))]
    #[name = "StreamGGAudioCaptureOutput"]
    #[ivars = Arc<Shared>]
    struct Output;

    // SAFETY: `NSObject` implements the protocol.
    unsafe impl NSObjectProtocol for Output {}

    // SAFETY: the method has the signature the protocol declares.
    unsafe impl SCStreamOutput for Output {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn output(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            let shared = self.ivars();
            if kind != SCStreamOutputType::Audio || shared.stopped.load(Ordering::Acquire) {
                return;
            }
            // Never taken elsewhere while the stream runs: this succeeds without waiting.
            if let Ok(mut sink) = shared.sink.try_lock() {
                deliver(sample, &mut sink);
            }
        }
    }

    // SAFETY: the method has the signature the protocol declares.
    unsafe impl SCStreamDelegate for Output {
        #[unsafe(method(stream:didStopWithError:))]
        fn stopped(&self, _stream: &SCStream, _error: &NSError) {
            self.ivars().end();
        }
    }
);

impl Output {
    fn new(shared: Arc<Shared>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(shared);
        // SAFETY: `NSObject`'s initialiser, on an object whose instance variables are set.
        unsafe { msg_send![super(this), init] }
    }
}

/// Ends the capture when `application` quits: a dispatch source on its process, which calls
/// back on `queue`.
fn on_exit(
    application: &SCRunningApplication,
    queue: &DispatchQueue,
    shared: &Arc<Shared>,
) -> DispatchRetained<DispatchSource> {
    // SAFETY: a plain property read of an object ScreenCaptureKit handed out.
    let process = unsafe { application.processID() };
    // SAFETY: a process source takes a pid as its handle and the process flags as its mask. A
    // process that is gone already makes the source fire at once.
    let source = unsafe {
        DispatchSource::new(
            &raw const _dispatch_source_type_proc as *mut _,
            process as usize,
            dispatch_source_proc_flags_t::DISPATCH_PROC_EXIT.0 as usize,
            Some(queue),
        )
    };
    let shared = Arc::clone(shared);
    let quit = RcBlock::new(move || shared.end());
    // SAFETY: the source copies the block.
    unsafe { source.set_event_handler_with_block(RcBlock::as_ptr(&quit)) };
    source.activate();
    source
}

/// Starts a stream of `target` as `content` has it. `None` when it is not there, or the stream
/// cannot be set up.
fn open(shared: &Arc<Shared>, content: &SCShareableContent, target: &Target) -> Option<()> {
    // SAFETY: the objects are the ones ScreenCaptureKit handed out, used on the queue it called
    // on; the calls are initialisers, property reads and property writes.
    unsafe {
        // Any display: the sound is not the display's.
        let display = content.displays().firstObject()?;
        let nothing = NSArray::<SCWindow>::new();
        let queue = DispatchQueue::new("gg.stream.audio-capture", DispatchQueueAttr::SERIAL);
        let mut exit = None;
        let filter = match target {
            Target::Desktop => SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                &display,
                &nothing,
            ),
            Target::Application(_) | Target::Window(_) => {
                let application = match target {
                    Target::Window(window) => find_window(content, window)?.owningApplication()?,
                    Target::Application(bundle) => {
                        let bundle = NSString::from_str(bundle);
                        let applications = content.applications();
                        applications.iter().find(|application| {
                            application.bundleIdentifier().isEqualToString(&bundle)
                        })?
                    }
                    Target::Desktop => unreachable!("matched above"),
                };
                exit = Some(on_exit(&application, &queue, shared));
                SCContentFilter::initWithDisplay_includingApplications_exceptingWindows(
                    SCContentFilter::alloc(),
                    &display,
                    &NSArray::from_retained_slice(&[application]),
                    &nothing,
                )
            }
        };

        let configuration = SCStreamConfiguration::new();
        configuration.setCapturesAudio(true);
        configuration.setExcludesCurrentProcessAudio(true);
        configuration.setSampleRate(RATE as isize);
        configuration.setChannelCount(2);
        // The picture nobody looks at: as small and as rare as the stream allows.
        configuration.setWidth(2);
        configuration.setHeight(2);
        configuration.setMinimumFrameInterval(CMTime::new(1, 1));
        configuration.setShowsCursor(false);

        let output = Output::new(Arc::clone(shared));
        let stream = SCStream::initWithFilter_configuration_delegate(
            SCStream::alloc(),
            &filter,
            &configuration,
            Some(ProtocolObject::from_ref(&*output)),
        );
        // The picture goes to the same output, which lets it go: a stream without an output for
        // it logs every frame it drops.
        for kind in [SCStreamOutputType::Audio, SCStreamOutputType::Screen] {
            stream
                .addStreamOutput_type_sampleHandlerQueue_error(
                    ProtocolObject::from_ref(&*output),
                    kind,
                    Some(&queue),
                )
                .ok()?;
        }

        let mut session = shared.session();
        if session.cancelled {
            return Some(());
        }
        let failed = Arc::clone(shared);
        let started = RcBlock::new(move |error: *mut NSError| {
            if !error.is_null() {
                failed.end();
            }
        });
        stream.startCaptureWithCompletionHandler(Some(&started));
        session.running = Some(Running {
            stream,
            output,
            queue,
            exit,
        });
        Some(())
    }
}

/// One running capture of the desktop's sound or of one application's. Dropping it ends the
/// stream.
pub(crate) struct AudioCapture {
    shared: Arc<Shared>,
}

impl AudioCapture {
    /// Starts capturing `source` into `sink`. The stream starts behind this call, which only
    /// reads the settings: asking for the permission and for what there is to capture takes
    /// milliseconds the audio thread does not have. When the app may not record the screen, the
    /// application is not running or the stream stops, the sink's lost flag says so.
    ///
    /// An application that is not running is looked for less and less often, every 30 seconds
    /// in the end (see [`LOOK_AGAIN`]): in between, the capture is lost at once without asking
    /// ScreenCaptureKit anything.
    pub(crate) fn start(source: &SourceSpec, sink: Sink) -> Result<Self, MediaError> {
        let target = Target::of(source)?;
        let shared = Arc::new(Shared {
            lost: sink.lost_flag(),
            sink: Mutex::new(sink),
            stopped: AtomicBool::new(false),
            session: Mutex::default(),
        });
        let id = source.id;
        let absent = || ABSENT.lock().unwrap_or_else(PoisonError::into_inner);
        if let Target::Application(bundle) = &target
            && !looks(&mut absent(), id, bundle, Instant::now())
        {
            shared.end();
            return Ok(Self { shared });
        }
        let stream = Arc::clone(&shared);
        let background = GlobalQueueIdentifier::QualityOfService(DispatchQoS::UserInitiated);
        DispatchQueue::global_queue(background).exec_async(move || {
            autoreleasepool(|_| {
                if !permitted() {
                    stream.end();
                    return;
                }
                shareable_content(false, move |content| {
                    let opened = content.and_then(|content| open(&stream, content, &target));
                    if let Target::Application(bundle) = &target {
                        looked(&mut absent(), id, bundle, opened.is_some(), Instant::now());
                    }
                    if opened.is_none() {
                        stream.end();
                    }
                });
            });
        });
        Ok(Self { shared })
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.shared.stopped.store(true, Ordering::Release);
        let running = {
            let mut session = self.shared.session();
            session.cancelled = true;
            session.running.take()
        };
        let Some(Running {
            stream,
            output,
            queue,
            exit,
        }) = running
        else {
            return;
        };
        if let Some(exit) = exit {
            exit.cancel();
        }
        // On the audio thread, which has no pool of its own.
        autoreleasepool(|_| {
            let stopping = stream.clone();
            // The stream and its output live until ScreenCaptureKit is done with them.
            let stopped = RcBlock::new(move |_: *mut NSError| {
                let _ = (&stream, &output);
            });
            // SAFETY: stops a stream this capture started; the block is copied.
            unsafe { stopping.stopCaptureWithCompletionHandler(Some(&stopped)) };
        });
        // A callback that is under way finishes before this returns; the ones after it see
        // `stopped` and write nothing.
        queue.exec_sync(|| {});
    }
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;
    use std::process::{Child, Command};
    use std::thread::sleep;
    use std::time::{Duration, Instant};

    use serde_json::json;

    use super::super::super::audio::{Reader, ring};
    use super::*;
    use crate::SourceId;

    fn spec(obs_id: &str, kind: SourceKind, settings: Value) -> SourceSpec {
        SourceSpec {
            id: SourceId(1),
            kind,
            obs_id: obs_id.into(),
            settings: settings.as_object().cloned().unwrap_or_default(),
        }
    }

    #[test]
    fn the_settings_name_whose_sound_is_captured() {
        let desktop = spec(OUTPUT_CAPTURE, SourceKind::AudioOutput, json!({}));
        assert_eq!(Target::of(&desktop).ok(), Some(Target::Desktop));
        let device = json!({ "device_id": "BuiltInSpeakerDevice" });
        let desktop = spec(OUTPUT_CAPTURE, SourceKind::AudioOutput, device);
        assert_eq!(Target::of(&desktop).ok(), Some(Target::Desktop));
        let named = json!({ "application": "com.apple.Music" });
        let application = spec(APPLICATION_CAPTURE, SourceKind::AppAudio, named);
        let expected = Target::Application("com.apple.Music".into());
        assert_eq!(Target::of(&application).ok(), Some(expected));
        for settings in [json!({}), json!({ "application": "" })] {
            let nameless = spec(APPLICATION_CAPTURE, SourceKind::AppAudio, settings);
            assert!(matches!(Target::of(&nameless), Err(MediaError::Capture(_))));
        }
        // A window or game capture is heard as the application it shows; a display is not.
        let window = json!({ "type": 1, "window": 42, "capture_audio": true });
        let window = Target::of(&spec("screen_capture", SourceKind::Window, window));
        assert!(matches!(window, Ok(Target::Window(_))), "{window:?}");
        let game = json!({ "type": 2, "application": "com.example.game" });
        let game = spec("screen_capture", SourceKind::Game, game);
        let expected = Target::Application("com.example.game".into());
        assert_eq!(Target::of(&game).ok(), Some(expected));
        let display = spec("screen_capture", SourceKind::Display, json!({ "type": 0 }));
        assert!(matches!(
            Target::of(&display),
            Err(MediaError::Unsupported(_))
        ));
        assert!(audio_captures("screen_capture"));
        assert!(audio_captures(OUTPUT_CAPTURE) && audio_captures(APPLICATION_CAPTURE));
        assert!(!audio_captures("coreaudio_input_capture"));
        let outputs = audio_devices(SourceKind::AudioOutput);
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0].id, DEFAULT_DEVICE);
    }

    #[test]
    fn an_application_that_is_not_running_is_looked_for_less_and_less_often() {
        let mut absent = Vec::new();
        let (source, start) = (SourceId(7), Instant::now());
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        // The mixer starts the capture every two seconds for five minutes; each look fails.
        let mut looks_at = Vec::new();
        for seconds in (0..300).step_by(2) {
            if looks(&mut absent, source, "com.example.game", at(seconds)) {
                looks_at.push(seconds);
                looked(&mut absent, source, "com.example.game", false, at(seconds));
            }
        }
        // After 2, 4, 8 and 16 seconds, then every 30.
        assert_eq!(looks_at[..7], [0, 2, 6, 14, 30, 60, 90]);
        assert_eq!(looks_at.len(), 13);
        // Another source is not held back by this one, and another application for the same
        // source is looked for at once.
        assert!(looks(&mut absent, SourceId(8), "com.example.game", at(280)));
        assert!(!looks(&mut absent, source, "com.example.game", at(280)));
        assert!(looks(&mut absent, source, "com.example.chat", at(280)));
        // Found: when it quits later, it is looked for every two seconds at first again.
        looked(&mut absent, source, "com.example.chat", false, at(300));
        looked(&mut absent, source, "com.example.chat", true, at(302));
        assert!(absent.is_empty());
    }

    /// A WAV file of `seconds` of a sine at `hertz`, `amplitude` of full scale, 16-bit stereo.
    fn tone(path: &std::path::Path, hertz: f32, amplitude: f32, seconds: u32) {
        let frames = 48_000 * seconds;
        let mut wav = Vec::new();
        let data = frames * 4;
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        for field in [16u32, 0x0002_0001, 48_000, 48_000 * 4, 0x0010_0004] {
            wav.extend_from_slice(&field.to_le_bytes());
        }
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data.to_le_bytes());
        for n in 0..frames {
            let sample = amplitude * (TAU * hertz * n as f32 / 48_000.0).sin();
            let sample = ((sample * 32767.0) as i16).to_le_bytes();
            wav.extend_from_slice(&sample);
            wav.extend_from_slice(&sample);
        }
        std::fs::write(path, wav).expect("the tone file is written");
    }

    /// Kills the player when the test ends, however it ends.
    struct Player(Child);

    impl Drop for Player {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// The amplitude of the sine at `hertz` in `samples` (Goertzel).
    fn amplitude(samples: &[f32], hertz: f64) -> f64 {
        let coefficient = 2.0 * (TAU as f64 * hertz / f64::from(RATE)).cos();
        let (mut s1, mut s2) = (0.0f64, 0.0f64);
        for sample in samples {
            (s1, s2) = (f64::from(*sample) + coefficient * s1 - s2, s1);
        }
        let power = s1 * s1 + s2 * s2 - coefficient * s1 * s2;
        2.0 * power.max(0.0).sqrt() / samples.len() as f64
    }

    fn median(mut values: Vec<f64>) -> f64 {
        values.sort_by(f64::total_cmp);
        values[values.len() / 2]
    }

    /// Captures `source` while `play` makes a 1 kHz tone of amplitude 0.05, and checks that the
    /// sink heard it. The ring is read like the mixer reads it, a block every 1024 frames. In
    /// 100 ms windows of the left side, from half a second in, the 1 kHz line stands far above
    /// its neighbours 50 and 100 Hz away. Other sound the machine plays meanwhile is heard too,
    /// so the tone is measured, not counted from zero crossings.
    fn hears_a_tone(source: SourceSpec, play: impl FnOnce(&std::path::Path) -> Child) {
        let path = std::env::temp_dir().join(format!("streamgg-tone-{}.wav", std::process::id()));
        tone(&path, 1000.0, 0.05, 3);
        // The player first: an application is only found while it runs.
        let _player = Player(play(&path));
        let (sink, mut reader): (Sink, Reader) = ring(RATE);
        let lost = sink.lost_flag();
        let capture = AudioCapture::start(&source, sink).expect("the capture starts");

        let mut heard: Vec<f32> = Vec::new();
        let mut block = vec![0.0; 2048];
        let block_time = Duration::from_secs(1024) / RATE;
        let started = Instant::now();
        let mut blocks = 0;
        while started.elapsed() < Duration::from_secs(3) && heard.len() < 72_000 {
            blocks += 1;
            sleep((started + block_time * blocks).saturating_duration_since(Instant::now()));
            if reader.read(&mut block) {
                heard.extend(block.iter().step_by(2));
            }
        }
        drop(capture);
        let _ = std::fs::remove_file(&path);
        assert!(!lost.load(Ordering::Relaxed), "the capture ended");
        assert!(heard.len() >= 72_000, "heard {} frames", heard.len());
        let windows = heard[24_000..72_000].as_chunks::<4800>().0.iter();
        let tone = median(
            windows
                .clone()
                .map(|window| amplitude(window, 1000.0))
                .collect(),
        );
        let neighbours = windows.map(|window| {
            let around = [900.0, 950.0, 1050.0, 1100.0].map(|hertz| amplitude(window, hertz));
            around.into_iter().fold(0.0, f64::max)
        });
        let neighbours = median(neighbours.collect());
        let whole = amplitude(&heard[24_000..72_000], 1000.0);
        eprintln!(
            "heard: 1 kHz at {tone:.4} (median of 100 ms), {whole:.4} over 1 s; 900 to 1100 Hz at most {neighbours:.4}"
        );
        assert!(tone > 0.02, "no 1 kHz tone: {tone}");
        assert!(tone > 4.0 * neighbours, "1 kHz {tone} against {neighbours}");
    }

    /// Plays a short, quiet tone with `afplay` and hears it as desktop audio.
    #[test]
    #[ignore = "plays a tone and needs the Screen Recording permission; run it by hand"]
    fn desktop_audio_hears_what_the_system_plays() {
        let source = spec(OUTPUT_CAPTURE, SourceKind::AudioOutput, json!({}));
        hears_a_tone(source, |path| {
            Command::new("afplay").arg(path).spawn().expect("afplay")
        });
    }

    /// Plays the tone in QuickTime Player, which has a window, and hears it as its application
    /// audio.
    #[test]
    #[ignore = "opens QuickTime Player, plays a tone and needs the Screen Recording permission"]
    fn application_audio_hears_one_application() {
        let bundle = "com.apple.QuickTimePlayerX";
        let source = spec(
            APPLICATION_CAPTURE,
            SourceKind::AppAudio,
            json!({ "application": bundle }),
        );
        hears_a_tone(source, |path| {
            let script = format!(
                "tell application \"QuickTime Player\"\nset movie to open POSIX file \"{}\"\nplay movie\nend tell",
                path.display()
            );
            let opened = Command::new("osascript").arg("-e").arg(script).status();
            assert!(
                opened.is_ok_and(|status| status.success()),
                "QuickTime Player plays"
            );
            // Something that ends with the test; QuickTime Player itself is quit by hand.
            Command::new("sleep").arg("5").spawn().expect("sleep")
        });
    }
}
