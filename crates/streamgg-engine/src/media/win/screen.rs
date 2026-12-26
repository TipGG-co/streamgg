//! Displays and windows through Windows Graphics Capture: the compositor hands over each picture
//! as a texture on our device, and the render thread samples straight from it. A window that
//! fills its screen, as a game in full screen does, is shown as that screen's picture meanwhile
//! (`duplication.rs`).

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, Once, PoisonError};
use std::time::{Duration, Instant};

use serde_json::Value;
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureAccess,
    GraphicsCaptureAccessKind, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, MAX_PATH, POINT, RECT};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11DeviceContext,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, DEVMODEW, DISPLAY_DEVICEW, ENUM_CURRENT_SETTINGS, EnumDisplayDevicesW,
    EnumDisplayMonitors, EnumDisplaySettingsW, GetMonitorInfoW, HDC, HMONITOR,
    MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
    MONITORINFOEXW, MonitorFromPoint, MonitorFromWindow,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, RRF_RT_REG_SZ, RegCloseKey, RegEnumKeyExW, RegGetValueW,
    RegOpenKeyExW,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FindWindowExW, GW_OWNER, GWL_EXSTYLE, GetClassNameW, GetClientRect, GetWindow,
    GetWindowLongW, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow,
    IsWindowVisible, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
};
use windows::core::{BOOL, IInspectable, Interface, PCWSTR, PWSTR, factory, w};

use self::fullscreen::{Above, Rect, Refusal, Watch, fills};
use super::capture::{Frame, decode, encode};
use super::duplication::{Duplication, End};
use super::os;
use crate::media::MediaError;
use crate::{CaptureDevice, Settings, SourceKind};

pub(super) mod fullscreen;
mod games;

/// The source types of the scene collection format captured here.
///
/// A display stays with Windows Graphics Capture, though a duplication (`duplication.rs`) would
/// also show a game in exclusive full screen and has no yellow border on Windows 10: it cannot
/// duplicate a screen on another graphics card than ours (a laptop with two) or a rotated one,
/// and it draws the pointer with GDI for every picture, where the compositor draws it for free.
/// To be weighed again with the benchmark on a Windows desktop.
pub(super) const DISPLAY: &str = "monitor_capture";
pub(super) const WINDOW: &str = "window_capture";
/// A game is captured as its window, through Windows Graphics Capture like any window: no hook in
/// the game's process. The settings name the window the way a window source's do. In exclusive
/// full screen, where Windows Graphics Capture shows one frozen picture, the game's screen is
/// duplicated instead ([`Fullscreen`]): still no hook.
pub(super) const GAME: &str = "game_capture";

/// `EDD_GET_DEVICE_INTERFACE_NAME`: `EnumDisplayDevicesW` then names a monitor by its device
/// interface path, which stays the same when displays are plugged in another order.
const INTERFACE_NAME: u32 = 1;
/// `MONITORINFOF_PRIMARY`.
const PRIMARY: u32 = 1;

/// The frames the pool holds: the one being shown and the one arriving.
const BUFFERS: i32 = 2;
const FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;

/// What a source's settings say to capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Target {
    /// The display with this device interface path; the primary display when it is empty.
    Display(String),
    Window(Wanted),
}

/// The window a `window` setting describes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Wanted {
    /// The setting as it is written: what a window found for it is remembered under.
    setting: String,
    title: String,
    class: String,
    executable: String,
    must: Must,
}

/// What of a window has to be the same for it to be the one wanted, besides its program: the
/// `priority` key of the scene collection format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Must {
    /// 0: the title.
    Title,
    /// 1: the window class.
    Class,
    /// 2: nothing more; any window of the program will do.
    Program,
}

/// Reads a source's settings. An error when they name nothing that can be captured.
pub(super) fn target(obs_id: &str, settings: &Settings) -> Result<Target, MediaError> {
    let text = |key: &str| settings.get(key).and_then(Value::as_str).unwrap_or("");
    match obs_id {
        DISPLAY => Ok(Target::Display(text("monitor_id").to_owned())),
        WINDOW | GAME => {
            let window = text("window");
            let mut parts = window.split(':').map(decode);
            let (Some(title), Some(class), Some(executable)) =
                (parts.next(), parts.next(), parts.next())
            else {
                return Err(MediaError::Capture(format!("no window {window:?}")));
            };
            // Without a priority the title has to match. That is the strictest reading: a source
            // then shows nothing rather than another window of the same program, which could be
            // one its user never meant to put on a stream.
            let must = match settings.get("priority").and_then(Value::as_i64) {
                Some(1) => Must::Class,
                Some(2) => Must::Program,
                _ => Must::Title,
            };
            Ok(Target::Window(Wanted {
                setting: window.to_owned(),
                title,
                class,
                executable,
                must,
            }))
        }
        _ => Err(MediaError::Unsupported("capturing this kind of source")),
    }
}

/// Whether the pointer is drawn into the picture. The key is `capture_cursor` for a display and
/// `cursor` for a window.
pub(super) fn cursor(settings: &Settings) -> bool {
    let flag = |key: &str| settings.get(key).and_then(Value::as_bool);
    flag("cursor").or(flag("capture_cursor")).unwrap_or(true)
}

/// Whether a window is shown without its title bar and borders, as OBS's `client_area` does,
/// which is on unless the settings say no. A game is always: its picture is what it draws.
pub(super) fn client_area(obs_id: &str, settings: &Settings) -> bool {
    match obs_id {
        WINDOW => settings
            .get("client_area")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        GAME => true,
        _ => false,
    }
}

/// How well a window with this title and class fits `wanted`, once its program is the wanted
/// one; `None` when it is not the window meant. A window that shares only the program is never
/// meant unless the settings ask for exactly that.
fn fit(wanted: &Wanted, title: &str, class: &str) -> Option<u32> {
    let (same_title, same_class) = (title == wanted.title, class == wanted.class);
    let meant = match wanted.must {
        Must::Title => same_title,
        Must::Class => same_class,
        // Windows whose program the system does not name all look alike here.
        Must::Program => !wanted.executable.is_empty() || same_class,
    };
    // The class tells a program's windows apart more durably than the title, which changes
    // with what the window shows.
    meant.then_some(u32::from(same_class) * 2 + u32::from(same_title))
}

