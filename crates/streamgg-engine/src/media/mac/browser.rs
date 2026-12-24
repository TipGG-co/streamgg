//! Browser sources (`browser_source`): a web page in an off-screen `WKWebView`, drawn into a
//! texture with `CARenderer` (ADR 0010).
//!
//! WebKit is loaded when the first browser source starts, not with the engine. Each page is a
//! `WKWebView` the size of the source in a borderless window of its own, far off every display,
//! with a transparent background. WebKit's views belong to the main thread, so the pages live
//! there; the render thread holds a [`Browser`], which asks the main queue for a picture once per
//! frame at the source's rate and draws the texture it was drawn into.
//!
//! **The frame path.** WebKit composites a page in the app process: a layer tree whose contents
//! are the surfaces the page's web process painted. `CARenderer` renders that layer tree into a
//! Metal texture on the engine's own command queue, so the picture never leaves the GPU and the
//! compositor's command buffers come after it in the queue's order. It costs the main thread
//! about 0.3 ms a picture on an M1 Pro. (`takeSnapshotWithConfiguration:` would copy every
//! picture through system memory.) `CARenderer` draws bottom row first and over what the texture
//! holds, so each picture goes into a scratch texture that was cleared and is then copied the
//! right way up (`gpu::Upright`).
//!
//! **Throttling.** WebKit stops a page it believes nobody sees: `document.hidden`, no animation
//! frames, timers once a second. The window is ordered in, on every space, and the view's
//! occlusion detection is off, so a page runs at its rate while the app is hidden, covered or
//! behind the lock screen. The render thread's activity keeps App Nap away (`mac.rs`).
//!
//! **Lifetime.** A page is opened when the render thread starts its source and closed when the
//! render thread lets go of it (no picture that is drawn shows the source), unless the source's
//! settings say `shutdown: false`: then the page is kept, hidden, until something shows it again,
//! its settings change or it leaves the collection ([`keep_pages`]). A hidden page keeps its
//! state and its connections, and WebKit throttles it.
//!
//! **Sound.** A page plays through the system's output device, as any web view does. WebKit has
//! no public way to take a page's sound, so `reroute_audio` does not bring it into the mixer
//! (ADR 0010).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::{c_char, c_int, c_void};
use std::panic::AssertUnwindSafe;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use dispatch2::DispatchQueue;
use objc2::exception::catch;
use objc2::rc::{Allocated, Retained, autoreleasepool};
use objc2::runtime::{AnyClass, AnyObject, NSObject, NSObjectProtocol};
use objc2::{AllocAnyThread, DefinedClass, MainThreadMarker, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSBackingStoreType, NSColor, NSView, NSWindow, NSWindowAnimationBehavior,
    NSWindowCollectionBehavior, NSWindowSharingType, NSWindowStyleMask,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{NSDictionary, NSError, NSNumber, NSString, NSURL, NSURLRequest, ns_string};
use objc2_quartz_core::{
    CACurrentMediaTime, CARenderer, kCARendererColorSpace, kCARendererMetalCommandQueue,
};
use serde_json::Value;

use super::super::MediaError;
use super::super::compose::SourceSpec;
use super::gpu::{Frame, Gpu, Upright};
use super::still::{LONGEST_SIDE, srgb};
use crate::{Settings, SourceId};

/// The source type of the scene collection format.
pub(super) const SOURCE: &str = "browser_source";

/// `RTLD_LAZY` of `<dlfcn.h>`.
const LAZY: c_int = 1;
/// `NSURLErrorCancelled`: a load that gave way to another one.
const CANCELLED: isize = -999;
/// `WKUserScriptInjectionTimeAtDocumentEnd`.
const AT_DOCUMENT_END: isize = 1;

// SAFETY: the declaration of `<dlfcn.h>`, in libSystem.
unsafe extern "C" {
    fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
}

/// The classes of WebKit a page uses.
struct WebKit {
    web_view: &'static AnyClass,
    configuration: &'static AnyClass,
    user_script: &'static AnyClass,
}

/// WebKit, loaded on first use; `None` when it cannot be.
fn webkit() -> Option<&'static WebKit> {
    static WEBKIT: OnceLock<Option<WebKit>> = OnceLock::new();
    let load = || {
        let framework = c"/System/Library/Frameworks/WebKit.framework/WebKit";
        // SAFETY: a path that is a C string; loading a system framework runs no code of ours.
        if unsafe { dlopen(framework.as_ptr(), LAZY) }.is_null() {
            return None;
        }
        Some(WebKit {
            web_view: AnyClass::get(c"WKWebView")?,
            configuration: AnyClass::get(c"WKWebViewConfiguration")?,
            user_script: AnyClass::get(c"WKUserScript")?,
        })
    };
    WEBKIT.get_or_init(load).as_ref()
}

