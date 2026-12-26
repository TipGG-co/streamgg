//! Cameras and capture cards with AVFoundation: an `AVCaptureSession` whose video output
//! delivers BGRA pixel buffers that are IOSurfaces, which the render thread wraps as textures
//! like the frames of a screen capture.
//!
//! AVFoundation is loaded when the first camera is asked for, not with the app, and it is used
//! through the Objective-C runtime: its classes and constants are looked up by name.
//!
//! # Timing
//!
//! Each frame keeps its capture time (its presentation time, on the host clock) and is shown
//! at its own pace: see [`pacing`](super::super::pacing).
//!
//! The camera permission is never asked for here. A capture starts only when the user has
//! allowed the camera already; asking is for the shell to do, while someone is there to answer.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use block2::RcBlock;
use std::time::{Duration, Instant};

use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};
use objc2::exception::catch;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyClass, AnyObject, NSObject, NSObjectProtocol};
use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send};
use objc2_core_foundation::{
    CFBoolean, CFMutableDictionary, CFNumber, CFRetained, CFString, CFType,
};
use objc2_core_media::{
    CMFormatDescription, CMSampleBuffer, CMTime, CMVideoFormatDescriptionGetDimensions,
};
use objc2_core_video::{
    CVPixelBuffer, kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferMetalCompatibilityKey,
    kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_32BGRA,
};
use objc2_foundation::{NSArray, NSDictionary, NSNotification, NSNotificationCenter, NSString};
use serde_json::Value;

use super::super::MediaError;
use super::super::compose::SourceSpec;
use super::super::pacing::{Stall, Waiting};
use super::capture::Shown;
use super::gpu::{Frame, Gpu};
use crate::CaptureDevice;
use crate::camera::{self, CameraChoice, CameraMode, FrameRate};

/// Surfaces a capture session's pool is expected to cycle through; more than that and the
/// texture used longest ago makes room.
const SURFACES: usize = 8;

/// The one queue that opens and stops every camera session, in order. A session that starts
/// while an older one on the same device is still stopping can run without ever delivering a
/// frame; on this queue the older one has stopped first.
fn sessions() -> &'static DispatchQueue {
    static QUEUE: OnceLock<DispatchRetained<DispatchQueue>> = OnceLock::new();
    QUEUE.get_or_init(|| DispatchQueue::new("gg.stream.camera.sessions", DispatchQueueAttr::SERIAL))
}

/// The largest picture a camera is asked for when the settings name no preset.
const LARGEST: (i32, i32) = (1920, 1080);

/// `AVAuthorizationStatusAuthorized`.
const AUTHORIZED: isize = 3;

/// `RTLD_LAZY` of `<dlfcn.h>`.
const LAZY: c_int = 1;

/// `mach_timebase_info_data_t`.
#[repr(C)]
#[derive(Default)]
struct Timebase {
    numer: u32,
    denom: u32,
}

// SAFETY: the declarations of `<dlfcn.h>` and `<mach/mach_time.h>`, in libSystem.
unsafe extern "C" {
    fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut Timebase) -> c_int;
}

/// The host clock, in nanoseconds: the clock of a capture session's timestamps on macOS.
fn host_nanos() -> i128 {
    static TIMEBASE: OnceLock<(i128, i128)> = OnceLock::new();
    let (numer, denom) = *TIMEBASE.get_or_init(|| {
        let mut timebase = Timebase::default();
        // SAFETY: the out pointer is a local of the struct's layout.
        unsafe { mach_timebase_info(&mut timebase) };
        (
            i128::from(timebase.numer),
            i128::from(timebase.denom.max(1)),
        )
    });
    // SAFETY: no arguments, no state.
    i128::from(unsafe { mach_absolute_time() }) * numer / denom
}

/// How long ago a frame of presentation time `time` was captured. Zero when the time is not one
/// of the host clock or not a recent one: the frame then counts as captured when it arrived.
fn captured_ago(time: CMTime) -> Duration {
    if time.timescale <= 0 {
        return Duration::ZERO;
    }
    let time = i128::from(time.value) * 1_000_000_000 / i128::from(time.timescale);
    let ago = u64::try_from(host_nanos() - time).map(Duration::from_nanos);
    ago.ok()
        .filter(|ago| *ago < Duration::from_secs(1))
        .unwrap_or_default()
}