/// A capture of a display or window that runs: the session and the frames it delivers.
pub(super) struct Screen {
    device: ID3D11Device,
    /// The device's immediate context: [`Screen::advance`] runs on the render thread.
    context: ID3D11DeviceContext,
    /// The window whose client area alone is shown; `None` shows all that is captured.
    window: Option<HWND>,
    /// The part shown when it is not the whole texture: a copy of it, which the render thread
    /// samples instead of the pool's texture.
    copy: Option<(ID3D11Texture2D, Frame)>,
    /// The same device as the capture API wants it.
    shared: IDirect3DDevice,
    item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    /// The size the pool's textures have.
    size: SizeInt32,
    /// The frame being shown. The pool does not write to its texture while this holds it.
    current: Option<(Direct3D11CaptureFrame, Frame)>,
    /// The pool's textures, by address, as the compositor samples them: the pool hands out the
    /// same few again and again, so no frame costs a new view.
    pictures: Vec<(usize, Frame)>,
    closed: Arc<AtomicBool>,
    /// The registration of the `Closed` handler.
    closed_token: i64,
    /// For a window: what shows its screen's picture instead while it fills that screen.
    full: Option<Fullscreen>,
}

// SAFETY: everything in it is free-threaded but `shared`, our Direct3D 11 device behind the
// interface the capture API takes; `context` and the duplication in `full`, which only the render
// thread uses (it calls `advance`, which is also what starts the duplication); and the window
// handles, which any thread may ask about.
unsafe impl Send for Screen {}

/// What shows a captured window as its screen's picture while it fills that screen: Windows
/// Graphics Capture shows a game in exclusive full screen as one frozen picture.
struct Fullscreen {
    window: HWND,
    /// What the window's own capture was started with, to start it again.
    cursor: bool,
    interval: Option<TimeSpan>,
    fps: u32,
    watch: Watch,
    /// The window's screen, while the window fills it. The window's own capture is stopped
    /// meanwhile: while it runs, the system keeps taking the duplication away.
    duplication: Option<Duplication>,
    /// The screen's last picture, shown until the window's own first one is there again.
    last: Option<Frame>,
}

/// Asks the system, once, to let this app capture without the yellow border around what is
/// captured. A session's `IsBorderRequired(false)` counts only after that.
fn request_borderless() {
    static ASKED: Once = Once::new();
    ASKED.call_once(|| {
        let (answered, answer) = mpsc::channel();
        let ask = move || {
            // An older Windows has no such request, and no way to capture without the border.
            let access =
                GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless);
            let _ = access.and_then(|access| access.join());
            let _ = answered.send(());
        };
        // On a thread of its own, and waited for only a moment: should the system ever want
        // to ask the user first, the capture starts meanwhile, with the border.
        if std::thread::Builder::new()
            .name("capture-access".into())
            .spawn(ask)
            .is_ok()
        {
            let _ = answer.recv_timeout(Duration::from_secs(1));
        }
    });
}

