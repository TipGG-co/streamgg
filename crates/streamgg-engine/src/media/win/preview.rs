//! A preview: a flip-model swap chain shown where the shell placed its child window.
//!
//! Not a swap chain *of* that window: the app window's WebView covers its child windows, and
//! WebView2 lets see through it only to what DirectComposition puts below the child windows of
//! the app window. So every preview is a visual of one composition target on the app window, kept
//! beneath its child windows, at the place of the shell's child window, which only says where.

use std::ptr::NonNull;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, POINT, RECT, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11RenderTargetView, ID3D11Texture2D};
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_PRESENT, DXGI_SCALING_STRETCH,
    DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
    DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory2, IDXGISwapChain1, IDXGISwapChain2,
};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, GA_ROOT, GetAncestor, GetWindowRect, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_POPUP,
};
use windows::core::{Interface, w};

use super::gpu::{Canvas, Gpu, Layer};
use super::os;
use crate::media::{MediaError, NativeView};

/// A surface in a view of the app window. `Send`: made and dropped on the main thread, drawn on
/// the render thread.
pub(crate) struct Preview {
    /// The shell's view: where a swap chain of another device goes when this one's is gone.
    window: HWND,
    /// `None` between a device that went and a swap chain on the next (`rebind`): nothing is
    /// shown then.
    chain: Option<Chain>,
    /// The back buffer; `None` until the first frame after the buffers changed.
    target: Option<ID3D11RenderTargetView>,
    size: (u32, u32),
    /// Whether a failed present was reported, so that it is reported once.
    complained: bool,
}

/// The swap chain of a preview, on one device.
struct Chain {
    swap_chain: IDXGISwapChain1,
    /// Signalled while the swap chain takes a frame at once. `Present` waits when it has a
    /// frame queued that the display has not shown yet (the canvas is faster than the display,
    /// or the GPU is behind); a frame for which this is not signalled is not presented.
    ready: HANDLE,
    /// The swap chain's visual in the app window's composition.
    visual: IDCompositionVisual,
    /// Where the visual is, in device pixels from the app window's client area.
    offset: (i32, i32),
}

// SAFETY: the swap chain and the view of its buffer are free-threaded, `ready` is a handle to a
// kernel object, which any thread may wait on and close, the window's handle is only ever asked
// where the window is, which any thread may ask, and the composition objects are only touched
// with the lock of `COMPOSITION` held.
unsafe impl Send for Preview {}

impl Drop for Chain {
    fn drop(&mut self) {
        Composition::remove(&self.visual);
        // SAFETY: the handle the swap chain gave us in `Chain::new`, closed once.
        unsafe {
            let _ = CloseHandle(self.ready);
        }
    }
}

/// The composition of the app window: one target below its child windows, one visual per
/// preview in it. A window has one such target, and the previews share it.
struct Composition {
    device: IDCompositionDevice,
    /// The app window.
    window: HWND,
    _target: IDCompositionTarget,
    /// The visual the previews' visuals are in.
    root: IDCompositionVisual,
    /// How many previews are in it; the composition goes with the last one.
    previews: usize,
}

// SAFETY: DirectComposition objects may be used from any thread one at a time, which the lock
// of `COMPOSITION` makes sure of.
unsafe impl Send for Composition {}

static COMPOSITION: Mutex<Option<Composition>> = Mutex::new(None);

impl Composition {
    /// Runs `work` with the composition of `window`, made first if there is none.
    fn with<T>(
        window: HWND,
        work: impl FnOnce(&mut Composition) -> windows::core::Result<T>,
    ) -> Result<T, MediaError> {
        let mut shared = COMPOSITION.lock().unwrap_or_else(PoisonError::into_inner);
        // shortcut: one app window has previews at a time; a preview in
        // another window (the tests' offscreen views) replaces the composition. Keep one per
        // window if the app ever shows previews in two windows.
        if shared.as_ref().is_none_or(|shared| shared.window != window) {
            // SAFETY: `window` is a live window (the contract of `NativeView::new`); the device
            // needs no Direct3D device to show swap chains.
            let made = unsafe {
                let device: IDCompositionDevice = DCompositionCreateDevice(None::<&IDXGIDevice>)
                    .map_err(os("DCompositionCreateDevice"))?;
                // Not topmost: below the child windows, which are the WebView.
                let target = device
                    .CreateTargetForHwnd(window, false)
                    .map_err(os("IDCompositionDevice::CreateTargetForHwnd"))?;
                let root = device.CreateVisual().map_err(os("CreateVisual"))?;
                target.SetRoot(&root).map_err(os("SetRoot"))?;
                Composition {
                    device,
                    window,
                    _target: target,
                    root,
                    previews: 0,
                }
            };
            *shared = Some(made);
        }
        let composition = shared.as_mut().expect("made above");
        let result = work(composition).map_err(os("DirectComposition"));
        // SAFETY: commits what `work` did to objects of this device.
        let _ = unsafe { composition.device.Commit() };
        result
    }

