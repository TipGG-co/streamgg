//! Capture of displays, windows and applications with ScreenCaptureKit.
//!
//! A stream delivers its frames as IOSurfaces on a queue of its own. The newest one waits in an
//! atomic slot until the render thread takes it and wraps it as a texture: no copy, no lock.
//!
//! The source types are `screen_capture`, whose `type` says display, window or application, and
//! the two it replaced, `display_capture` and `window_capture`, which older collections have.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, Once, PoisonError};
use std::time::{Duration, Instant};

use block2::RcBlock;
use dispatch2::{DispatchQoS, DispatchQueue, DispatchQueueAttr, GlobalQueueIdentifier};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AllocAnyThread, DefinedClass, MainThreadMarker, define_class, msg_send, sel};
use objc2_app_kit::{NSDeviceDescriptionKey, NSRunningApplication, NSScreen};
use objc2_core_foundation::{CFRetained, CFUUID, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGDirectDisplayID, CGDisplayChangeSummaryFlags, CGDisplayCopyDisplayMode, CGDisplayMode,
    CGDisplayRegisterReconfigurationCallback, CGGetActiveDisplayList, CGMainDisplayID,
    CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess, kCGColorSpaceSRGB,
};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::kCVPixelFormatType_32BGRA;
use objc2_foundation::{NSArray, NSBundle, NSDictionary, NSError, NSNumber, NSString, ns_string};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCFrameStatus, SCRunningApplication, SCShareableContent, SCStream,
    SCStreamConfiguration, SCStreamDelegate, SCStreamFrameInfoStatus, SCStreamOutput,
    SCStreamOutputType, SCWindow,
};
use serde_json::Value;

use super::super::MediaError;
use super::super::compose::SourceSpec;
use super::capture::{Newest, Shown};
use super::gpu::{Frame, Gpu};
use crate::{CaptureDevice, SourceKind};

/// The source types of the scene collection format that ScreenCaptureKit captures.
const SCREEN_CAPTURE: &str = "screen_capture";
const DISPLAY_CAPTURE: &str = "display_capture";
const WINDOW_CAPTURE: &str = "window_capture";

/// Frames the stream may have underway at once: the one being drawn, the newest one waiting
/// for the render thread, and two for ScreenCaptureKit to fill. With fewer the stream stalls
/// when a frame is held a little longer; each more is a display-sized surface of memory.
const QUEUE_DEPTH: isize = 4;

/// A stream that did not call back for this long has stalled and is started again.
/// ScreenCaptureKit calls back for a picture that did not change too, with an idle frame, so
/// silence is not a still screen.
const STALL: Duration = Duration::from_secs(6);
/// The longest wait between two restarts of a stream that stays silent: a minimised window's
/// may, and asking what there is to capture every six seconds for it is waste.
const STALL_MOST: Duration = Duration::from_secs(60);
/// How long the displays must have been left alone before the streams start again: one change
/// of resolution or arrangement is reported several times, once for each display at least.
const SETTLE: Duration = Duration::from_secs(1);

/// How long the device list waits for ScreenCaptureKit, which answers on a queue of its own.
pub(super) const LIST_TIMEOUT: Duration = Duration::from_secs(2);

// SAFETY: the declaration of `ColorSync/ColorSyncDevice.h`, which has no binding. The function
// follows the create rule: the caller owns the UUID.
#[link(name = "ColorSync", kind = "framework")]
unsafe extern "C" {
    fn CGDisplayCreateUUIDFromDisplayID(display: CGDirectDisplayID) -> Option<NonNull<CFUUID>>;
}

/// Whether sources of the type `obs_id` are captured here.
pub(super) fn handles(obs_id: &str) -> bool {
    matches!(obs_id, SCREEN_CAPTURE | DISPLAY_CAPTURE | WINDOW_CAPTURE)
}

/// What the windows that were found by their id were: the bundle id of their application, or
/// its name when it has none, and their title. An id lives as long as its window, so this is what finds a window again that
/// was closed and opened again while the app runs.
static REMEMBERED: Mutex<BTreeMap<u32, (String, String)>> = Mutex::new(BTreeMap::new());

/// The UUID string the scene collection format names a display by.
fn display_uuid(display: CGDirectDisplayID) -> Option<String> {
    // SAFETY: any display id is a valid argument; the UUID is owned by the caller.
    let uuid = unsafe { CFRetained::from_raw(CGDisplayCreateUUIDFromDisplayID(display)?) };
    Some(CFUUID::new_string(None, Some(&uuid))?.to_string())
}

/// The size of a display in pixels. ScreenCaptureKit gives it in points.
fn display_pixels(display: &SCDisplay) -> (usize, usize) {
    // SAFETY: plain property reads of an object ScreenCaptureKit handed out.
    let (id, width, height) = unsafe { (display.displayID(), display.width(), display.height()) };
    let mode = CGDisplayCopyDisplayMode(id);
    let pixels = (
        CGDisplayMode::pixel_width(mode.as_deref()),
        CGDisplayMode::pixel_height(mode.as_deref()),
    );
    match pixels {
        (0, _) | (_, 0) => (width.max(1) as usize, height.max(1) as usize),
        pixels => pixels,
    }
}

/// Which display a source names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Display {
    /// None: the main display.
    Main,
    /// By the UUID string the scene collection format names a display with.
    Uuid(String),
    /// By its `CGDirectDisplayID`, as collections from before the UUID name it.
    Id(CGDirectDisplayID),
    /// By its place among the displays, as a `display_capture` source names it; not 0, which
    /// is the main display.
    Index(usize),
}

