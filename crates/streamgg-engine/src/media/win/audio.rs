//! The Windows side of the audio engine: what `cpal` does not do. See "Audio" in the contract at
//! the top of `media.rs`.
//!
//! - The audio of one application (`wasapi_process_output_capture`, and the sound of a window or
//!   game capture whose `capture_audio` setting is on): WASAPI process loopback, here.
//! - The AAC encoder: Media Foundation, in `aac`.
//!
//! Microphones and what an output device plays are `cpal`'s (`audio/device.rs`) and are not
//! claimed here.
//!
//! # Application audio
//!
//! Process loopback hands over what one process and the processes it started play, whatever
//! device they play it on (`ActivateAudioInterfaceAsync` on the process loopback device with
//! `AUDIOCLIENT_ACTIVATION_PARAMS`). That is never StreamGG's own sound, so the monitor output
//! does not come back into the mix. Microsoft documents it from Windows 10 build 20348 on
//! ([`PROCESS_LOOPBACK_BUILD`]); on an older Windows the source type is not captured at all and
//! its sources are reported as unavailable.
//!
//! The source's settings name a window, like a window capture's (`window`, `priority`), and
//! the process is the one that window belongs to. Every capture has a thread of its own, which
//! finds the process, opens the stream and then sleeps until Windows says that sound arrived:
//! the audio thread, which starts and drops captures, waits for none of it. When the window is
//! not there, the application quits or the stream fails, the thread ends and the sink's lost
//! flag says so; the mixer starts a new capture two seconds later. Looking for a window is one
//! walk over the top-level windows, on that thread, so nothing spaces the looks out (macOS
//! does, where a look asks for everything the screen shows).

use std::ffi::c_void;
use std::iter::repeat_n;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use serde_json::Value;
use windows::Wdk::System::SystemServices::RtlGetVersion;
use windows::Win32::Foundation::{
    CloseHandle, E_NOINTERFACE, E_POINTER, HANDLE, HWND, LPARAM, MAX_PATH, S_OK, WAIT_EVENT,
    WAIT_OBJECT_0,
};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK, AUDIOCLIENT_ACTIVATION_PARAMS,
    AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, ActivateAudioInterfaceAsync,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Vtbl,
    IAudioCaptureClient, IAudioClient, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVEFORMATEX,
};
use windows::Win32::System::Com::BLOB;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::SystemInformation::OSVERSIONINFOW;
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcessId, GetCurrentThread, INFINITE, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW, SetEvent,
    SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL, WaitForMultipleObjects,
};
use windows::Win32::System::Variant::VT_BLOB;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowTextW, GetWindowThreadProcessId,
};
use windows::core::{BOOL, GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface, PCWSTR, PWSTR};

use super::super::MediaError;
use super::super::audio::{RATE, Sink};
use super::super::compose::SourceSpec;
use super::gpu::Apartment;
use super::screen;
use crate::{CaptureDevice, SourceId, SourceKind};

mod aac;
mod format;

pub(crate) use aac::AacEncoder;
use format::Wanted;

/// The source type of the scene collection format captured here.
const APPLICATION_CAPTURE: &str = "wasapi_process_output_capture";

/// The first build of Windows with process loopback, as `AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS`
/// is documented ("Windows 10 Build 20348"): Windows Server 2022 and every Windows 11.
const PROCESS_LOOPBACK_BUILD: u32 = 20_348;

/// `WAVE_FORMAT_IEEE_FLOAT`.
const IEEE_FLOAT: u16 = 3;

/// How long the system gets to hand over the audio client: it answers within milliseconds.
const ACTIVATION_MS: u32 = 5_000;

/// The build number of the Windows this runs on; 0 when it does not say.
fn build() -> u32 {
    static BUILD: OnceLock<u32> = OnceLock::new();
    *BUILD.get_or_init(|| {
        let mut version = OSVERSIONINFOW {
            dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32,
            ..Default::default()
        };
        // SAFETY: the structure says its size and outlives the call. Not `GetVersionExW`,
        // which answers with what the program's manifest claims to know.
        let _ = unsafe { RtlGetVersion(&mut version) };
        version.dwBuildNumber
    })
}

