//! Sources that are one picture: an image file, a text. The picture is made once, on a
//! background queue, in a bitmap of CoreGraphics, and copied into a texture; from then on the
//! render thread only draws that texture. A text read from a file is made again when the file's
//! text changes.

use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use dispatch2::{DispatchQoS, DispatchQueue, GlobalQueueIdentifier};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextGetBytesPerRow, CGBitmapContextGetData, CGColorSpace,
    CGContext, CGImageAlphaInfo, CGImageByteOrderInfo, kCGColorSpaceSRGB,
};
use objc2_metal::MTLDevice;

use super::super::MediaError;
use super::super::text_file;
use super::gpu::{Frame, Gpu};

/// The longest side of a picture's texture, in pixels. A canvas is not larger than this, and a
/// picture stored at more would only be scaled down again for every frame.
pub(super) const LONGEST_SIDE: usize = 4096;

/// The device a picture is copied to.
pub(super) type Device = ProtocolObject<dyn MTLDevice>;

/// sRGB, the colour space of the canvas.
pub(super) fn srgb() -> Option<CFRetained<CGColorSpace>> {
    // SAFETY: the name is a constant of CoreGraphics.
    CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))
}

/// A bitmap to draw into, in the layout of the textures the compositor samples: BGRA, alpha
/// premultiplied, sRGB, top row first. It starts transparent.
pub(super) struct Bitmap {
    context: CFRetained<CGContext>,
    width: usize,
    height: usize,
}

impl Bitmap {
    /// `None` for a size nothing can be drawn at: no pixel, or more than [`LONGEST_SIDE`].
    pub(super) fn new(width: usize, height: usize) -> Option<Self> {
        let side = 1..=LONGEST_SIDE;
        if !side.contains(&width) || !side.contains(&height) {
            return None;
        }
        // Blue first in memory: alpha first in a 32-bit word of the little-endian byte order.
        let layout = CGImageAlphaInfo::PremultipliedFirst.0 | CGImageByteOrderInfo::Order32Little.0;
        // SAFETY: no pixels are passed, so CoreGraphics makes and owns them, zeroed; eight
        // bits a component, and a row as long as CoreGraphics likes it.
        let context = unsafe {
            CGBitmapContextCreate(
                std::ptr::null_mut(),
                width,
                height,
                8,
                0,
                srgb().as_deref(),
                layout,
            )
        }?;
        Some(Self {
            context,
            width,
            height,
        })
    }

    pub(super) fn context(&self) -> &CGContext {
        &self.context
    }

    /// The whole bitmap, in the coordinates of its context: the origin is the bottom left.
    pub(super) fn bounds(&self) -> CGRect {
        let size = CGSize::new(self.width as f64, self.height as f64);
        CGRect::new(CGPoint::new(0.0, 0.0), size)
    }

    /// The pixels as they are drawn: rows from the top, and the length of a row in bytes, which
    /// may be more than four bytes a pixel.
    pub(super) fn pixels_mut(&mut self) -> Option<(&mut [u8], usize)> {
        let pixels = NonNull::new(CGBitmapContextGetData(Some(&self.context)))?;
        let bytes_per_row = CGBitmapContextGetBytesPerRow(Some(&self.context));
        // SAFETY: the pixels of the bitmap context, a row of `bytes_per_row` for each row, alive
        // with `self` and reached by nothing else while `self` is borrowed mutably.
        let pixels = unsafe {
            std::slice::from_raw_parts_mut(pixels.as_ptr().cast(), bytes_per_row * self.height)
        };
        Some((pixels, bytes_per_row))
    }

    /// The bitmap as a texture. `size` is what the source says its size is.
    pub(super) fn frame(&self, device: &Device, size: (u32, u32)) -> Option<Frame> {
        let pixels = NonNull::new(CGBitmapContextGetData(Some(&self.context)))?;
        let bytes_per_row = CGBitmapContextGetBytesPerRow(Some(&self.context));
        let texture = (self.width, self.height);
        // SAFETY: the pixels of a bitmap context of this width and height, alive with `self`.
        unsafe { Frame::from_pixels(device, texture, pixels, bytes_per_row, size) }
    }
}

