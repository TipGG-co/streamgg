//! What the render thread calls a capture: every source that is not a colour. The source type of
//! the scene collection format says which kind it is, and each kind has a module of its own.
//!
//! The live kinds (screen, camera) share how a frame gets from the queue it arrives on to the
//! render thread: [`Newest`] and [`Shown`].

use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicPtr, Ordering};
use std::time::Instant;

use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::CFRetained;
use objc2_core_video::{CVPixelBuffer, CVPixelBufferGetIOSurface};
use objc2_io_surface::IOSurfaceRef;
use objc2_metal::MTLDevice;

use super::super::MediaError;
use super::super::compose::SourceSpec;
use super::browser::{self, Browser};
use super::camera::{self, Camera};
use super::gpu::{Frame, Gpu, SurfaceTextures};
use super::media::{self, Media};
use super::screen::{self, Screen};
use super::still::Still;
use super::{image, text};
use crate::{CaptureDevice, SourceKind};

/// One running capture. `Send`; dropping it ends the capture.
pub(crate) enum Capture {
    Screen(Screen),
    Camera(Camera),
    /// An image or a text: one picture, made once.
    Still(Still),
    /// A video or audio file.
    Media(Media),
    /// A web page.
    Browser(Browser),
}

impl Capture {
    /// Starts capturing what `spec` names, at up to `fps` frames a second. Never waits: what
    /// takes time happens behind this call, and [`Capture::ended`] says when it came to nothing.
    pub(crate) fn start(gpu: &Gpu, spec: &SourceSpec, fps: u32) -> Result<Self, MediaError> {
        match spec.obs_id.as_str() {
            id if screen::handles(id) => Screen::start(gpu, spec, fps).map(Self::Screen),
            id if camera::handles(id) => Camera::start(gpu, spec, fps).map(Self::Camera),
            image::SOURCE => image::start(gpu, spec).map(Self::Still),
            text::SOURCE => text::start(gpu, spec).map(Self::Still),
            media::SOURCE => Media::start(gpu, spec).map(Self::Media),
            browser::SOURCE => Browser::start(gpu, spec, fps).map(Self::Browser),
            _ => Err(MediaError::Unsupported("this kind of source")),
        }
    }

    /// Takes the frame to show in the canvas frame due at `due`, if there is a newer one. Never
    /// waits.
    pub(crate) fn advance(&mut self, due: Instant) {
        match self {
            Self::Screen(screen) => screen.advance(),
            Self::Camera(camera) => camera.advance(due),
            Self::Still(still) => still.advance(),
            Self::Media(media) => media.advance(due),
            Self::Browser(browser) => browser.advance(),
        }
    }

    /// The frame [`Capture::advance`] took last; `None` until the first arrived.
    pub(crate) fn frame(&self) -> Option<&Frame> {
        match self {
            Self::Screen(screen) => screen.frame(),
            Self::Camera(camera) => camera.frame(),
            Self::Still(still) => still.frame(),
            Self::Media(media) => media.frame(),
            Self::Browser(browser) => browser.frame(),
        }
    }

    /// The size of a camera's default format, which OBS opens it at when the settings name
    /// none. `None` here: the macOS camera names its size in the settings OBS saves.
    pub(crate) fn default_size(&self) -> Option<(u32, u32)> {
        None
    }

    /// Whether the capture is over for good: its window closed, its device went away, its file
    /// cannot be read, the OS took the permission back. The render thread then starts a new one
    /// every two seconds.
    pub(crate) fn ended(&self) -> bool {
        match self {
            Self::Screen(screen) => screen.ended(),
            Self::Camera(camera) => camera.ended(),
            Self::Still(still) => still.ended(),
            Self::Media(media) => media.ended(),
            Self::Browser(browser) => browser.ended(),
        }
    }
}

/// Whether sources of the type `obs_id` can be captured here.
pub(crate) fn captures(obs_id: &str) -> bool {
    screen::handles(obs_id)
        || camera::handles(obs_id)
        || obs_id == image::SOURCE
        || obs_id == text::SOURCE
        || obs_id == media::SOURCE
        || obs_id == browser::SOURCE
}

