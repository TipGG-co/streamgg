//! Browser sources (`browser_source`): a web page in an off-screen WebView2, captured with Windows
//! Graphics Capture (ADR 0010).
//!
//! Nothing of WebView2 exists until the first browser source starts. The pages live on a thread
//! of their own, made then: WebView2 and Windows.UI.Composition want a single-threaded apartment
//! with a message loop and a dispatcher queue, which `CreateDispatcherQueueController` makes. One
//! WebView2 environment, with a user data folder apart from the app UI's, runs every page; it is
//! let go of when the last page closes, and its browser processes end.
//!
//! **The frame path.** Each page is a WebView2 composition controller: WebView2 draws the page into
//! a Windows.UI.Composition visual of ours instead of a window of its own, and Windows Graphics
//! Capture captures that visual (`GraphicsCaptureItem::CreateFromVisual`) into textures of the
//! engine's device, as it captures displays and windows (`screen`). The picture never leaves the
//! GPU, keeps its alpha, is the right way up, and arrives only when the page changed. The visual
//! is in no window, and the window WebView2 wants as the page's parent is never shown.
//! Something outside the app can still hide or minimise the window WebView2's browser process
//! presents pages through, which freezes them; every 5 s a shown page's is put back ([`revive`]).
//!
//! **Size.** Bounds in raw pixels at a rasterization scale of 1, whatever the display's DPI: one
//! CSS pixel is one picture pixel.
//!
//! **Lifetime.** As on macOS: a page opens when the render thread starts its source and closes
//! when the render thread lets go of it, unless the source's settings say `shutdown: false`; then
//! the page is kept, hidden (`IsVisible` off, so Chromium throttles it), until something shows it
//! again, its settings change or it leaves the collection ([`keep_pages`]).
//!
//! **Sound.** A page plays through the system's output device. WebView2 has no way to take one
//! page's sound, so `reroute_audio` does not bring it into the mixer (ADR 0010).

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use serde_json::Value;
use webview2_com::Microsoft::Web::WebView2::Win32::{
    COREWEBVIEW2_BOUNDS_MODE_USE_RAW_PIXELS, COREWEBVIEW2_COLOR, COREWEBVIEW2_PROCESS_FAILED_KIND,
    COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED,
    COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE, COREWEBVIEW2_WEB_ERROR_STATUS,
    COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED, CreateCoreWebView2EnvironmentWithOptions,
    ICoreWebView2AddScriptToExecuteOnDocumentCreatedCompletedHandler,
    ICoreWebView2CompositionController, ICoreWebView2Controller, ICoreWebView2Controller2,
    ICoreWebView2Controller3, ICoreWebView2Environment, ICoreWebView2Environment3,
    ICoreWebView2EnvironmentOptions,
};
use webview2_com::{
    CoreWebView2EnvironmentOptions, CreateCoreWebView2CompositionControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, NavigationCompletedEventHandler,
    NewWindowRequestedEventHandler, ProcessFailedEventHandler,
};
use windows::Graphics::Capture::GraphicsCaptureItem;
use windows::System::{DispatcherQueueController, DispatcherQueueHandler};
use windows::UI::Composition::{Compositor, ContainerVisual};
use windows::Win32::Foundation::{E_POINTER, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::System::WinRT::{
    CreateDispatcherQueueController, DQTAT_COM_STA, DQTYPE_THREAD_DEDICATED, DispatcherQueueOptions,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, EnumChildWindows, EnumWindows, GWL_STYLE, GetClassNameW,
    GetWindowLongW, GetWindowThreadProcessId, SW_SHOWNOACTIVATE, ShowWindow, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_MINIMIZE, WS_POPUP, WS_VISIBLE,
};
use windows::core::{BOOL, HSTRING, IUnknown, Interface, PCWSTR, w};

use super::capture::Frame;
use super::screen::{self, Screen};
use crate::media::MediaError;
use crate::media::compose::SourceSpec;
use crate::{Settings, SourceId};

/// The source type of the scene collection format.
pub(super) const SOURCE: &str = "browser_source";

/// The longest side of a page, as on macOS.
const LONGEST_SIDE: u64 = 4096;

/// Chromium's switch that lets a page play sound without a click first, for alerts (macOS: no
/// media type requires a user action).
const ARGUMENTS: &str = "--autoplay-policy=no-user-gesture-required";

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
        let side = |key, default| number(key, default).clamp(1, LONGEST_SIDE) as u32;
        Self {
            url: text("url").trim().to_owned(),
            size: (side("width", 800), side("height", 600)),
            fps: number("fps", 30).clamp(1, 60) as u32,
            css: text("css").to_owned(),
        }
    }
}