/// Whether this Windows has process loopback.
pub(crate) fn supported() -> bool {
    build() >= PROCESS_LOOPBACK_BUILD
}

/// Whether audio sources of the type `obs_id` are captured by this module: application audio,
/// and the application of a window or game capture, where Windows has it.
pub(crate) fn audio_captures(obs_id: &str) -> bool {
    application(obs_id) && supported()
}

/// Whether sources of the type `obs_id` name a window whose application is heard: application
/// audio, and window and game captures, whose `window` setting is the same.
fn application(obs_id: &str) -> bool {
    [APPLICATION_CAPTURE, screen::WINDOW, screen::GAME].contains(&obs_id)
}

/// What a new audio source of `kind` could capture here: for application audio the windows of
/// the running applications, each named as its `window` setting names it. The same list as a
/// window capture's.
pub(crate) fn audio_devices(kind: SourceKind) -> Vec<CaptureDevice> {
    match kind {
        SourceKind::AppAudio if supported() => screen::listed_windows(kind),
        _ => Vec::new(),
    }
}

fn failed(call: &'static str) -> impl FnOnce(windows::core::Error) -> MediaError {
    move |error| MediaError::Capture(format!("{call}: {error}"))
}

/// An event or a process, closed when dropped.
struct Handle(HANDLE);

// SAFETY: a kernel handle is a number that any thread may wait on, signal and close.
unsafe impl Send for Handle {}
// SAFETY: as above.
unsafe impl Sync for Handle {}

impl Handle {
    /// A new event that is not set. `manual`: it stays set once it is.
    fn event(manual: bool) -> Result<Self, MediaError> {
        // SAFETY: no pointers; the handle is closed once, in `drop`.
        let event = unsafe { CreateEventW(None, manual, false, PCWSTR::null()) };
        event.map(Self).map_err(failed("CreateEventW"))
    }

