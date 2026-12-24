//! The OS's "reduce motion" setting (macOS: Accessibility › Display › Reduce motion; Windows:
//! Accessibility › Visual effects › Animation effects off).
//!
//! It goes on gpui's own app-wide switch, `App::set_reduce_motion`, which `App::reduce_motion`
//! reads: gpui's animations (`with_animation`, animated images) and gpui-component's (spinners,
//! dialogs, sheets, popovers, switches) already show their end state when it is set, and the app's
//! own motion asks it too (the Mixer's meters). The setting is read at start-up and again each time
//! the OS says it changed.

use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui::App;

/// Follows the OS setting from now on. Call it once, on the main thread, as the app starts.
pub fn init(cx: &mut App) {
    let follow = |cx: &mut App| {
        let reduce = os::reduce_motion();
        if reduce != cx.reduce_motion() {
            log::info!(
                "the OS's reduce motion setting is {}",
                if reduce { "on" } else { "off" }
            );
        }
        cx.set_reduce_motion(reduce);
    };
    follow(cx);
    let (changed, mut changes) = mpsc::unbounded();
    os::on_change(changed);
    cx.spawn(async move |cx| {
        while changes.next().await.is_some() {
            cx.update(follow);
        }
    })
    .detach();
}

#[cfg(target_os = "macos")]
mod os {
    use futures::channel::mpsc::UnboundedSender;
    use objc2::rc::Retained;
    use objc2::runtime::NSObject;
    use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send, sel};
    use objc2_app_kit::{NSWorkspace, NSWorkspaceAccessibilityDisplayOptionsDidChangeNotification};
    use objc2_foundation::NSNotification;

    pub fn reduce_motion() -> bool {
        NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
    }

    define_class!(
        // SAFETY: `NSObject` has no requirements for subclasses, and this class implements no
        // `Drop` (its ivar, the sender, is dropped by objc2 as the object goes).
        #[unsafe(super(NSObject))]
        #[name = "StreamGGReduceMotionObserver"]
        #[ivars = UnboundedSender<()>]
        struct Observer;

        impl Observer {
            // SAFETY: the signature of a notification observer's selector: one `NSNotification`
            // argument, no return value.
            #[unsafe(method(displayOptionsChanged:))]
            fn display_options_changed(&self, _notification: &NSNotification) {
                let _ = self.ivars().unbounded_send(());
            }
        }
    );

    /// Sends on `changed` each time the accessibility display options change.
    pub fn on_change(changed: UnboundedSender<()>) {
        let observer = Observer::alloc().set_ivars(changed);
        // SAFETY: `NSObject`'s designated initialiser, on an object allocated just above.
        let observer: Retained<Observer> = unsafe { msg_send![super(observer), init] };
        let center = NSWorkspace::sharedWorkspace().notificationCenter();
        // SAFETY: AppKit's own constant, read after the app started; the observer has the method
        // the selector names, with the signature notifications are sent to; any sender counts.
        unsafe {
            center.addObserver_selector_name_object(
                &observer,
                sel!(displayOptionsChanged:),
                Some(NSWorkspaceAccessibilityDisplayOptionsDidChangeNotification),
                None,
            );
        }
        // The centre holds its observers weakly; this one is wanted for as long as the app runs.
        std::mem::forget(observer);
    }
}

#[cfg(windows)]
mod os {
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::OnceLock;

    use futures::channel::mpsc::UnboundedSender;

    type Hwnd = *mut c_void;
    type WndProc = unsafe extern "system" fn(Hwnd, u32, usize, isize) -> isize;

    /// `WNDCLASSW`.
    #[repr(C)]
    struct WndClass {
        style: u32,
        wnd_proc: Option<WndProc>,
        cls_extra: i32,
        wnd_extra: i32,
        instance: *mut c_void,
        icon: *mut c_void,
        cursor: *mut c_void,
        background: *mut c_void,
        menu_name: *const u16,
        class_name: *const u16,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn SystemParametersInfoW(action: u32, param: u32, value: *mut c_void, ini: u32) -> i32;
        fn RegisterClassW(class: *const WndClass) -> u16;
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
        fn DefWindowProcW(window: Hwnd, message: u32, wparam: usize, lparam: isize) -> isize;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    }

    const SPI_GETCLIENTAREAANIMATION: u32 = 0x1042;
    const WM_SETTINGCHANGE: u32 = 0x001A;
    const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;

    static CHANGED: OnceLock<UnboundedSender<()>> = OnceLock::new();

    pub fn reduce_motion() -> bool {
        let mut animate: i32 = 1;
        // SAFETY: SPI_GETCLIENTAREAANIMATION writes one BOOL to the pointer, which points at one.
        let read = unsafe {
            SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, (&raw mut animate).cast(), 0)
        };
        read != 0 && animate == 0
    }

    /// The window procedure of the watcher window: any setting change is passed on (the setting is
    /// read again, which costs nothing when another one changed; the change does not always name
    /// SPI_SETCLIENTAREAANIMATION in `wparam`).
    unsafe extern "system" fn watch(
        window: Hwnd,
        message: u32,
        wparam: usize,
        lparam: isize,
    ) -> isize {
        if message == WM_SETTINGCHANGE
            && let Some(changed) = CHANGED.get()
        {
            let _ = changed.unbounded_send(());
        }
        // SAFETY: the arguments Windows called this window procedure with.
        unsafe { DefWindowProcW(window, message, wparam, lparam) }
    }

    /// Sends on `changed` each time a system setting changes. Windows broadcasts
    /// `WM_SETTINGCHANGE` to top-level windows only (not to message-only ones) and gpui keeps it to
    /// itself, so a hidden top-level window of this thread, the UI thread, receives it.
    pub fn on_change(changed: UnboundedSender<()>) {
        if CHANGED.set(changed).is_err() {
            return;
        }
        let class: Vec<u16> = "StreamGGSettingsWatcher\0".encode_utf16().collect();
        // SAFETY: a null name asks for this executable's own module handle.
        let instance = unsafe { GetModuleHandleW(ptr::null()) };
        let description = WndClass {
            style: 0,
            wnd_proc: Some(watch),
            cls_extra: 0,
            wnd_extra: 0,
            instance,
            icon: ptr::null_mut(),
            cursor: ptr::null_mut(),
            background: ptr::null_mut(),
            menu_name: ptr::null(),
            class_name: class.as_ptr(),
        };
        // SAFETY: the description and the class name it points at live through the call, which
        // copies them.
        if unsafe { RegisterClassW(&description) } == 0 {
            log::warn!("a change of the reduce motion setting is seen only after a restart");
            return;
        }
        // SAFETY: the class registered above; no parent, menu or creation data; the window
        // belongs to this thread, whose message loop (gpui's) dispatches its messages. It is
        // never shown and lives as long as the app.
        let window = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                class.as_ptr(),
                ptr::null(),
                0,
                0,
                0,
                0,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                instance,
                ptr::null_mut(),
            )
        };
        if window.is_null() {
            log::warn!("a change of the reduce motion setting is seen only after a restart");
        }
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod os {
    use futures::channel::mpsc::UnboundedSender;

    pub fn reduce_motion() -> bool {
        false
    }

    pub fn on_change(_changed: UnboundedSender<()>) {}
}