/// Which window a source names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Window {
    /// Its `CGWindowID`, which lives as long as the window.
    id: Option<u32>,
    /// Its application, by name or bundle id, and its title, when the collection has both
    /// (`owner_name`, `window_name`): what tells that an id is another window's by now, and
    /// what finds the window again.
    known: Option<(String, String)>,
}

/// What a source captures.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Target {
    Display(Display),
    Window(Window),
    /// Every window of the application with this bundle id.
    Application(String),
}

impl Target {
    /// Reads the settings of a source. `screen_capture` settings without a `type` capture what
    /// the source's kind says, and a display source that names no display the main one.
    pub(super) fn of(spec: &SourceSpec) -> Result<Self, MediaError> {
        let text = |key: &str| {
            let value = spec.settings.get(key).and_then(Value::as_str);
            value.filter(|value| !value.is_empty()).map(str::to_owned)
        };
        // A number in an imported collection, the device list's id as text otherwise. Zero is
        // no display and no window.
        let id = |key: &str| {
            let id = spec.settings.get(key).and_then(|id| match id {
                Value::String(text) => text.parse().ok(),
                id => id.as_u64().and_then(|id| u32::try_from(id).ok()),
            });
            id.filter(|id| *id != 0)
        };
        let kind = match spec.obs_id.as_str() {
            DISPLAY_CAPTURE => 0,
            WINDOW_CAPTURE => 1,
            SCREEN_CAPTURE => {
                let kind = spec.settings.get("type").and_then(Value::as_i64);
                kind.unwrap_or(match spec.kind {
                    SourceKind::Window => 1,
                    SourceKind::Game => 2,
                    _ => 0,
                })
            }
            _ => return Err(MediaError::Unsupported("this kind of capture")),
        };
        let nothing = |what: &str| MediaError::Capture(format!("the source names no {what}"));
        match kind {
            0 => Ok(Self::Display(match (text("display_uuid"), id("display")) {
                (Some(uuid), _) => Display::Uuid(uuid),
                // What is an id in `screen_capture` is a place in the list in the older type.
                (None, Some(index)) if spec.obs_id == DISPLAY_CAPTURE => {
                    Display::Index(index as usize)
                }
                (None, Some(id)) => Display::Id(id),
                (None, None) => Display::Main,
            })),
            1 => {
                let window = Window {
                    id: id("window"),
                    known: text("owner_name").zip(text("window_name")),
                };
                let named = window.id.is_some() || window.known.is_some();
                named
                    .then_some(Self::Window(window))
                    .ok_or_else(|| nothing("window"))
            }
            2 => text("application")
                .map(Self::Application)
                .ok_or_else(|| nothing("application")),
            _ => Err(MediaError::Unsupported("this kind of screen capture")),
        }
    }
}

/// The display `named`, as `content` has it.
fn find_display(content: &SCShareableContent, named: &Display) -> Option<Retained<SCDisplay>> {
    // SAFETY: plain property reads of objects ScreenCaptureKit handed out.
    let displays = unsafe { content.displays() };
    // SAFETY: as above.
    let id = |display: &SCDisplay| unsafe { display.displayID() };
    let with_id = |wanted: CGDirectDisplayID| displays.iter().find(|display| id(display) == wanted);
    match named {
        Display::Uuid(uuid) => displays.iter().find(|display| {
            display_uuid(id(display)).is_some_and(|found| found.eq_ignore_ascii_case(uuid))
        }),
        Display::Id(wanted) => with_id(*wanted),
        // shortcut: the place in CoreGraphics' list of active displays, main display first.
        // With three or more displays that need not be the order the collection was written
        // with; such a source may show another display until it is pointed at one again.
        Display::Index(index) => {
            let mut active = [0; 16];
            let mut count = 0;
            // SAFETY: the list has room for the 16 ids asked for, and both pointers are valid.
            unsafe { CGGetActiveDisplayList(16, active.as_mut_ptr(), &mut count) };
            with_id(*active[..count as usize].get(*index)?)
        }
        Display::Main => with_id(CGMainDisplayID()).or_else(|| displays.firstObject()),
    }
}

/// The window `named`, as `content` has it. A window is only taken for the named one when
/// nothing that is known about that one speaks against it: rather no picture than another
/// window's.
pub(super) fn find_window(
    content: &SCShareableContent,
    named: &Window,
) -> Option<Retained<SCWindow>> {
    // The bundle id and the name of a window's application, and its title.
    let identity = |window: &SCWindow| {
        // SAFETY: plain property reads of objects ScreenCaptureKit handed out.
        unsafe {
            let owner = window.owningApplication()?;
            let title = window.title().map(|title| title.to_string());
            Some((
                owner.bundleIdentifier().to_string(),
                owner.applicationName().to_string(),
                title.unwrap_or_default(),
            ))
        }
    };
    let remembered = || REMEMBERED.lock().unwrap_or_else(PoisonError::into_inner);
    let before = named.id.and_then(|id| remembered().get(&id).cloned());
    // What the collection says of the window, or what it was when it was last found.
    let known = named.known.as_ref().or(before.as_ref());
    let owned_by = |window: &SCWindow, owner: &str| {
        identity(window).is_some_and(|(bundle, name, _)| bundle == owner || name == owner)
    };
    let titled = |window: &SCWindow, title: &str| {
        identity(window).is_some_and(|(_, _, found)| found == title)
    };

    // SAFETY: plain property reads of objects ScreenCaptureKit handed out.
    let windows = unsafe { content.windows() };
    let with_id = named.id.and_then(|id| {
        // SAFETY: as above.
        let found = windows
            .iter()
            .find(|window| unsafe { window.windowID() } == id)?;
        // The system gives the id of a window that is gone to a new one.
        known
            .is_none_or(|(owner, _)| owned_by(&found, owner))
            .then_some(found)
    });
    let found = with_id.or_else(|| {
        let (owner, title) = known?;
        let same = |window: &Retained<SCWindow>| owned_by(window, owner) && titled(window, title);
        windows.iter().find(same)
    })?;
    if let (Some(id), Some((bundle, name, title))) = (named.id, identity(&found)) {
        // A program that is no bundle has a name only.
        let owner = if bundle.is_empty() { name } else { bundle };
        if !owner.is_empty() && !title.is_empty() {
            remembered().insert(id, (owner, title));
        }
    }
    Some(found)
}