/// A pixel buffer of the capture's pool.
struct Buffer(CFRetained<CVPixelBuffer>);

// SAFETY: a pixel buffer may be used and released on any thread; here one thread at a time
// holds it, under the mutex or after taking it out.
unsafe impl Send for Buffer {}

/// Whether sources of the type `obs_id` are captured here.
pub(super) fn handles(obs_id: &str) -> bool {
    matches!(obs_id, "macos-avcapture" | "macos-avcapture-fast")
}

/// The classes and constants of AVFoundation that a capture uses.
struct Av {
    device: &'static AnyClass,
    discovery: &'static AnyClass,
    input: &'static AnyClass,
    session: &'static AnyClass,
    output: &'static AnyClass,
    /// `AVMediaTypeVideo`.
    video: &'static NSString,
    /// The kinds of devices that are listed: the ones this macOS knows of built-in, external
    /// and Continuity cameras.
    kinds: Vec<&'static NSString>,
    /// Posted when a device is unplugged, and when a session cannot go on.
    disconnected: &'static NSString,
    failed: &'static NSString,
}

// SAFETY: classes, and string constants that are never changed.
unsafe impl Send for Av {}
// SAFETY: as above.
unsafe impl Sync for Av {}

/// AVFoundation, loaded at the first call. `None` when this macOS does not have what is used.
fn av() -> Option<&'static Av> {
    static AV: OnceLock<Option<Av>> = OnceLock::new();
    let load = || {
        let framework = c"/System/Library/Frameworks/AVFoundation.framework/AVFoundation";
        // SAFETY: a path that is a C string; loading a system framework runs no code of ours.
        let handle = unsafe { dlopen(framework.as_ptr(), LAZY) };
        if handle.is_null() {
            return None;
        }
        // A string constant of the framework: the symbol is a pointer to the string.
        let constant = |name: &CStr| {
            // SAFETY: `handle` is the loaded framework. A symbol that is there is an
            // `NSString *const`, valid for as long as the framework, which is never unloaded.
            unsafe {
                dlsym(handle, name.as_ptr())
                    .cast::<&'static NSString>()
                    .as_ref()
            }
            .copied()
        };
        // The newer kinds are missing before macOS 14, and the older one may go.
        let kinds = [
            c"AVCaptureDeviceTypeBuiltInWideAngleCamera",
            c"AVCaptureDeviceTypeExternal",
            c"AVCaptureDeviceTypeExternalUnknown",
            c"AVCaptureDeviceTypeContinuityCamera",
        ];
        let mut kinds: Vec<_> = kinds.into_iter().filter_map(constant).collect();
        // One name has replaced the other with the same value on some systems.
        kinds.dedup_by(|a, b| a.isEqualToString(b));
        Some(Av {
            device: AnyClass::get(c"AVCaptureDevice")?,
            discovery: AnyClass::get(c"AVCaptureDeviceDiscoverySession")?,
            input: AnyClass::get(c"AVCaptureDeviceInput")?,
            session: AnyClass::get(c"AVCaptureSession")?,
            output: AnyClass::get(c"AVCaptureVideoDataOutput")?,
            video: constant(c"AVMediaTypeVideo")?,
            kinds,
            disconnected: constant(c"AVCaptureDeviceWasDisconnectedNotification")?,
            failed: constant(c"AVCaptureSessionRuntimeErrorNotification")?,
        })
    };
    AV.get_or_init(load).as_ref()
}

/// The video devices: cameras and capture cards, which macOS does not tell apart. Listing asks
/// for no permission.
pub(super) fn devices() -> Vec<CaptureDevice> {
    let list = || {
        let av = av()?;
        let kinds = NSArray::from_slice(&av.kinds);
        // SAFETY: the class method of `AVCaptureDeviceDiscoverySession` with its arguments: an
        // array of device types, a media type and `AVCaptureDevicePositionUnspecified`.
        let found: Option<Retained<AnyObject>> = unsafe {
            msg_send![
                av.discovery,
                discoverySessionWithDeviceTypes: &*kinds,
                mediaType: av.video,
                position: 0_isize,
            ]
        };
        // SAFETY: `devices` is an array of `AVCaptureDevice`, whose `uniqueID` and
        // `localizedName` are strings.
        unsafe {
            let devices: Retained<NSArray<AnyObject>> = msg_send![&*found?, devices];
            let listed = devices.iter().map(|device| {
                let id: Retained<NSString> = msg_send![&*device, uniqueID];
                let name: Retained<NSString> = msg_send![&*device, localizedName];
                CaptureDevice {
                    game: false,
                    id: id.to_string(),
                    name: name.to_string(),
                }
            });
            Some(listed.collect())
        }
    };
    // An exception of AVFoundation is no device list, not the end of the app.
    autoreleasepool(|_| {
        catch(AssertUnwindSafe(list))
            .ok()
            .flatten()
            .unwrap_or_default()
    })
}