    fn set(&self) {
        // SAFETY: the handle is open for as long as `self` lives.
        unsafe {
            let _ = SetEvent(self.0);
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: closes the handle this owns, once.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// The process `process`, open to be asked its program and to be waited for. `None` when it is
/// gone, or the system does not open it to this one.
fn open(process: u32) -> Option<Handle> {
    let access = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE;
    // SAFETY: no pointers; the handle is closed by `Handle`.
    unsafe { OpenProcess(access, false, process) }
        .ok()
        .map(Handle)
}

/// The file name of the program `process` runs; empty when the system does not say.
fn program(process: &Handle) -> String {
    let mut path = [0_u16; MAX_PATH as usize];
    let mut length = path.len() as u32;
    // SAFETY: the handle is open, and `length` is the buffer's size in characters.
    let named = unsafe {
        QueryFullProcessImageNameW(
            process.0,
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut length,
        )
    };
    if named.is_err() {
        return String::new();
    }
    let path = String::from_utf16_lossy(&path[..length as usize]);
    path.rsplit('\\').next().unwrap_or_default().to_owned()
}

/// Every top-level window, front to back. Hidden ones too: a program that plays from the
/// notification area still has a window, and here it only has to name its process.
fn windows() -> Vec<HWND> {
    unsafe extern "system" fn add(handle: HWND, handles: LPARAM) -> BOOL {
        // SAFETY: `handles` is the list `EnumWindows` was given below, which is not touched
        // otherwise while the enumeration runs.
        unsafe { (*(handles.0 as *mut Vec<HWND>)).push(handle) };
        true.into()
    }
    let mut handles: Vec<HWND> = Vec::new();
    // SAFETY: `add` gets the list back as the last argument, and only during this call.
    unsafe {
        let _ = EnumWindows(Some(add), LPARAM(&raw mut handles as isize));
    }
    handles
}

/// A window's title and class; empty what it does not have.
fn title_and_class(window: HWND) -> (String, String) {
    let mut title = [0_u16; 512];
    let mut class = [0_u16; 256];
    // SAFETY: the buffers are locals of the sizes given; a stale handle yields nothing. Not a
    // window of this process, whose title would be asked of the thread that owns the window.
    let (titled, classed) = unsafe {
        (
            GetWindowTextW(window, &mut title),
            GetClassNameW(window, &mut class),
        )
    };
    let text =
        |units: &[u16], length: i32| String::from_utf16_lossy(&units[..length.max(0) as usize]);
    (text(&title, titled), text(&class, classed))
}

/// The process each `window` setting was last found to mean.
///
/// A window's title changes with the tab or the document it shows, and a capture ends whenever
/// nothing listens to the mix. Without this the next start would not find the window under its
/// old title. Only for this run of the app: after a restart the settings alone decide.
static FOUND: Mutex<Vec<(String, u32)>> = Mutex::new(Vec::new());

/// The process whose sound `wanted` means, open: the one it meant before while that still runs
/// the program, otherwise the process of the window that fits best, of equals the one in
/// front. The rules are a window capture's (`screen.rs`), whose own search is private to it.
/// Never this process.
fn find(wanted: &Wanted) -> Option<(u32, Handle)> {
    let found = || FOUND.lock().unwrap_or_else(PoisonError::into_inner);
    let known = |(setting, _): &(String, u32)| *setting == wanted.setting;
    let runs = |process: &Handle| program(process).eq_ignore_ascii_case(&wanted.executable);
    let before = found()
        .iter()
        .find(|entry| known(entry))
        .map(|entry| entry.1);
    // A process number can be given out again: only a program with a name is known again.
    if let Some(process) = before
        && !wanted.executable.is_empty()
        && let Some(handle) = open(process).filter(runs)
    {
        return Some((process, handle));
    }

    // SAFETY: no pointers.
    let own = unsafe { GetCurrentProcessId() };
    let mut best: Option<(u32, u32, Handle)> = None;
    for window in windows() {
        let mut process = 0;
        // SAFETY: the out value is a local; a stale handle leaves it 0.
        unsafe { GetWindowThreadProcessId(window, Some(&mut process)) };
        if process == 0 || process == own {
            continue;
        }
        let (title, class) = title_and_class(window);
        let Some(fit) = wanted.fit(&title, &class) else {
            continue;
        };
        // The process is opened only for a window that is otherwise the one.
        if best.as_ref().is_none_or(|(known, ..)| fit > *known)
            && let Some(handle) = open(process).filter(runs)
        {
            best = Some((fit, process, handle));
        }
    }
    let (_, process, handle) = best?;
    let mut found = found();
    found.retain(|entry| !known(entry));
    // A handful of sources at most; settings that are no longer used fall out.
    if found.len() >= 64 {
        found.remove(0);
    }
    found.push((wanted.setting.clone(), process));
    Some((process, handle))
}

/// What was last said about a source that is not heard, so that the try every two seconds
/// says it once and not for ever.
static COMPLAINTS: Mutex<Vec<(SourceId, String)>> = Mutex::new(Vec::new());

/// Notes how the capture of `source` went: an error is logged when it is news.
fn report(source: SourceId, error: Option<&MediaError>) {
    let mut complaints = COMPLAINTS.lock().unwrap_or_else(PoisonError::into_inner);
    let said = complaints.iter().position(|(known, _)| *known == source);
    let message = error.map(ToString::to_string);
    let before = said.map(|at| complaints.swap_remove(at).1);
    if let Some(message) = message {
        if before.as_ref() != Some(&message) {
            log::warn!("source {} is not heard yet: {message}", source.0);
        }
        // Sources that were removed while failing stay here; they are few and small.
        if complaints.len() < 256 {
            complaints.push((source, message));
        }
    }
}

/// `IAgileObject`: what an object that any apartment may call says it is.
const AGILE: GUID = GUID::from_u128(0x94ea2b94_e9cc_49e0_c0ff_ee64ca8f5b90);

/// The COM object Windows calls when the audio client is there: it sets `done`.
///
/// Written out by hand: the `implement` macro of the `windows` crate names the `windows-core`
/// crate, which the engine does not depend on by that name.
#[repr(C)]
struct Activated {
    /// First: an interface pointer is a pointer to the pointer to its methods.
    methods: &'static IActivateAudioInterfaceCompletionHandler_Vtbl,
    references: AtomicU32,
    done: Arc<Handle>,
}

static ACTIVATED: IActivateAudioInterfaceCompletionHandler_Vtbl =
    IActivateAudioInterfaceCompletionHandler_Vtbl {
        base__: IUnknown_Vtbl {
            QueryInterface: Activated::query,
            AddRef: Activated::add_reference,
            Release: Activated::release,
        },
        ActivateCompleted: Activated::completed,
    };

impl Activated {
    /// A handler that sets `done`, with the one reference the caller holds.
    fn handler(done: Arc<Handle>) -> IActivateAudioInterfaceCompletionHandler {
        let object = Box::new(Self {
            methods: &ACTIVATED,
            references: AtomicU32::new(1),
            done,
        });
        // SAFETY: the object starts with the pointer to the interface's methods, and its one
        // reference becomes the interface's, which `release` frees it with.
        unsafe { IActivateAudioInterfaceCompletionHandler::from_raw(Box::into_raw(object).cast()) }
    }

    unsafe extern "system" fn query(
        this: *mut c_void,
        iid: *const GUID,
        interface: *mut *mut c_void,
    ) -> HRESULT {
        if iid.is_null() || interface.is_null() {
            return E_POINTER;
        }
        // SAFETY: COM calls this with the object and with pointers that are valid for the call,
        // which were checked for null. The object has one interface, so every identity it has
        // is the same pointer.
        unsafe {
            let known = [
                IUnknown::IID,
                IActivateAudioInterfaceCompletionHandler::IID,
                AGILE,
            ];
            if known.contains(&*iid) {
                Self::add_reference(this);
                *interface = this;
                S_OK
            } else {
                *interface = std::ptr::null_mut();
                E_NOINTERFACE
            }
        }
    }

    unsafe extern "system" fn add_reference(this: *mut c_void) -> u32 {
        // SAFETY: `this` is an `Activated` that is alive: the caller holds a reference.
        let references = unsafe { &(*this.cast::<Self>()).references };
        references.fetch_add(1, Ordering::Relaxed) + 1
    }

    unsafe extern "system" fn release(this: *mut c_void) -> u32 {
        // SAFETY: `this` is an `Activated` made by `handler` and alive until its last reference,
        // the caller's, is given back here; then nobody else has it and the box is freed.
        unsafe {
            let left = (*this.cast::<Self>())
                .references
                .fetch_sub(1, Ordering::AcqRel)
                - 1;
            if left == 0 {
                drop(Box::from_raw(this.cast::<Self>()));
            }
            left
        }
    }

    unsafe extern "system" fn completed(this: *mut c_void, _operation: *mut c_void) -> HRESULT {
        // SAFETY: `this` is an `Activated` that is alive: Windows holds a reference.
        unsafe { (*this.cast::<Self>()).done.set() };
        S_OK
    }
}

/// The audio client that hears `process` and the processes it started. `None` when `stop` was
/// set before the system answered.
fn activate(process: u32, stop: &Handle) -> Result<Option<IAudioClient>, MediaError> {
    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: process,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    let done = Arc::new(Handle::event(true)?);
    let handler = Activated::handler(Arc::clone(&done));
    // SAFETY: a zeroed `PROPVARIANT` is empty; the type and the field of the union that goes
    // with it make it a blob that points at `params`, which it does not own and which
    // outlives the call that reads it. The other pointers are live locals and constants.
    unsafe {
        // Never dropped: `PROPVARIANT`'s `Drop` is `PropVariantClear`, which would hand the
        // blob, a pointer to the stack, to `CoTaskMemFree` and corrupt the heap.
        let mut variant = ManuallyDrop::new(PROPVARIANT::default());
        let inner = &mut *variant.Anonymous.Anonymous;
        inner.vt = VT_BLOB;
        inner.Anonymous.blob = BLOB {
            cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
            pBlobData: (&raw mut params).cast(),
        };
        let operation = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&raw const *variant),
            &handler,
        )
        .map_err(failed("ActivateAudioInterfaceAsync"))?;
        // The first that is set counts: being stopped before the answer.
        let woken = WaitForMultipleObjects(&[stop.0, done.0], false, ACTIVATION_MS);
        if woken == WAIT_OBJECT_0 {
            return Ok(None);
        }
        if woken != WAIT_EVENT(WAIT_OBJECT_0.0 + 1) {
            let message = "the system did not hand over the application's sound";
            return Err(MediaError::Capture(message.into()));
        }
        let mut result = S_OK;
        let mut client = None;
        operation
            .GetActivateResult(&mut result, &mut client)
            .and_then(|()| result.ok())
            .and_then(|()| client.ok_or_else(|| super::gpu::failed("no audio client")))
            .and_then(|client| client.cast())
            .map(Some)
            .map_err(failed("activating process loopback"))
    }
}

/// Writes every packet the stream holds into `sink`.
///
/// # Safety
/// `packets` is the capture client of a stream that was opened as 48 kHz stereo `f32`.
unsafe fn deliver(packets: &IAudioCaptureClient, sink: &mut Sink) -> windows::core::Result<()> {
    // SAFETY: a buffer the client hands out holds `frames` frames of the stream's format and
    // lives until it is released; the out pointers are locals.
    unsafe {
        while packets.GetNextPacketSize()? > 0 {
            let mut data = std::ptr::null_mut();
            let (mut frames, mut flags) = (0, 0);
            packets.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
            let samples = data.cast::<f32>();
            // A silent packet says so with a flag, and what its buffer holds is not sound.
            let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
            if silent || samples.is_null() || !samples.is_aligned() {
                sink.frames(repeat_n([0.0; 2], frames as usize), RATE);
            } else {
                let samples = std::slice::from_raw_parts(samples, frames as usize * 2);
                sink.write(samples, 2, RATE);
            }
            packets.ReleaseBuffer(frames)?;
        }
    }
    Ok(())
}

/// Captures what `process` plays into `sink` until `stop` is set, the process ends (`exited`)
/// or the stream fails.
fn capture(
    source: SourceId,
    process: u32,
    exited: &Handle,
    stop: &Handle,
    sink: &mut Sink,
) -> Result<(), MediaError> {
    // This thread never joined an apartment: it is in the multithreaded one while that lives.
    let _apartment = Apartment::enter().map_err(failed("CoIncrementMTAUsage"))?;
    // Before the client, so that it is closed after the stream that sets it is released.
    let arrived = Handle::event(false)?;
    let Some(client) = activate(process, stop)? else {
        return Ok(());
    };
    // The mix's own format: the system converts what the application plays (`AUTOCONVERTPCM`).
    // A process loopback stream has no mix format to ask for.
    let format = WAVEFORMATEX {
        wFormatTag: IEEE_FLOAT,
        nChannels: 2,
        nSamplesPerSec: RATE,
        nAvgBytesPerSec: RATE * 8,
        nBlockAlign: 8,
        wBitsPerSample: 32,
        cbSize: 0,
    };
    let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
        | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM;
    // SAFETY: calls on the client that was just handed over, with a format and an event that
    // outlive them; the event outlives the stream, which is stopped before this returns. The
    // handles waited on are open for as long as their owners live.
    unsafe {
        client
            .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 0, 0, &format, None)
            .map_err(failed("IAudioClient::Initialize"))?;
        client
            .SetEventHandle(arrived.0)
            .map_err(failed("IAudioClient::SetEventHandle"))?;
        let packets: IAudioCaptureClient =
            client.GetService().map_err(failed("IAudioCaptureClient"))?;
        client.Start().map_err(failed("IAudioClient::Start"))?;
        report(source, None);
        // It only copies what arrived, and must not be late for it.
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
        let ended = loop {
            // The first that is set counts. Sound arrives only while the application plays.
            let woken = WaitForMultipleObjects(&[stop.0, exited.0, arrived.0], false, INFINITE);
            if woken != WAIT_EVENT(WAIT_OBJECT_0.0 + 2) {
                break Ok(());
            }
            if let Err(error) = deliver(&packets, sink) {
                break Err(failed("reading the application's sound")(error));
            }
        };
        let _ = client.Stop();
        ended
    }
}