/// WebView2's user data folder for browser sources; see [`set_browser_data_dir`].
static DATA_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

/// The browser sources whose page is kept while nothing shows it; see [`keep_pages`].
static KEEP: Mutex<Vec<SourceId>> = Mutex::new(Vec::new());

/// The thread the pages live on, made when the first browser source starts.
static PAGE_THREAD: OnceLock<Result<DispatcherQueueController, String>> = OnceLock::new();

/// Where WebView2 keeps the pages' data (cookies, storage, cache): a folder apart from the app
/// UI's. From any thread; the engine calls it when the backend starts.
pub(crate) fn set_browser_data_dir(dir: PathBuf) {
    *DATA_DIR.lock().unwrap_or_else(PoisonError::into_inner) = Some(dir);
}

/// The browser sources whose page stays, hidden, while nothing shows them: the ones whose
/// settings say `shutdown: false`. A page kept for any other source is closed. From any thread;
/// the engine calls it whenever the collection changes, and with none when the backend stops.
pub(crate) fn keep_pages(sources: Vec<SourceId>) {
    *KEEP.lock().unwrap_or_else(PoisonError::into_inner) = sources;
    // Without the pages' thread there is no page, and nothing is started for none.
    if PAGE_THREAD.get().is_some() {
        let _ = on_page_thread(prune);
    }
}

fn kept(source: SourceId) -> bool {
    KEEP.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains(&source)
}

/// Runs `task` on the pages' thread, which is made on first use.
fn on_page_thread(task: impl FnOnce() + Send + 'static) -> Result<(), MediaError> {
    let thread = PAGE_THREAD.get_or_init(|| {
        let options = DispatcherQueueOptions {
            dwSize: size_of::<DispatcherQueueOptions>() as u32,
            threadType: DQTYPE_THREAD_DEDICATED,
            apartmentType: DQTAT_COM_STA,
        };
        // SAFETY: options of the size given. The thread lives as long as the process.
        unsafe { CreateDispatcherQueueController(options) }.map_err(|error| error.to_string())
    });
    let failed = |error: &dyn std::fmt::Display| {
        MediaError::Capture(format!("the thread of browser sources: {error}"))
    };
    let queue = thread
        .as_ref()
        .map_err(|error| failed(error))?
        .DispatcherQueue()
        .map_err(|error| failed(&error))?;
    let task = Mutex::new(Some(task));
    let handler = DispatcherQueueHandler::new(move || {
        let task = task.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(task) = task {
            task();
        }
        Ok(())
    });
    match queue.TryEnqueue(&handler) {
        Ok(true) => Ok(()),
        Ok(false) => Err(failed(&"it has ended")),
        Err(error) => Err(failed(&error)),
    }
}

/// The tickets of the pages of running sources.
static TICKETS: AtomicU64 = AtomicU64::new(1);

/// What the pages' thread hands a running source: the capture of its page, and whether the page
/// can no longer be shown.
struct Shown {
    screen: Screen,
    failed: Arc<AtomicBool>,
}

enum State {
    /// The pages' thread has not handed the capture over yet.
    Opening(Receiver<Option<Shown>>),
    Shown(Box<Shown>),
    /// The page did not open; the render thread starts the source again in a while.
    Failed,
}