/// The format a camera is set to: the index of the largest of `formats` that is not larger than
/// [`LARGEST`], and among equally large ones the one that comes closest to `fps` frames a
/// second without need. A format is its width, its height and the most frames a second it has.
fn best_format(formats: &[(i32, i32, f64)], fps: u32) -> Option<usize> {
    let fits = |(width, height, rate): &(i32, i32, f64)| {
        (1..=LARGEST.0).contains(width) && (1..=LARGEST.1).contains(height) && *rate >= 1.0
    };
    let fitting = formats
        .iter()
        .enumerate()
        .filter(|(_, format)| fits(format));
    // More pixels first, then more of the frames the canvas can use, then fewer frames that
    // it cannot.
    let rank = |(width, height, rate): &(i32, i32, f64)| {
        let useful = rate.min(f64::from(fps));
        (
            i64::from(*width) * i64::from(*height),
            (useful * 1000.0) as i64,
            -((rate - useful) * 1000.0) as i64,
        )
    };
    fitting
        .max_by_key(|(_, format)| rank(format))
        .map(|(index, _)| index)
}

/// What a camera shares with the queues AVFoundation calls back on.
#[derive(Default)]
struct Shared {
    waiting: Mutex<Waiting<Buffer>>,
    /// Frames delivered so far, for the stall check.
    delivered: AtomicU64,
    ended: AtomicBool,
    session: Mutex<Session>,
}

#[derive(Default)]
struct Session {
    /// The capture was dropped: a session that is not running yet must not start.
    cancelled: bool,
    running: Option<Running>,
}

/// A running session and what belongs to it.
struct Running {
    session: Retained<AnyObject>,
    output: Retained<AnyObject>,
    /// What listens for the device going away, to be taken out of the notification centre.
    observers: Vec<Retained<AnyObject>>,
    _delegate: Retained<Delegate>,
}

// SAFETY: a capture session, its output and the notification centre may be used from any
// thread; here one thread at a time does, under the mutex or after taking them out of it.
unsafe impl Send for Running {}

impl Running {
    /// Stops the session. Waits until it has stopped: not for the render thread.
    fn stop(self) {
        // SAFETY: the methods of `NSNotificationCenter`, `AVCaptureVideoDataOutput` and
        // `AVCaptureSession` with the arguments they declare; null is no delegate, no queue.
        let stop = || unsafe {
            let center = NSNotificationCenter::defaultCenter();
            for observer in &self.observers {
                center.removeObserver(observer);
            }
            let nobody: *const AnyObject = std::ptr::null();
            let _: () = msg_send![&*self.output, setSampleBufferDelegate: nobody, queue: nobody];
            let _: () = msg_send![&*self.session, stopRunning];
        };
        autoreleasepool(|_| drop(catch(AssertUnwindSafe(stop))));
    }
}