impl Screen {
    /// Finds `target` and starts capturing it. Takes tens of milliseconds.
    pub(super) fn start(
        device: ID3D11Device,
        target: &Target,
        cursor: bool,
        client_area: bool,
        fps: u32,
    ) -> Result<Self, MediaError> {
        let capture = |call: &'static str| {
            move |error: windows::core::Error| MediaError::Capture(format!("{call}: {error}"))
        };
        if !GraphicsCaptureSession::IsSupported().unwrap_or(false) {
            return Err(MediaError::Capture(
                "this Windows has no Windows Graphics Capture".into(),
            ));
        }
        let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            .map_err(capture("IGraphicsCaptureItemInterop"))?;
        let (item, display, window): (GraphicsCaptureItem, HMONITOR, _) = match target {
            Target::Display(id) => {
                let display = find_display(id)
                    .ok_or_else(|| MediaError::Capture(format!("no display {id:?}")))?;
                // SAFETY: the handle was found just now; a display that went away since then
                // is an error from the call.
                let item = unsafe { interop.CreateForMonitor(display) };
                (item.map_err(capture("CreateForMonitor"))?, display, None)
            }
            Target::Window(wanted) => {
                let window = find_window(wanted).ok_or_else(|| {
                    MediaError::Capture(format!(
                        "no window {:?} of {:?}",
                        wanted.title, wanted.executable
                    ))
                })?;
                // SAFETY: the handle was found just now; a window that closed since then is an
                // error from the first call. The second asks which display a window is on,
                // and takes any handle.
                let (item, display) = unsafe {
                    (
                        interop.CreateForWindow(window),
                        MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST),
                    )
                };
                (
                    item.map_err(capture("CreateForWindow"))?,
                    display,
                    Some(window),
                )
            }
        };
        let refresh = device_name(display).map_or(0, |(name, _)| mode(&name).1);
        let interval = update_interval(refresh, fps);
        // A window comes with its menus and dialogs, which are windows of their own.
        let secondary = matches!(target, Target::Window(_));
        let mut screen = Self::open(device, item, cursor, interval, secondary)?;
        screen.window = window.filter(|_| client_area);
        screen.full = window.map(|window| Fullscreen {
            window,
            cursor,
            interval,
            fps,
            watch: Watch::default(),
            duplication: None,
            last: None,
        });
        Ok(screen)
    }

    /// Starts capturing `item`, a display, a window or a visual (a browser source's page), with
    /// at least `interval` between two frames.
    pub(super) fn capture(
        device: ID3D11Device,
        item: GraphicsCaptureItem,
        cursor: bool,
        interval: Option<TimeSpan>,
    ) -> Result<Self, MediaError> {
        Self::open(device, item, cursor, interval, false)
    }

    /// [`Screen::capture`], with the windows `item` owns (its menus, its dialogs) in the picture
    /// when `secondary` says so.
    fn open(
        device: ID3D11Device,
        item: GraphicsCaptureItem,
        cursor: bool,
        interval: Option<TimeSpan>,
        secondary: bool,
    ) -> Result<Self, MediaError> {
        let capture = |call: &'static str| {
            move |error: windows::core::Error| MediaError::Capture(format!("{call}: {error}"))
        };
        let dxgi: IDXGIDevice = device.cast().map_err(os("IDXGIDevice"))?;
        // SAFETY: `dxgi` is our live device.
        let shared = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) };
        let shared: IDirect3DDevice = shared
            .and_then(|device| device.cast())
            .map_err(capture("CreateDirect3D11DeviceFromDXGIDevice"))?;
        let size = item.Size().map_err(capture("GraphicsCaptureItem::Size"))?;
        // Free-threaded: frames wait in the pool until the render thread asks, and no thread of
        // ours is called back for them.
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(&shared, FORMAT, BUFFERS, size)
            .map_err(capture("Direct3D11CaptureFramePool::CreateFreeThreaded"))?;
        let session = pool
            .CreateCaptureSession(&item)
            .map_err(capture("CreateCaptureSession"))?;
        // What an older Windows does not have stays as it is there: a yellow border around
        // what is captured (before Windows 11), a frame for every refresh of the display, and
        // a window without its menus and dialogs (before Windows 11 24H2): the session then
        // does not have the interface, and the call fails.
        request_borderless();
        if secondary {
            let _ = session.SetIncludeSecondaryWindows(true);
        }
        let _ = session.SetIsBorderRequired(false);
        let _ = session.SetIsCursorCaptureEnabled(cursor);
        if let Some(interval) = interval {
            let _ = session.SetMinUpdateInterval(interval);
        }

        let closed = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&closed);
        let handler = TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
            seen.store(true, Ordering::Relaxed);
            Ok(())
        });
        let closed_token = item.Closed(&handler).map_err(capture("Closed"))?;
        // SAFETY: asks our live device for its context.
        let context = unsafe { device.GetImmediateContext() }.map_err(os("GetImmediateContext"))?;
        // From here on dropping it ends the session.
        let running = Self {
            device,
            context,
            window: None,
            copy: None,
            shared,
            item,
            pool,
            session,
            size,
            current: None,
            pictures: Vec::with_capacity(BUFFERS as usize + 1),
            closed,
            closed_token,
            full: None,
        };
        running
            .session
            .StartCapture()
            .map_err(capture("StartCapture"))?;
        Ok(running)
    }

    /// The frame [`Screen::advance`] took last; `None` until the first arrived.
    pub(super) fn frame(&self) -> Option<&Frame> {
        let full = self.full.as_ref();
        full.and_then(|full| full.duplication.as_ref()?.frame())
            .or(self.current.as_ref().map(|(_, picture)| picture))
            .or(full.and_then(|full| full.last.as_ref()))
    }

    /// Whether what is captured is gone: the window closed, the display went away.
    pub(super) fn ended(&self) -> bool {
        // Not while the window's screen stands in for it: the system may end the capture of a
        // window that goes to exclusive full screen. A window that closes stops filling its
        // screen, and starting its own capture again then fails ([`Screen::resume`]).
        let duplicated = |full: &Fullscreen| full.duplication.is_some();
        self.closed.load(Ordering::Relaxed) && !self.full.as_ref().is_some_and(duplicated)
    }

    /// Looks, four times a second, whether the window fills its screen, and takes that screen's
    /// newest picture while it does. Whether the screen's picture is the one to show.
    fn duplicated(&mut self) -> bool {
        let Some(full) = self.full.as_mut() else {
            return false;
        };
        let now = Instant::now();
        let window = full.window;
        let Some(duplication) = full.duplication.as_mut() else {
            if !full.watch.due(now) {
                return false;
            }
            let Some(screen) = full.watch.look(filled_screen(window), now) else {
                return false;
            };
            let display = HMONITOR(screen as *mut c_void);
            let started =
                Duplication::start(&self.device, &self.context, display, full.cursor, full.fps);
            return match started {
                Ok(duplication) => {
                    log::info!("a captured window fills its screen: showing the screen instead");
                    let _ = self.session.Close();
                    full.duplication = Some(duplication);
                    true
                }
                // On another graphics card, rotated, or the system is busy with it: the
                // window's own capture goes on.
                Err(refusal) => {
                    log::info!("the screen a captured window fills is not duplicated: {refusal:?}");
                    full.watch.refuse(screen, refusal, now);
                    false
                }
            };
        };
        let screen = duplication.screen();
        // Looked at on the clock too: a still screen delivers nothing to look at.
        let left = full.watch.due(now) && full.watch.look(filled_screen(window), now).is_none();
        let ended = if left {
            Err(End::Left)
        } else {
            duplication.advance(now, || filled_screen(window) == Some(screen))
        };
        match ended {
            Ok(()) => return true,
            Err(End::Left) => {
                log::info!(
                    "a captured window no longer fills its screen: showing the window again"
                );
                full.watch.look(None, now);
            }
            // Not at every look from now on: each try stops the window's own capture.
            Err(End::Failed) => {
                log::warn!("the screen a captured window fills can no longer be duplicated");
                full.watch.refuse(screen, Refusal::Later, now);
            }
        }
        full.last = duplication.frame().cloned();
        full.duplication = None;
        self.resume();
        false
    }

    /// Starts the window's own capture again, after its screen's picture stood in for it: a
    /// session that was closed does not start again, so all of it is made anew.
    fn resume(&mut self) {
        let Some(full) = self.full.take() else {
            return;
        };
        let again = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
            // SAFETY: a window that closed meanwhile is an error from the call.
            .and_then(|interop| unsafe {
                interop.CreateForWindow::<GraphicsCaptureItem>(full.window)
            })
            .map_err(|error| MediaError::Capture(format!("CreateForWindow: {error}")))
            .and_then(|item| {
                Self::open(self.device.clone(), item, full.cursor, full.interval, true)
            });
        match again {
            Ok(mut screen) => {
                screen.window = self.window;
                screen.full = Some(full);
                // Drops, and so ends, what there was.
                *self = screen;
            }
            // The window is gone: the capture has ended.
            Err(_) => self.closed.store(true, Ordering::Relaxed),
        }
    }

    /// Takes the newest frame the pool holds, if there is a newer one.
    pub(super) fn advance(&mut self) {
        if self.duplicated() {
            return;
        }
        let mut newest = None;
        // No frame is an error with the code `S_OK`.
        while let Ok(frame) = self.pool.TryGetNextFrame() {
            if let Some(older) = newest.replace(frame) {
                let _ = older.Close();
            }
        }
        let Some(frame) = newest else {
            return;
        };
        let Some(picture) = self.picture(&frame) else {
            let _ = frame.Close();
            return;
        };
        let content = frame.ContentSize();
        let client = self.window.and_then(client_rect);
        let area = shown_area(picture.size(), content.as_ref().ok().copied(), client);
        let picture = self.cut(&picture, area).unwrap_or(picture);
        if let Some((shown, _)) = self.current.replace((frame, picture)) {
            // Gives the texture back to the pool.
            let _ = shown.Close();
        }
        if let Some(full) = self.full.as_mut() {
            full.last = None;
        }
        // The window or the display changed its size: the textures follow. The frames that are
        // out keep theirs.
        if let Ok(content) = content
            && content != self.size
            && content.Width > 0
            && content.Height > 0
            && self
                .pool
                .Recreate(&self.shared, FORMAT, BUFFERS, content)
                .is_ok()
        {
            self.size = content;
            self.pictures.clear();
        }
    }

    /// The part `area` of `picture`: the picture itself when that is all of it, otherwise a copy
    /// of the part. `None` when the copy cannot be made.
    fn cut(&mut self, picture: &Frame, area: RECT) -> Option<Frame> {
        let size = (
            (area.right - area.left) as u32,
            (area.bottom - area.top) as u32,
        );
        if area.left == 0 && area.top == 0 && size == picture.size() {
            self.copy = None;
            return Some(picture.clone());
        }
        if self
            .copy
            .as_ref()
            .is_none_or(|(_, copy)| copy.size() != size)
        {
            self.copy = None;
            let desc = D3D11_TEXTURE2D_DESC {
                Width: size.0,
                Height: size.1,
                MipLevels: 1,
                ArraySize: 1,
                Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                ..Default::default()
            };
            let (mut texture, mut view) = (None, None);
            // SAFETY: the description and the out pointers are locals; the texture is ours.
            unsafe {
                self.device
                    .CreateTexture2D(&desc, None, Some(&mut texture))
                    .ok()?;
                self.device
                    .CreateShaderResourceView(texture.as_ref()?, None, Some(&mut view))
                    .ok()?;
            }
            self.copy = Some((texture?, Frame::new(view?, size)));
        }
        let (texture, copy) = self.copy.as_ref()?;
        let source: ID3D11Texture2D = picture.texture()?;
        let part = D3D11_BOX {
            left: area.left as u32,
            top: area.top as u32,
            front: 0,
            right: area.right as u32,
            bottom: area.bottom as u32,
            back: 1,
        };
        // SAFETY: both textures are live textures of our device, of the same format, and the
        // box lies inside the source (`shown_area`) and fits the copy, which has its size. The
        // render thread is the one that calls this and draws with the context.
        unsafe {
            self.context
                .CopySubresourceRegion(texture, 0, 0, 0, 0, &source, 0, Some(&part));
        }
        Some(copy.clone())
    }

    /// `frame`'s texture as the compositor samples it.
    fn picture(&mut self, frame: &Direct3D11CaptureFrame) -> Option<Frame> {
        let surface: IDirect3DDxgiInterfaceAccess = frame.Surface().ok()?.cast().ok()?;
        // SAFETY: asks the surface for the texture it wraps.
        let texture: ID3D11Texture2D = unsafe { surface.GetInterface() }.ok()?;
        let address = texture.as_raw() as usize;
        // A view keeps its texture alive, so an address here is never another texture's.
        if let Some((_, picture)) = self.pictures.iter().find(|(known, _)| *known == address) {
            return Some(picture.clone());
        }
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        let mut view = None;
        // SAFETY: `texture` is a live texture of our device and the out pointers are locals.
        unsafe {
            texture.GetDesc(&mut desc);
            self.device
                .CreateShaderResourceView(&texture, None, Some(&mut view))
                .ok()?;
        }
        let picture = Frame::new(view?, (desc.Width, desc.Height));
        // The pool has `BUFFERS` textures; more than a few here would be a leak.
        if self.pictures.len() > BUFFERS as usize * 2 {
            self.pictures.clear();
        }
        self.pictures.push((address, picture.clone()));
        Some(picture)
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = self.item.RemoveClosed(self.closed_token);
        if let Some((frame, _)) = self.current.take() {
            let _ = frame.Close();
        }
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

/// The least time between two frames of a display that refreshes `refresh` times a second, for
/// a canvas of `fps`: the compositor then copies only the frames the canvas can show. `None`
/// when every refresh is wanted, or when the refresh rate is not known.
fn update_interval(refresh: u32, fps: u32) -> Option<TimeSpan> {
    // 0 and 1 are "the display's default rate".
    if refresh < 2 || fps == 0 || refresh <= fps {
        return None;
    }
    // Every `refreshes`th refresh is at least `fps` frames a second (144 Hz for 60: every
    // second one, 72 a second). Half a refresh less than that, so that a frame a little early
    // is not held back for a whole refresh more.
    //
    // shortcut: measured once, when the capture starts; a window dragged to a display with
    // another refresh rate keeps the old interval, which can cost frames (240 Hz to 144 Hz for
    // 60: 48 a second). Follow the window's display when that shows.
    let refreshes = i64::from(refresh / fps);
    let ticks = (2 * refreshes - 1) * 10_000_000 / (2 * i64::from(refresh));
    Some(TimeSpan { Duration: ticks })
}

/// Where `window`'s client area is in its captured picture, in physical pixels: relative to the
/// window's visible bounds, which is what Windows Graphics Capture captures of a window. `None`
/// when the system does not say.
fn client_rect(window: HWND) -> Option<RECT> {
    let (mut bounds, mut client, mut corner) = (RECT::default(), RECT::default(), POINT::default());
    // SAFETY: queries about a window handle, which may be stale: each then fails. The out values
    // are locals of the sizes given. The thread's DPI awareness is set back before returning.
    let known = unsafe {
        // Physical pixels, as the extended frame bounds always are, whatever the process is.
        let before = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let known = DwmGetWindowAttribute(
            window,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&raw mut bounds).cast(),
            size_of::<RECT>() as u32,
        )
        .is_ok()
            && GetClientRect(window, &mut client).is_ok()
            && ClientToScreen(window, &mut corner).as_bool();
        if !before.is_invalid() {
            SetThreadDpiAwarenessContext(before);
        }
        known
    };
    let (left, top) = (corner.x - bounds.left, corner.y - bounds.top);
    known.then_some(RECT {
        left,
        top,
        right: left + client.right,
        bottom: top + client.bottom,
    })
}