    /// Takes a preview's visual out; the last one takes the composition with it.
    fn remove(visual: &IDCompositionVisual) {
        let mut shared = COMPOSITION.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(composition) = shared.as_mut() else {
            return;
        };
        // SAFETY: a visual of this device, in its root visual.
        unsafe {
            let _ = composition.root.RemoveVisual(visual);
            let _ = composition.device.Commit();
        }
        composition.previews = composition.previews.saturating_sub(1);
        if composition.previews == 0 {
            *shared = None;
        }
    }
}

/// Where the shell's child `window` is, in device pixels from the app window's client area.
fn offset(window: HWND, app: HWND) -> (i32, i32) {
    let mut rect = RECT::default();
    // SAFETY: questions about two windows with locals as answers; a window that is gone leaves
    // the answers at zero.
    unsafe {
        let _ = GetWindowRect(window, &mut rect);
        let mut corner = POINT {
            x: rect.left,
            y: rect.top,
        };
        let _ = ScreenToClient(app, &mut corner);
        (corner.x, corner.y)
    }
}

impl Chain {
    /// A swap chain of `gpu`'s device for `window`, `size` pixels.
    fn new(gpu: &Gpu, window: HWND, size: (u32, u32)) -> Result<Self, MediaError> {
        // SAFETY: `window` is a live window (the contract of `NativeView::new`), the device is
        // ours, and the description and the out value are locals valid for their calls.
        unsafe {
            let device: IDXGIDevice = gpu.device.cast().map_err(os("IDXGIDevice"))?;
            let adapter = device.GetAdapter().map_err(os("IDXGIDevice::GetAdapter"))?;
            let factory: IDXGIFactory2 = adapter.GetParent().map_err(os("IDXGIFactory2"))?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: size.0,
                Height: size.1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                // The one on the display, the one queued behind it and the one drawn into.
                BufferCount: 3,
                // Between a resize of the view and the next frame the old picture is stretched.
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: FLAGS.0 as u32,
                ..Default::default()
            };
            let swap_chain = factory
                .CreateSwapChainForComposition(&gpu.device, &desc, None)
                .map_err(os("CreateSwapChainForComposition"))?;
            let latency: IDXGISwapChain2 = swap_chain.cast().map_err(os("IDXGISwapChain2"))?;
            // One frame queued at most: a preview shows the newest picture, not a backlog.
            latency
                .SetMaximumFrameLatency(1)
                .map_err(os("SetMaximumFrameLatency"))?;
            let ready = latency.GetFrameLatencyWaitableObject();
            if ready.is_invalid() {
                return Err(MediaError::Platform(
                    "GetFrameLatencyWaitableObject: no handle".into(),
                ));
            }
            let app = GetAncestor(window, GA_ROOT);
            let at = offset(window, app);
            let visual = Composition::with(app, |composition| {
                let visual = composition.device.CreateVisual()?;
                visual.SetContent(&swap_chain)?;
                visual.SetOffsetX2(at.0 as f32)?;
                visual.SetOffsetY2(at.1 as f32)?;
                composition.root.AddVisual(&visual, true, None)?;
                composition.previews += 1;
                Ok(visual)
            });
            let visual = match visual {
                Ok(visual) => visual,
                Err(error) => {
                    let _ = CloseHandle(ready);
                    return Err(error);
                }
            };
            Ok(Self {
                swap_chain,
                ready,
                visual,
                offset: at,
            })
        }
    }
}

impl Preview {
    pub(crate) fn new(gpu: &Gpu, view: NativeView, size: (u32, u32)) -> Result<Self, MediaError> {
        let size = (size.0.max(1), size.1.max(1));
        let window = HWND(view.as_ptr());
        let chain = match Chain::new(gpu, window, size) {
            Ok(chain) => Some(chain),
            // The device is gone and the render thread is about to make a new one: `rebind`
            // makes the swap chain on that.
            Err(_) if gpu.lost() => None,
            Err(error) => return Err(error),
        };
        Ok(Self {
            window,
            chain,
            target: None,
            size,
            complained: false,
        })
    }

    /// Shows the canvases of `gpu` from the next frame on: the device the swap chain was made
    /// on is gone. On the render thread: DXGI is free-threaded and makes a swap chain for a
    /// window of another thread, and the shell does nothing with the view but place it.
    ///
    /// A window has one flip-model swap chain at a time, so the old one goes first, and for
    /// good: Direct3D 11 destroys what was released when its context is next flushed, not
    /// before. When no swap chain can be made on `gpu` the preview is left without one, shows
    /// nothing, and can be bound again.
    pub(crate) fn rebind(&mut self, gpu: &Gpu) -> Result<(), MediaError> {
        self.target = None;
        if let Some(old) = self.chain.take() {
            // SAFETY: asks the swap chain for the device it was made on, releases the swap
            // chain and flushes that device's context, which is protected against the other
            // threads that use it. Nothing of the swap chain is bound: the compositor unbinds
            // the render target after every draw. A device that is gone takes both calls.
            unsafe {
                let device = old.swap_chain.GetDevice::<ID3D11Device>();
                drop(old);
                if let Ok(context) = device.and_then(|device| device.GetImmediateContext()) {
                    context.Flush();
                }
            }
        }
        self.chain = Some(Chain::new(gpu, self.window, self.size)?);
        self.complained = false;
        Ok(())
    }

