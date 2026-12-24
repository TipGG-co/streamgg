//! The Win32 side of the native preview, the counterpart of `appkit.rs` and like it one of the
//! preview's only modules with `unsafe`.
//!
//! It makes the empty child window the engine shows a preview at, keeps it on the element's box
//! and hands it to gpui as a [`gpui::NativeView`]. The engine takes a window handle and knows no
//! window (`streamgg_engine::NativeView`): it shows its swap chain in the app window's
//! non-topmost DirectComposition target, at the child's place. gpui draws in the window's topmost
//! target (patched, `vendor/PATCHES.md`) and cuts the element's box out of its content, so the
//! picture shows there beneath what gpui paints after it. gpui does not move the child on
//! Windows: it is placed here, in device pixels from the client area, where gpui's coordinates
//! start.
//!
//! It also keeps a window out of screen captures (`set_hidden_from_capture`).
//!
//! Everything here belongs to the thread that runs gpui's event loop, which owns the app window.

use std::ffi::c_void;
use std::ptr::{self, NonNull};

use gpui::{App, Window};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use streamgg_engine::{NativeView, PixelRect};

type Hwnd = *mut c_void;

#[link(name = "user32")]
unsafe extern "system" {
    #[allow(clippy::too_many_arguments)]
    fn CreateWindowExW(
        ex_style: u32,
        class: *const u16,
        title: *const u16,
        style: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        parent: Hwnd,
        menu: *mut c_void,
        instance: *mut c_void,
        param: *mut c_void,
    ) -> Hwnd;
    fn DestroyWindow(window: Hwnd) -> i32;
    fn SetWindowPos(
        window: Hwnd,
        after: Hwnd,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        flags: u32,
    ) -> i32;
    fn IsWindowVisible(window: Hwnd) -> i32;
    fn IsIconic(window: Hwnd) -> i32;
    fn SetWindowDisplayAffinity(window: Hwnd, affinity: u32) -> i32;
}

const WS_CHILD: u32 = 0x4000_0000;
const WS_VISIBLE: u32 = 0x1000_0000;
const WS_CLIPSIBLINGS: u32 = 0x0400_0000;
const WS_DISABLED: u32 = 0x0800_0000;
/// `HWND_BOTTOM`: below every sibling.
const HWND_BOTTOM: Hwnd = 1 as Hwnd;
const SWP_NOSIZE: u32 = 0x0001;
const SWP_NOZORDER: u32 = 0x0004;
const SWP_NOACTIVATE: u32 = 0x0010;
const WDA_NONE: u32 = 0x0000_0000;
/// Windows 10 2004 and later: the window is left out of captures, not shown black.
const WDA_EXCLUDEFROMCAPTURE: u32 = 0x0000_0011;

/// The `HWND` of a gpui window. `None` when gpui has no Win32 handle for it (its tests).
fn hwnd(window: &Window) -> Option<Hwnd> {
    let RawWindowHandle::Win32(handle) = HasWindowHandle::window_handle(window).ok()?.as_raw()
    else {
        return None;
    };
    Some(handle.hwnd.get() as Hwnd)
}

/// Leaves `window` out of screen captures (`WDA_EXCLUDEFROMCAPTURE`), or lets them see it again.
pub fn set_hidden_from_capture(window: &Window, hidden: bool) {
    let Some(hwnd) = hwnd(window) else {
        log::warn!("a window is still captured as before: it has no HWND");
        return;
    };
    let affinity = if hidden {
        WDA_EXCLUDEFROMCAPTURE
    } else {
        WDA_NONE
    };
    // SAFETY: the handle of an open window that this thread owns, which the call requires.
    if unsafe { SetWindowDisplayAffinity(hwnd, affinity) } == 0 {
        log::warn!("a window is still captured as before: SetWindowDisplayAffinity failed");
    }
}

/// Moves `window`'s top-left corner to the point it is given (logical pixels), from the top left
/// of the main screen. Windows tells gpui at once, so call it while gpui holds no borrow of the app.
pub fn window_mover(window: &Window) -> impl Fn(gpui::Point<gpui::Pixels>) + use<> {
    let hwnd = hwnd(window);
    let scale = window.scale_factor();
    move |origin| {
        let Some(hwnd) = hwnd else {
            return;
        };
        let (x, y) = (f32::from(origin.x) * scale, f32::from(origin.y) * scale);
        // SAFETY: called on this thread, which owns the window (the closure is not `Send`); only
        // its position changes. A handle of a window closed since fails the call, nothing else.
        unsafe {
            SetWindowPos(
                hwnd,
                ptr::null_mut(),
                x as i32,
                y as i32,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            )
        };
    }
}