/// One running capture of one application's sound. Dropping it ends the capture.
pub(crate) struct AudioCapture {
    /// Set when the capture is dropped: its thread ends.
    stop: Arc<Handle>,
}

impl AudioCapture {
    /// Starts capturing `source` into `sink`. Only the settings are read here: the window is
    /// looked for and the stream opened on the capture's thread. When the window is not there,
    /// the application quits or the stream fails, the sink's lost flag says so.
    pub(crate) fn start(source: &SourceSpec, sink: Sink) -> Result<Self, MediaError> {
        if !application(&source.obs_id) {
            return Err(MediaError::Unsupported("this kind of audio capture"));
        }
        if !supported() {
            return Err(MediaError::Unsupported(
                "application audio on a Windows before build 20348",
            ));
        }
        let setting = |key: &str| source.settings.get(key);
        let window = setting("window").and_then(Value::as_str).unwrap_or("");
        let wanted = format::wanted(window, setting("priority").and_then(Value::as_i64))
            .ok_or_else(|| MediaError::Capture(format!("no window {window:?}")))?;
        Self::of(source.id, sink, move || {
            find(&wanted).ok_or_else(|| {
                MediaError::Capture(format!(
                    "no window {:?} of {:?}",
                    wanted.title, wanted.executable
                ))
            })
        })
    }