/// A running browser source, the render thread's side. `Send`; dropping it lets go of the page.
pub(super) struct Browser {
    /// The page's key on the pages' thread.
    ticket: u64,
    state: State,
    /// When [`revive`] last looked at the page.
    checked: Instant,
}

/// How often [`revive`] looks at a shown page. Not "when no picture came for a while": a still
/// page sends none either (Windows Graphics Capture sends only changes), and a page whose output
/// window is minimised still sends pictures, empty ones.
const CHECK: Duration = Duration::from_secs(5);

impl Browser {
    /// Opens the source's page on the pages' thread; never waits for it. The page is captured at
    /// the source's frame rate, no faster than the canvas' `fps`. `None` for a source with no
    /// address, which has no page and shows nothing: a TipGG widget before TipGG gave its address.
    pub(super) fn start(
        device: ID3D11Device,
        spec: &SourceSpec,
        fps: u32,
    ) -> Result<Option<Self>, MediaError> {
        let mut page = PageSpec::new(&spec.settings);
        if page.url.is_empty() {
            return Ok(None);
        }
        page.fps = page.fps.min(fps).max(1);
        let ticket = TICKETS.fetch_add(1, Ordering::Relaxed);
        let (shown, opening) = mpsc::channel();
        let (source, settings) = (spec.id, spec.settings.clone());
        on_page_thread(move || open(ticket, source, settings, page, device, shown))?;
        Ok(Some(Self {
            ticket,
            state: State::Opening(opening),
            checked: Instant::now(),
        }))
    }

    /// Takes the newest picture of the page, if there is a newer one. Never waits.
    pub(super) fn advance(&mut self) {
        if let State::Opening(opening) = &self.state {
            self.state = match opening.try_recv() {
                Ok(Some(shown)) => State::Shown(Box::new(shown)),
                Ok(None) | Err(TryRecvError::Disconnected) => State::Failed,
                Err(TryRecvError::Empty) => return,
            };
        }
        if let State::Shown(shown) = &mut self.state {
            shown.screen.advance();
            if self.checked.elapsed() >= CHECK {
                self.checked = Instant::now();
                let ticket = self.ticket;
                let _ = on_page_thread(move || revive(ticket));
            }
        }
    }

    /// The page's picture, once the first one arrived.
    pub(super) fn frame(&self) -> Option<&Frame> {
        match &self.state {
            State::Shown(shown) => shown.screen.frame(),
            _ => None,
        }
    }

    /// Whether the page cannot be shown; the render thread then opens a new one in a while.
    pub(super) fn ended(&self) -> bool {
        match &self.state {
            State::Opening(_) => false,
            State::Shown(shown) => shown.failed.load(Ordering::Acquire) || shown.screen.ended(),
            State::Failed => true,
        }
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        // The capture ends first, then the pages' thread closes the page or hides it.
        self.state = State::Failed;
        let ticket = self.ticket;
        let _ = on_page_thread(move || close(ticket));
    }
}

/// Every page, and the WebView2 they run in, on the pages' thread.
#[derive(Default)]
struct Pages {
    /// The pages of running sources, by ticket.
    shown: HashMap<u64, Page>,
    /// Hidden pages that nothing shows, kept for when something does again.
    kept: HashMap<SourceId, Page>,
    web: Web,
}

#[derive(Default)]
enum Web {
    #[default]
    Off,
    /// WebView2's environment is being made; these tickets wait for it.
    Starting(Vec<u64>),
    On(Host),
}

thread_local! {
    /// Only the pages' thread has pages.
    static PAGES: RefCell<Pages> = RefCell::new(Pages::default());
}

