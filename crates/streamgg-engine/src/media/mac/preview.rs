//! The preview: a `CAMetalLayer` in the view the shell placed below the WebView.
//!
//! `CAMetalLayer::nextDrawable` waits, for up to a second, while the layer has no drawable to
//! give: while nobody takes its frames because the window is covered or minimised or the display
//! sleeps. Nothing tells beforehand whether it will wait, so the render thread never calls it. A
//! queue of the preview's own fetches the drawable of the next frame ahead of time; the render
//! thread draws into the one that is ready and skips the frame when none is.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use block2::RcBlock;
use dispatch2::{DispatchQoS, DispatchQueue, DispatchQueueAttr, DispatchRetained};
use dispatch2::{GlobalQueueIdentifier, MainThreadBound};
use objc2::MainThreadMarker;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_app_kit::NSView;
use objc2_core_foundation::CGSize;
use objc2_core_graphics::{CGColorSpace, kCGColorSpaceSRGB};
use objc2_foundation::{NSPoint, NSRect, NSSize};
use objc2_metal::{
    MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue, MTLDevice, MTLDrawable, MTLLoadAction,
    MTLPixelFormat, MTLRenderPassDescriptor, MTLStoreAction,
};
use objc2_quartz_core::{CACurrentMediaTime, CAMetalDrawable, CAMetalLayer, CATransaction};

use super::super::{MediaError, NativeView, probe};
use super::gpu::{Canvas, Gpu, WHOLE};

fn drawable_size(size: (u32, u32)) -> CGSize {
    CGSize::new(f64::from(size.0.max(1)), f64::from(size.1.max(1)))
}

/// What the render thread and the fetching queue hand each other.
struct Handover {
    /// The drawable of the next frame, when the layer had one.
    ready: Option<Retained<ProtocolObject<dyn CAMetalDrawable>>>,
    /// The drawable size the view has now, and the one the layer was given.
    size: (u32, u32),
    applied: (u32, u32),
    /// The device the layer is to hand out drawables of from now on, until the queue has given
    /// it to the layer (`Preview::rebind`).
    device: Option<Retained<ProtocolObject<dyn MTLDevice>>>,
}

/// What a preview shares with the queue that fetches its drawables.
struct Surface {
    layer: Retained<CAMetalLayer>,
    queue: DispatchRetained<DispatchQueue>,
    handover: Mutex<Handover>,
    /// A fetch is queued or waits in `nextDrawable`.
    fetching: AtomicBool,
}

// SAFETY: `CAMetalLayer` hands out its drawables and takes its drawable size on any thread, and
// here one queue does both. A drawable is used by whoever took it out of the mutex, and Metal's
// and Core Animation's objects may be released on any thread.
unsafe impl Send for Surface {}
// SAFETY: as above.
unsafe impl Sync for Surface {}

impl Surface {
    fn handover(&self) -> MutexGuard<'_, Handover> {
        self.handover.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Asks the queue for the drawable of the next frame, unless it is at it already.
    fn fetch(self: &Arc<Self>) {
        if self.fetching.swap(true, Ordering::AcqRel) {
            return;
        }
        let surface = Arc::into_raw(Arc::clone(self)).cast_mut().cast();
        // SAFETY: `fetch_drawable` takes back the reference that `into_raw` gave away.
        unsafe { self.queue.exec_async_f(surface, fetch_drawable) };
    }
}

/// Runs on the preview's queue: the one place that may wait for a drawable.
extern "C" fn fetch_drawable(surface: *mut c_void) {
    // SAFETY: the reference `Surface::fetch` gave away for this call.
    let surface = unsafe { Arc::from_raw(surface.cast_const().cast::<Surface>()) };
    autoreleasepool(|_| {
        loop {
            let (resized, device) = {
                let mut handover = surface.handover();
                let resized = (handover.applied != handover.size).then_some(handover.size);
                handover.applied = handover.size;
                (resized, handover.device.take())
            };
            if resized.is_some() || device.is_some() {
                // This queue has no run loop to commit an implicit transaction.
                CATransaction::begin();
                CATransaction::setDisableActions(true);
                if let Some(device) = &device {
                    surface.layer.setDevice(Some(device));
                }
                if let Some(size) = resized {
                    surface.layer.setDrawableSize(drawable_size(size));
                }
                CATransaction::commit();
            }
            // Waits here, where it costs nobody a frame: for up to a second while the layer has
            // no drawable, after which it gives a spare one or none. With none the next frame of
            // the preview asks again.
            let drawable = surface.layer.nextDrawable();
            let mut handover = surface.handover();
            // A device that came during the wait: this drawable is of the one that is gone, and
            // one of the new device is fetched right away.
            if handover.device.is_none() {
                handover.ready = drawable;
                break;
            }
        }
    });
    surface.fetching.store(false, Ordering::Release);
}

