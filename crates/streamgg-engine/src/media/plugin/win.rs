//! What a plugin's host needs of Windows: a message loop, the plugin's DLL and a window for its
//! view.

use std::collections::VecDeque;
use std::ffi::{c_int, c_void};
use std::fs::File;
use std::io::stdout;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::AsHandle;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::{Mutex, Once};

use vst3::Steinberg::{FIDString, kPlatformTypeHWND};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::Console::{
    GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
};
use windows::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LOAD_WITH_ALTERED_SEARCH_PATH, LoadLibraryExW,
};
use windows::Win32::System::Ole::OleInitialize;
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::WindowsAndMessaging::{
    CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    HWND_MESSAGE, IDC_ARROW, LoadCursorW, MSG, PostMessageW, RegisterClassW, SW_SHOWNORMAL,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SetForegroundWindow, SetWindowDisplayAffinity,
    SetWindowPos, ShowWindow, TranslateMessage, WDA_EXCLUDEFROMCAPTURE, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_APP, WM_CLOSE, WM_SIZE, WNDCLASSW, WS_CAPTION, WS_CLIPCHILDREN,
    WS_MINIMIZEBOX, WS_OVERLAPPED, WS_SYSMENU, WS_THICKFRAME,
};
use windows::core::{HSTRING, PCSTR, PCWSTR, s, w};

use super::host::{self, GetFactory};
use super::lock;

pub(super) const VIEW_TYPE: FIDString = kPlatformTypeHWND;

// SAFETY: the declaration of `<io.h>`, of the C library Rust's standard library links.
unsafe extern "C" {
    fn _dup2(from: c_int, to: c_int) -> c_int;
}

/// The pipe to the engine, moved off the standard output: what a plugin prints goes where its
/// errors go. The C library a plugin shares with this program has its own idea of it.
pub(super) fn keep_stdout() -> File {
    let kept = stdout().as_handle().try_clone_to_owned();
    let kept = File::from(kept.expect("a standard output"));
    // SAFETY: the process' own standard handles and descriptors, before any other thread runs;
    // what was the output is kept above.
    unsafe {
        if let Ok(errors) = GetStdHandle(STD_ERROR_HANDLE) {
            let _ = SetStdHandle(STD_OUTPUT_HANDLE, errors);
        }
        _dup2(2, 1);
    }
    kept
}

type Work = Box<dyn FnOnce() + Send>;

/// Work for the main thread, and the window that is told of it: a message to the thread itself
/// would be lost while a menu or a dialog of the plugin has a loop of its own.
static WORK: Mutex<VecDeque<Work>> = Mutex::new(VecDeque::new());
static WAKE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
const WM_WORK: u32 = WM_APP;

/// Runs `first` and then the message loop, for good.
pub(super) fn run(first: impl FnOnce()) -> ! {
    // SAFETY: the main thread becomes an OLE one, as a plugin's window expects (drag and drop);
    // a window that only takes messages; and the usual loop.
    unsafe {
        let _ = OleInitialize(None);
        let wake = create(
            w!("StreamGG plugin host"),
            WINDOW_STYLE(0),
            Some(HWND_MESSAGE),
        );
        WAKE.store(wake.expect("a message window").0, Ordering::Release);
        first();
        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    std::process::exit(0)
}

/// Has `work` run on the main thread.
pub(super) fn post(work: impl FnOnce() + Send + 'static) {
    lock(&WORK).push_back(Box::new(work));
    let wake = HWND(WAKE.load(Ordering::Acquire));
    // SAFETY: the message window, which lives as long as the process.
    let _ = unsafe { PostMessageW(Some(wake), WM_WORK, WPARAM(0), LPARAM(0)) };
}

/// The DLL of the plugin at `path`: the file itself, or the one in a bundle.
fn library(path: &Path) -> PathBuf {
    if !path.is_dir() {
        return path.to_owned();
    }
    let name = path.file_name().unwrap_or_default();
    path.join("Contents").join("x86_64-win").join(name)
}

/// Loads the plugin's DLL and returns its entry point. It stays loaded.
pub(super) fn load(path: &Path) -> Result<GetFactory, String> {
    let file: Vec<u16> = library(path).as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: a null-terminated path; loading runs the plugin's own code, which is what the user
    // asked for. DLLs it brings are looked for beside it. `InitDll` takes nothing and says
    // whether the module is ready, and `GetPluginFactory` is what `factory` takes.
    unsafe {
        let module = LoadLibraryExW(PCWSTR(file.as_ptr()), None, LOAD_WITH_ALTERED_SEARCH_PATH);
        let module = module.map_err(|error| error.message())?;
        let symbol = |name: PCSTR| GetProcAddress(module, name);
        let factory = symbol(s!("GetPluginFactory")).ok_or("it is not a VST3 plugin")?;
        if let Some(init) = symbol(s!("InitDll")) {
            let init: unsafe extern "system" fn() -> bool = std::mem::transmute(init);
            if !init() {
                return Err("it did not start".into());
            }
        }
        host::factory(factory as *mut c_void).ok_or_else(|| "it is not a VST3 plugin".into())
    }
}

/// A window of the host's class.
///
/// # Safety
/// On the main thread, which runs the message loop.
unsafe fn create(
    title: impl windows::core::Param<PCWSTR>,
    style: WINDOW_STYLE,
    parent: Option<HWND>,
) -> windows::core::Result<HWND> {
    const CLASS: PCWSTR = w!("StreamGGPluginHost");
    static REGISTERED: Once = Once::new();
    // SAFETY: a class with a procedure of ours and names that are constants, registered once.
    unsafe {
        let module = GetModuleHandleW(None)?.into();
        REGISTERED.call_once(|| {
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(procedure),
                hInstance: module,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: CLASS,
                ..Default::default()
            });
        });
        let (x, y) = (CW_USEDEFAULT, CW_USEDEFAULT);
        let extended = WINDOW_EX_STYLE(0);
        CreateWindowExW(
            extended,
            CLASS,
            title,
            style,
            x,
            y,
            400,
            300,
            parent,
            None,
            Some(module),
            None,
        )
    }
}

