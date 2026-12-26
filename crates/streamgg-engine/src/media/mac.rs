//! The macOS side of the native engine. See the contract at the top of `media.rs`.
//!
//! Metal draws, ScreenCaptureKit captures and VideoToolbox encodes; a frame is an IOSurface from
//! the capture to the encoder and never passes through system memory.
//!
//! The sources are in `capture`: screens and windows (`screen`), cameras (`camera`), web pages
//! (`browser`), and the ones that are one picture made once (`still`): image files (`image`) and
//! text (`text`).

use std::cell::RefCell;
use std::ffi::{c_int, c_uint, c_void};

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSString, ns_string};

mod audio;
mod browser;
mod camera;
mod capture;
mod encoder;
mod filters;
mod gpu;
mod image;
mod media;
mod preview;
mod screen;
mod still;
mod text;

pub(crate) use audio::{AacEncoder, AudioCapture, audio_captures, audio_devices};
pub(crate) use browser::{keep_pages, set_browser_data_dir};
pub(crate) use camera::camera_modes;
pub(crate) use capture::{Capture, capture_devices, captures};
pub(crate) use encoder::{VideoEncoder, video_encoders};
pub(crate) use filters::load_image;
#[cfg(test)]
pub(super) use gpu::tests as gpu_tests;
pub(crate) use gpu::{Canvas, Frame, Gpu};
pub(crate) use preview::{Preview, offscreen_view};

/// `QOS_CLASS_USER_INTERACTIVE` of `<sys/qos.h>`.
const USER_INTERACTIVE: c_uint = 0x21;

/// `THREAD_TIME_CONSTRAINT_POLICY` of `<mach/thread_policy.h>`, its data and its size in `int`s.
const THREAD_TIME_CONSTRAINT_POLICY: c_uint = 2;
#[repr(C)]
struct TimeConstraint {
    period: u32,
    computation: u32,
    constraint: u32,
    preemptible: c_int,
}
const TIME_CONSTRAINT_COUNT: c_uint = 4;

/// `mach_timebase_info_data_t`: Mach absolute time units are `numer / denom` nanoseconds.
#[repr(C)]
#[derive(Default)]
struct Timebase {
    numer: u32,
    denom: u32,
}

// SAFETY: the declarations of `<pthread/qos.h>`, `<pthread.h>`, `<mach/mach_time.h>` and
// `<mach/thread_policy.h>`; libSystem has the functions on every macOS the app runs on.
unsafe extern "C" {
    fn pthread_set_qos_class_self_np(class: c_uint, relative_priority: c_int) -> c_int;
    fn pthread_self() -> *mut c_void;
    fn pthread_mach_thread_np(thread: *mut c_void) -> c_uint;
    fn mach_timebase_info(info: *mut Timebase) -> c_int;
    fn thread_policy_set(thread: c_uint, flavor: c_uint, info: *mut c_int, count: c_uint) -> c_int;
}

/// The system knows that frames are produced for as long as this lives.
struct Activity(Retained<ProtocolObject<dyn NSObjectProtocol>>);

impl Drop for Activity {
    fn drop(&mut self) {
        // SAFETY: the token `beginActivityWithOptions:reason:` returned, ended once.
        autoreleasepool(|_| unsafe { NSProcessInfo::processInfo().endActivity(&self.0) });
    }
}

thread_local! {
    /// The render thread's activities; see [`render_thread_active`] and [`outputs_running`]. A
    /// thread that ends without saying so, because it panicked, ends them with its thread-local
    /// storage.
    static ACTIVITY: RefCell<Option<Activity>> = const { RefCell::new(None) };
    static AWAKE: RefCell<Option<Activity>> = const { RefCell::new(None) };
}

/// Begins (`hold`) or ends the activity in `slot`; the same value again changes nothing.
fn hold(
    slot: &RefCell<Option<Activity>>,
    hold: bool,
    options: NSActivityOptions,
    reason: &NSString,
) {
    let mut activity = slot.borrow_mut();
    match (hold, activity.is_some()) {
        (true, false) => autoreleasepool(|_| {
            let process = NSProcessInfo::processInfo();
            *activity = Some(Activity(
                process.beginActivityWithOptions_reason(options, reason),
            ));
        }),
        (false, true) => *activity = None,
        _ => {}
    }
}