impl Shared {
    fn waiting(&self) -> MutexGuard<'_, Waiting<Buffer>> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn session(&self) -> MutexGuard<'_, Session> {
        self.session.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

define_class!(
    // SAFETY: `NSObject` has no subclassing requirements, and `Delegate` has no `Drop`.
    #[unsafe(super(NSObject))]
    #[name = "StreamGGCameraOutput"]
    #[ivars = Arc<Shared>]
    struct Delegate;

    // SAFETY: `NSObject` implements the protocol.
    unsafe impl NSObjectProtocol for Delegate {}

    /// `AVCaptureVideoDataOutputSampleBufferDelegate`, whose methods are all optional.
    impl Delegate {
        // SAFETY: the signature the protocol declares for this selector.
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        fn output(&self, _output: &AnyObject, sample: &CMSampleBuffer, _connection: &AnyObject) {
            // A queue drains its pool when it likes; this runs for every frame.
            autoreleasepool(|_| {
                // SAFETY: a valid sample buffer.
                if let Some(frame) = unsafe { sample.image_buffer() } {
                    let now = Instant::now();
                    // SAFETY: a valid sample buffer.
                    let ago = captured_ago(unsafe { sample.presentation_time_stamp() });
                    let shared = self.ivars();
                    shared.delivered.fetch_add(1, Ordering::Relaxed);
                    shared.waiting().arrived(Buffer(frame), ago, now);
                }
            });
        }
    }
);

impl Delegate {
    fn new(shared: Arc<Shared>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(shared);
        // SAFETY: `NSObject`'s initialiser, on an object whose instance variables are set.
        unsafe { msg_send![super(this), init] }
    }
}

/// The rates between a format's slowest and fastest that are offered; most devices list single
/// rates, but the cameras of a Mac or an iPhone take any in a range.
const COMMON_RATES: [u32; 5] = [24, 25, 30, 50, 60];

/// The name settings have for the format `subtype`. The two of a pair differ in the range of their
/// values only, which AVFoundation evens out on the way to BGRA.
fn format_name(subtype: u32) -> Option<&'static str> {
    Some(match &subtype.to_be_bytes() {
        b"420v" | b"420f" => "NV12",
        b"yuvs" | b"yuvf" => "YUY2",
        b"2vuy" => "UYVY",
        b"BGRA" => "BGRA",
        b"x420" | b"xf20" => "P010",
        _ => return None,
    })
}

/// The modes of `formats`, each with the index of its format.
///
/// # Safety
/// `formats` are `AVCaptureDeviceFormat`s.
unsafe fn modes(formats: &NSArray<AnyObject>) -> Vec<(usize, CameraMode)> {
    let mut modes = Vec::new();
    for (index, format) in formats.iter().enumerate() {
        // SAFETY: the properties of `AVCaptureDeviceFormat` and `AVFrameRateRange` with the types
        // they declare; a description that is there is valid while its format is.
        unsafe {
            let description: *const CMFormatDescription = msg_send![&*format, formatDescription];
            let Some(description) = description.as_ref() else {
                continue;
            };
            let size = CMVideoFormatDescriptionGetDimensions(description);
            let (Ok(width), Ok(height)) = (u32::try_from(size.width), u32::try_from(size.height))
            else {
                continue;
            };
            let name = format_name(description.media_sub_type());
            let mut add = |num, den| {
                modes.push((
                    index,
                    CameraMode {
                        size: (width, height),
                        rate: FrameRate { num, den },
                        format: name,
                    },
                ));
            };
            let ranges: Retained<NSArray<AnyObject>> =
                msg_send![&*format, videoSupportedFrameRateRanges];
            for range in &ranges {
                let least: f64 = msg_send![&*range, minFrameRate];
                let most: f64 = msg_send![&*range, maxFrameRate];
                // The fraction itself: a duration outside the range is an exception.
                let shortest: CMTime = msg_send![&*range, minFrameDuration];
                let (num, den) = (shortest.timescale, shortest.value);
                if let (Ok(num), Ok(den)) = (u32::try_from(num), u32::try_from(den)) {
                    add(num, den);
                }
                let within = |rate: &&u32| (least..most).contains(&f64::from(**rate));
                for rate in COMMON_RATES.iter().filter(within) {
                    add(*rate, 1);
                }
            }
        }
    }
    modes
}

/// The device `id`, or the system's default camera without one.
///
/// # Safety
/// The caller catches an exception of AVFoundation.
unsafe fn find(av: &Av, id: Option<&str>) -> Option<Retained<AnyObject>> {
    // SAFETY: class methods of `AVCaptureDevice` with the arguments they declare.
    unsafe {
        match id {
            Some(id) => msg_send![av.device, deviceWithUniqueID: &*NSString::from_str(id)],
            None => msg_send![av.device, defaultDeviceWithMediaType: av.video],
        }
    }
}

/// See [`crate::camera_modes`]. Asks for no permission and opens no camera.
pub(crate) fn camera_modes(device: &str) -> Vec<CameraMode> {
    // SAFETY: `formats` is a property of `AVCaptureDevice`: an array of its formats.
    let list = || unsafe {
        let device = find(av()?, Some(device).filter(|id| !id.is_empty()))?;
        let formats: Retained<NSArray<AnyObject>> = msg_send![&*device, formats];
        Some(modes(&formats))
    };
    let modes = autoreleasepool(|_| catch(AssertUnwindSafe(list)).ok().flatten());
    let modes = modes.unwrap_or_default().into_iter();
    camera::offered(modes.map(|(_, mode)| mode).collect())
}

/// Sets `device` to the format `choice` names, or when it names none the device has, to the best
/// one for a canvas of `fps` frames a second, and leaves it locked for configuration: `Some` says
/// that the caller has to unlock it, which it does once the session runs.
///
/// A session whose preset is not `AVCaptureSessionPresetInputPriority` "is free to change its
/// inputs' activeFormat as needed" (`AVCaptureSessionPreset.h`), which it does when it starts,
/// and macOS has no such preset (`API_UNAVAILABLE(macos)`): setting the format does not change
/// the preset here as it does on iOS. What keeps the format is the device lock, which is for
/// clients that "require settable device properties to remain unchanged"
/// (`AVCaptureDevice.h`, `lockForConfiguration:`), held until the session has started.
///
/// # Safety
/// `device` is an `AVCaptureDevice` that is an input of a session.
unsafe fn choose_format(device: &AnyObject, choice: Option<&CameraChoice>, fps: u32) -> Option<()> {
    // SAFETY: the properties and methods of `AVCaptureDevice`, `AVCaptureDeviceFormat` and
    // `AVFrameRateRange` with the types they declare.
    unsafe {
        let formats: Retained<NSArray<AnyObject>> = msg_send![device, formats];
        let most = |format: &AnyObject| {
            let ranges: Retained<NSArray<AnyObject>> =
                msg_send![format, videoSupportedFrameRateRanges];
            let rates = ranges
                .iter()
                .map(|range| -> f64 { msg_send![&*range, maxFrameRate] });
            rates.fold(0.0, f64::max)
        };
        let described: Vec<(i32, i32, f64)> = formats
            .iter()
            .map(|format| {
                let description: *const CMFormatDescription =
                    msg_send![&*format, formatDescription];
                let size = description
                    .as_ref()
                    .map(|description| CMVideoFormatDescriptionGetDimensions(description));
                let (width, height) = size.map_or((0, 0), |size| (size.width, size.height));
                (width, height, most(&format))
            })
            .collect();
        let canvas = FrameRate { num: fps, den: 1 };
        let by_hand = choice.and_then(|choice| {
            let (formats, modes): (Vec<_>, Vec<_>) = modes(&formats).into_iter().unzip();
            let at = camera::chosen(&modes, choice, fps)?;
            let rate = choice.rate.map_or(canvas, |_| modes[at].rate);
            Some((formats[at], rate))
        });
        let best = || best_format(&described, fps).map(|at| (at, canvas));
        let (at, rate) = by_hand.or_else(best)?;
        let format = formats.objectAtIndex(at);
        let duration = frame_duration(&format, rate);

        let locked: Result<(), Retained<objc2_foundation::NSError>> =
            msg_send![device, lockForConfiguration: _];
        locked.ok()?;
        let _: () = msg_send![device, setActiveFormat: &*format];
        hold_frame_rate(device, duration);
        Some(())
    }
}

/// The frame duration that gives a camera of `format` the frame rate `rate`, or the format's most
/// where that is less. `None` when the format names no rates.
///
/// # Safety
/// `format` is an `AVCaptureDeviceFormat`.
unsafe fn frame_duration(format: &AnyObject, rate: FrameRate) -> Option<CMTime> {
    // SAFETY: the properties of `AVCaptureDeviceFormat` and `AVFrameRateRange` with the types
    // they declare.
    unsafe {
        // A duration outside the format's ranges is an exception.
        let ranges: Retained<NSArray<AnyObject>> = msg_send![format, videoSupportedFrameRateRanges];
        let wanted = f64::from(rate.num) / f64::from(rate.den.max(1));
        let rates = |range: &AnyObject| -> (f64, f64) {
            (
                msg_send![range, minFrameRate],
                msg_send![range, maxFrameRate],
            )
        };
        let has = |range: &Retained<AnyObject>| {
            let (least, most) = rates(range);
            (least..=most).contains(&wanted)
        };
        // The fastest of a range, which the device writes as 30.00003, say: in its own fraction.
        let fastest = |range: &Retained<AnyObject>| (rates(range).1 - wanted).abs() < 0.005;
        if let Some(range) = ranges.iter().find(fastest) {
            return Some(msg_send![&*range, minFrameDuration]);
        }
        match ranges.iter().find(has) {
            Some(_) => Some(CMTime::new(i64::from(rate.den), rate.num as i32)),
            None => {
                let fastest = ranges
                    .iter()
                    .max_by(|a, b| rates(a).1.total_cmp(&rates(b).1));
                let slower = fastest.filter(|fastest| rates(fastest).1 < wanted);
                slower.map(|fastest| -> CMTime { msg_send![&*fastest, minFrameDuration] })
            }
        }
    }
}

/// Sets the shortest and the longest frame duration of `device` to `duration`: a steady rate.
/// Left to itself a camera lengthens its frames in a dim room (the low-light boost of the
/// built-in cameras), and a 30 fps camera then delivers 15 to 24 frames a second.
///
/// # Safety
/// `device` is an `AVCaptureDevice` locked for configuration, and `duration` one of the ranges
/// of its active format.
unsafe fn hold_frame_rate(device: &AnyObject, duration: Option<CMTime>) {
    if let Some(duration) = duration {
        // SAFETY: what the caller promises.
        unsafe {
            let _: () = msg_send![device, setActiveVideoMinFrameDuration: duration];
            let _: () = msg_send![device, setActiveVideoMaxFrameDuration: duration];
        }
    }
}

/// Starts a session for the device `id`, or for the system's default camera when there is none.
/// `None` when the camera may not be used, the device is not there, or the session cannot be
/// set up.
fn open(
    shared: &Arc<Shared>,
    id: Option<&str>,
    preset: Option<&str>,
    choice: Option<&CameraChoice>,
    fps: u32,
) -> Option<Running> {
    let av = av()?;
    // SAFETY: the classes are AVFoundation's, and every message is one the class declares,
    // with the argument and return types it declares; the objects are alive for their calls.
    unsafe {
        // Not allowed, or not asked yet. Asking shows a prompt that someone has to answer, so
        // it is not done from here: the capture comes to nothing and is tried again.
        let allowed: isize = msg_send![av.device, authorizationStatusForMediaType: av.video];
        if allowed != AUTHORIZED {
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Ordering::Relaxed) {
                log::error!("this app is not allowed to use the camera (status {allowed})");
            }
            return None;
        }
        let device = find(av, id)?;
        let input: Result<Retained<AnyObject>, Retained<objc2_foundation::NSError>> =
            msg_send![av.input, deviceInputWithDevice: &*device, error: _];
        let input = input.ok()?;

        let session: Retained<AnyObject> = msg_send![av.session, new];
        let fits: bool = msg_send![&*session, canAddInput: &*input];
        if !fits {
            return None;
        }
        let _: () = msg_send![&*session, addInput: &*input];

        // BGRA, as the compositor samples it, in surfaces that Metal can wrap.
        let output: Retained<AnyObject> = msg_send![av.output, new];
        let format = CFMutableDictionary::<CFString, CFType>::empty();
        let bgra = CFNumber::new_i32(kCVPixelFormatType_32BGRA as i32);
        format.set(kCVPixelBufferPixelFormatTypeKey, &bgra);
        format.set(
            kCVPixelBufferIOSurfacePropertiesKey,
            &CFMutableDictionary::<CFString, CFType>::empty(),
        );
        format.set(kCVPixelBufferMetalCompatibilityKey, CFBoolean::new(true));
        // `CFDictionary` is toll-free bridged to `NSDictionary`.
        let format: *const NSDictionary = (&raw const *format).cast();
        let _: () = msg_send![&*output, setVideoSettings: format];
        // A frame the delegate cannot take at once is of no use: it would only be later.
        let _: () = msg_send![&*output, setAlwaysDiscardsLateVideoFrames: true];
        let delegate = Delegate::new(Arc::clone(shared));
        let queue = DispatchQueue::new("gg.stream.camera", DispatchQueueAttr::SERIAL);
        let _: () = msg_send![&*output, setSampleBufferDelegate: &*delegate, queue: &*queue];
        let fits: bool = msg_send![&*session, canAddOutput: &*output];
        if !fits {
            return None;
        }
        let _: () = msg_send![&*session, addOutput: &*output];

        // What the settings say, when they do and the session can; the best format otherwise.
        let preset = preset.map(NSString::from_str).filter(|preset| {
            let can: bool = msg_send![&*session, canSetSessionPreset: &**preset];
            can
        });
        let locked = match preset {
            Some(preset) => {
                let _: () = msg_send![&*session, setSessionPreset: &*preset];
                false
            }
            // A device that takes no format keeps the one it has.
            None => choose_format(&device, choice, fps).is_some(),
        };

        // The device is unplugged, or the session cannot go on: the capture is over.
        let center = NSNotificationCenter::defaultCenter();
        let observe = |name: &NSString, of: &AnyObject| {
            let ended = Arc::clone(shared);
            let over = RcBlock::new(move |_: std::ptr::NonNull<NSNotification>| {
                ended.ended.store(true, Ordering::Release);
            });
            let observer = center.addObserverForName_object_queue_usingBlock(
                Some(name),
                Some(of),
                None,
                &over,
            );
            Retained::cast_unchecked::<AnyObject>(observer)
        };
        let observers = vec![
            observe(av.disconnected, &device),
            observe(av.failed, &session),
        ];
        let running = Running {
            session,
            output,
            observers,
            _delegate: delegate,
        };

        // Returns when the camera runs, which takes a moment. The device stays locked until
        // then, or the session would set it to a format of its own; see `choose_format`.
        let _: () = msg_send![&*running.session, startRunning];
        if locked {
            let _: () = msg_send![&*device, unlockForConfiguration];
        }
        let runs: bool = msg_send![&*running.session, isRunning];
        if !runs {
            running.stop();
            return None;
        }
        // A preset picks the format, not the rate: the rate is held as without one.
        if !locked {
            let locked: Result<(), Retained<objc2_foundation::NSError>> =
                msg_send![&*device, lockForConfiguration: _];
            if locked.is_ok() {
                let format: Retained<AnyObject> = msg_send![&*device, activeFormat];
                let canvas = FrameRate { num: fps, den: 1 };
                hold_frame_rate(&device, frame_duration(&format, canvas));
                let _: () = msg_send![&*device, unlockForConfiguration];
            }
        }
        Some(running)
    }
}