/// Whether the host itself is changing the window's size.
static RESIZING: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn procedure(
    window: HWND,
    message: u32,
    wide: WPARAM,
    long: LPARAM,
) -> LRESULT {
    match message {
        WM_WORK => {
            // Out of the lock first: the work may post more.
            let work = lock(&WORK).pop_front();
            if let Some(work) = work {
                work();
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            // The plugin's view leaves the window first, which destroys it.
            post(host::window_closed);
            LRESULT(0)
        }
        WM_SIZE if !RESIZING.load(Ordering::Relaxed) => {
            let (width, height) = (long.0 as u32 & 0xFFFF, long.0 as u32 >> 16);
            // A minimised window has no size.
            if width > 0 && height > 0 {
                host::window_resized(width as i32, height as i32);
            }
            LRESULT(0)
        }
        // SAFETY: the message as it came.
        _ => unsafe { DefWindowProcW(window, message, wide, long) },
    }
}

/// The plugin's window; the plugin puts its own child window into it.
pub(super) struct Window {
    window: HWND,
    style: WINDOW_STYLE,
}

impl Window {
    pub(super) fn new(title: &str, resizable: bool, hidden_from_capture: bool) -> Option<Self> {
        let mut style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
        if resizable {
            style |= WS_THICKFRAME;
        }
        // SAFETY: on the main thread, as every call of the session's.
        unsafe {
            let window = create(&HSTRING::from(title), style, None).ok()?;
            if hidden_from_capture {
                let _ = SetWindowDisplayAffinity(window, WDA_EXCLUDEFROMCAPTURE);
            }
            Some(Self { window, style })
        }
    }

    pub(super) fn parent(&self) -> *mut c_void {
        self.window.0
    }

    /// Device pixels per logical pixel, which a plugin on Windows is told.
    pub(super) fn scale(&self) -> f32 {
        // SAFETY: a window of ours.
        unsafe { GetDpiForWindow(self.window) as f32 / 96.0 }
    }

    /// Gives what is inside the window this size, in device pixels.
    pub(super) fn resize(&self, width: i32, height: i32) {
        let side = |side: i32| side.clamp(1, 16_384);
        let mut outer = RECT {
            left: 0,
            top: 0,
            right: side(width),
            bottom: side(height),
        };
        RESIZING.store(true, Ordering::Relaxed);
        // SAFETY: a window of ours and a rectangle that outlives the call.
        unsafe {
            let dpi = GetDpiForWindow(self.window);
            let extended = WINDOW_EX_STYLE(0);
            let _ = AdjustWindowRectExForDpi(&mut outer, self.style, false, extended, dpi);
            let (width, height) = (outer.right - outer.left, outer.bottom - outer.top);
            let flags = SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE;
            let _ = SetWindowPos(self.window, None, 0, 0, width, height, flags);
        }
        RESIZING.store(false, Ordering::Relaxed);
    }

    pub(super) fn show(&self) {
        self.focus();
    }

    pub(super) fn focus(&self) {
        // SAFETY: a window of ours.
        unsafe {
            let _ = ShowWindow(self.window, SW_SHOWNORMAL);
            let _ = SetForegroundWindow(self.window);
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        // SAFETY: a window of ours, on the thread that made it.
        let _ = unsafe { DestroyWindow(self.window) };
    }
}