/// What a page is made of, from the source's settings in the scene collection format. The
/// address is the one `Engine::browser_url` gives, which `media.rs` put under `url`.
struct PageSpec {
    url: String,
    /// CSS pixels, which are the picture's pixels.
    size: (u32, u32),
    fps: u32,
    css: String,
}

impl PageSpec {
    fn new(settings: &Settings) -> Self {
        let text = |key| {
            settings
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or_default()
        };
        let number = |key, default| settings.get(key).and_then(Value::as_u64).unwrap_or(default);
        let side = |key, default| number(key, default).clamp(1, LONGEST_SIDE as u64) as u32;
        Self {
            url: text("url").trim().to_owned(),
            size: (side("width", 800), side("height", 600)),
            fps: number("fps", 30).clamp(1, 60) as u32,
            css: text("css").to_owned(),
        }
    }
}

/// What a running source and its page share.
#[derive(Default)]
struct Shared {
    /// Pictures drawn into the frame so far.
    drawn: AtomicU64,
    /// A picture was asked for and is not drawn yet.
    asked: AtomicBool,
    /// The page cannot be shown: it did not load, or its web process ended.
    failed: AtomicBool,
}

/// The tickets of the pages of running sources; 0 is none.
static TICKETS: AtomicU64 = AtomicU64::new(1);

/// A running browser source, the render thread's side. `Send`; dropping it lets go of the page.
pub(crate) struct Browser {
    /// The page's key on the main thread. 0 for a source with no address, which has no page and
    /// shows nothing: a TipGG widget before TipGG gave its address.
    ticket: u64,
    shared: Arc<Shared>,
    /// Where the page's pictures arrive; `None` without a page.
    frame: Option<Frame>,
    /// Time between two pictures, and when the next one is due.
    interval: Duration,
    due: Instant,
}

impl Browser {
    /// Starts the source's page, on the main queue; never waits for it. The page draws at the
    /// source's frame rate, no faster than the canvas' `fps`.
    pub(super) fn start(gpu: &Gpu, spec: &SourceSpec, fps: u32) -> Result<Self, MediaError> {
        let page = PageSpec::new(&spec.settings);
        let interval = Duration::from_secs(1) / page.fps.min(fps).max(1);
        let shared = Arc::new(Shared::default());
        let mut browser = Self {
            ticket: 0,
            shared: Arc::clone(&shared),
            frame: None,
            interval,
            due: Instant::now(),
        };
        if page.url.is_empty() {
            return Ok(browser);
        }
        let upright = gpu.upright(page.size)?;
        browser.frame = Some(upright.frame.clone());
        browser.ticket = TICKETS.fetch_add(1, Ordering::Relaxed);
        let (ticket, source, settings) = (browser.ticket, spec.id, spec.settings.clone());
        DispatchQueue::main().exec_async(move || {
            open(ticket, source, settings, &page, upright, shared);
        });
        Ok(browser)
    }