/// One running camera. `Send`; dropping it ends the capture.
pub(crate) struct Camera {
    shared: Arc<Shared>,
    shown: Shown,
    stall: Stall,
}

impl Camera {
    /// Starts capturing the device the settings name, at up to `fps` frames a second. The
    /// session starts behind this call, on a background queue: starting a camera takes long.
    /// [`Camera::ended`] says when it came to nothing.
    pub(super) fn start(gpu: &Gpu, spec: &SourceSpec, fps: u32) -> Result<Self, MediaError> {
        let text = |key: &str| {
            let value = spec.settings.get(key).and_then(Value::as_str);
            value.filter(|value| !value.is_empty()).map(str::to_owned)
        };
        // No device is the "Default camera" of the UI.
        let device = text("device");
        let preset = spec.settings.get("use_preset").and_then(Value::as_bool) == Some(true);
        let preset = preset.then(|| text("preset")).flatten();
        let choice = camera::choice(&spec.obs_id, &spec.settings);

        let shared = Arc::new(Shared::default());
        let session = Arc::clone(&shared);
        sessions().exec_async(move || {
            autoreleasepool(|_| {
                // An exception of AVFoundation is a capture that did not start.
                let (device, preset) = (device.as_deref(), preset.as_deref());
                let open = || open(&session, device, preset, choice.as_ref(), fps);
                let opened = catch(AssertUnwindSafe(open));
                let Some(running) = opened.ok().flatten() else {
                    session.ended.store(true, Ordering::Release);
                    return;
                };
                let mut state = session.session();
                match state.cancelled {
                    // Dropped while the camera started.
                    true => {
                        drop(state);
                        running.stop();
                    }
                    false => state.running = Some(running),
                }
            });
        });
        Ok(Self {
            shared,
            shown: Shown::new(gpu, SURFACES),
            stall: Stall::new(Instant::now()),
        })
    }