/// Asks the system something in physical pixels, whatever this process's DPI awareness is.
pub(super) fn physical<T>(ask: impl FnOnce() -> T) -> T {
    // SAFETY: no pointers; the thread's DPI awareness is set back before returning.
    unsafe {
        let before = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let answer = ask();
        if !before.is_invalid() {
            SetThreadDpiAwarenessContext(before);
        }
        answer
    }
}

/// Whether a window is drawn on the desktop: visible, not minimised, not on another virtual
/// desktop.
fn shown(window: HWND) -> bool {
    let mut cloaked = 0_u32;
    // SAFETY: queries about a window handle, which may be stale: each then fails. The out value
    // is a local of the size given.
    unsafe {
        // The compositor is asked last: most windows are not visible, and every window in
        // front of a full-screen one is asked about for every picture of its screen.
        IsWindowVisible(window).as_bool() && !IsIconic(window).as_bool() && {
            let _ = DwmGetWindowAttribute(
                window,
                DWMWA_CLOAKED,
                (&raw mut cloaked).cast(),
                size_of::<u32>() as u32,
            );
            cloaked == 0
        }
    }
}

/// Where a window is on the desktop, with its borders.
fn window_rect(window: HWND) -> Option<Rect> {
    let mut rect = RECT::default();
    // SAFETY: the out value is a local; a stale handle fails.
    unsafe { GetWindowRect(window, &mut rect) }.ok()?;
    Some(desktop_rect(rect))
}