    /// Captures the process `find` returns, with the handle that tells when it ends, into
    /// `sink`, on a thread of its own.
    fn of(
        source: SourceId,
        mut sink: Sink,
        find: impl FnOnce() -> Result<(u32, Handle), MediaError> + Send + 'static,
    ) -> Result<Self, MediaError> {
        let stop = Arc::new(Handle::event(true)?);
        let stopped = Arc::clone(&stop);
        let run = move || {
            let lost = sink.lost_flag();
            let ended = find().and_then(|(process, exited)| {
                capture(source, process, &exited, &stopped, &mut sink)
            });
            if let Err(error) = ended {
                report(source, Some(&error));
            }
            // Over, whatever ended it: the mixer lets go of this capture and starts another.
            lost.store(true, Ordering::Relaxed);
        };
        std::thread::Builder::new()
            .name("app-audio".into())
            .spawn(run)
            .map_err(|error| {
                MediaError::Capture(format!("the thread that captures it: {error}"))
            })?;
        Ok(Self { stop })
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        // Not waited for: this is the audio thread. The capture's thread owns everything it
        // uses and frees it when it ends, which is as soon as it sees the event.
        self.stop.set();
    }
}

#[cfg(test)]
mod tests {
    use std::process::{Child, Command, Stdio};
    use std::thread::sleep;
    use std::time::{Duration, Instant};