/// Called once on the render thread: give it the priority of a thread that must not miss frames.
///
/// The QoS class alone still lets the system wake the thread up to half a frame late (timer
/// leeway: 4 ms late on average at 60 fps, measured), so frames came 10 to 24 ms apart while the
/// average stayed 60 a second, and the preview, which shows each frame as soon as it is drawn,
/// lost whole display refreshes. A time-constraint (real-time) thread is woken on time. It is
/// preemptible and asks for little: the computation is a few milliseconds a frame.
pub(crate) fn render_thread_started() {
    const COMPUTATION_NANOS: u64 = 5_000_000;
    const CONSTRAINT_NANOS: u64 = 16_666_667;
    let mut timebase = Timebase::default();
    // SAFETY: sets the class and the policy of the calling thread, with data of the size given;
    // a failure leaves it as it was.
    unsafe {
        pthread_set_qos_class_self_np(USER_INTERACTIVE, 0);
        if mach_timebase_info(&mut timebase) != 0 || timebase.numer == 0 {
            return;
        }
        let ticks =
            |nanos: u64| (nanos * u64::from(timebase.denom) / u64::from(timebase.numer)) as u32;
        let mut policy = TimeConstraint {
            // Not periodic: the frame rate can change, and the thread keeps its own clock.
            period: 0,
            computation: ticks(COMPUTATION_NANOS),
            constraint: ticks(CONSTRAINT_NANOS),
            preemptible: 1,
        };
        thread_policy_set(
            pthread_mach_thread_np(pthread_self()),
            THREAD_TIME_CONSTRAINT_POLICY,
            (&raw mut policy).cast(),
            TIME_CONSTRAINT_COUNT,
        );
    }
}

/// Called on the render thread when it starts (`true`) or stops (`false`) producing frames, and
/// possibly again with the same value. While frames are produced the process is exempt from App
/// Nap and timer coalescing, which would stretch the frame clock of an app nobody looks at, and
/// the system does not go to sleep by itself.
pub(crate) fn render_thread_active(active: bool) {
    ACTIVITY.with(|slot| hold(slot, active, FRAMES, ns_string!("Producing video frames")));
}

/// Called on the render thread when the first output (a stream, a recording, the replay buffer)
/// starts (`true`) and when the last one ends (`false`), and possibly again with the same value.
/// While one runs the display does not go to sleep by itself either: a display that sleeps takes
/// the capture of that display, and the picture of a game, with it. A preview alone lets it sleep.
pub(crate) fn outputs_running(running: bool) {
    AWAKE.with(|slot| hold(slot, running, OUTPUTS, ns_string!("Streaming or recording")));
}

/// What the process asks of the system while frames are produced, and on top while an output runs.
const FRAMES: NSActivityOptions =
    NSActivityOptions(NSActivityOptions::UserInitiated.0 | NSActivityOptions::LatencyCritical.0);
const OUTPUTS: NSActivityOptions = NSActivityOptions::IdleDisplaySleepDisabled;

/// The bytes free for this user's files on the volume `path` is on: what Finder calls available,
/// space the system can purge included. `None` if the system did not say.
pub(crate) fn free_space(path: &std::path::Path) -> Option<u64> {
    use objc2_foundation::{
        NSArray, NSNumber, NSURL, NSURLVolumeAvailableCapacityForImportantUsageKey,
    };
    autoreleasepool(|_| {
        let url = NSURL::fileURLWithPath(&NSString::from_str(path.to_str()?));
        // SAFETY: a constant of Foundation, which is loaded with the process.
        let key = unsafe { NSURLVolumeAvailableCapacityForImportantUsageKey };
        let values = url.resourceValuesForKeys_error(&NSArray::from_slice(&[key]));
        let number = values
            .ok()?
            .objectForKey(key)?
            .downcast::<NSNumber>()
            .ok()?;
        u64::try_from(number.longLongValue()).ok()
    })
}