    /// Asks the main queue for the next picture when it is due and the one before is drawn.
    /// Never waits.
    pub(super) fn advance(&mut self) {
        let now = Instant::now();
        // A quarter of a picture early is on time: the canvas' frames do not fall on the page's.
        if self.ticket == 0 || now + self.interval / 4 < self.due {
            return;
        }
        if self.shared.asked.swap(true, Ordering::AcqRel) {
            return;
        }
        self.due += self.interval;
        if self.due < now {
            // Behind, because the main thread was busy: from now on, not making up for it.
            self.due = now + self.interval;
        }
        let ticket = self.ticket;
        DispatchQueue::main().exec_async(move || draw(ticket));
    }

    /// The page's picture, once the first one is drawn.
    pub(super) fn frame(&self) -> Option<&Frame> {
        let drawn = self.shared.drawn.load(Ordering::Acquire) > 0;
        self.frame.as_ref().filter(|_| drawn)
    }

    /// Whether the page cannot be shown; the render thread then opens a new one in a while.
    pub(super) fn ended(&self) -> bool {
        self.shared.failed.load(Ordering::Acquire)
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        if self.ticket != 0 {
            let ticket = self.ticket;
            DispatchQueue::main().exec_async(move || close(ticket));
        }
    }
}

/// The browser sources whose page stays, hidden, while nothing shows them: the ones whose
/// settings say `shutdown: false`. A page kept for any other source is closed. From any thread;
/// the engine calls it whenever the collection changes, and with none when the backend stops.
pub(crate) fn keep_pages(sources: Vec<SourceId>) {
    DispatchQueue::main().exec_async(move || {
        let closed = PAGES.with_borrow_mut(|pages| {
            pages.keep = sources.into_iter().collect();
            let keep = &pages.keep;
            let gone: Vec<SourceId> = pages
                .kept
                .keys()
                .filter(|source| !keep.contains(source))
                .copied()
                .collect();
            let closed: Vec<Page> = gone.iter().filter_map(|id| pages.kept.remove(id)).collect();
            closed
        });
        // Outside the borrow: closing a page calls into AppKit and WebKit.
        drop(closed);
    });
}

/// WebKit keeps a page's data in the app's own website data store; there is no folder to choose.
pub(crate) fn set_browser_data_dir(_dir: std::path::PathBuf) {}

/// Every page, on the main thread.
#[derive(Default)]
struct Pages {
    /// The pages of running sources, by ticket.
    shown: HashMap<u64, Page>,
    /// Hidden pages that nothing shows, kept for when something does again.
    kept: HashMap<SourceId, Page>,
    /// The sources whose pages are kept; see [`keep_pages`].
    keep: HashSet<SourceId>,
}

thread_local! {
    /// Only the main thread has pages: WebKit's views are used there.
    static PAGES: RefCell<Pages> = RefCell::new(Pages::default());
}

/// Opens the page of a source that started, or shows the page kept for it when that was made
/// from the same settings. On the main queue.
fn open(
    ticket: u64,
    source: SourceId,
    settings: Settings,
    spec: &PageSpec,
    upright: Upright,
    shared: Arc<Shared>,
) {
    let Some(main) = MainThreadMarker::new() else {
        return;
    };
    let kept = PAGES.with_borrow_mut(|pages| pages.kept.remove(&source));
    let page = match kept {
        Some(mut page) if page.settings == settings => {
            page.adopt(upright, Arc::clone(&shared));
            Ok(page)
        }
        _ => autoreleasepool(|_| Page::open(main, source, settings, spec, upright, &shared)),
    };
    match page {
        Ok(page) => {
            let old = PAGES.with_borrow_mut(|pages| pages.shown.insert(ticket, page));
            drop(old);
        }
        Err(reason) => {
            say(source, &reason);
            shared.failed.store(true, Ordering::Release);
        }
    }
}

