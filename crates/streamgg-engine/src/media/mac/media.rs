//! The media source's picture on macOS. Decoding and the clock are shared
//! (`media_source.rs`); this turns a decoded picture into a texture.
//!
//! - A picture VideoToolbox decoded is a BGRA pixel buffer over an IOSurface (FFmpeg asks the
//!   decoder for BGRA): it is wrapped as a texture without a copy, as a camera frame is
//!   ([`Shown`]).
//! - A picture decoded in software (VP8, GIF, PNG, a stream the hardware does not take, or
//!   `hw_decode` off) is BGRA in system memory: it is copied into one of two textures that are
//!   used in turn, so that the one the GPU may still read from the frame before is not written.

use std::ptr::NonNull;
use std::time::Instant;

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::CFRetained;
use objc2_core_video::CVPixelBuffer;
use objc2_metal::{MTLDevice, MTLOrigin, MTLRegion, MTLSize, MTLTexture};
use streamgg_ffmpeg::VideoFrame;

use super::super::MediaError;
use super::super::compose::SourceSpec;
use super::super::media_source::{self, Change, Video};
use super::capture::{Newest, Shown};
use super::gpu::{Frame, Gpu};

pub(super) const SOURCE: &str = media_source::SOURCE;

/// Surfaces of VideoToolbox's pool whose textures are kept: what the decoder keeps ahead and its
/// reference frames.
const SURFACES: usize = 24;

/// A running media source. `Send`.
pub(crate) struct Media {
    /// `None` when the settings name no file.
    video: Option<Video>,
    device: Retained<ProtocolObject<dyn MTLDevice>>,
    newest: Newest,
    shown: Shown,
    /// The two textures of software pictures and which of them is shown.
    uploads: [Option<Frame>; 2],
    uploaded: Option<usize>,
}

// SAFETY: the Metal device and textures may be used from any thread; the render thread is the
// only one that uses these.
unsafe impl Send for Media {}

impl Media {
    pub(super) fn start(gpu: &Gpu, spec: &SourceSpec) -> Result<Self, MediaError> {
        Ok(Self {
            video: Video::start(spec)?,
            device: gpu.device.clone(),
            newest: Newest::default(),
            shown: Shown::new(gpu, SURFACES),
            uploads: [None, None],
            uploaded: None,
        })
    }

    pub(super) fn advance(&mut self, due: Instant) {
        let Some(video) = &mut self.video else {
            return;
        };
        let change = video.advance(due);
        // The render thread has no pool of its own.
        autoreleasepool(|_| match change {
            Change::Keep => {}
            Change::Show(frame) => self.show(&frame),
            Change::Clear => {
                self.shown.clear();
                self.uploaded = None;
            }
        });
    }

    fn show(&mut self, frame: &VideoFrame) {
        if let Some(buffer) = frame.pixel_buffer() {
            // SAFETY: a hardware frame's `CVPixelBufferRef`, alive while `frame` is; retained
            // here so that it outlives it.
            let buffer = unsafe { CFRetained::retain(buffer.cast::<CVPixelBuffer>()) };
            self.newest.offer(Some(buffer));
            self.shown.advance(&self.newest);
            self.uploaded = None;
        } else if let Some(bgra) = frame.bgra() {
            let next = self.uploaded.map_or(0, |shown| 1 - shown);
            let size = (bgra.width as usize, bgra.height as usize);
            let pixels = NonNull::from(bgra.data).cast();
            let fits = |frame: &Frame| frame.size() == (bgra.width, bgra.height);
            match &self.uploads[next] {
                Some(texture) if fits(texture) => {
                    let region = MTLRegion {
                        origin: MTLOrigin { x: 0, y: 0, z: 0 },
                        size: MTLSize {
                            width: size.0,
                            height: size.1,
                            depth: 1,
                        },
                    };
                    // SAFETY: `pixels` is `height` rows of `stride` bytes with `width` BGRA
                    // pixels each, and the region is the whole texture, which has that size.
                    unsafe {
                        texture
                            .texture
                            .0
                            .replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                                region,
                                0,
                                pixels,
                                bgra.stride,
                            );
                    }
                }
                _ => {
                    // SAFETY: as above.
                    let made = unsafe {
                        Frame::from_pixels(
                            &self.device,
                            size,
                            pixels,
                            bgra.stride,
                            (bgra.width, bgra.height),
                        )
                    };
                    self.uploads[next] = made;
                }
            }
            if self.uploads[next].is_some() {
                self.uploaded = Some(next);
                self.shown.clear();
            }
        }
    }

    pub(super) fn frame(&self) -> Option<&Frame> {
        match self.uploaded {
            Some(index) => self.uploads[index].as_ref(),
            None => self.shown.frame(),
        }
    }

    /// Whether the file could not be opened or read on: the render thread tries again in two
    /// seconds, which opens it again.
    pub(super) fn ended(&self) -> bool {
        self.video.as_ref().is_some_and(Video::failed)
    }
}