/// The display an application is captured on: the one its first window on screen is on, or the
/// main one while it shows none.
// shortcut: one display per application source; an application with windows on several
// displays needs a stream per display, composed side by side.
fn application_display(
    content: &SCShareableContent,
    bundle: &NSString,
) -> Option<Retained<SCDisplay>> {
    let shown = application_windows(content, bundle).into_iter().next();
    // SAFETY: plain property reads of objects ScreenCaptureKit handed out.
    unsafe {
        let displays = content.displays();
        let on = shown.and_then(|frame| {
            // Windows and displays are placed in the same global coordinates.
            let x = frame.origin.x + frame.size.width / 2.0;
            let y = frame.origin.y + frame.size.height / 2.0;
            displays.iter().find(|display| {
                let display = display.frame();
                (display.origin.x..display.origin.x + display.size.width).contains(&x)
                    && (display.origin.y..display.origin.y + display.size.height).contains(&y)
            })
        });
        on.or_else(|| find_display(content, &Display::Main))
    }
}

/// The part of a display an application shows: the bounding box of `windows` (global points, as
/// ScreenCaptureKit places windows and displays) cut to `display`, relative to the display's
/// corner. `None` when no window is on it. An application stream covers its whole display, with
/// only the application's windows drawn; cut to them, the picture is the application, so centring
/// the item centres it (not a display whose menu bar and Dock leave it off centre).
fn application_area(windows: &[CGRect], display: CGRect) -> Option<CGRect> {
    let (left, top) = (display.origin.x, display.origin.y);
    let (right, bottom) = (left + display.size.width, top + display.size.height);
    let mut area: Option<(f64, f64, f64, f64)> = None;
    for window in windows {
        let x0 = window.origin.x.max(left);
        let y0 = window.origin.y.max(top);
        let x1 = (window.origin.x + window.size.width).min(right);
        let y1 = (window.origin.y + window.size.height).min(bottom);
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        area = Some(match area {
            Some((a, b, c, d)) => (a.min(x0), b.min(y0), c.max(x1), d.max(y1)),
            None => (x0, y0, x1, y1),
        });
    }
    let (x0, y0, x1, y1) = area?;
    Some(CGRect::new(
        CGPoint::new(x0 - left, y0 - top),
        CGSize::new(x1 - x0, y1 - y0),
    ))
}

/// The frames of the windows of the application `bundle` that are on screen, in global points.
fn application_windows(content: &SCShareableContent, bundle: &NSString) -> Vec<CGRect> {
    // SAFETY: plain property reads of objects ScreenCaptureKit handed out.
    unsafe {
        content
            .windows()
            .iter()
            .filter(|window| {
                let owner = window.owningApplication();
                window.isOnScreen()
                    && window.windowLayer() == 0
                    && owner.is_some_and(|owner| owner.bundleIdentifier().isEqualToString(bundle))
            })
            .map(|window| window.frame())
            .collect()
    }
}

/// A running stream and the object it delivers to.
struct Running {
    stream: Retained<SCStream>,
    output: Retained<Output>,
}

#[derive(Default)]
struct Session {
    /// The capture was dropped: a stream that is not running yet must not start.
    cancelled: bool,
    running: Option<Running>,
}

/// What a capture shares with the queues ScreenCaptureKit calls back on.
#[derive(Default)]
struct Shared {
    /// The newest complete frame nobody took yet.
    newest: Newest,
    ended: AtomicBool,
    /// Which of the streams started for this capture is the one that counts. One that was
    /// replaced may still call back; it is not heard.
    generation: AtomicU64,
    /// Times the stream called back, with a frame of any status, for the stall check.
    callbacks: AtomicU64,
    session: Mutex<Session>,
}

// SAFETY: the stream and its output are only started and stopped, which ScreenCaptureKit allows
// from any thread, under the mutex.
unsafe impl Send for Shared {}
// SAFETY: as above.
unsafe impl Sync for Shared {}

impl Shared {
    fn session(&self) -> std::sync::MutexGuard<'_, Session> {
        self.session.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the stream of `generation` is still the one that counts.
    fn current(&self, generation: u64) -> bool {
        self.generation.load(Ordering::Acquire) == generation
    }

    /// The stream of `generation` came to nothing.
    fn end(&self, generation: u64) {
        if self.current(generation) {
            self.ended.store(true, Ordering::Release);
        }
    }
}

/// Times the displays changed: resolution, scale, arrangement, one added or taken away.
static DISPLAYS: AtomicU64 = AtomicU64::new(0);

// SAFETY: the signature of a `CGDisplayReconfigurationCallBack`; only an atomic is touched.
unsafe extern "C-unwind" fn displays_changed(
    _display: CGDirectDisplayID,
    flags: CGDisplayChangeSummaryFlags,
    _user: *mut c_void,
) {
    // The system calls before a change too; the streams start again after it.
    if !flags.contains(CGDisplayChangeSummaryFlags::BeginConfigurationFlag) {
        DISPLAYS.fetch_add(1, Ordering::Relaxed);
    }
}