fn desktop_rect(rect: RECT) -> Rect {
    Rect {
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
    }
}

/// The top-level window behind `after` in the order windows are drawn, or the frontmost one.
/// `FindWindowEx` and not `GetWindow`, which leaves out the windows the system keeps above all
/// others (a system dialog and what dims the screen behind it, a notification, the Start menu):
/// those are in a picture of the screen like any other window.
fn next_window(after: Option<HWND>) -> Option<HWND> {
    // SAFETY: a query with no names to look for; a stale handle fails.
    let next = unsafe { FindWindowExW(None, after, PCWSTR::null(), PCWSTR::null()) }.ok()?;
    (!next.is_invalid()).then_some(next)
}

/// The window `how` says of `window`: the one that owns it.
fn related(
    window: HWND,
    how: windows::Win32::UI::WindowsAndMessaging::GET_WINDOW_CMD,
) -> Option<HWND> {
    // SAFETY: a query about a window handle, which may be stale: it then fails.
    let other = unsafe { GetWindow(window, how) }.ok()?;
    (!other.is_invalid()).then_some(other)
}

/// The display `window` is on and where that is on the desktop. Asked within [`physical`].
fn display_of(window: HWND) -> Option<(HMONITOR, Rect)> {
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: asks which display a window is on, and takes any handle; the structure says its
    // size and outlives the call.
    let known = unsafe {
        let display = MonitorFromWindow(window, MONITOR_DEFAULTTONULL);
        (!display.is_invalid() && GetMonitorInfoW(display, &mut info).as_bool()).then_some(display)
    };
    known.map(|display| (display, desktop_rect(info.rcMonitor)))
}

/// Whether `window` has the size and place of its display, whatever is in front of it: StreamGG
/// itself is, while its user chooses a game.
fn covers_screen(window: HWND) -> bool {
    shown(window)
        && physical(|| {
            display_of(window).is_some_and(|(_, screen)| window_rect(window) == Some(screen))
        })
}

/// The screen `window` fills, as [`fills`] says it: a picture of that screen is then a picture
/// of the window.
fn filled_screen(window: HWND) -> Option<usize> {
    if !shown(window) {
        return None;
    }
    physical(|| {
        let (display, screen) = display_of(window)?;
        // From the frontmost window down to this one. Never without an end, should the order
        // change while it is read: a window that is never reached has all others in front.
        let above = std::iter::successors(next_window(None), |other| next_window(Some(*other)))
            .take(4096)
            .take_while(|other| *other != window)
            .filter(|other| shown(*other))
            .filter_map(|other| {
                // SAFETY: a query about a window handle, which may be stale: it then says 0.
                let style = unsafe { GetWindowLongW(other, GWL_EXSTYLE) } as u32;
                let overlay = WS_EX_TRANSPARENT.0 | WS_EX_LAYERED.0;
                Some(Above {
                    rect: window_rect(other)?,
                    // Its owner, or its owner's owner: a dialog of a dialog.
                    owned: std::iter::successors(related(other, GW_OWNER), |owner| {
                        related(*owner, GW_OWNER)
                    })
                    .take(8)
                    .any(|owner| owner == window),
                    click_through: style & overlay == overlay,
                })
            });
        fills(window_rect(window)?, screen, above).then_some(display.0 as usize)
    })
}

/// The part of a captured texture of `texture` pixels that is shown: what the frame holds of its
/// `content` (the pool's texture is larger while a window grows), cut to `client` (the window's
/// client area, as [`client_rect`] finds it) when that is given and shows something. Never empty.
fn shown_area(texture: (u32, u32), content: Option<SizeInt32>, client: Option<RECT>) -> RECT {
    let (width, height) = (texture.0 as i32, texture.1 as i32);
    let content = content.filter(|size| size.Width > 0 && size.Height > 0);
    let mut area = RECT {
        left: 0,
        top: 0,
        right: content.map_or(width, |size| size.Width.min(width)),
        bottom: content.map_or(height, |size| size.Height.min(height)),
    };
    if let Some(client) = client {
        let cut = RECT {
            left: client.left.max(area.left),
            top: client.top.max(area.top),
            right: client.right.min(area.right),
            bottom: client.bottom.min(area.bottom),
        };
        // A minimised window's client area is empty: the whole picture rather than nothing.
        if cut.right > cut.left && cut.bottom > cut.top {
            area = cut;
        }
    }
    area
}

