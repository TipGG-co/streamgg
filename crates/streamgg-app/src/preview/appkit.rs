//! The AppKit side of the native preview, and with `win32.rs` the only module of the preview with
//! `unsafe`.
//!
//! It makes the empty `NSView` the engine draws a preview into and hands it to gpui as a
//! [`gpui::NativeView`]: gpui puts it beneath its own view in the window's content view, places
//! it in points over its element's box every frame (clipped to the element's content mask), cuts
//! the box out of its Metal layer so the view shows there, and hides it in a frame that does not
//! draw it. The engine takes the view and knows no window (`streamgg_engine::NativeView`); it
//! hosts its `CAMetalLayer` in it.
//!
//! It also keeps a window out of screen captures (`set_hidden_from_capture`).
//!
//! Everything here belongs to the main thread, which is gpui's UI thread on macOS.

use std::ffi::c_void;
use std::ptr::NonNull;

use gpui::{App, Window};
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::{NSView, NSWindow, NSWindowOcclusionState, NSWindowSharingType};
use objc2_foundation::NSRect;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use streamgg_engine::{NativeView, PixelRect};

use crate::theme::Palette;

/// The empty view of one preview, in gpui's window while this lives.
pub struct Surface {
    /// gpui's handle on the view. Declared first, so it lets go of the view (which takes it out of
    /// the window) before `view` is released.
    shown: gpui::NativeView,
    view: Retained<NSView>,
}

impl Surface {
    /// Adds an empty view to `window`. `None` off the main thread (gpui's tests) or when gpui
    /// cannot show native views.
    pub fn new(window: &mut Window, cx: &mut App) -> Option<Self> {
        let main = MainThreadMarker::new()?;
        let view = NSView::initWithFrame(main.alloc(), NSRect::ZERO);
        let pointer = NonNull::from(&*view).cast::<c_void>();
        // SAFETY: a live `NSView` made just now on the main thread, in no view hierarchy. gpui
        // retains it and alone decides its frame, whether it is hidden and its order; nothing here
        // touches those, and the engine only sets its layer.
        let shown = unsafe { gpui::NativeView::new(pointer, window, cx) }
            .inspect_err(|error| log::warn!("gpui shows no native view here: {error:#}"))
            .ok()?;
        // Where the view lags a frame behind its element while it moves, the window shows this.
        shown.set_background(Palette::global(cx).ground, cx);
        Some(Self { shown, view })
    }

    /// The element that shows the view: gpui's handle, drawn as an element.
    pub fn element(&self) -> gpui::NativeView {
        self.shown.clone()
    }

    /// Nothing to do: gpui places the view over its element every frame.
    pub fn place(&self, _pixels: PixelRect) {}

    /// The view, for the engine to draw into. Detach the preview before dropping the surface.
    pub fn native(&self) -> NativeView {
        let view = NonNull::from(&*self.view).cast::<c_void>();
        // SAFETY: an `NSView`, alive for as long as this surface exists: `preview::Shown` detaches
        // the engine before it drops the surface.
        unsafe { NativeView::new(view) }
    }

    /// The window the preview is in, as far as [`Host::seen`] asks.
    pub fn host(&self) -> Host {
        Host(self.view.clone())
    }
}

/// Whether anyone can see `window`, by the rule the previews pause by ([`Host::seen`]). A window
/// without an AppKit handle (gpui's tests) counts as seen.
pub fn window_seen(window: &Window) -> bool {
    ns_window(window)
        .and_then(|window| window.contentView())
        .is_none_or(|view| Host(view).seen(false))
}

/// The view of a preview, asked about the window it is in.
pub struct Host(Retained<NSView>);

impl Host {
    /// Whether anyone can see the window: it is open, not minimised and, unless `bench`, on a
    /// screen someone can see (not on another Space, wholly behind other windows, or behind a
    /// locked or sleeping screen). A view in no window is not seen.
    pub fn seen(&self, bench: bool) -> bool {
        self.0.window().is_some_and(|window| {
            let open = window.isVisible() && !window.isMiniaturized();
            let on_screen = window
                .occlusionState()
                .contains(NSWindowOcclusionState::Visible);
            open && (on_screen || bench)
        })
    }
}

/// The `NSWindow` of a gpui window, through the `NSView` gpui hands out. `None` when gpui has no
/// AppKit handle for it (its tests) or the view is in no window.
fn ns_window(window: &Window) -> Option<Retained<NSWindow>> {
    let RawWindowHandle::AppKit(handle) = HasWindowHandle::window_handle(window).ok()?.as_raw()
    else {
        return None;
    };
    // SAFETY: gpui's own `NSView` of an open window, and `Window` lives on the main thread only.
    let view = unsafe { handle.ns_view.cast::<NSView>().as_ref() };
    view.window()
}

/// Moves `window`'s bottom-left corner to the point it is given, from the bottom left of the main
/// screen. AppKit tells gpui at once, so call it while gpui holds no borrow of the app.
pub fn window_mover(window: &Window) -> impl Fn(gpui::Point<gpui::Pixels>) + use<> {
    let ns_window = ns_window(window);
    move |origin| {
        if let Some(ns_window) = &ns_window {
            ns_window.setFrameOrigin(objc2_foundation::NSPoint::new(
                f64::from(f32::from(origin.x)),
                f64::from(f32::from(origin.y)),
            ));
        }
    }
}

/// Stops sharing `window` with screen captures (`NSWindowSharingNone`), or shares it again.
pub fn set_hidden_from_capture(window: &Window, hidden: bool) {
    let Some(ns_window) = ns_window(window) else {
        log::warn!("a window is still captured as before: it has no NSWindow");
        return;
    };
    ns_window.setSharingType(if hidden {
        NSWindowSharingType::None
    } else {
        NSWindowSharingType::ReadOnly
    });
}
