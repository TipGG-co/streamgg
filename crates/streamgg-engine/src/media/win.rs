//! The Windows side of the native engine. See the contract at the top of `media.rs`.
//!
//! One Direct3D 11 device does everything: it composes the canvases (`gpu`), the sources hand
//! it their pictures as textures (`capture`: displays and windows from Windows Graphics Capture
//! in `screen`, web pages from WebView2 in `browser`, cameras in `camera`, image files in
//! `image`, text in `text`), a flip-model swap chain shows a canvas in the shell's view
//! (`preview`), and a Media Foundation encoder reads the canvas as an NV12 texture (`encoder`).
//! No frame of a display, a window, a web page or the canvas is copied through system memory on
//! the way, unless the software encoder is the one in use.

use std::cell::Cell;

use windows::core::w;

use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_LITE, MFShutdown, MFStartup};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::Power::{
    ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
};
use windows::Win32::System::Threading::{
    AvSetMmThreadCharacteristicsW, GetCurrentProcess, GetCurrentThread,
    PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
    PROCESS_POWER_THROTTLING_STATE, ProcessPowerThrottling, SetProcessInformation,
    SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};

use super::MediaError;

mod audio;
mod browser;
mod camera;
mod capture;
mod convert;
mod duplication;
mod encoder;
mod filters;
mod gpu;
mod hardware;
mod image;
mod media;
mod preview;
mod screen;
mod software;
mod text;

pub(crate) use audio::{
    AacEncoder, AudioCapture, audio_captures, audio_devices, supported as app_audio_supported,
};
pub(crate) use browser::{keep_pages, set_browser_data_dir};
pub(crate) use camera::camera_modes;
pub(crate) use capture::{Capture, Frame, capture_devices, captures};
pub(crate) use encoder::{VideoEncoder, video_encoders};
pub(crate) use filters::load_image;
pub(crate) use gpu::{Canvas, Gpu};
pub(crate) use preview::{Preview, offscreen_view};

/// Turns the failure of the system call `call` into the engine's error.
fn os(call: &'static str) -> impl FnOnce(windows::core::Error) -> MediaError {
    move |error| MediaError::Platform(format!("{call}: {error}"))
}

/// Media Foundation, started for as long as this lives. Starts are counted by the system, so
/// everything that uses it (encoders, cameras, their threads) holds one of its own.
struct MediaFoundation;

impl MediaFoundation {
    fn start() -> Result<Self, MediaError> {
        // SAFETY: no pointers. Ended once, in `drop`.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }.map_err(os("MFStartup"))?;
        Ok(Self)
    }
}

impl Drop for MediaFoundation {
    fn drop(&mut self) {
        // SAFETY: ends the start of `start`.
        unsafe {
            let _ = MFShutdown();
        }
    }
}

/// Called once on the render thread: give it the priority of a thread that must not miss frames.
///
/// A high thread priority alone still let the thread wake 45 to 61 ms late about once in five
/// minutes (measured over ten minutes of recording, with no command in the way), which left a
/// frame out of the recording. The multimedia class scheduler (MMCSS, the "Games" task) runs it
/// in the band above every ordinary thread, as Windows does for its own media threads.
pub(crate) fn render_thread_started() {
    let throttling = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
        StateMask: 0,
    };
    // SAFETY: the pseudo handles of this thread and process are always valid, `throttling` is the
    // structure `ProcessPowerThrottling` takes, of the size given, and the task name is a
    // constant wide string.
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
        // Held for the life of the thread; Windows lets go of it when the thread ends.
        let mut task = 0;
        let _ = AvSetMmThreadCharacteristicsW(w!("Games"), &mut task);
        // Windows 11 ignores a process' timer resolution while none of its windows is visible:
        // a stream goes on while the app is minimised, so its frame times must stay exact. An
        // older Windows does not know the request and always honours the resolution.
        let _ = SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            (&raw const throttling).cast(),
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        );
    }
}

thread_local! {
    /// Whether this thread holds the timer resolution, so that begin and end stay in pairs.
    static TIMER_RAISED: Cell<bool> = const { Cell::new(false) };
}

/// Called on the render thread when it starts (`true`) or stops (`false`) producing frames, and
/// possibly again with the same value. Timed waits are as coarse as the system timer, 15.6 ms by
/// default: one millisecond while frames are produced.
pub(crate) fn render_thread_active(active: bool) {
    if TIMER_RAISED.replace(active) == active {
        return;
    }
    // SAFETY: no pointers; every `timeBeginPeriod(1)` is ended by one `timeEndPeriod(1)`.
    unsafe {
        if active {
            timeBeginPeriod(1);
        } else {
            timeEndPeriod(1);
        }
    }
}

/// Called on the render thread when the first output (a stream, a recording, the replay buffer)
/// starts (`true`) and when the last one ends (`false`), and possibly again with the same value.
/// While one runs neither the system nor the display goes to sleep by itself: a stream must not
/// end because nobody touched the mouse. A preview alone lets both sleep. The request is the
/// thread's own: Windows drops it when the thread ends.
pub(crate) fn outputs_running(running: bool) {
    let state = if running {
        ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED
    } else {
        ES_CONTINUOUS
    };
    // SAFETY: no pointers; it sets what this thread asks of the power manager.
    unsafe {
        SetThreadExecutionState(state);
    }
}

/// The bytes free for this user's files on the volume `path` is on, quotas taken into account.
/// `None` if the system did not say.
pub(crate) fn free_space(path: &std::path::Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;

    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    use windows::core::PCWSTR;

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0u64;
    // SAFETY: `wide` is a NUL-terminated UTF-16 path that outlives the call, and `free` a local
    // the call writes; the other two counts are not asked for.
    unsafe { GetDiskFreeSpaceExW(PCWSTR(wide.as_ptr()), Some(&raw mut free), None, None) }.ok()?;
    Some(free)
}

/// The CPU time this process has used so far, user and kernel, for the status bar's CPU readout.
pub(crate) fn process_cpu_time() -> Option<std::time::Duration> {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::GetProcessTimes;

    let [mut creation, mut exit, mut kernel, mut user] = [FILETIME::default(); 4];
    // SAFETY: the pseudo handle of this process is always valid, and each out pointer is a local
    // `FILETIME` the call writes.
    unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    }
    .ok()?;
    // Units of 100 ns.
    let ticks =
        |time: FILETIME| u64::from(time.dwHighDateTime) << 32 | u64::from(time.dwLowDateTime);
    Some(std::time::Duration::from_nanos(
        (ticks(kernel) + ticks(user)) * 100,
    ))
}

#[cfg(test)]
mod process_tests {
    #[test]
    fn the_free_space_of_a_folder_is_that_of_its_volume() {
        let free = super::free_space(&std::env::temp_dir()).expect("the temporary folder's volume");
        assert!(free > 0);
        assert_eq!(
            super::free_space(std::path::Path::new(r"Q:\no\such\folder")),
            None
        );
    }

    #[test]
    fn process_cpu_time_grows_while_this_process_works() {
        let before = super::process_cpu_time().expect("GetProcessTimes");
        let start = std::time::Instant::now();
        let mut spin = 0_u64;
        while start.elapsed() < std::time::Duration::from_millis(50) {
            spin = std::hint::black_box(spin.wrapping_add(1));
        }
        assert!(super::process_cpu_time().expect("GetProcessTimes") > before);
    }
}