    /// Takes the frame to show in the canvas frame due at `due`, if there is a newer one: see
    /// the module's "Timing".
    pub(super) fn advance(&mut self, due_at: Instant) {
        let delivered = self.shared.delivered.load(Ordering::Relaxed);
        self.stall.saw(delivered, Instant::now());
        let frame = self.shared.waiting().due(due_at);
        if let Some(Buffer(frame)) = frame {
            // The render thread has no pool of its own.
            autoreleasepool(|_| self.shown.show(frame));
        }
    }

    pub(super) fn frame(&self) -> Option<&Frame> {
        self.shown.frame()
    }

    /// Whether the capture is over: the device is gone, the camera may not be used, or it
    /// stalled (see [`Stall`]), after which the render thread starts it again.
    pub(super) fn ended(&self) -> bool {
        self.shared.ended.load(Ordering::Acquire) || self.stall.stalled(Instant::now())
    }
}

impl Drop for Camera {
    fn drop(&mut self) {
        let running = {
            let mut session = self.shared.session();
            session.cancelled = true;
            session.running.take()
        };
        autoreleasepool(|_| self.shown.clear());
        if let Some(running) = running {
            // Stopping waits for the camera: on the sessions queue, so the next start waits for it.
            sessions().exec_async(move || running.stop());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_largest_format_that_fits_is_taken_at_the_frame_rate_the_canvas_can_use() {
        let formats = [
            (640, 480, 30.0),
            (1280, 720, 60.0),
            (1920, 1080, 30.0),
            (1920, 1080, 60.0),
            (1920, 1080, 120.0),
            (3840, 2160, 30.0),
        ];
        // The largest that fits; of those the one that has the canvas' rate and no more.
        assert_eq!(best_format(&formats, 60), Some(3));
        assert_eq!(best_format(&formats, 30), Some(2));
        // No format has as many frames: the most there are.
        assert_eq!(best_format(&formats[..3], 60), Some(2));
        assert_eq!(best_format(&formats, 144), Some(4));
        // Size comes before frames.
        assert_eq!(best_format(&formats[..3], 120), Some(2));
        // Nothing fits: the device keeps what it has.
        assert_eq!(best_format(&formats[5..], 60), None);
        assert_eq!(best_format(&[], 60), None);
        assert_eq!(best_format(&[(0, 0, 30.0), (1280, 720, 0.0)], 60), None);
    }

    #[test]
    fn a_time_off_the_host_clock_counts_as_captured_on_arrival() {
        // SAFETY: `CMTimeMake` takes any value.
        let future = unsafe { CMTime::new(i64::MAX / 2, 1_000_000_000) };
        assert_eq!(captured_ago(future), Duration::ZERO);
        // SAFETY: as above.
        let invalid = unsafe { CMTime::new(5, 0) };
        assert_eq!(captured_ago(invalid), Duration::ZERO);
        let now = host_nanos();
        // SAFETY: as above.
        let recent = unsafe { CMTime::new((now - 40_000_000) as i64, 1_000_000_000) };
        let ago = captured_ago(recent);
        assert!(
            (Duration::from_millis(40)..Duration::from_millis(60)).contains(&ago),
            "{ago:?}"
        );
    }

    #[test]
    fn the_video_devices_are_listed_without_a_camera_being_started() {
        // Whatever this machine has, and nothing on one without a camera.
        for device in devices() {
            assert!(
                !device.id.is_empty() && !device.name.is_empty(),
                "{device:?}"
            );
        }
    }

    #[test]
    fn the_modes_of_a_device_are_listed_without_it_being_started() {
        for device in devices() {
            for mode in camera_modes(&device.id) {
                assert!(mode.size.0 > 0 && mode.rate.hundredths() > 0, "{mode:?}");
            }
        }
        assert_eq!(camera_modes("no such device"), []);
    }

    #[test]
    fn the_camera_source_types_are_handled() {
        // Not started here: a source that names no device opens the default camera.
        assert!(handles("macos-avcapture") && handles("macos-avcapture-fast"));
        assert!(!handles("av_capture_input") && !handles("dshow_input"));
    }
}