/// Opens the page of a source that started, or shows the page kept for it when that was made
/// from the same settings. On the pages' thread.
fn open(
    ticket: u64,
    source: SourceId,
    settings: Settings,
    spec: PageSpec,
    device: ID3D11Device,
    shown: Sender<Option<Shown>>,
) {
    let kept = PAGES.with_borrow_mut(|pages| pages.kept.remove(&source));
    let mut page = match kept {
        Some(mut page) if page.settings == settings => {
            page.device = device;
            page
        }
        other => {
            // Outside the borrow: closing a page calls into WebView2.
            drop(other);
            Page {
                source,
                settings,
                spec,
                device,
                shown: None,
                view: None,
            }
        }
    };
    page.shown = Some(shown);
    let ready = page.view.is_some();
    if ready {
        page.show();
    }
    let next = PAGES.with_borrow_mut(|pages| {
        pages.shown.insert(ticket, page);
        if ready {
            return None;
        }
        match &mut pages.web {
            Web::On(host) => Some(Some((host.environment.clone(), host.parent))),
            Web::Starting(waiting) => {
                waiting.push(ticket);
                None
            }
            Web::Off => {
                pages.web = Web::Starting(vec![ticket]);
                Some(None)
            }
        }
    });
    match next {
        Some(Some((environment, parent))) => create(ticket, &environment, parent),
        Some(None) => start_web(),
        None => {}
    }
}

/// Closes the page of a source the render thread let go of, or hides and keeps it. On the
/// pages' thread.
fn close(ticket: u64) {
    let Some(page) = PAGES.with_borrow_mut(|pages| pages.shown.remove(&ticket)) else {
        return;
    };
    let usable = page
        .view
        .as_ref()
        .is_some_and(|view| !view.failed.load(Ordering::Acquire));
    if usable && kept(page.source) {
        page.hide();
        let old = PAGES.with_borrow_mut(|pages| pages.kept.insert(page.source, page));
        drop(old);
    } else {
        drop(page);
    }
    idle();
}

/// Puts back the window WebView2's browser process presents a shown page through when something
/// outside the app hid or minimised it (a screen automation tool hid every window of the app).
/// That window, Chromium's `Intermediate D3D Window`, is never on screen, but hidden it stops the
/// page's pictures and minimised it empties them, while the page runs on. Only looks, for a page
/// that is fine. On the pages' thread.
fn revive(ticket: u64) {
    let found = PAGES.with_borrow(|pages| {
        let page = pages.shown.get(&ticket)?;
        // SAFETY: a controller of this thread.
        let web = unsafe { page.view.as_ref()?.controller.CoreWebView2() }.ok()?;
        Some((web, page.source, page.spec.url.clone()))
    });
    let Some((web, source, url)) = found else {
        return;
    };
    let mut hidden = Hidden::default();
    // SAFETY: the page's WebView2 on its thread; the callback runs during the call and gets a
    // pointer to `hidden`, which outlives it.
    unsafe {
        if web.BrowserProcessId(&mut hidden.process).is_err() {
            return;
        }
        let _ = EnumWindows(Some(show_output), LPARAM(&raw mut hidden as isize));
    }
    if hidden.shown > 0 {
        say(
            source,
            &url,
            "a window of WebView2 was hidden or minimised; shown again",
        );
    }
}

/// What [`show_output`] looks for and found.
#[derive(Default)]
struct Hidden {
    /// WebView2's browser process.
    process: u32,
    shown: u32,
}

/// Looks under the top-level `window` when it is a window of the browser process in the
/// [`Hidden`] `hidden` points at.
unsafe extern "system" fn show_output(window: HWND, hidden: LPARAM) -> BOOL {
    // SAFETY: `revive` passes a pointer to its `Hidden`, alive during `EnumWindows`.
    let process = unsafe { (*(hidden.0 as *const Hidden)).process };
    let mut owner = 0;
    // SAFETY: any window handle; `owner` is a local. Windows of another process are only looked
    // at and shown, never activated.
    unsafe {
        GetWindowThreadProcessId(window, Some(&mut owner));
        if owner == process {
            let _ = EnumChildWindows(Some(window), Some(show_if_output), hidden);
        }
    }
    true.into()
}