/// Has the system count the changes of the displays in [`DISPLAYS`], from the first capture on.
fn watch_displays() {
    static WATCHED: Once = Once::new();
    WATCHED.call_once(|| {
        // SAFETY: the callback is a function that lives as long as the process and takes no
        // user data.
        let error = unsafe {
            CGDisplayRegisterReconfigurationCallback(Some(displays_changed), std::ptr::null_mut())
        };
        if error.0 != 0 {
            log::warn!(
                "changes of the displays are not reported: error {}",
                error.0
            );
        }
    });
}

/// Why a running stream is started again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Restart {
    /// It stopped calling back.
    Stalled,
    /// The displays changed: it would go on in the size and place its target had.
    Reconfigured,
}

/// Decides when a stream must start again, from two counters the render thread reads each
/// frame: the stream's callbacks and the changes of the displays.
struct Watch {
    callbacks: u64,
    /// When the stream last called back, or was last started again.
    heard: Instant,
    /// How long silence is borne; twice as long after each restart that silence caused.
    patience: Duration,
    displays: u64,
    /// When the displays last changed, until the streams started again for it.
    changed: Option<Instant>,
}

impl Watch {
    fn new(now: Instant, displays: u64) -> Self {
        Self {
            callbacks: 0,
            heard: now,
            patience: STALL,
            displays,
            changed: None,
        }
    }

    fn check(&mut self, now: Instant, callbacks: u64, displays: u64) -> Option<Restart> {
        if callbacks != self.callbacks {
            self.callbacks = callbacks;
            self.heard = now;
            self.patience = STALL;
        }
        if displays != self.displays {
            self.displays = displays;
            self.changed = Some(now);
        }
        if let Some(changed) = self.changed {
            // A stream is often silent while the displays change: not a stall.
            if now.duration_since(changed) < SETTLE {
                return None;
            }
            self.changed = None;
            self.heard = now;
            return Some(Restart::Reconfigured);
        }
        if now.duration_since(self.heard) <= self.patience {
            return None;
        }
        self.heard = now;
        self.patience = (self.patience * 2).min(STALL_MOST);
        Some(Restart::Stalled)
    }
}

/// Whether the frame in `sample` is a whole new picture. An idle or blank frame has no surface.
fn complete(sample: &CMSampleBuffer) -> bool {
    // SAFETY: a valid sample buffer; `false` asks for no array to be made.
    let Some(attachments) = (unsafe { sample.sample_attachments_array(false) }) else {
        return false;
    };
    let attachments = CFRetained::as_ptr(&attachments).as_ptr();
    // SAFETY: `CFArray` and `CFDictionary` are toll-free bridged to their Foundation classes,
    // and ScreenCaptureKit keys a frame's attachments with the `SCStreamFrameInfo` strings.
    let attachments = unsafe { &*attachments.cast::<NSArray<NSDictionary<NSString, AnyObject>>>() };
    // SAFETY: a constant of ScreenCaptureKit.
    let status = unsafe { SCStreamFrameInfoStatus };
    let status = attachments
        .firstObject()
        .and_then(|info| info.objectForKey(status))
        .and_then(|status| status.downcast::<NSNumber>().ok());
    status.is_some_and(|status| status.integerValue() == SCFrameStatus::Complete.0)
}

define_class!(
    // SAFETY: `NSObject` has no subclassing requirements, and `Output` has no `Drop`.
    #[unsafe(super(NSObject))]
    #[name = "StreamGGCaptureOutput"]
    #[ivars = (Arc<Shared>, u64)]
    struct Output;

    // SAFETY: `NSObject` implements the protocol.
    unsafe impl NSObjectProtocol for Output {}

    // SAFETY: the method has the signature the protocol declares.
    unsafe impl SCStreamOutput for Output {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn output(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            // A queue drains its pool when it likes; this runs for every frame.
            autoreleasepool(|_| {
                let (shared, generation) = self.ivars();
                if kind != SCStreamOutputType::Screen || !shared.current(*generation) {
                    return;
                }
                // An idle frame counts: the stream is alive, the picture did not change.
                shared.callbacks.fetch_add(1, Ordering::Relaxed);
                if !complete(sample) {
                    return;
                }
                // SAFETY: a valid sample buffer.
                if let Some(frame) = unsafe { sample.image_buffer() } {
                    shared.newest.offer(Some(frame));
                }
            });
        }
    }

    // SAFETY: the method has the signature the protocol declares.
    unsafe impl SCStreamDelegate for Output {
        #[unsafe(method(stream:didStopWithError:))]
        fn stopped(&self, _stream: &SCStream, _error: &NSError) {
            let (shared, generation) = self.ivars();
            shared.end(*generation);
        }
    }
);

impl Output {
    fn new(shared: Arc<Shared>, generation: u64) -> Retained<Self> {
        let this = Self::alloc().set_ivars((shared, generation));
        // SAFETY: `NSObject`'s initialiser, on an object whose instance variables are set.
        unsafe { msg_send![super(this), init] }
    }
}