/// A surface in a view of the app window. `Send`: made and dropped on the main thread, drawn on
/// the render thread.
pub(crate) struct Preview {
    /// Only the main thread may use the view.
    view: Option<MainThreadBound<Retained<NSView>>>,
    surface: Arc<Surface>,
    /// Draws into the drawable of the frame; its texture is set per frame.
    pass: Retained<MTLRenderPassDescriptor>,
}

// SAFETY: the view is behind `MainThreadBound`, which lets only the main thread at it, and the
// pass descriptor is used by the one thread that draws the preview.
unsafe impl Send for Preview {}

impl Preview {
    pub(crate) fn new(gpu: &Gpu, view: NativeView, size: (u32, u32)) -> Result<Self, MediaError> {
        let Some(main) = MainThreadMarker::new() else {
            let message = "a preview is made on the main thread";
            return Err(MediaError::Platform(message.into()));
        };
        // SAFETY: `NativeView::new` promises an `NSView` that outlives the preview, and this is
        // the main thread, where views are used.
        let view = unsafe { Retained::retain(view.as_ptr().cast::<NSView>()) }
            .ok_or_else(|| MediaError::Platform("the preview has no view".into()))?;
        let mut preview = Self::on_layer(gpu, size);
        // The layer first, then `wantsLayer`: the view hosts this layer instead of making its
        // own, and AppKit keeps it as large as the view. The drawable is stretched over it.
        view.setLayer(Some(&preview.surface.layer));
        view.setWantsLayer(true);
        preview.view = Some(MainThreadBound::new(view, main));
        Ok(preview)
    }