    use serde_json::json;

    use super::super::super::audio::ring;
    use super::*;

    fn spec(obs_id: &str, kind: SourceKind, settings: Value) -> SourceSpec {
        SourceSpec {
            id: SourceId(1),
            kind,
            obs_id: obs_id.into(),
            settings: settings.as_object().cloned().unwrap_or_default(),
        }
    }

    fn start(obs_id: &str, kind: SourceKind, settings: Value) -> Option<MediaError> {
        let (sink, _reader) = ring(RATE);
        AudioCapture::start(&spec(obs_id, kind, settings), sink).err()
    }

    #[test]
    fn application_audio_is_captured_here_and_devices_are_not() {
        eprintln!("Windows build {}", build());
        assert!(build() > 0, "the build of this Windows is not known");
        assert_eq!(audio_captures(APPLICATION_CAPTURE), supported());
        // `cpal` captures these (`audio/device.rs`): nothing is claimed twice.
        assert!(!audio_captures("wasapi_input_capture"));
        assert!(!audio_captures("wasapi_output_capture"));
        // A window or game capture is heard as its application; a display is not.
        assert_eq!(audio_captures(screen::WINDOW), supported());
        assert_eq!(audio_captures(screen::GAME), supported());
        assert!(!audio_captures(screen::DISPLAY));
        assert!(audio_devices(SourceKind::AudioInput).is_empty());
        assert!(audio_devices(SourceKind::AudioOutput).is_empty());
        assert!(matches!(
            start("wasapi_output_capture", SourceKind::AudioOutput, json!({})),
            Some(MediaError::Unsupported(_))
        ));

        let nameless = start(APPLICATION_CAPTURE, SourceKind::AppAudio, json!({}));
        if supported() {
            // Settings that name no window are an error at once, without a thread.
            assert!(matches!(nameless, Some(MediaError::Capture(_))));
            let named = json!({ "window": "No such window:NoSuchClass:no-such-program.exe" });
            // A window that is not there is found out on the capture's thread.
            assert!(start(APPLICATION_CAPTURE, SourceKind::AppAudio, named).is_none());
        } else {
            assert!(matches!(nameless, Some(MediaError::Unsupported(_))));
            assert!(audio_devices(SourceKind::AppAudio).is_empty());
        }
    }