/// Shows `window`, without activating it, when it is an `Intermediate D3D Window` that is hidden
/// or minimised.
unsafe extern "system" fn show_if_output(window: HWND, hidden: LPARAM) -> BOOL {
    const OUTPUT: &str = "Intermediate D3D Window";
    let mut class = [0_u16; 32];
    // SAFETY: a window handle from `EnumChildWindows`; the buffer is a local. `hidden` is the
    // pointer `revive` passed, alive during the enumeration.
    unsafe {
        let length = GetClassNameW(window, &mut class) as usize;
        let style = GetWindowLongW(window, GWL_STYLE) as u32;
        let wrong = style & WS_VISIBLE.0 == 0 || style & WS_MINIMIZE.0 != 0;
        if wrong && String::from_utf16_lossy(&class[..length]) == OUTPUT {
            let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
            (*(hidden.0 as *mut Hidden)).shown += 1;
        }
    }
    true.into()
}

/// Closes the kept pages of sources that no longer keep theirs. On the pages' thread.
fn prune() {
    let keep = KEEP.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let closed: Vec<Page> = PAGES.with_borrow_mut(|pages| {
        let gone: Vec<SourceId> = pages
            .kept
            .keys()
            .filter(|source| !keep.contains(source))
            .copied()
            .collect();
        gone.iter().filter_map(|id| pages.kept.remove(id)).collect()
    });
    // Outside the borrow: closing a page calls into WebView2.
    drop(closed);
    idle();
}

/// Lets WebView2 go when no page is left, so that its processes end. On the pages' thread.
fn idle() {
    let web = PAGES.with_borrow_mut(|pages| {
        let empty = pages.shown.is_empty() && pages.kept.is_empty();
        empty.then(|| std::mem::take(&mut pages.web))
    });
    drop(web);
}

/// Starts making WebView2's environment; [`web_started`] gets it. On the pages' thread.
fn start_web() {
    let started = (|| {
        let folder = DATA_DIR
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let folder = folder.ok_or("there is no folder for its data")?;
        let options = CoreWebView2EnvironmentOptions::default();
        // SAFETY: the options are not shared yet.
        unsafe { options.set_additional_browser_arguments(ARGUMENTS.to_owned()) };
        let options: ICoreWebView2EnvironmentOptions = options.into();
        let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
            |result, environment| {
                let environment = result.and_then(|()| environment.ok_or(E_POINTER.into()));
                web_started(environment.map_err(|error| error.to_string()));
                Ok(())
            },
        ));
        // SAFETY: the folder and the options are read during the call; the handler is called
        // later, on this thread, through its message loop.
        unsafe {
            CreateCoreWebView2EnvironmentWithOptions(
                PCWSTR::null(),
                &HSTRING::from(folder.as_path()),
                &options,
                &handler,
            )
        }
        .map_err(|error| error.to_string())
    })();
    if let Err(reason) = started {
        web_started(Err(reason));
    }
}

/// WebView2's environment is made, or why not: the pages waiting for it are made or fail. On the
/// pages' thread.
fn web_started(environment: Result<ICoreWebView2Environment, String>) {
    let waiting = PAGES.with_borrow_mut(|pages| match &mut pages.web {
        Web::Starting(waiting) => Some(std::mem::take(waiting)),
        _ => None,
    });
    // Nobody waits for it: the last page went meanwhile, or another start was quicker.
    let Some(waiting) = waiting else {
        return;
    };
    match environment.and_then(Host::new) {
        Ok(host) => {
            let (environment, parent) = (host.environment.clone(), host.parent);
            PAGES.with_borrow_mut(|pages| pages.web = Web::On(host));
            for ticket in waiting {
                create(ticket, &environment, parent);
            }
        }
        Err(reason) => {
            let failed: Vec<Page> = PAGES.with_borrow_mut(|pages| {
                pages.web = Web::Off;
                let failed = waiting
                    .iter()
                    .filter_map(|ticket| pages.shown.remove(ticket));
                failed.collect()
            });
            for mut page in failed {
                page.fail(&format!("WebView2 did not start: {reason}"));
            }
        }
    }
}

