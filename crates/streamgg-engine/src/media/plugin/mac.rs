//! What a plugin's host needs of macOS: an application object without a Dock icon, the plugin's
//! bundle and a window for its view.

use std::cell::Cell;
use std::ffi::{c_int, c_void};
use std::fs::File;
use std::io::stdout;
use std::os::fd::AsFd;
use std::path::Path;
use std::ptr::null_mut;

use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSView, NSWindow,
    NSWindowDelegate, NSWindowSharingType, NSWindowStyleMask,
};
use objc2_core_foundation::{CFBundle, CFRetained, CFString, CFURL, CGPoint, CGRect, CGSize};
use objc2_foundation::{NSNotification, NSObject, NSString};
use vst3::Steinberg::{FIDString, kPlatformTypeNSView};

use super::host::{self, GetFactory};

pub(super) const VIEW_TYPE: FIDString = kPlatformTypeNSView;

// SAFETY: the declaration of `<unistd.h>`.
unsafe extern "C" {
    fn dup2(from: c_int, to: c_int) -> c_int;
}

/// The pipe to the engine, moved off the standard output: what a plugin prints goes where its
/// errors go.
pub(super) fn keep_stdout() -> File {
    let kept = stdout().as_fd().try_clone_to_owned();
    // SAFETY: two descriptors every process has; what was the second is kept above.
    unsafe { dup2(2, 1) };
    File::from(kept.expect("a standard output"))
}

/// Runs `first` and then the event loop, for good.
pub(super) fn run(first: impl FnOnce()) -> ! {
    let main = MainThreadMarker::new().expect("the main thread");
    let application = NSApplication::sharedApplication(main);
    application.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    first();
    application.run();
    std::process::exit(0)
}

/// Has `work` run on the main thread.
pub(super) fn post(work: impl FnOnce() + Send + 'static) {
    DispatchQueue::main().exec_async(work);
}

/// Loads the plugin's bundle and returns its entry point. It stays loaded.
pub(super) fn load(path: &Path) -> Result<GetFactory, String> {
    let url = CFURL::from_directory_path(path).ok_or("its path is not one macOS takes")?;
    let bundle = CFBundle::new(None, Some(&url)).ok_or("it is not a plugin bundle")?;
    // SAFETY: this runs the plugin's own code, which is what the user asked for; no error is
    // asked for, only whether it loaded.
    if !unsafe { bundle.load_executable_and_return_error(null_mut()) } {
        return Err(
            "macOS could not load it: it may be damaged, blocked by Gatekeeper or built \
                    for another processor"
                .into(),
        );
    }
    let symbol = |name: &'static str| {
        bundle.function_pointer_for_name(Some(&CFString::from_static_str(name)))
    };
    let entry = symbol("bundleEntry");
    if entry.is_null() {
        return Err("it is not a VST3 plugin".into());
    }
    // SAFETY: `bundleEntry` of a VST3 bundle takes the bundle and says whether it is ready; the
    // bundle is never released. `GetPluginFactory` is what `factory` takes.
    unsafe {
        let entry: unsafe extern "C" fn(*const c_void) -> bool = std::mem::transmute(entry);
        let factory = host::factory(symbol("GetPluginFactory"));
        if !entry(CFRetained::into_raw(bundle).as_ptr().cast()) {
            return Err("it did not start".into());
        }
        factory.ok_or_else(|| "it is not a VST3 plugin".into())
    }
}

/// The plugin's window, with an empty view the plugin puts its own into.
pub(super) struct Window {
    window: Retained<NSWindow>,
    view: Retained<NSView>,
    delegate: Retained<Delegate>,
}

impl Window {
    pub(super) fn new(title: &str, resizable: bool, hidden_from_capture: bool) -> Option<Self> {
        let main = MainThreadMarker::new()?;
        let mut style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable;
        if resizable {
            style |= NSWindowStyleMask::Resizable;
        }
        let frame = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(400.0, 300.0));
        // SAFETY: a titled window that keeps its backing store and is not released by being
        // closed.
        let window = unsafe {
            let window = NSWindow::initWithContentRect_styleMask_backing_defer(
                main.alloc(),
                frame,
                style,
                NSBackingStoreType::Buffered,
                false,
            );
            window.setReleasedWhenClosed(false);
            window
        };
        window.setTitle(&NSString::from_str(title));
        if hidden_from_capture {
            window.setSharingType(NSWindowSharingType::None);
        }
        let view = NSView::initWithFrame(main.alloc(), frame);
        window.setContentView(Some(&view));
        let delegate = Delegate::new(main);
        window.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        Some(Self {
            window,
            view,
            delegate,
        })
    }

    pub(super) fn parent(&self) -> *mut c_void {
        Retained::as_ptr(&self.view).cast_mut().cast()
    }

    /// A view on macOS counts in points, which are the same on every display.
    pub(super) fn scale(&self) -> f32 {
        1.0
    }

    /// Gives what is inside the window this size; its top left corner stays.
    pub(super) fn resize(&self, width: i32, height: i32) {
        let side = |side: i32| f64::from(side.clamp(1, 16_384));
        let frame = self.window.frame();
        let corner = CGPoint::new(frame.origin.x, frame.origin.y + frame.size.height);
        self.delegate.ivars().set(true);
        self.window
            .setContentSize(CGSize::new(side(width), side(height)));
        self.window.setFrameTopLeftPoint(corner);
        self.delegate.ivars().set(false);
    }

    pub(super) fn show(&self) {
        self.window.center();
        self.focus();
    }

    pub(super) fn focus(&self) {
        if let Some(main) = MainThreadMarker::new() {
            self.window.makeKeyAndOrderFront(None);
            // `activate`, its successor, needs macOS 14 and gives way to the app in front, which
            // is StreamGG: the user just asked it for this window.
            #[allow(deprecated)]
            NSApplication::sharedApplication(main).activateIgnoringOtherApps(true);
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        self.window.setDelegate(None);
        self.window.close();
    }
}

define_class!(
    // SAFETY: `NSObject` has no subclassing requirements, and `Delegate` has no `Drop`.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "StreamGGPluginWindow"]
    // Whether the host itself is changing the window's size.
    #[ivars = Cell<bool>]
    struct Delegate;

    // SAFETY: `NSObject` implements the protocol.
    unsafe impl NSObjectProtocol for Delegate {}

    // SAFETY: the methods have the signatures the protocol declares.
    unsafe impl NSWindowDelegate for Delegate {
        #[unsafe(method(windowShouldClose:))]
        fn should_close(&self, _window: &NSWindow) -> bool {
            // The plugin's view leaves the window first, outside this event.
            post(host::window_closed);
            false
        }

        #[unsafe(method(windowDidResize:))]
        fn did_resize(&self, notification: &NSNotification) {
            let window = notification.object();
            let window = window.and_then(|window| window.downcast::<NSWindow>().ok());
            if let Some(view) = window.and_then(|window| window.contentView())
                && !self.ivars().get()
            {
                let size = view.frame().size;
                host::window_resized(size.width as i32, size.height as i32);
            }
        }
    }
);

impl Delegate {
    fn new(main: MainThreadMarker) -> Retained<Self> {
        let delegate = main.alloc().set_ivars(Cell::new(false));
        // SAFETY: the superclass' initialiser.
        unsafe { msg_send![super(delegate), init] }
    }
}