    /// A preview on a layer of its own that no view shows yet.
    pub(crate) fn on_layer(gpu: &Gpu, size: (u32, u32)) -> Self {
        let layer = CAMetalLayer::new();
        layer.setDevice(Some(&gpu.device));
        layer.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
        layer.setFramebufferOnly(true);
        layer.setOpaque(true);
        // Each frame is shown at a display refresh of its own. Without the sync a frame that came
        // in the same refresh as the one before replaced it: about one frame in ten never showed.
        layer.setDisplaySyncEnabled(true);
        // The canvas is sRGB; without a colour space the display would show it unmatched.
        // SAFETY: the name is a constant of CoreGraphics.
        let srgb = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }));
        layer.setColorspace(srgb.as_deref());
        layer.setDrawableSize(drawable_size(size));

        let pass = MTLRenderPassDescriptor::new();
        // SAFETY: index 0 is within the attachments every descriptor has.
        let color = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
        // The canvas covers every pixel.
        color.setLoadAction(MTLLoadAction::DontCare);
        color.setStoreAction(MTLStoreAction::Store);

        // As urgent as the thread that waits for what the queue fetches.
        let urgent = GlobalQueueIdentifier::QualityOfService(DispatchQoS::UserInteractive);
        let queue = DispatchQueue::new_with_target(
            "gg.stream.preview",
            DispatchQueueAttr::SERIAL,
            Some(&DispatchQueue::global_queue(urgent)),
        );
        let surface = Arc::new(Surface {
            layer,
            queue,
            handover: Mutex::new(Handover {
                ready: None,
                size,
                applied: size,
                device: None,
            }),
            fetching: AtomicBool::new(false),
        });
        surface.fetch();
        Self {
            view: None,
            surface,
            pass,
        }
    }

    /// The size of the view in device pixels, as last told.
    pub(crate) fn size(&self) -> (u32, u32) {
        self.surface.handover().size
    }

    /// The view is `size` device pixels now. The queue gives the layer the size before it
    /// fetches the next drawable; nothing of Core Animation is touched here.
    pub(crate) fn resize(&mut self, size: (u32, u32)) {
        self.surface.handover().size = size;
    }

    /// Shows the canvases of `gpu` from the next frame on: the device the layer had is gone.
    /// On the render thread. The drawable that was ready is of the old device and goes; the
    /// queue gives the layer the new device before it fetches the next one, and nothing of
    /// Core Animation is touched here.
    pub(crate) fn rebind(&mut self, gpu: &Gpu) -> Result<(), MediaError> {
        let mut handover = self.surface.handover();
        handover.ready = None;
        handover.device = Some(gpu.device.clone());
        drop(handover);
        self.surface.fetch();
        Ok(())
    }

    /// Shows `canvas`, the frame due at `due`, scaled to the whole view. Never waits: without a
    /// drawable ready the frame is skipped. `due` is for the benchmark's timing (`probe`) only.
    pub(crate) fn present(&mut self, gpu: &Gpu, canvas: &Canvas, due: Instant) {
        let drawable = self.surface.handover().ready.take();
        // For the next frame, or for this one's successor when the layer had none in time.
        self.surface.fetch();
        let Some(drawable) = drawable else {
            probe::no_drawable();
            return;
        };
        // The frame's due time as `CACurrentMediaTime`, which counts the same clock as `Instant`.
        let due = probe::on().then(|| {
            CACurrentMediaTime() - Instant::now().saturating_duration_since(due).as_secs_f64()
        });
        if let Some(due) = due {
            let surface = Arc::as_ptr(&self.surface) as usize;
            let handler = RcBlock::new(move |shown: NonNull<ProtocolObject<dyn MTLDrawable>>| {
                // SAFETY: Metal passes the drawable the handler was added to.
                probe::presented(surface, unsafe { shown.as_ref() }.presentedTime(), due);
            });
            // SAFETY: the block is alive; Metal copies it and calls it once, with the drawable.
            unsafe { drawable.addPresentedHandler(RcBlock::as_ptr(&handler)) };
        }
        autoreleasepool(|_| {
            let Some(commands) = gpu.queue.commandBuffer() else {
                return;
            };
            // SAFETY: index 0 is within the attachments every descriptor has.
            let color = unsafe { self.pass.colorAttachments().objectAtIndexedSubscript(0) };
            color.setTexture(Some(&drawable.texture()));
            let encoder = commands.renderCommandEncoderWithDescriptor(&self.pass);
            // The drawable goes back to the layer with the frame, not with the next one.
            color.setTexture(None);
            let Some(encoder) = encoder else {
                return;
            };
            gpu.draw(
                &encoder,
                &canvas.texture,
                WHOLE,
                [0.0, 0.0, 1.0, 1.0],
                [1.0; 4],
            );
            encoder.endEncoding();
            let drawable: &ProtocolObject<dyn MTLDrawable> = ProtocolObject::from_ref(&*drawable);
            commands.presentDrawable(drawable);
            if let Some(due) = due.filter(|_| probe::raw()) {
                let done =
                    RcBlock::new(move |done: NonNull<ProtocolObject<dyn MTLCommandBuffer>>| {
                        // SAFETY: Metal passes the command buffer the handler was added to.
                        probe::drawn(due, unsafe { done.as_ref() }.GPUEndTime());
                    });
                // SAFETY: the block is alive; Metal copies it and calls it once.
                unsafe { commands.addCompletedHandler(RcBlock::as_ptr(&done)) };
            }
            commands.commit();
        });
    }
}

impl Drop for Preview {
    /// The view gets back what it had, no layer. That is the main thread's to do: the contract
    /// drops a preview there, but a render thread that panics unwinds with its previews, and
    /// then the view is handed over to the main queue.
    fn drop(&mut self) {
        // A drawable that was fetched and not shown goes back to the layer.
        self.surface.handover().ready = None;
        let Some(view) = self.view.take() else {
            return;
        };
        let restore = |view: &NSView| {
            view.setLayer(None);
            view.setWantsLayer(false);
        };
        match MainThreadMarker::new() {
            Some(main) => restore(view.get(main)),
            None => DispatchQueue::main().exec_async(move || {
                if let Some(main) = MainThreadMarker::new() {
                    restore(view.get(main));
                }
            }),
        }
    }
}