    /// The size of the view in device pixels, as last told.
    pub(crate) fn size(&self) -> (u32, u32) {
        self.size
    }

    /// The view is `size` device pixels now.
    pub(crate) fn resize(&mut self, size: (u32, u32)) {
        let size = (size.0.max(1), size.1.max(1));
        if size == self.size {
            return;
        }
        let Some(chain) = &self.chain else {
            // The swap chain that is made next has this size.
            self.size = size;
            return;
        };
        // The buffers cannot change while a view of one exists.
        self.target = None;
        // SAFETY: no view of a buffer is left: ours is dropped above, and the compositor
        // unbinds the render target after every draw.
        let resized = unsafe {
            chain
                .swap_chain
                .ResizeBuffers(0, size.0, size.1, DXGI_FORMAT_UNKNOWN, FLAGS)
        };
        match resized {
            Ok(()) => self.size = size,
            Err(error) => log::warn!("the preview keeps its size: {error}"),
        }
    }

    /// Shows `canvas`, scaled to the whole view. Never waits for the display: a frame the swap
    /// chain has no room for is left out. `_due`, the frame's due time, is for the benchmark's
    /// timing on macOS.
    pub(crate) fn present(&mut self, gpu: &Gpu, canvas: &Canvas, _due: Instant) {
        let Some(chain) = &mut self.chain else {
            return;
        };
        // The shell moves its window when the layout changes; the visual follows.
        // SAFETY: asks for the app window of a live window.
        let app = unsafe { GetAncestor(self.window, GA_ROOT) };
        let at = offset(self.window, app);
        if at != chain.offset {
            chain.offset = at;
            let visual = &chain.visual;
            // SAFETY: a visual of the composition, with its lock held.
            let _ = Composition::with(app, |_| unsafe {
                visual.SetOffsetX2(at.0 as f32)?;
                visual.SetOffsetY2(at.1 as f32)
            });
        }
        let chain = &*chain;
        if self.target.is_none() {
            // SAFETY: buffer 0 of a flip-model swap chain is always its current back buffer,
            // a texture of our device; the out value is a local.
            unsafe {
                let Ok(buffer) = chain.swap_chain.GetBuffer::<ID3D11Texture2D>(0) else {
                    return;
                };
                let _ = gpu
                    .device
                    .CreateRenderTargetView(&buffer, None, Some(&mut self.target));
            }
        }
        let Some(target) = &self.target else {
            return;
        };
        // Asked last before the frame is drawn: the signal is used up by asking, and comes
        // again only after a present.
        // SAFETY: a wait of no length on the swap chain's own handle.
        if unsafe { WaitForSingleObject(chain.ready, 0) } != WAIT_OBJECT_0 {
            return;
        }
        let (width, height) = (self.size.0 as f32, self.size.1 as f32);
        let whole = Layer {
            picture: Some(&canvas.picture),
            corners: [[0.0, 0.0], [width, 0.0], [width, height], [0.0, height]],
            uv: [0.0, 0.0, 1.0, 1.0],
            color: [1.0; 4],
            outline: crate::media::Outline::PLAIN,
        };
        gpu.draw(target, self.size, std::iter::once(whole));
        // SAFETY: a present without a sync interval, into a swap chain that said it has room.
        let presented = unsafe { chain.swap_chain.Present(0, DXGI_PRESENT(0)) };
        if presented == DXGI_ERROR_DEVICE_REMOVED || presented == DXGI_ERROR_DEVICE_RESET {
            gpu.report_lost(presented);
        } else if presented.is_err() && !self.complained {
            // A status (the window is hidden, for example) is no error.
            self.complained = true;
            log::warn!("a preview is not shown: {}", presented.message());
        }
    }
}

/// The same flags when the buffers are resized as when they were made. No tearing: the
/// compositor shows a composition swap chain, never the display directly.
const FLAGS: DXGI_SWAP_CHAIN_FLAG = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT;

/// A view in no window, `size` device pixels, for the tests: a preview draws into it and nothing
/// shows it. `None` when the system has no place for one (no desktop). Main thread only.
pub(crate) fn offscreen_view(size: (u32, u32)) -> Option<NativeView> {
    // SAFETY: creates a window of a system class with constant strings; it is never shown and
    // never destroyed, which is what the caller is promised.
    let window = unsafe {
        CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            w!("STATIC"),
            w!(""),
            WS_POPUP,
            0,
            0,
            size.0 as i32,
            size.1 as i32,
            None,
            None,
            None,
            None,
        )
    };
    let window = NonNull::new(window.ok()?.0)?;
    // SAFETY: a window handle that lives as long as the process.
    Some(unsafe { NativeView::new(window) })
}