/// The least time between two frames of a picture that is on no display (a browser source's page)
/// for a canvas of `fps`: the compositor paces it at the primary display's refresh rate.
pub(super) fn offscreen_interval(fps: u32) -> Option<TimeSpan> {
    let refresh = find_display("")
        .and_then(device_name)
        .map_or(0, |(name, _)| mode(&name).1);
    update_interval(refresh, fps)
}

/// The text of a NUL-terminated UTF-16 buffer.
fn text(units: &[u16]) -> String {
    let length = units.iter().position(|unit| *unit == 0);
    String::from_utf16_lossy(&units[..length.unwrap_or(units.len())])
}

/// A display's name in the system (`\\.\DISPLAY1`).
type DeviceName = [u16; 32];

fn displays() -> Vec<HMONITOR> {
    unsafe extern "system" fn add(handle: HMONITOR, _: HDC, _: *mut RECT, handles: LPARAM) -> BOOL {
        // SAFETY: `handles` is the list `EnumDisplayMonitors` was given below, which is not
        // touched otherwise while the enumeration runs.
        unsafe { (*(handles.0 as *mut Vec<HMONITOR>)).push(handle) };
        true.into()
    }
    let mut handles: Vec<HMONITOR> = Vec::new();
    // SAFETY: `add` gets the list back as the last argument, and only during this call.
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(add), LPARAM(&raw mut handles as isize));
    }
    handles
}

/// A display's name, and whether it is the primary one.
fn device_name(display: HMONITOR) -> Option<(DeviceName, bool)> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: the structure says its size and outlives the call; a stale handle fails.
    let known = unsafe { GetMonitorInfoW(display, (&raw mut info).cast()) };
    known
        .as_bool()
        .then_some((info.szDevice, info.monitorInfo.dwFlags & PRIMARY != 0))
}

/// The device interface path of a display's monitor: what `monitor_id` holds.
fn interface_path(name: &DeviceName) -> String {
    let mut device = DISPLAY_DEVICEW {
        cb: size_of::<DISPLAY_DEVICEW>() as u32,
        ..Default::default()
    };
    // SAFETY: the structure says its size and outlives the call; the name is NUL-terminated.
    unsafe {
        let _ = EnumDisplayDevicesW(PCWSTR(name.as_ptr()), 0, &mut device, INTERFACE_NAME);
    }
    text(&device.DeviceID)
}

/// A display's size in physical pixels and its refresh rate in hertz (0 when not known). Not
/// the monitor rectangle: that is in the units of this process' DPI awareness.
fn mode(name: &DeviceName) -> ((u32, u32), u32) {
    let mut mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: the structure says its size and outlives the call; the name is NUL-terminated.
    unsafe {
        let _ = EnumDisplaySettingsW(PCWSTR(name.as_ptr()), ENUM_CURRENT_SETTINGS, &mut mode);
    }
    (
        (mode.dmPelsWidth, mode.dmPelsHeight),
        mode.dmDisplayFrequency,
    )
}

/// The display `monitor_id` names; the primary one when it names none.
fn find_display(id: &str) -> Option<HMONITOR> {
    if id.is_empty() {
        // SAFETY: no pointers. The primary display is the one at the origin.
        return Some(unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) });
    }
    displays().into_iter().find(|display| {
        device_name(*display)
            .is_some_and(|(name, _)| interface_path(&name).eq_ignore_ascii_case(id))
    })
}

/// The top-level windows a user would call windows: visible, on this desktop, nobody's tool or
/// dialog.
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
    handles.retain(|handle| {
        let mut cloaked = 0_u32;
        // SAFETY: queries about a window handle, which may be stale: each then fails. The out
        // value is a local of the size given.
        unsafe {
            let tool = GetWindowLongW(*handle, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0;
            let owned = GetWindow(*handle, GW_OWNER).is_ok_and(|owner| !owner.is_invalid());
            // Cloaked: on another virtual desktop, or a suspended app's window.
            let _ = DwmGetWindowAttribute(
                *handle,
                DWMWA_CLOAKED,
                (&raw mut cloaked).cast(),
                size_of::<u32>() as u32,
            );
            IsWindowVisible(*handle).as_bool() && !tool && !owned && cloaked == 0
        }
    });
    handles
}

/// A window's title and class. `None` for a window without a title.
fn title_and_class(window: HWND) -> Option<(String, String)> {
    let mut title = [0_u16; 512];
    let mut class = [0_u16; 256];
    // SAFETY: the buffers are locals of the sizes given; a stale handle yields nothing.
    unsafe {
        if GetWindowTextW(window, &mut title) <= 0 {
            return None;
        }
        GetClassNameW(window, &mut class);
    }
    Some((text(&title), text(&class)))
}

/// The path of the program that owns `window`; empty when the system does not say. Opens the
/// process, so it is asked only for a window that is otherwise the one.
///
/// The right asked for only tells what the system knows of a process, as Task Manager does. Never
/// ask a game for more (its memory, its modules): anti-cheat software looks for that.
fn program(window: HWND) -> String {
    let mut process = 0;
    let mut path = [0_u16; MAX_PATH as usize];
    let mut length = path.len() as u32;
    // SAFETY: the out pointers are locals, `length` is the buffer's size in characters, and the
    // process handle is closed before returning.
    unsafe {
        GetWindowThreadProcessId(window, Some(&mut process));
        let Ok(handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process) else {
            return String::new();
        };
        let named = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut length,
        );
        let _ = CloseHandle(handle);
        if named.is_err() {
            return String::new();
        }
    }
    String::from_utf16_lossy(&path[..length as usize])
}

/// The file name of the program that owns `window`; empty when the system does not say.
fn executable(window: HWND) -> String {
    games::file_name(&program(window)).to_owned()
}