/// A view in no window, `size` device pixels, for the tests: a preview draws into it and nothing
/// shows it. `None` when this is not the main thread.
pub(crate) fn offscreen_view(size: (u32, u32)) -> Option<NativeView> {
    let main = MainThreadMarker::new()?;
    let size = NSSize::new(f64::from(size.0), f64::from(size.1));
    let view = NSView::initWithFrame(main.alloc(), NSRect::new(NSPoint::ZERO, size));
    // Never released, as the contract says: whoever got the handle may still draw into it.
    let view = NonNull::new(Retained::into_raw(view))?;
    // SAFETY: an `NSView` that lives for the rest of the process.
    Some(unsafe { NativeView::new(view.cast()) })
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::CanvasSize;

    /// Waits until `done`, for a few seconds at most.
    fn eventually(done: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        done()
    }

    #[test]
    fn a_preview_draws_on_the_device_it_is_bound_to_again() {
        let size = CanvasSize {
            width: 64,
            height: 36,
        };
        let old = Gpu::new().expect("a Metal device");
        let mut preview = Preview::on_layer(&old, (64, 36));
        let surface = Arc::clone(&preview.surface);
        let ready = || surface.handover().ready.is_some();
        assert!(eventually(ready), "the layer has a drawable");
        preview.present(&old, &old.canvas(size).expect("a canvas"), Instant::now());

        let gpu = Gpu::new().expect("a Metal device");
        drop(old);
        preview.rebind(&gpu).expect("the layer takes the device");
        assert!(!ready(), "the old device's drawable is not drawn into");
        let canvas = gpu.canvas(size).expect("a canvas");
        gpu.compose(&canvas, &[]);
        for _ in 0..5 {
            assert!(
                eventually(ready),
                "the layer has a drawable of the new device"
            );
            preview.present(&gpu, &canvas, Instant::now());
        }
        assert!(
            surface.handover().device.is_none(),
            "the layer was given it"
        );
    }

    #[test]
    fn a_layer_without_a_drawable_costs_the_render_thread_no_time() {
        let gpu = Gpu::new().expect("a Metal device");
        let size = CanvasSize {
            width: 64,
            height: 36,
        };
        let canvas = gpu.canvas(size).expect("a canvas");
        gpu.compose(&canvas, &[]);
        let mut preview = Preview::on_layer(&gpu, (64, 36));
        let surface = Arc::clone(&preview.surface);
        let ready = || surface.handover().ready.is_some();
        let fetching = || surface.fetching.load(Ordering::Acquire);

        // While drawables come, every frame gets one.
        for _ in 0..5 {
            assert!(eventually(ready), "the layer has a drawable");
            preview.present(&gpu, &canvas, Instant::now());
        }

        // What a compositor that stopped taking frames does: every drawable stays out. The
        // one that is ready is kept, and the others are taken until the layer has none left.
        assert!(eventually(ready));
        let mut kept = vec![surface.handover().ready.take()];
        while kept.len() < surface.layer.maximumDrawableCount() {
            kept.push(surface.layer.nextDrawable());
        }

        // The render thread goes on at its pace: no frame of it waits for the layer.
        let started = Instant::now();
        for _ in 0..120 {
            preview.present(&gpu, &canvas, Instant::now());
        }
        assert!(
            started.elapsed() < Duration::from_millis(50),
            "presenting waited"
        );
        // The queue is the one that waits, and it still does after a good while.
        std::thread::sleep(Duration::from_millis(300));
        assert!(fetching() && !ready(), "the layer had a drawable to give");
        preview.present(&gpu, &canvas, Instant::now());

        // The drawables come back, and the preview draws again by itself.
        kept.clear();
        assert!(eventually(ready), "the layer has a drawable again");
        preview.present(&gpu, &canvas, Instant::now());
        assert!(eventually(|| !fetching()));
    }
}