/// What a new source of `kind` could capture: displays, windows, applications or video devices.
pub(crate) fn capture_devices(kind: SourceKind) -> Vec<CaptureDevice> {
    match kind {
        SourceKind::Camera | SourceKind::CaptureCard => camera::devices(),
        kind => screen::devices(kind),
    }
}

/// The newest frame of a live capture that the render thread has not taken yet: a retained
/// pixel buffer in an atomic slot, or null. The queue the frames arrive on puts them in, the
/// render thread takes them out, and neither waits for the other.
#[derive(Default)]
pub(super) struct Newest(AtomicPtr<CVPixelBuffer>);

// SAFETY: the pixel buffer in the slot is owned by whoever swaps it out, and a pixel buffer may
// be released on any thread.
unsafe impl Send for Newest {}
// SAFETY: as above.
unsafe impl Sync for Newest {}

impl Newest {
    /// Puts `frame` where the render thread finds it, and lets go of the one it did not take.
    pub(super) fn offer(&self, frame: Option<CFRetained<CVPixelBuffer>>) {
        let frame = frame.map_or(ptr::null_mut(), |frame| {
            CFRetained::into_raw(frame).as_ptr()
        });
        let old = self.0.swap(frame, Ordering::AcqRel);
        // SAFETY: a pointer in the slot came from `CFRetained::into_raw` above, and the swap
        // made this the only place that has it.
        drop(NonNull::new(old).map(|old| unsafe { CFRetained::from_raw(old) }));
    }

    fn take(&self) -> Option<CFRetained<CVPixelBuffer>> {
        let frame = NonNull::new(self.0.swap(ptr::null_mut(), Ordering::AcqRel))?;
        // SAFETY: as in `offer`.
        Some(unsafe { CFRetained::from_raw(frame) })
    }
}

impl Drop for Newest {
    fn drop(&mut self) {
        self.offer(None);
    }
}

/// The frame being drawn. While it lives its surface counts as in use, so the pool it came from
/// does not write the next frame into it.
struct Current {
    frame: Frame,
    surface: CFRetained<IOSurfaceRef>,
    _buffer: CFRetained<CVPixelBuffer>,
}

impl Drop for Current {
    fn drop(&mut self) {
        self.surface.decrement_use_count();
    }
}

/// The render thread's side of a live capture: the frame it draws, as a texture over the
/// surface the frame arrived in.
pub(super) struct Shown {
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    textures: SurfaceTextures,
    current: Option<Current>,
}

// SAFETY: the surface and the pixel buffer of the current frame are reference-counted Core
// Foundation objects that are only released here, which any thread may do.
unsafe impl Send for Shown {}

impl Shown {
    /// For a capture whose pool cycles through `surfaces` surfaces.
    pub(super) fn new(gpu: &Gpu, surfaces: usize) -> Self {
        Self {
            device: gpu.device.clone(),
            textures: SurfaceTextures::new(surfaces),
            current: None,
        }
    }

    /// Takes the frame in `newest`, if there is one. The caller has an autorelease pool: a new
    /// surface's texture needs a descriptor, and the frame before is let go here.
    pub(super) fn advance(&mut self, newest: &Newest) {
        if let Some(buffer) = newest.take() {
            self.show(buffer);
        }
    }

    /// Shows `buffer` from now on. The caller has an autorelease pool, as for
    /// [`Shown::advance`].
    pub(super) fn show(&mut self, buffer: CFRetained<CVPixelBuffer>) {
        // A buffer that is no surface would have to be copied: it is not shown.
        let Some(surface) = CVPixelBufferGetIOSurface(Some(&buffer)) else {
            return;
        };
        let Some(frame) = self.textures.get(&self.device, &surface) else {
            return;
        };
        surface.increment_use_count();
        self.current = Some(Current {
            frame,
            surface,
            _buffer: buffer,
        });
    }

    pub(super) fn frame(&self) -> Option<&Frame> {
        self.current.as_ref().map(|current| &current.frame)
    }

    /// Lets go of the frame being drawn.
    pub(super) fn clear(&mut self) {
        self.current = None;
    }
}