/// Draws a picture of the page of `ticket`. On the main queue.
fn draw(ticket: u64) {
    PAGES.with_borrow(|pages| {
        if let Some(page) = pages.shown.get(&ticket) {
            page.draw();
        }
    });
}

/// Closes the page of a source the render thread let go of, or hides and keeps it. On the main
/// queue.
fn close(ticket: u64) {
    let closed = PAGES.with_borrow_mut(|pages| {
        let page = pages.shown.remove(&ticket)?;
        let failed = page.failed.load(Ordering::Acquire);
        if failed || !pages.keep.contains(&page.source) {
            return Some(page);
        }
        page.window.orderOut(None);
        pages.kept.insert(page.source, page)
    });
    // Outside the borrow: closing a page calls into AppKit and WebKit.
    drop(closed);
}

/// Says why a page cannot be shown, once: the render thread tries again every two seconds.
fn say(source: SourceId, reason: &str) {
    static SAID: Mutex<String> = Mutex::new(String::new());
    let line = format!("browser source {}: {reason}", source.0);
    let mut said = SAID.lock().unwrap_or_else(PoisonError::into_inner);
    if *said != line {
        log::warn!("{line}");
        *said = line;
    }
}

/// A web page in a window of its own. Main thread only.
struct Page {
    source: SourceId,
    /// The source's settings the page was made from.
    settings: Settings,
    window: Retained<NSWindow>,
    /// The `WKWebView`.
    view: Retained<NSView>,
    _navigation: Retained<Navigation>,
    renderer: Retained<CARenderer>,
    bounds: CGRect,
    upright: Upright,
    shared: Arc<Shared>,
    /// What the navigation delegate sets when the page cannot be shown.
    failed: Arc<AtomicBool>,
}

impl Page {
    fn open(
        main: MainThreadMarker,
        source: SourceId,
        settings: Settings,
        spec: &PageSpec,
        upright: Upright,
        shared: &Arc<Shared>,
    ) -> Result<Self, String> {
        let webkit = webkit().ok_or("WebKit could not be loaded")?;
        let url = NSURL::URLWithString(&NSString::from_str(&spec.url))
            .filter(|url| url.scheme().is_some())
            .ok_or("its address is not one WebKit can load")?;
        let size = CGSize::new(f64::from(spec.size.0), f64::from(spec.size.1));
        let bounds = CGRect::new(CGPoint::new(0.0, 0.0), size);

        // The shell's application object; a process without one (a test) gets one here.
        let _ = NSApplication::sharedApplication(main);
        // Far off every display, so that nobody sees it and no click lands on it.
        let frame = CGRect::new(CGPoint::new(-30_000.0, -30_000.0), size);
        let style = NSWindowStyleMask::Borderless;
        // SAFETY: a borderless window that keeps its backing store; `drop` closes it, and it is
        // not released by being closed.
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
        window.setOpaque(false);
        window.setBackgroundColor(Some(&NSColor::clearColor()));
        window.setHasShadow(false);
        window.setIgnoresMouseEvents(true);
        window.setExcludedFromWindowsMenu(true);
        window.setAnimationBehavior(NSWindowAnimationBehavior::None);
        // Kept out of display and window captures, this app's own included.
        window.setSharingType(NSWindowSharingType::None);
        // On every space: WebKit counts a page in a window on another space as hidden.
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::IgnoresCycle,
        );