/// The programs Windows itself has recorded as games on this account, by path: what the Game Bar
/// goes by. Not documented, so only one sign among others; none when it is not there.
fn recorded_games() -> Vec<String> {
    let mut games = Vec::new();
    let mut key = HKEY::default();
    // SAFETY: the names are NUL-terminated literals or buffers the system filled, each buffer is
    // a local passed with its size, and the key is closed after its last use.
    unsafe {
        let children = w!(r"System\GameConfigStore\Children");
        if RegOpenKeyExW(HKEY_CURRENT_USER, children, None, KEY_READ, &mut key).is_err() {
            return games;
        }
        for index in 0.. {
            // The longest name of a key, and its NUL.
            let mut name = [0_u16; 256];
            let mut length = name.len() as u32;
            let name = PWSTR(name.as_mut_ptr());
            if RegEnumKeyExW(key, index, Some(name), &mut length, None, None, None, None).is_err() {
                break;
            }
            let mut path = [0_u16; MAX_PATH as usize];
            let mut bytes = size_of_val(&path) as u32;
            let read = RegGetValueW(
                key,
                PCWSTR(name.0),
                w!("MatchedExeFullPath"),
                RRF_RT_REG_SZ,
                None,
                Some(path.as_mut_ptr().cast()),
                Some(&mut bytes),
            );
            // Most records are of games Windows knows of but never saw here: without a path.
            if read.is_ok() {
                games.push(text(&path));
            }
        }
        let _ = RegCloseKey(key);
    }
    games
}

/// The window each `window` setting was last found to mean, as the address in its handle.
///
/// A picked window keeps its handle for as long as it is open, while its title changes with the
/// tab or the document it shows. A capture ends whenever no drawn picture shows its source (a
/// switch to another scene), and without this the next start would not find the window under
/// its old title. Only for this run of the app: after a restart the settings alone decide.
static FOUND: Mutex<Vec<(String, usize)>> = Mutex::new(Vec::new());

/// Whether a window remembered for `wanted` is still the one meant: it has not become another
/// program's, or another kind of window of the same program (a handle can be given out again
/// after its window closed).
fn still_meant(wanted: &Wanted, class: &str, executable: &str) -> bool {
    class == wanted.class && executable.eq_ignore_ascii_case(&wanted.executable)
}

/// The window `wanted` means: the one it meant before while that is open, otherwise the open
/// window that fits best, of equals the one in front.
fn find_window(wanted: &Wanted) -> Option<HWND> {
    let found = || FOUND.lock().unwrap_or_else(PoisonError::into_inner);
    let known = |(setting, _): &(String, usize)| *setting == wanted.setting;
    let before = found()
        .iter()
        .find(|entry| known(entry))
        .map(|entry| entry.1);
    if let Some(address) = before {
        let window = HWND(address as *mut c_void);
        // SAFETY: asks whether a handle names a window; any value may be asked about.
        let open = unsafe { IsWindow(Some(window)) }.as_bool();
        if open
            && let Some((_, class)) = title_and_class(window)
            && still_meant(wanted, &class, &executable(window))
        {
            return Some(window);
        }
    }

    let mut best: Option<(u32, HWND)> = None;
    // Front to back.
    for window in windows() {
        let Some((title, class)) = title_and_class(window) else {
            continue;
        };
        let Some(fit) = fit(wanted, &title, &class) else {
            continue;
        };
        if best.is_none_or(|(known, _)| fit > known)
            && executable(window).eq_ignore_ascii_case(&wanted.executable)
        {
            best = Some((fit, window));
        }
    }
    let (_, window) = best?;
    let mut found = found();
    found.retain(|entry| !known(entry));
    // A handful of window sources at most; settings that are no longer used fall out.
    if found.len() >= 64 {
        found.remove(0);
    }
    found.push((wanted.setting.clone(), window.0 as usize));
    Some(window)
}

/// The displays a new source could capture.
pub(super) fn listed_displays() -> Vec<CaptureDevice> {
    let device = |display: HMONITOR| {
        let (name, primary) = device_name(display)?;
        let ((width, height), _) = mode(&name);
        Some(CaptureDevice {
            game: false,
            id: interface_path(&name),
            name: format!(
                "Display {}: {width}x{height}{}",
                // 1 for `\\.\DISPLAY1`.
                text(&name).trim_start_matches(r"\\.\DISPLAY"),
                if primary { " (primary)" } else { "" }
            ),
        })
    };
    displays().into_iter().filter_map(device).collect()
}