/// What every page needs: WebView2's environment, a compositor for the visuals and the window
/// WebView2 wants as a page's parent. Pages' thread only.
struct Host {
    environment: ICoreWebView2Environment3,
    compositor: Compositor,
    parent: HWND,
}

impl Host {
    fn new(environment: ICoreWebView2Environment) -> Result<Self, String> {
        let environment: ICoreWebView2Environment3 = environment
            .cast()
            .map_err(|_| "this WebView2 has no composition controller")?;
        let compositor = Compositor::new().map_err(|error| format!("Compositor: {error}"))?;
        // SAFETY: a window of a system class with no parent, which is never shown; `drop`
        // destroys it on this thread.
        let parent = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                PCWSTR::null(),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                None,
                None,
            )
        }
        .map_err(|error| format!("CreateWindowExW: {error}"))?;
        Ok(Self {
            environment,
            compositor,
            parent,
        })
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        // SAFETY: the window `new` made, on its thread; its pages are closed.
        unsafe {
            let _ = DestroyWindow(self.parent);
        }
    }
}

/// Asks WebView2 for the page of `ticket`; [`created`] gets it. On the pages' thread.
fn create(ticket: u64, environment: &ICoreWebView2Environment3, parent: HWND) {
    let handler = CreateCoreWebView2CompositionControllerCompletedHandler::create(Box::new(
        move |result, controller| {
            created(
                ticket,
                result.and_then(|()| controller.ok_or(E_POINTER.into())),
            );
            Ok(())
        },
    ));
    // SAFETY: a window of this thread; the handler is called later, on this thread.
    let asked = unsafe { environment.CreateCoreWebView2CompositionController(parent, &handler) };
    if let Err(error) = asked {
        created(ticket, Err(error));
    }
}

/// WebView2 made the page of `ticket`, or why not. On the pages' thread.
fn created(ticket: u64, controller: windows::core::Result<ICoreWebView2CompositionController>) {
    let (page, compositor) = PAGES.with_borrow_mut(|pages| {
        let compositor = match &pages.web {
            Web::On(host) => Some(host.compositor.clone()),
            _ => None,
        };
        (pages.shown.remove(&ticket), compositor)
    });
    let (Some(mut page), Some(compositor)) = (page, compositor) else {
        // The source went meanwhile.
        if let Ok(controller) = controller.and_then(|it| it.cast::<ICoreWebView2Controller>()) {
            // SAFETY: a controller of this thread that nothing else holds.
            unsafe {
                let _ = controller.Close();
            }
        }
        return;
    };
    let view = controller.and_then(|controller| View::new(&controller, &compositor, &page));
    match view {
        Ok(view) => {
            page.view = Some(view);
            page.show();
            let old = PAGES.with_borrow_mut(|pages| pages.shown.insert(ticket, page));
            drop(old);
        }
        Err(error) => page.fail(&format!("WebView2 did not make the page: {error}")),
    }
}

/// Says why a page cannot be shown, once: the render thread tries again every two seconds. Names
/// the page's host, never its address: a TipGG widget's carries its token.
fn say(source: SourceId, url: &str, reason: &str) {
    static SAID: Mutex<String> = Mutex::new(String::new());
    let host = match host(url) {
        "" => "a file",
        host => host,
    };
    let line = format!("browser source {} ({host}): {reason}", source.0);
    let mut said = SAID.lock().unwrap_or_else(PoisonError::into_inner);
    if *said != line {
        log::warn!("{line}");
        *said = line;
    }
}