/// The CPU time this process has used so far, user and system, for the status bar's CPU readout.
pub(crate) fn process_cpu_time() -> Option<std::time::Duration> {
    /// `struct timeval` of Darwin: a `long` of seconds and an `int` of microseconds.
    #[repr(C)]
    #[derive(Default)]
    struct Timeval {
        seconds: i64,
        micros: i32,
    }
    /// `struct rusage`: the two times, then fourteen `long` counters this does not read.
    #[repr(C)]
    #[derive(Default)]
    struct Rusage {
        user: Timeval,
        system: Timeval,
        counters: [i64; 14],
    }
    const RUSAGE_SELF: c_int = 0;
    unsafe extern "C" {
        fn getrusage(who: c_int, usage: *mut Rusage) -> c_int;
    }
    let mut usage = Rusage::default();
    // SAFETY: `usage` is a local with the layout and size of Darwin's `struct rusage`, which the
    // call fills in.
    if unsafe { getrusage(RUSAGE_SELF, &mut usage) } != 0 {
        return None;
    }
    let time = |t: &Timeval| {
        std::time::Duration::from_secs(t.seconds.max(0) as u64)
            + std::time::Duration::from_micros(t.micros.max(0) as u64)
    };
    Some(time(&usage.user) + time(&usage.system))
}

#[cfg(test)]
mod process_tests {
    #[test]
    fn the_free_space_of_a_folder_is_that_of_its_volume() {
        let free = super::free_space(&std::env::temp_dir()).expect("the temporary folder's volume");
        assert!(free > 0);
        assert_eq!(
            super::free_space(std::path::Path::new("/no/such/folder")),
            None
        );
    }

    #[test]
    fn process_cpu_time_grows_while_this_process_works() {
        let before = super::process_cpu_time().expect("getrusage");
        let start = std::time::Instant::now();
        let mut spin = 0_u64;
        while start.elapsed() < std::time::Duration::from_millis(50) {
            spin = std::hint::black_box(spin.wrapping_add(1));
        }
        assert!(super::process_cpu_time().expect("getrusage") > before);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    #[test]
    fn the_render_thread_wakes_up_on_time() {
        let late = std::thread::spawn(|| {
            super::render_thread_started();
            // The render thread waits for the next frame time on its command queue.
            let (_commands, queue) = mpsc::channel::<()>();
            let interval = Duration::from_nanos(16_666_667);
            let mut next = Instant::now();
            let mut late: Vec<Duration> = (0..60)
                .map(|_| {
                    next += interval;
                    let _ = queue.recv_timeout(next.saturating_duration_since(Instant::now()));
                    Instant::now().saturating_duration_since(next)
                })
                .collect();
            late.sort();
            late[late.len() / 2]
        })
        .join()
        .unwrap();
        // With the QoS class alone it is about 4 ms: up to half a frame of timer leeway.
        assert!(late < Duration::from_millis(2), "woken {late:?} late");
    }
}

#[cfg(test)]
mod power_tests {
    use std::process::Command;

    use super::*;

    /// The power assertions this process holds under `reason`, as the system lists them.
    fn assertions(reason: &str) -> String {
        let listed = Command::new("/usr/bin/pmset")
            .args(["-g", "assertions"])
            .output();
        let listed = String::from_utf8_lossy(&listed.expect("pmset").stdout).into_owned();
        let own = format!("pid {}(", std::process::id());
        let held = |line: &&str| line.contains(&own) && line.contains(reason);
        listed.lines().filter(held).collect()
    }

    #[test]
    fn the_display_stays_awake_only_while_an_output_runs() {
        // Names of this test's own: other tests produce frames in this process meanwhile.
        let (frames, outputs) = ("streamgg test: frames", "streamgg test: outputs");
        let slots = [const { RefCell::new(None) }; 2];
        hold(&slots[0], true, FRAMES, &NSString::from_str(frames));
        // Frames for a preview alone: the system stays awake, the display may sleep.
        let previewing = assertions(frames);
        assert!(
            previewing.contains("PreventUserIdleSystemSleep"),
            "{previewing}"
        );
        assert!(
            !previewing.contains("PreventUserIdleDisplaySleep"),
            "{previewing}"
        );

        for _ in 0..2 {
            hold(&slots[1], true, OUTPUTS, &NSString::from_str(outputs));
        }
        let live = assertions(outputs);
        assert_eq!(
            live.matches("PreventUserIdleDisplaySleep").count(),
            1,
            "{live}"
        );

        hold(&slots[1], false, OUTPUTS, &NSString::from_str(outputs));
        assert_eq!(assertions(outputs), "");
        hold(&slots[0], false, FRAMES, &NSString::from_str(frames));
        assert_eq!(assertions(frames), "");
    }
}