/// The windows a new source of `kind` (a window, a game, the audio of an application) could capture.
pub(super) fn listed_windows(kind: SourceKind) -> Vec<CaptureDevice> {
    let games = (kind == SourceKind::Game).then(recorded_games);
    let device = |window: HWND| {
        let (title, class) = title_and_class(window)?;
        let program = program(window);
        let executable = games::file_name(&program);
        Some(CaptureDevice {
            game: games
                .as_ref()
                .is_some_and(|games| games::is_game(&program, games, || covers_screen(window))),
            id: [&title, &class, executable].map(encode).join(":"),
            name: format!("[{executable}]: {title}"),
        })
    };
    windows().into_iter().filter_map(device).collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn window(setting: &str, priority: Option<i64>) -> Result<Target, MediaError> {
        let mut settings = json!({ "window": setting });
        if let Some(priority) = priority {
            settings["priority"] = json!(priority);
        }
        target(WINDOW, settings.as_object().unwrap())
    }

    fn wanted(setting: &str, priority: Option<i64>) -> Wanted {
        match window(setting, priority) {
            Ok(Target::Window(wanted)) => wanted,
            other => panic!("not a window: {other:?}"),
        }
    }

    #[test]
    fn a_window_setting_keeps_colons_and_hashes_of_its_parts() {
        let parts = ["C:\\notes #3A.txt - Editor", "Editor#Class", "editor.exe"];
        let setting = parts.map(encode).join(":");
        assert_eq!(
            setting,
            "C#3A\\notes #223A.txt - Editor:Editor#22Class:editor.exe"
        );
        let read = wanted(&setting, None);
        assert_eq!([&read.title, &read.class, &read.executable], parts);
        assert!(matches!(
            window("only:two", None),
            Err(MediaError::Capture(_))
        ));
        assert!(matches!(window("", None), Err(MediaError::Capture(_))));
    }

    #[test]
    fn settings_without_a_display_mean_the_primary_one() {
        let display = |settings: serde_json::Value| target(DISPLAY, settings.as_object().unwrap());
        assert_eq!(display(json!({})).unwrap(), Target::Display(String::new()));
        assert_eq!(
            display(json!({ "monitor_id": r"\\?\DISPLAY#X" })).unwrap(),
            Target::Display(r"\\?\DISPLAY#X".into())
        );
        assert!(matches!(
            target("dshow_input", &Settings::new()),
            Err(MediaError::Unsupported(_))
        ));
        // A game names its window like a window source does.
        let game = json!({ "window": "Game:UnityWndClass:game.exe", "priority": 2 });
        let read = target(GAME, game.as_object().unwrap()).unwrap();
        assert!(
            matches!(read, Target::Window(ref wanted) if wanted.executable == "game.exe" && wanted.must == Must::Program)
        );
    }

    #[test]
    fn another_window_of_the_program_is_taken_only_when_the_settings_say_so() {
        let setting = "Inbox:Mail:mail.exe";
        // Without a priority, and with priority 0, the title decides.
        for by_title in [wanted(setting, None), wanted(setting, Some(0))] {
            assert_eq!(by_title.must, Must::Title);
            assert_eq!(fit(&by_title, "Inbox", "Mail"), Some(3));
            assert_eq!(fit(&by_title, "Inbox", "Dialog"), Some(1));
            assert_eq!(fit(&by_title, "Sent", "Mail"), None);
            assert_eq!(fit(&by_title, "Sent", "Dialog"), None);
        }
        let by_class = wanted(setting, Some(1));
        assert_eq!(fit(&by_class, "Inbox", "Mail"), Some(3));
        assert_eq!(fit(&by_class, "Sent", "Mail"), Some(2));
        assert_eq!(fit(&by_class, "Inbox", "Dialog"), None);
        assert_eq!(fit(&by_class, "Sent", "Dialog"), None);
        // Priority 2 asks for any window of the program, and prefers the same one.
        let by_program = wanted(setting, Some(2));
        assert_eq!(fit(&by_program, "Inbox", "Mail"), Some(3));
        assert_eq!(fit(&by_program, "Sent", "Dialog"), Some(0));
        // Not when the program has no name: that would be any window whose program is hidden.
        let nameless = wanted("Inbox:Mail:", Some(2));
        assert_eq!(fit(&nameless, "Sent", "Dialog"), None);
        assert_eq!(fit(&nameless, "Sent", "Mail"), Some(2));
    }

    #[test]
    fn a_remembered_window_is_kept_while_it_is_the_same_program_and_class() {
        // Remembered as "Inbox"; the title is whatever the window shows by now.
        let picked = wanted("Inbox:Mail:mail.exe", None);
        assert!(still_meant(&picked, "Mail", "MAIL.EXE"));
        // The handle went to another window since.
        assert!(!still_meant(&picked, "Dialog", "mail.exe"));
        assert!(!still_meant(&picked, "Mail", "other.exe"));
    }

    #[test]
    fn the_pointer_is_captured_unless_the_settings_say_no() {
        let read = |settings: serde_json::Value| cursor(settings.as_object().unwrap());
        assert!(read(json!({})));
        assert!(!read(json!({ "cursor": false })));
        assert!(!read(json!({ "capture_cursor": false })));
    }

    #[test]
    fn a_window_is_shown_without_its_title_bar_and_borders() {
        let rect = |left, top, right, bottom| RECT {
            left,
            top,
            right,
            bottom,
        };
        let size = |width, height| {
            Some(SizeInt32 {
                Width: width,
                Height: height,
            })
        };
        // A window of 800x600 visible pixels with a 31-pixel title bar and 1-pixel borders.
        let client = Some(rect(1, 31, 799, 599));
        assert_eq!(
            shown_area((800, 600), size(800, 600), client),
            rect(1, 31, 799, 599)
        );
        // Without a client area (a display, or the setting off): all the frame holds.
        assert_eq!(
            shown_area((800, 600), size(800, 600), None),
            rect(0, 0, 800, 600)
        );
        // A borderless game: the client area is the whole window.
        assert_eq!(
            shown_area((1920, 1080), size(1920, 1080), Some(rect(0, 0, 1920, 1080))),
            rect(0, 0, 1920, 1080)
        );
        // Maximised: the client area reaches past the visible bounds, and is cut to them.
        assert_eq!(
            shown_area(
                (3440, 1392),
                size(3440, 1392),
                Some(rect(-8, 23, 3448, 1400))
            ),
            rect(0, 23, 3440, 1392)
        );
        // The window grew: the pool's texture is the old, smaller one until it is made again.
        assert_eq!(
            shown_area((800, 600), size(1000, 700), client),
            rect(1, 31, 799, 599)
        );
        // It shrank: the texture is larger than what the frame holds.
        assert_eq!(
            shown_area((800, 600), size(400, 300), client),
            rect(1, 31, 400, 300)
        );
        // Minimised: the client area is empty, so the frame is shown whole.
        assert_eq!(
            shown_area((800, 600), size(800, 600), Some(rect(1, 31, 1, 31))),
            rect(0, 0, 800, 600)
        );
    }

    #[test]
    fn a_window_shows_its_client_area_unless_the_settings_say_no() {
        let read = |obs_id, settings: serde_json::Value| {
            client_area(obs_id, settings.as_object().unwrap())
        };
        assert!(read(WINDOW, json!({})));
        assert!(!read(WINDOW, json!({ "client_area": false })));
        assert!(read(GAME, json!({ "client_area": false })));
        assert!(!read(DISPLAY, json!({})));
    }

    #[test]
    fn a_fast_display_is_asked_for_the_frames_the_canvas_shows() {
        let milliseconds = |refresh, fps| {
            update_interval(refresh, fps).map(|interval| interval.Duration as f64 / 10_000.0)
        };
        // Every third refresh of 180 Hz, with half a refresh to spare.
        assert_eq!(milliseconds(180, 60).map(f64::round), Some(14.0));
        // Every second refresh of 144 Hz: 72 frames a second, not 48.
        assert_eq!(milliseconds(144, 60).map(f64::round), Some(10.0));
        assert_eq!(milliseconds(60, 60), None);
        assert_eq!(milliseconds(0, 60), None);
    }
}