/// Starts the stream of `generation` of `target` as `content` has it. `None` when it is not
/// there, or the stream cannot be set up.
fn open(
    shared: &Arc<Shared>,
    generation: u64,
    content: &SCShareableContent,
    target: &Target,
    fps: u32,
    cursor: bool,
) -> Option<()> {
    // SAFETY: the objects are the ones ScreenCaptureKit handed out, used on the queue it called
    // on; the calls are initialisers, property reads and property writes.
    unsafe {
        let nothing = NSArray::<SCWindow>::new();
        // The part of the target streamed, in the display's points; all of it when `None`.
        let mut area = None;
        let (filter, size) = match target {
            Target::Display(named) => {
                let display = find_display(content, named)?;
                let filter = SCContentFilter::initWithDisplay_excludingWindows(
                    SCContentFilter::alloc(),
                    &display,
                    &nothing,
                );
                (filter, display_pixels(&display))
            }
            Target::Window(named) => {
                let window = find_window(content, named)?;
                let filter = SCContentFilter::initWithDesktopIndependentWindow(
                    SCContentFilter::alloc(),
                    &window,
                );
                // Pixels per point of the window's display, where the system tells
                // (macOS 14); the main display's before that.
                let scale = if filter.respondsToSelector(sel!(pointPixelScale)) {
                    f64::from(filter.pointPixelScale())
                } else {
                    let main = find_display(content, &Display::Main)?;
                    display_pixels(&main).0 as f64 / (main.width().max(1) as f64)
                };
                let frame = window.frame();
                let pixels = |points: f64| (points * scale).round().max(1.0) as usize;
                (
                    filter,
                    (pixels(frame.size.width), pixels(frame.size.height)),
                )
            }
            Target::Application(bundle) => {
                let bundle = NSString::from_str(bundle);
                let applications = content.applications();
                let application = applications
                    .iter()
                    .find(|application| application.bundleIdentifier().isEqualToString(&bundle))?;
                let display = application_display(content, &bundle)?;
                let filter =
                    SCContentFilter::initWithDisplay_includingApplications_exceptingWindows(
                        SCContentFilter::alloc(),
                        &display,
                        &NSArray::from_retained_slice(&[application]),
                        &nothing,
                    );
                // shortcut: the area is the windows' when the stream starts; a window moved or
                // resized later is cut or shown with empty space until the source restarts.
                let pixels = display_pixels(&display);
                let scale = pixels.0 as f64 / (display.width().max(1) as f64);
                area = application_area(&application_windows(content, &bundle), display.frame());
                let size = area.map_or(pixels, |area| {
                    let pixels = |points: f64| (points * scale).round().max(1.0) as usize;
                    (pixels(area.size.width), pixels(area.size.height))
                });
                (filter, size)
            }
        };

        // shortcut: the stream keeps the size its target has now. A window that is resized
        // later is scaled into it, up or down, in its own shape: from the top left, with what
        // it does not cover left empty. Restart the stream on a size change when window
        // capture gets its settings UI.
        let configuration = SCStreamConfiguration::new();
        configuration.setWidth(size.0);
        configuration.setHeight(size.1);
        if let Some(area) = area {
            configuration.setSourceRect(area);
        }
        // Without it a window that shrinks is not scaled up again but padded.
        configuration.setScalesToFit(true);
        configuration.setMinimumFrameInterval(CMTime::new(1, fps.max(1) as i32));
        configuration.setPixelFormat(kCVPixelFormatType_32BGRA);
        configuration.setQueueDepth(QUEUE_DEPTH);
        configuration.setShowsCursor(cursor);
        // The canvas is sRGB whatever the display is.
        configuration.setColorSpaceName(kCGColorSpaceSRGB);

        let output = Output::new(Arc::clone(shared), generation);
        let stream = SCStream::initWithFilter_configuration_delegate(
            SCStream::alloc(),
            &filter,
            &configuration,
            Some(ProtocolObject::from_ref(&*output)),
        );
        let queue = DispatchQueue::new("gg.stream.capture", DispatchQueueAttr::SERIAL);
        stream
            .addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*output),
                SCStreamOutputType::Screen,
                Some(&queue),
            )
            .ok()?;

        let mut session = shared.session();
        // Dropped, or started again since: a newer stream is on its way.
        if session.cancelled || !shared.current(generation) {
            return Some(());
        }
        let failed = Arc::clone(shared);
        let started = RcBlock::new(move |error: *mut NSError| {
            if !error.is_null() {
                failed.end(generation);
            }
        });
        stream.startCaptureWithCompletionHandler(Some(&started));
        session.running = Some(Running { stream, output });
        Some(())
    }
}

/// Whether this app may record the screen. The first time it may not, the system is asked once:
/// that shows its prompt and puts the app into the list in System Settings. Asking takes
/// milliseconds: not for the render thread.
pub(super) fn permitted() -> bool {
    static ASKED: Once = Once::new();
    let allowed = CGPreflightScreenCaptureAccess();
    if !allowed {
        ASKED.call_once(|| {
            log::error!("this app is not allowed to record the screen");
            CGRequestScreenCaptureAccess();
        });
    }
    allowed
}

/// Asks ScreenCaptureKit what can be captured and calls `found` with it, or with `None`, on a
/// queue of ScreenCaptureKit's.
pub(super) fn shareable_content(
    on_screen_only: bool,
    found: impl Fn(Option<&SCShareableContent>) + 'static,
) {
    let handler = RcBlock::new(move |content: *mut SCShareableContent, _: *mut NSError| {
        // SAFETY: ScreenCaptureKit passes its content, alive for the call, or null.
        autoreleasepool(|_| found(unsafe { content.as_ref() }));
    });
    // SAFETY: a class method that copies the block and calls it once.
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            true,
            on_screen_only,
            &handler,
        );
    }
}

/// Starts the stream that counts for `shared` now, behind this call: asking for the permission
/// and for what there is to capture takes milliseconds the render thread does not have.
fn launch(shared: &Arc<Shared>, target: &Target, fps: u32, cursor: bool) {
    let generation = shared.generation.load(Ordering::Acquire);
    let stream = Arc::clone(shared);
    let target = target.clone();
    let background = GlobalQueueIdentifier::QualityOfService(DispatchQoS::UserInitiated);
    DispatchQueue::global_queue(background).exec_async(move || {
        autoreleasepool(|_| {
            if !permitted() {
                stream.end(generation);
                return;
            }
            // A window that is minimised or on another Space is found too.
            shareable_content(false, move |content| {
                let opened = content
                    .and_then(|content| open(&stream, generation, content, &target, fps, cursor));
                if opened.is_none() {
                    stream.end(generation);
                }
            });
        });
    });
}