/// The host of an address and its port, without a user or password; empty when there is none.
fn host(url: &str) -> &str {
    let rest = url.split_once("://").map_or("", |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    authority.rsplit('@').next().unwrap_or_default()
}

/// A browser source's page. Pages' thread only.
struct Page {
    source: SourceId,
    /// The source's settings the page was made from.
    settings: Settings,
    spec: PageSpec,
    device: ID3D11Device,
    /// Where the running source waits for the page's capture; `None` once it has it.
    shown: Option<Sender<Option<Shown>>>,
    /// `None` while WebView2 makes the page.
    view: Option<View>,
}

impl Page {
    /// Shows the page and hands its capture to the running source.
    fn show(&mut self) {
        let (Some(view), Some(shown)) = (&self.view, self.shown.take()) else {
            return;
        };
        match view.show(self.device.clone(), self.spec.fps) {
            Ok(screen) => {
                let failed = Arc::clone(&view.failed);
                let _ = shown.send(Some(Shown { screen, failed }));
            }
            Err(reason) => {
                view.failed.store(true, Ordering::Release);
                say(self.source, &self.spec.url, &reason);
                let _ = shown.send(None);
            }
        }
    }

    fn hide(&self) {
        if let Some(view) = &self.view {
            // SAFETY: a controller of this thread.
            unsafe {
                let _ = view.controller.SetIsVisible(false);
            }
        }
    }

    /// The page cannot be made: says why, and tells the running source.
    fn fail(&mut self, reason: &str) {
        say(self.source, &self.spec.url, reason);
        if let Some(shown) = self.shown.take() {
            let _ = shown.send(None);
        }
    }
}

/// The WebView2 of a page and the visual it draws into. Pages' thread only; dropping it closes
/// the page.
struct View {
    controller: ICoreWebView2Controller,
    visual: ContainerVisual,
    /// What the page's event handlers set when it cannot be shown.
    failed: Arc<AtomicBool>,
}

impl View {
    /// Draws the page into a visual of its size, transparent, and loads it.
    fn new(
        composition: &ICoreWebView2CompositionController,
        compositor: &Compositor,
        page: &Page,
    ) -> windows::core::Result<Self> {
        let (width, height) = page.spec.size;
        let visual = compositor.CreateContainerVisual()?;
        // `Vector2` is in a crate of its own, which the engine does not use otherwise.
        let mut size = visual.Size()?;
        (size.X, size.Y) = (width as f32, height as f32);
        visual.SetSize(size)?;
        let view = Self {
            controller: composition.cast()?,
            visual,
            failed: Arc::new(AtomicBool::new(false)),
        };
        let controller = &view.controller;
        let (source, url) = (page.source, page.spec.url.clone());
        // SAFETY: WebView2's interfaces on the thread that made them, with arguments of the types
        // its headers declare. The handlers are called on this thread.
        unsafe {
            composition.SetRootVisualTarget(&view.visual.cast::<IUnknown>()?)?;
            let sized: ICoreWebView2Controller3 = controller.cast()?;
            sized.SetBoundsMode(COREWEBVIEW2_BOUNDS_MODE_USE_RAW_PIXELS)?;
            sized.SetShouldDetectMonitorScaleChanges(false)?;
            sized.SetRasterizationScale(1.0)?;
            controller.SetBounds(RECT {
                left: 0,
                top: 0,
                right: width as i32,
                bottom: height as i32,
            })?;
            let transparent = COREWEBVIEW2_COLOR {
                A: 0,
                R: 0,
                G: 0,
                B: 0,
            };
            controller
                .cast::<ICoreWebView2Controller2>()?
                .SetDefaultBackgroundColor(transparent)?;
            controller.SetIsVisible(true)?;

            let web = controller.CoreWebView2()?;
            let settings = web.Settings()?;
            // No window of WebView2's own: an `alert()` returns at once, a failed load shows
            // nothing (the source fails), a new window is not opened.
            settings.SetAreDefaultScriptDialogsEnabled(false)?;
            settings.SetIsBuiltInErrorPageEnabled(false)?;
            let mut token = 0;
            let no_windows = NewWindowRequestedEventHandler::create(Box::new(|_, args| {
                if let Some(args) = args {
                    args.SetHandled(true)?;
                }
                Ok(())
            }));
            web.add_NewWindowRequested(&no_windows, &mut token)?;

            let (failed, address) = (Arc::clone(&view.failed), url.clone());
            let loaded = NavigationCompletedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else {
                    return Ok(());
                };
                let mut success = BOOL::default();
                let mut status = COREWEBVIEW2_WEB_ERROR_STATUS::default();
                args.IsSuccess(&mut success)?;
                args.WebErrorStatus(&mut status)?;
                // A load that gave way to another one is not a failure.
                if !success.as_bool() && status != COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED
                {
                    let reason = format!("the page did not load (WebView2 status {})", status.0);
                    say(source, &address, &reason);
                    failed.store(true, Ordering::Release);
                }
                Ok(())
            }));
            web.add_NavigationCompleted(&loaded, &mut token)?;

            let (failed, address) = (Arc::clone(&view.failed), url.clone());
            let ended = ProcessFailedEventHandler::create(Box::new(move |_, args| {
                let Some(args) = args else {
                    return Ok(());
                };
                let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
                args.ProcessFailedKind(&mut kind)?;
                // Chromium starts its other processes (GPU, utilities) again by itself.
                let process = match kind {
                    COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED => {
                        "browser process ended"
                    }
                    COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED => "web process ended",
                    COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE => {
                        "web process hangs"
                    }
                    _ => return Ok(()),
                };
                say(
                    source,
                    &address,
                    &format!("the page cannot be shown: its {process}"),
                );
                failed.store(true, Ordering::Release);
                Ok(())
            }));
            web.add_ProcessFailed(&ended, &mut token)?;

            if !page.spec.css.is_empty() {
                // The source's own style sheet, added once the document is there, as OBS does.
                let script = format!(
                    "(function(){{var add=function(){{var s=document.createElement('style');\
                     s.textContent={};(document.head||document.documentElement).appendChild(s)}};\
                     if(document.readyState==='loading'){{document.addEventListener(\
                     'DOMContentLoaded',add)}}else{{add()}}}})();",
                    Value::from(page.spec.css.as_str())
                );
                let none: Option<
                    &ICoreWebView2AddScriptToExecuteOnDocumentCreatedCompletedHandler,
                > = None;
                web.AddScriptToExecuteOnDocumentCreated(&HSTRING::from(script), none)?;
            }
            web.Navigate(&HSTRING::from(url))?;
        }
        Ok(view)
    }

    /// Shows the page and starts capturing its visual at `fps`.
    fn show(&self, device: ID3D11Device, fps: u32) -> Result<Screen, String> {
        // SAFETY: a controller of this thread.
        unsafe { self.controller.SetIsVisible(true) }
            .map_err(|error| format!("IsVisible: {error}"))?;
        let item = GraphicsCaptureItem::CreateFromVisual(&self.visual)
            .map_err(|error| format!("GraphicsCaptureItem::CreateFromVisual: {error}"))?;
        Screen::capture(device, item, false, screen::offscreen_interval(fps))
            .map_err(|error| error.to_string())
    }
}

impl Drop for View {
    fn drop(&mut self) {
        // SAFETY: a controller of this thread; closing ends the page and its handlers.
        unsafe {
            let _ = self.controller.Close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::host;

    #[test]
    fn the_log_names_a_host_and_never_a_token_or_password() {
        let widget = "http://localhost:5173/alert?token=secret";
        assert_eq!(host(widget), "localhost:5173");
        assert_eq!(
            host("https://user:pw@overlays.tip.gg/a/b#t=secret"),
            "overlays.tip.gg"
        );
        assert_eq!(host("file:///C:/overlays/alert.html"), "");
        assert_eq!(host("not an address"), "");
    }
}