/// The empty child window of one preview, in gpui's window while this lives. It is disabled and a
/// `STATIC` without `SS_NOTIFY`, so the mouse goes through it to gpui's window.
pub struct Surface {
    /// gpui's handle on the child, which cuts its element's box out of gpui's content.
    shown: gpui::NativeView,
    window: NonNull<c_void>,
    parent: Hwnd,
}

impl Surface {
    /// Adds the child window to `window`. `None` when gpui has no handle for it or Windows refuses
    /// the child.
    pub fn new(window: &mut Window, cx: &mut App) -> Option<Self> {
        let parent = hwnd(window)?;
        let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
        // SAFETY: `STATIC` is a system window class and its NUL-terminated name outlives the
        // call; `parent` is the handle of an open window this thread owns, and the other handles
        // may be null. The child is destroyed with the surface, or with its parent.
        let child = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                ptr::null(),
                WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS | WS_DISABLED,
                0,
                0,
                0,
                0,
                parent,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        let child = NonNull::new(child)?;
        // SAFETY: on Windows gpui keeps the pointer and does nothing with it (`vendor/PATCHES.md`);
        // the child is alive until this surface drops, after gpui's handle.
        let shown = unsafe { gpui::NativeView::new(child, window, cx) };
        let shown = match shown {
            Ok(shown) => shown,
            Err(error) => {
                log::warn!("gpui shows no native view here: {error:#}");
                // SAFETY: the child made above, alive and of this thread; nothing uses it.
                unsafe { DestroyWindow(child.as_ptr()) };
                return None;
            }
        };
        Some(Self {
            shown,
            window: child,
            parent,
        })
    }

    /// The element that shows the picture: gpui's handle, drawn as an element.
    pub fn element(&self) -> gpui::NativeView {
        self.shown.clone()
    }

    /// Puts the child at `pixels`, in device pixels from the top-left corner of the client area.
    pub fn place(&self, pixels: PixelRect) {
        let to_i32 = |value: u32| i32::try_from(value).unwrap_or(i32::MAX);
        // SAFETY: the child window is alive (this surface owns it) and belongs to this thread.
        unsafe {
            SetWindowPos(
                self.window.as_ptr(),
                HWND_BOTTOM,
                pixels.x,
                pixels.y,
                to_i32(pixels.width),
                to_i32(pixels.height),
                SWP_NOACTIVATE,
            );
        }
    }

    /// The child window, for the engine. Detach the preview before dropping the surface.
    pub fn native(&self) -> NativeView {
        // SAFETY: an `HWND`, alive for as long as this surface exists: `preview::Shown` detaches
        // the engine before it drops the surface.
        unsafe { NativeView::new(self.window) }
    }

    /// The app window the preview is in, as far as [`Host::seen`] asks.
    pub fn host(&self) -> Host {
        Host(self.parent)
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: the child window is alive and belongs to this thread; nothing draws there any
        // more.
        unsafe { DestroyWindow(self.window.as_ptr()) };
    }
}

/// Whether anyone can see `window`, by the rule the previews pause by ([`Host::seen`]). A window
/// without a handle (gpui's tests) counts as seen.
pub fn window_seen(window: &Window) -> bool {
    hwnd(window).is_none_or(|hwnd| Host(hwnd).seen(false))
}

/// The app window of a preview.
pub struct Host(Hwnd);

impl Host {
    /// Whether anyone can see the window: it is open and not minimised.
    // shortcut: a window wholly behind others still counts as seen; ask DWM for its cloak state or
    // DXGI for occlusion if the preview's cost behind a game shows in the benchmark.
    pub fn seen(&self, _bench: bool) -> bool {
        // SAFETY: questions about a window handle; one that is gone answers false.
        unsafe { IsWindowVisible(self.0) != 0 && IsIconic(self.0) == 0 }
    }
}