        let failed = Arc::new(AtomicBool::new(false));
        let navigation = Navigation::new(Watched {
            source,
            failed: Arc::clone(&failed),
        });
        // SAFETY: WebKit's classes and methods with the types of its headers, on the main
        // thread: a configuration, a user script, a web view (an `NSView`), its delegate (kept
        // alive by the page, as the view holds it weakly) and its first load.
        let view = unsafe {
            let configuration: Retained<AnyObject> = msg_send![webkit.configuration, new];
            // Alerts play their sound without anyone clicking first.
            let _: () =
                msg_send![&configuration, setMediaTypesRequiringUserActionForPlayback: 0_usize];
            if !spec.css.is_empty() {
                // The source's own style sheet, added once the document is there, as OBS does.
                let script = format!(
                    "(function(){{var s=document.createElement('style');s.textContent={};\
                     (document.head||document.documentElement).appendChild(s);}})();",
                    Value::from(spec.css.as_str())
                );
                let user_script: Allocated<AnyObject> = msg_send![webkit.user_script, alloc];
                let user_script: Retained<AnyObject> = msg_send![
                    user_script,
                    initWithSource: &*NSString::from_str(&script),
                    injectionTime: AT_DOCUMENT_END,
                    forMainFrameOnly: true
                ];
                let scripts: Retained<AnyObject> = msg_send![&configuration, userContentController];
                let _: () = msg_send![&scripts, addUserScript: &*user_script];
            }
            let view: Allocated<NSView> = msg_send![webkit.web_view, alloc];
            let view: Retained<NSView> =
                msg_send![view, initWithFrame: bounds, configuration: &*configuration];
            // A transparent page: WebKit's `drawsBackground`, as the shell's own WebView. A
            // WebKit without the key raises, and the page stays opaque.
            let no = NSNumber::new_bool(false);
            let clear = || {
                let _: () = msg_send![&view, setValue: &*no, forKey: ns_string!("drawsBackground")];
            };
            if catch(AssertUnwindSafe(clear)).is_err() {
                say(
                    source,
                    "WebKit has no transparent background; the page is opaque",
                );
            }
            // WebKit stops painting a page whose window it believes covered, and the window
            // is off every display.
            if view.respondsToSelector(sel!(_setWindowOcclusionDetectionEnabled:)) {
                let _: () = msg_send![&view, _setWindowOcclusionDetectionEnabled: false];
            }
            // One pixel per CSS pixel, as the source's size counts them: a Retina display
            // would have the web process paint four times the pixels.
            if view.respondsToSelector(sel!(_setOverrideDeviceScaleFactor:)) {
                let _: () = msg_send![&view, _setOverrideDeviceScaleFactor: 1.0_f64];
            }
            let _: () = msg_send![&view, setNavigationDelegate: &*navigation];
            if url.isFileURL() {
                let folder = url.URLByDeletingLastPathComponent();
                let _: Option<Retained<AnyObject>> = msg_send![
                    &view,
                    loadFileURL: &*url,
                    allowingReadAccessToURL: folder.as_deref()
                ];
            } else {
                let request = NSURLRequest::requestWithURL(&url);
                let _: Option<Retained<AnyObject>> = msg_send![&view, loadRequest: &*request];
            }
            view
        };
        window.setContentView(Some(&view));
        window.orderFrontRegardless();