/// Stops a stream this module started, if there is one. The caller has an autorelease pool.
fn stop(running: Option<Running>) {
    let Some(Running { stream, output }) = running else {
        return;
    };
    let stopping = stream.clone();
    // The stream and its output live until ScreenCaptureKit is done with them.
    let stopped = RcBlock::new(move |_: *mut NSError| {
        let _ = (&stream, &output);
    });
    // SAFETY: stops a stream this module started; the block is copied.
    unsafe { stopping.stopCaptureWithCompletionHandler(Some(&stopped)) };
}

/// One running stream. `Send`; dropping it ends the stream.
pub(crate) struct Screen {
    shared: Arc<Shared>,
    shown: Shown,
    target: Target,
    fps: u32,
    cursor: bool,
    watch: Watch,
}

impl Screen {
    /// Starts capturing what `spec` names, at up to `fps` frames a second. The stream starts
    /// behind this call, which only reads the settings: asking for the permission and for what
    /// there is to capture takes milliseconds the render thread does not have. When the app may
    /// not record the screen, or what `spec` names is not there, [`Screen::ended`] says so.
    pub(super) fn start(gpu: &Gpu, spec: &SourceSpec, fps: u32) -> Result<Self, MediaError> {
        let target = Target::of(spec)?;
        let cursor = spec.settings.get("show_cursor").and_then(Value::as_bool);
        let cursor = cursor.unwrap_or(true);
        let shared = Arc::new(Shared::default());
        watch_displays();
        launch(&shared, &target, fps, cursor);
        Ok(Self {
            shared,
            // A stream fills as many surfaces in turn as its queue is deep.
            shown: Shown::new(gpu, QUEUE_DEPTH as usize),
            target,
            fps,
            cursor,
            watch: Watch::new(Instant::now(), DISPLAYS.load(Ordering::Relaxed)),
        })
    }

    pub(super) fn advance(&mut self) {
        let callbacks = self.shared.callbacks.load(Ordering::Relaxed);
        let displays = DISPLAYS.load(Ordering::Relaxed);
        if let Some(why) = self.watch.check(Instant::now(), callbacks, displays) {
            self.restart(why);
        }
        // The render thread has no pool of its own.
        autoreleasepool(|_| self.shown.advance(&self.shared.newest));
    }

    /// Ends the running stream and starts a new one of the same target, found again as the
    /// source names it (a display by its UUID). The last picture stays until the new stream
    /// has one; when the target is gone, [`Screen::ended`] says so.
    fn restart(&mut self, why: Restart) {
        log::warn!("a screen capture starts again: {why:?}");
        let running = {
            let mut session = self.shared.session();
            // Under the lock: a stream that is being opened sees it is not wanted any more.
            self.shared.generation.fetch_add(1, Ordering::AcqRel);
            session.running.take()
        };
        // On the render thread, which has no pool of its own.
        autoreleasepool(|_| stop(running));
        launch(&self.shared, &self.target, self.fps, self.cursor);
    }

    pub(super) fn frame(&self) -> Option<&Frame> {
        self.shown.frame()
    }

    /// Whether the stream is over for good: its window closed, its display went away, the OS
    /// took the permission back.
    pub(super) fn ended(&self) -> bool {
        self.shared.ended.load(Ordering::Acquire)
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let running = {
            let mut session = self.shared.session();
            session.cancelled = true;
            session.running.take()
        };
        // On the render thread, which has no pool of its own.
        autoreleasepool(|_| {
            self.shown.clear();
            stop(running);
        });
    }
}

/// The names AppKit has for the displays, by display id. Empty off the main thread.
fn screen_names() -> Vec<(CGDirectDisplayID, String)> {
    let Some(main) = MainThreadMarker::new() else {
        return Vec::new();
    };
    let key: &NSDeviceDescriptionKey = ns_string!("NSScreenNumber");
    let screens = NSScreen::screens(main);
    let named = screens.iter().filter_map(|screen| {
        let number = screen.deviceDescription().objectForKey(key)?;
        let number = number.downcast::<NSNumber>().ok()?;
        Some((
            number.unsignedIntValue(),
            screen.localizedName().to_string(),
        ))
    });
    named.collect()
}

/// What `content` has of `kind`, as the devices a source can be pointed at.
fn listed(
    content: &SCShareableContent,
    kind: SourceKind,
    names: &[(CGDirectDisplayID, String)],
) -> Vec<CaptureDevice> {
    // SAFETY: plain property reads of objects ScreenCaptureKit handed out.
    unsafe {
        match kind {
            SourceKind::Display => {
                let displays = content.displays();
                let listed = displays.iter().enumerate().filter_map(|(index, display)| {
                    let id = display.displayID();
                    let named = names.iter().find(|(known, _)| *known == id);
                    let name = named.map_or_else(
                        || format!("Display {}", index + 1),
                        |(_, name)| name.clone(),
                    );
                    let (width, height) = display_pixels(&display);
                    Some(CaptureDevice {
                        game: false,
                        id: display_uuid(id)?,
                        name: format!("{name} ({width} × {height})"),
                    })
                });
                listed.collect()
            }
            SourceKind::Window => {
                let windows = content.windows();
                let listed = windows.iter().filter_map(|window| {
                    // Layer 0 is where the windows of applications are; above it are the menu
                    // bar, the Dock and overlays.
                    let title = window.title().filter(|title| !title.is_empty())?;
                    let application = window.owningApplication()?.applicationName();
                    (window.windowLayer() == 0 && window.isOnScreen()).then(|| CaptureDevice {
                        game: false,
                        id: window.windowID().to_string(),
                        name: format!("{application} — {title}"),
                    })
                });
                listed.collect()
            }
            SourceKind::Game => {
                let applications = content.applications();
                let listed = applications.iter().filter_map(|application| {
                    named_application(&application).map(|(id, name)| CaptureDevice {
                        game: category(&id).is_some_and(|category| is_game(&category)),
                        id,
                        name,
                    })
                });
                listed.collect()
            }
            _ => Vec::new(),
        }
    }
}