    #[test]
    fn a_window_that_is_not_there_loses_the_capture() {
        if !supported() {
            eprintln!("skipped: Windows build {} has no process loopback", build());
            return;
        }
        let (sink, reader) = ring(RATE);
        let named = json!({ "window": "No such window:NoSuchClass:no-such-program.exe" });
        let source = spec(APPLICATION_CAPTURE, SourceKind::AppAudio, named);
        let _capture = AudioCapture::start(&source, sink).expect("the capture starts");
        let started = Instant::now();
        while !reader.lost() && started.elapsed() < Duration::from_secs(5) {
            sleep(Duration::from_millis(10));
        }
        assert!(reader.lost(), "the capture of nothing goes on");
    }

    /// Kills the player when the test ends, however it ends.
    struct Player(Child);

    impl Drop for Player {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Starts PowerShell playing one of Windows' own sounds over and over, captures that
    /// process (it has no window, so by its number) and checks that the sink hears it, and
    /// that the capture is lost when the process ends. The ring is read like the mixer reads
    /// it, a block every 1024 frames.
    ///
    /// It needs an audio output device, and it plays the sound aloud. It does not ask for the
    /// build of Windows first: on one older than [`PROCESS_LOOPBACK_BUILD`] it says whether
    /// process loopback works there all the same.
    #[test]
    #[ignore = "plays a sound through PowerShell and needs an audio output device"]
    fn application_audio_hears_one_process() {
        eprintln!("Windows build {}", build());
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let sound = format!(r"{root}\Media\chimes.wav");
        assert!(
            std::path::Path::new(&sound).exists(),
            "{sound} is not there"
        );
        let play = format!(
            "$player = New-Object Media.SoundPlayer '{sound}'; 1..20 | ForEach-Object {{ $player.PlaySync() }}"
        );
        let player = Command::new("powershell")
            .args(["-NoProfile", "-Command", &play])
            .stdin(Stdio::null())
            .spawn()
            .expect("PowerShell starts");
        let process = player.id();
        let player = Player(player);

        let (sink, mut reader) = ring(RATE);
        let capture = AudioCapture::of(SourceId(1), sink, move || {
            let gone = || MediaError::Capture(format!("process {process} is gone"));
            Ok((process, open(process).ok_or_else(gone)?))
        })
        .expect("the capture starts");

        let mut block = vec![0.0f32; 2048];
        let block_time = Duration::from_secs(1024) / RATE;
        let started = Instant::now();
        let (mut blocks, mut heard, mut loudest) = (0, 0usize, 0.0f32);
        while started.elapsed() < Duration::from_secs(6) {
            blocks += 1;
            sleep((started + block_time * blocks).saturating_duration_since(Instant::now()));
            if reader.read(&mut block) {
                heard += block.len() / 2;
                loudest = block
                    .iter()
                    .fold(loudest, |most, sample| most.max(sample.abs()));
            }
        }
        eprintln!("heard {heard} frames in 6 s, the loudest sample {loudest:.4}");
        assert!(
            !reader.lost(),
            "the capture ended while the process played: see the log line above"
        );
        assert!(heard > 0, "no sound arrived from process {process}");
        assert!(loudest > 0.01, "only silence arrived: {loudest}");

        // The process ends: the capture is lost, and the mixer would start another.
        drop(player);
        let ended = Instant::now();
        while !reader.lost() && ended.elapsed() < Duration::from_secs(2) {
            sleep(Duration::from_millis(10));
        }
        assert!(reader.lost(), "the capture outlives its process");
        drop(capture);
    }
}