        let colors = srgb().ok_or("no sRGB colour space")?;
        // SAFETY: two constants of Core Animation.
        let keys = unsafe { [kCARendererMetalCommandQueue, kCARendererColorSpace] };
        let values: [&AnyObject; 2] = [upright.queue.as_ref(), (*colors).as_ref()];
        let options = NSDictionary::from_slices(&keys, &values);
        // SAFETY: a texture that lives as long as the page (in `upright`), and options of the
        // types Core Animation documents for these keys, in a dictionary with any key type.
        let renderer = unsafe {
            let options = Retained::cast_unchecked::<NSDictionary>(options);
            CARenderer::rendererWithMTLTexture_options(&upright.scratch.texture.0, Some(&options))
        };
        renderer.setBounds(bounds);
        Ok(Self {
            source,
            settings,
            window,
            view,
            _navigation: navigation,
            renderer,
            bounds,
            upright,
            shared: Arc::clone(shared),
            failed,
        })
    }

    /// Draws into the textures of a source that starts again, and shows the page.
    fn adopt(&mut self, upright: Upright, shared: Arc<Shared>) {
        // SAFETY: a texture that lives as long as the page, in `upright`.
        unsafe { self.renderer.setDestination(&upright.scratch.texture.0) };
        self.upright = upright;
        self.shared = shared;
        self.window.orderFrontRegardless();
    }

    /// Draws the page as it is now into the frame.
    fn draw(&self) {
        if self.failed.load(Ordering::Acquire) {
            self.shared.failed.store(true, Ordering::Release);
        }
        autoreleasepool(|_| {
            // The view's layer, taken out of the window's layer tree (a layer is in one tree),
            // which AppKit has laid out by the first picture. Should AppKit take it back while
            // laying the window out again, it is taken again here.
            if self.renderer.layer().is_none() {
                self.renderer.setLayer(self.view.layer().as_deref());
            }
            self.upright.clear();
            // SAFETY: no time stamp, which the method allows.
            unsafe {
                let now = CACurrentMediaTime();
                self.renderer
                    .beginFrameAtTime_timeStamp(now, ptr::null_mut());
            }
            // The whole page: what WebKit changed reaches the layers as new surface contents,
            // and the scratch texture starts empty.
            self.renderer.addUpdateRect(self.bounds);
            self.renderer.render();
            self.renderer.endFrame();
            self.upright.finish();
        });
        self.shared.drawn.fetch_add(1, Ordering::Release);
        self.shared.asked.store(false, Ordering::Release);
    }
}

impl Drop for Page {
    fn drop(&mut self) {
        autoreleasepool(|_| {
            self.renderer.setLayer(None);
            // SAFETY: WebKit's own methods on its view, on the main thread.
            unsafe {
                let _: () = msg_send![&self.view, stopLoading];
                let none: Option<&AnyObject> = None;
                let _: () = msg_send![&self.view, setNavigationDelegate: none];
            }
            self.window.setContentView(None);
            self.window.close();
        });
    }
}

/// What a page's navigation delegate reports to.
struct Watched {
    source: SourceId,
    failed: Arc<AtomicBool>,
}

define_class!(
    // SAFETY: `NSObject` has no subclassing requirements, and `Navigation` has no `Drop`.
    #[unsafe(super(NSObject))]
    #[name = "StreamGGBrowserNavigation"]
    #[ivars = Watched]
    struct Navigation;

    // SAFETY: `NSObject` implements the protocol.
    unsafe impl NSObjectProtocol for Navigation {}

    /// `WKNavigationDelegate`, whose methods are all optional.
    impl Navigation {
        // SAFETY: the signature the protocol declares for this selector.
        #[unsafe(method(webView:didFailProvisionalNavigation:withError:))]
        fn failed_to_start(
            &self,
            _view: &AnyObject,
            _navigation: Option<&AnyObject>,
            error: &NSError,
        ) {
            self.failed(error);
        }

        // SAFETY: as above.
        #[unsafe(method(webView:didFailNavigation:withError:))]
        fn failed_to_load(
            &self,
            _view: &AnyObject,
            _navigation: Option<&AnyObject>,
            error: &NSError,
        ) {
            self.failed(error);
        }

        // SAFETY: as above.
        #[unsafe(method(webViewWebContentProcessDidTerminate:))]
        fn terminated(&self, _view: &AnyObject) {
            self.fail("its web process ended");
        }
    }
);

impl Navigation {
    fn new(watched: Watched) -> Retained<Self> {
        let this = Self::alloc().set_ivars(watched);
        // SAFETY: `NSObject`'s initialiser, on an object whose instance variables are set.
        unsafe { msg_send![super(this), init] }
    }

    fn failed(&self, error: &NSError) {
        if error.code() != CANCELLED {
            self.fail(&error.localizedDescription().to_string());
        }
    }

    fn fail(&self, reason: &str) {
        let watched = self.ivars();
        say(
            watched.source,
            &format!("the page cannot be shown: {reason}"),
        );
        watched.failed.store(true, Ordering::Release);
    }
}