/// The bundle id and name of an application that has both.
pub(super) fn named_application(application: &SCRunningApplication) -> Option<(String, String)> {
    // SAFETY: plain property reads of an object ScreenCaptureKit handed out.
    let (id, name) = unsafe {
        (
            application.bundleIdentifier().to_string(),
            application.applicationName().to_string(),
        )
    };
    (!id.is_empty() && !name.is_empty()).then_some((id, name))
}

/// The App Store category the running application `bundle` declares; many declare none.
fn category(bundle: &str) -> Option<String> {
    let bundle = NSString::from_str(bundle);
    let running = NSRunningApplication::runningApplicationsWithBundleIdentifier(&bundle);
    let place = running.firstObject()?.bundleURL()?;
    let category = NSBundle::bundleWithURL(&place)?
        .objectForInfoDictionaryKey(ns_string!("LSApplicationCategoryType"))?;
    Some(category.downcast::<NSString>().ok()?.to_string())
}

/// Whether an App Store category is the one of games or one of its genres (`puzzle-games`).
fn is_game(category: &str) -> bool {
    category
        .strip_prefix("public.app-category.")
        .is_some_and(|name| name == "games" || name.ends_with("-games"))
}

/// What a new source of `kind` could capture: displays, windows or applications. Empty while
/// the app may not record the screen. Waits for ScreenCaptureKit, but not for long: it answers
/// on a queue of its own, so the main thread may wait here.
pub(super) fn devices(kind: SourceKind) -> Vec<CaptureDevice> {
    let lists = matches!(
        kind,
        SourceKind::Display | SourceKind::Window | SourceKind::Game
    );
    if !lists || !CGPreflightScreenCaptureAccess() {
        return Vec::new();
    }
    autoreleasepool(|_| {
        let names = screen_names();
        let (found, devices_found) = mpsc::channel();
        shareable_content(true, move |content| {
            let devices = content.map(|content| listed(content, kind, &names));
            let _ = found.send(devices.unwrap_or_default());
        });
        devices_found.recv_timeout(LIST_TIMEOUT).unwrap_or_default()
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::SourceId;

    #[test]
    fn a_game_is_an_application_of_the_games_category_or_a_genre_of_it() {
        assert!(is_game("public.app-category.games"));
        assert!(is_game("public.app-category.role-playing-games"));
        assert!(!is_game("public.app-category.video"));
        assert!(!is_game(""));
    }

    fn target(obs_id: &str, kind: SourceKind, settings: Value) -> Result<Target, MediaError> {
        Target::of(&SourceSpec {
            id: SourceId(1),
            kind,
            obs_id: obs_id.into(),
            settings: settings.as_object().cloned().unwrap_or_default(),
        })
    }

    fn by_id(id: u32) -> Target {
        Target::Window(Window {
            id: Some(id),
            known: None,
        })
    }

    #[test]
    fn a_silent_stream_starts_again_and_one_that_sends_idle_frames_does_not() {
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        let mut watch = Watch::new(start, 0);
        // A still screen: a callback now and then, whatever the frames' status.
        for second in 1..=30 {
            assert_eq!(watch.check(at(second), second, 0), None);
        }
        // Silence: nothing while it is shorter than a stall, then one restart.
        assert_eq!(watch.check(at(36), 30, 0), None);
        assert_eq!(watch.check(at(37), 30, 0), Some(Restart::Stalled));
        // Still silent: the next restarts come after twice as long each, a minute at most.
        assert_eq!(watch.check(at(49), 30, 0), None);
        assert_eq!(watch.check(at(50), 30, 0), Some(Restart::Stalled));
        assert_eq!(watch.check(at(75), 30, 0), Some(Restart::Stalled));
        assert_eq!(watch.check(at(124), 30, 0), Some(Restart::Stalled));
        assert_eq!(watch.check(at(184), 30, 0), None);
        assert_eq!(watch.check(at(185), 30, 0), Some(Restart::Stalled));
        // The new stream calls back: six seconds of silence are a stall again.
        assert_eq!(watch.check(at(186), 31, 0), None);
        assert_eq!(watch.check(at(193), 31, 0), Some(Restart::Stalled));
    }

    #[test]
    fn a_change_of_the_displays_starts_the_stream_again_once_they_settled() {
        let start = Instant::now();
        let at = |millis: u64| start + Duration::from_millis(millis);
        let mut watch = Watch::new(start, 3);
        assert_eq!(watch.check(at(100), 1, 3), None);
        // One change is reported several times; the stream is silent meanwhile.
        assert_eq!(watch.check(at(200), 1, 4), None);
        assert_eq!(watch.check(at(900), 1, 6), None);
        assert_eq!(watch.check(at(1800), 1, 6), None);
        assert_eq!(watch.check(at(1900), 1, 6), Some(Restart::Reconfigured));
        assert_eq!(watch.check(at(2000), 1, 6), None);
        // The restart counts as heard: a stall is six seconds from it.
        assert_eq!(watch.check(at(7900), 1, 6), None);
        assert_eq!(watch.check(at(8000), 1, 6), Some(Restart::Stalled));
    }

    #[test]
    fn an_application_is_captured_as_the_area_of_its_windows() {
        let rect = |x, y, w, h| CGRect::new(CGPoint::new(x, y), CGSize::new(w, h));
        let near = |a: CGRect, b: CGRect| {
            let parts = |r: CGRect| [r.origin.x, r.origin.y, r.size.width, r.size.height];
            parts(a)
                .iter()
                .zip(parts(b))
                .all(|(a, b)| (a - b).abs() < 1e-9)
        };
        // A zoomed window under a 37 pt menu bar: the whole width, not the bar. Streaming the whole
        // display put the picture 18.5 pt low in its box, so Center left it off centre vertically.
        let display = rect(0.0, 0.0, 1800.0, 1169.0);
        let area = application_area(&[rect(0.0, 37.0, 1800.0, 1132.0)], display).unwrap();
        assert!(near(area, rect(0.0, 37.0, 1800.0, 1132.0)), "{area:?}");
        // Two windows: their bounding box, cut to the display; relative to a display that is not
        // at the origin.
        let display = rect(-1920.0, 100.0, 1920.0, 1080.0);
        let windows = [
            rect(-1900.0, 200.0, 400.0, 300.0),
            rect(-1000.0, 900.0, 1500.0, 500.0),
        ];
        let area = application_area(&windows, display).unwrap();
        assert!(near(area, rect(20.0, 100.0, 1900.0, 980.0)), "{area:?}");
        // No window on the display: no area, the whole display is streamed.
        assert!(
            application_area(&[rect(10.0, 10.0, 5.0, 5.0)], rect(100.0, 0.0, 50.0, 50.0)).is_none()
        );
        assert!(application_area(&[], display).is_none());
    }

    #[test]
    fn the_settings_name_what_is_captured() {
        let display = |settings| target(SCREEN_CAPTURE, SourceKind::Display, settings).ok();
        let window = |settings| target(SCREEN_CAPTURE, SourceKind::Window, settings);
        let main = Some(Target::Display(Display::Main));
        // What the UI creates today: no display named, with and without a type.
        assert_eq!(display(json!({})), main);
        assert_eq!(display(json!({ "type": 0 })), main);
        let uuid = || Some(Target::Display(Display::Uuid("ABC".into())));
        assert_eq!(display(json!({ "type": 0, "display_uuid": "ABC" })), uuid());
        // A collection from before the UUID names the display by its id; the UUID wins.
        let with_id = Some(Target::Display(Display::Id(69)));
        assert_eq!(display(json!({ "display": 69 })), with_id);
        assert_eq!(
            display(json!({ "display": 69, "display_uuid": "ABC" })),
            uuid()
        );
        assert_eq!(display(json!({ "display": 0 })), main);

        // A window id is a number in an imported collection and text from the device list.
        assert_eq!(
            window(json!({ "type": 1, "window": 42 })).ok(),
            Some(by_id(42))
        );
        assert_eq!(window(json!({ "window": "42" })).ok(), Some(by_id(42)));
        // The application and the title count only together.
        let named = json!({ "window": 42, "owner_name": "Notes", "window_name": "Shopping" });
        let known = Window {
            id: Some(42),
            known: Some(("Notes".into(), "Shopping".into())),
        };
        assert_eq!(window(named).ok(), Some(Target::Window(known)));
        let half = json!({ "window": 42, "owner_name": "Notes" });
        assert_eq!(window(half).ok(), Some(by_id(42)));

        let game = SourceKind::Game;
        let application = json!({ "application": "com.example.game" });
        let application = target(SCREEN_CAPTURE, game, application);
        let expected = Target::Application("com.example.game".into());
        assert_eq!(application.ok(), Some(expected));

        // A source that names nothing is not started; the render thread tries again.
        for nothing in [
            window(json!({ "type": 1 })),
            window(json!({ "window": 0 })),
            window(json!({ "owner_name": "Notes" })),
            target(
                SCREEN_CAPTURE,
                game,
                json!({ "type": 2, "application": "" }),
            ),
        ] {
            assert!(matches!(nothing, Err(MediaError::Capture(_))));
        }
        // The type wins over the kind, as in the collection format.
        assert_eq!(window(json!({ "type": 0 })).ok(), main);
    }

    #[test]
    fn the_older_source_types_name_a_display_by_its_place_and_a_window_by_what_it_was() {
        let display = |settings| target(DISPLAY_CAPTURE, SourceKind::Display, settings).ok();
        assert_eq!(display(json!({})), Some(Target::Display(Display::Main)));
        assert_eq!(
            display(json!({ "display": 0 })),
            Some(Target::Display(Display::Main))
        );
        assert_eq!(
            display(json!({ "display": 1 })),
            Some(Target::Display(Display::Index(1)))
        );
        // No `type` in these: one that is there by accident does not make a display a window.
        assert_eq!(
            display(json!({ "type": 1 })),
            Some(Target::Display(Display::Main))
        );

        let window = |settings| target(WINDOW_CAPTURE, SourceKind::Window, settings);
        let saved = json!({ "window": 7, "owner_name": "Notes", "window_name": "Shopping" });
        let known = Some(("Notes".to_owned(), "Shopping".to_owned()));
        let expected = Window {
            id: Some(7),
            known: known.clone(),
        };
        assert_eq!(window(saved).ok(), Some(Target::Window(expected)));
        // Without an id the names are enough.
        let named = json!({ "owner_name": "Notes", "window_name": "Shopping" });
        let expected = Window { id: None, known };
        assert_eq!(window(named).ok(), Some(Target::Window(expected)));
        assert!(matches!(window(json!({})), Err(MediaError::Capture(_))));

        assert!(handles(SCREEN_CAPTURE) && handles(DISPLAY_CAPTURE) && handles(WINDOW_CAPTURE));
        assert!(!handles("monitor_capture"));
    }
}