/// The picture is still being made.
const PENDING: u8 = 0;
/// The picture waits in [`Made::frame`].
const READY: u8 = 1;
/// The render thread has what there is: the picture, or nothing for a source that shows none.
const TAKEN: u8 = 2;
/// The picture cannot be made.
const FAILED: u8 = 3;

/// What the queue that makes a picture hands to the render thread.
struct Made {
    state: AtomicU8,
    frame: Mutex<Option<Frame>>,
}

impl Made {
    /// Hands what `make` answered to the render thread: a picture, none (which also takes away
    /// the one shown before), or the reason there is none.
    fn settle(&self, made: Result<Option<Frame>, String>) {
        let state = match made {
            Ok(frame) => {
                *self.frame.lock().unwrap_or_else(PoisonError::into_inner) = frame;
                READY
            }
            Err(reason) => {
                // The render thread tries again every two seconds: said once, not then.
                static SAID: Mutex<String> = Mutex::new(String::new());
                let mut said = SAID.lock().unwrap_or_else(PoisonError::into_inner);
                if *said != reason {
                    log::warn!("a source has no picture: {reason}");
                    *said = reason;
                }
                FAILED
            }
        };
        self.state.store(state, Ordering::Release);
    }
}

/// A source that is one picture. `Send`.
pub(crate) struct Still {
    made: Arc<Made>,
    frame: Option<Frame>,
}

impl Still {
    /// Makes the picture with `make` on a background queue: reading a file or setting text
    /// takes milliseconds the render thread does not have. `make` answers `Ok(None)` for a
    /// source that shows nothing, and with the reason when there is no picture to be had,
    /// which [`Still::ended`] then says.
    pub(super) fn start(
        gpu: &Gpu,
        make: impl FnOnce(&Device) -> Result<Option<Frame>, String> + Send + 'static,
    ) -> Self {
        let made = Arc::new(Made {
            state: AtomicU8::new(PENDING),
            frame: Mutex::new(None),
        });
        let (result, device) = (Arc::clone(&made), Retained::clone(&gpu.device));
        let background = GlobalQueueIdentifier::QualityOfService(DispatchQoS::UserInitiated);
        DispatchQueue::global_queue(background)
            .exec_async(move || result.settle(autoreleasepool(|_| make(&device))));
        Self { made, frame: None }
    }

    /// Makes the picture with `make` of the text of the file at `path`, and again whenever that
    /// text changes ([`text_file::watch`]), on a thread that ends with the source.
    pub(super) fn watch(
        gpu: &Gpu,
        path: PathBuf,
        mut make: impl FnMut(&Device, &str) -> Result<Option<Frame>, String> + Send + 'static,
    ) -> Result<Self, MediaError> {
        let made = Arc::new(Made {
            state: AtomicU8::new(PENDING),
            frame: Mutex::new(None),
        });
        let (result, device) = (Arc::downgrade(&made), Retained::clone(&gpu.device));
        let tick = move |text: Option<String>| {
            let Some(result) = result.upgrade() else {
                return false;
            };
            if let Some(text) = text {
                result.settle(autoreleasepool(|_| make(&device, &text)));
            }
            true
        };
        text_file::watch(path, tick)
            .map_err(|error| MediaError::Capture(format!("the text file's thread: {error}")))?;
        Ok(Self { made, frame: None })
    }

    /// Takes the picture once it is made. One atomic read a frame otherwise.
    pub(super) fn advance(&mut self) {
        if self.made.state.load(Ordering::Acquire) == READY {
            let mut frame = self.made.frame.lock();
            self.frame = frame.as_mut().ok().and_then(|frame| frame.take());
            self.made.state.store(TAKEN, Ordering::Release);
        }
    }

    pub(super) fn frame(&self) -> Option<&Frame> {
        self.frame.as_ref()
    }

    /// Whether the picture could not be made: the render thread tries again in a while.
    pub(super) fn ended(&self) -> bool {
        self.made.state.load(Ordering::Acquire) == FAILED
    }

    /// Whether the picture is made, shown or not, or cannot be.
    #[cfg(test)]
    pub(super) fn settled(&self) -> bool {
        self.made.state.load(Ordering::Acquire) != PENDING
    }
}
