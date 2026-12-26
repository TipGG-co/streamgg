//! The Metal device and the compositor: one pipeline that draws a textured quad, used for the
//! layers of a canvas and for scaling a canvas into a preview.

use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use block2::RcBlock;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
use objc2_foundation::ns_string;
use objc2_io_surface::IOSurfaceRef;
use objc2_metal::{
    MTLBlendFactor, MTLBlitCommandEncoder, MTLClearColor, MTLCommandBuffer, MTLCommandBufferError,
    MTLCommandBufferErrorDomain, MTLCommandEncoder, MTLCommandQueue, MTLCopyAllDevicesWithObserver,
    MTLCreateSystemDefaultDevice, MTLDevice, MTLDeviceNotificationName,
    MTLDeviceRemovalRequestedNotification, MTLDeviceWasRemovedNotification, MTLLibrary,
    MTLLoadAction, MTLOrigin, MTLPixelFormat, MTLPrimitiveType, MTLRegion, MTLRemoveDeviceObserver,
    MTLRenderCommandEncoder, MTLRenderPassDescriptor, MTLRenderPipelineDescriptor,
    MTLRenderPipelineState, MTLResource, MTLSamplerDescriptor, MTLSamplerMinMagFilter,
    MTLSamplerState, MTLSize, MTLStorageMode, MTLStoreAction, MTLTexture, MTLTextureDescriptor,
    MTLTextureUsage,
};

use super::super::{Fill, MediaError, Quad};
use crate::CanvasSize;

/// The one shader pair. A quad's corners arrive in clip space, so the vertex stage only passes
/// them on; a colour is a white pixel times its tint. An item's rounded corners or circle and
/// its border (`Outline`) are cut in the same fragment stage, from the distance of the pixel to
/// the outline, which also smooths the edge; a plain picture skips that.
const SHADER: &str = r"
#include <metal_stdlib>
using namespace metal;

struct Corner {
    float2 position;
    float2 uv;
    // Target pixels from the quad's top-left corner, along its edges.
    float2 local;
};

struct Varying {
    float4 position [[position]];
    float2 uv;
    float2 local;
};

// The tint, then `Outline`: width, height, border width and how far the edge fades out; the
// corners' radii (negative: an ellipse); and the border's colour.
struct Look {
    float4 tint;
    float4 shape;
    float4 radii;
    float4 border;
};

vertex Varying quad_vertex(uint index [[vertex_id]],
                           const device Corner *corners [[buffer(0)]]) {
    Varying out;
    out.position = float4(corners[index].position, 0.0, 1.0);
    out.uv = corners[index].uv;
    out.local = corners[index].local;
    return out;
}

// How far the point `p` is outside the outline, in pixels; negative inside. An ellipse's is
// its implicit function over the length of its gradient, close enough near the edge.
static float outside(float2 p, float2 size, float4 radii) {
    float2 half_size = size * 0.5;
    float2 q = p - half_size;
    if (radii.x < 0.0) {
        float2 n = q / half_size;
        float l = length(n);
        float2 slope = n / max(l, 1e-4) / half_size;
        return (l - 1.0) / max(length(slope), 1e-6);
    }
    float2 side = q.y < 0.0 ? radii.xy : radii.wz;
    float r = min(q.x < 0.0 ? side.x : side.y, min(half_size.x, half_size.y));
    float2 d = abs(q) - half_size + r;
    return length(max(d, 0.0)) + min(max(d.x, d.y), 0.0) - r;
}

fragment float4 quad_fragment(Varying in [[stage_in]],
                              texture2d<float> picture [[texture(0)]],
                              sampler bilinear [[sampler(0)]],
                              constant Look &look [[buffer(0)]]) {
    float4 c = picture.sample(bilinear, in.uv) * look.tint;
    if (all(look.shape == 0.0)) {
        return c;
    }
    float d = outside(in.local, look.shape.xy, look.radii);
    if (look.shape.z > 0.0) {
        c = mix(c, look.border, saturate(d + look.shape.z + 0.5));
    }
    if (look.shape.w > 1.0) {
        return c * smoothstep(0.0, look.shape.w, -d);
    }
    return c * saturate(0.5 - d);
}
";

/// The whole target in clip space: top-left, top-right, bottom-right, bottom-left.
pub(super) const WHOLE: [[f32; 2]; 4] = [[-1.0, 1.0], [1.0, 1.0], [1.0, -1.0], [-1.0, -1.0]];

/// A Metal texture that may go to another thread.
#[derive(Clone)]
pub(super) struct Texture(pub(super) Retained<ProtocolObject<dyn MTLTexture>>);

// SAFETY: Metal's resources may be used from any thread. What a texture holds is ordered by the
// one command queue everything here is drawn through.
unsafe impl Send for Texture {}
// SAFETY: as above.
unsafe impl Sync for Texture {}

/// What Metal calls when the GPU has run a command buffer.
pub(super) type Completed = RcBlock<dyn Fn(NonNull<ProtocolObject<dyn MTLCommandBuffer>>)>;

/// Notices that the device is gone: an external GPU that is unplugged, or ejected in the menu
/// bar. A Mac's built-in GPU never goes.
struct Watch {
    lost: Arc<AtomicBool>,
    /// What Metal calls when it has run the commands of a canvas: an error that says the device
    /// was removed sets `lost`. One block for every frame.
    completed: Completed,
    /// The system's notifications for a device that can be removed; `None` for one that cannot.
    observer: Option<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
}

// SAFETY: the block captures an `Arc<AtomicBool>` and Metal calls its own copy of it, on its own
// queue; the observer is only handed back to Metal, in `drop`.
unsafe impl Send for Watch {}
// SAFETY: as above.
unsafe impl Sync for Watch {}

impl Watch {
    fn new(device: &ProtocolObject<dyn MTLDevice>) -> Self {
        let lost = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&lost);
        let completed = RcBlock::new(
            move |commands: NonNull<ProtocolObject<dyn MTLCommandBuffer>>| {
                // SAFETY: Metal passes the command buffer that completed; the domain is a
                // constant of Metal.
                let removed = unsafe { commands.as_ref() }.error().is_some_and(|error| {
                    error.code() == MTLCommandBufferError::DeviceRemoved.0 as isize
                        && *error.domain() == *unsafe { MTLCommandBufferErrorDomain }
                });
                if removed {
                    flag.store(true, Ordering::Release);
                }
            },
        );
        // Asking for the notifications wakes every GPU the Mac has: only where one can go.
        let observer = device
            .isRemovable()
            .then(|| observe(device.registryID(), &lost))
            .flatten();
        Self {
            lost,
            completed,
            observer,
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        if let Some(observer) = &self.observer {
            // SAFETY: the observer `MTLCopyAllDevicesWithObserver` returned, removed once.
            unsafe { MTLRemoveDeviceObserver(observer) };
        }
    }
}

/// Sets `lost` when the system says that the device with the registry id `id` was removed or is
/// about to be: from then on nothing may be made on it or drawn with it.
fn observe(
    id: u64,
    lost: &Arc<AtomicBool>,
) -> Option<Retained<ProtocolObject<dyn NSObjectProtocol>>> {
    let lost = Arc::clone(lost);
    let handler = RcBlock::new(
        move |device: NonNull<ProtocolObject<dyn MTLDevice>>,
              name: NonNull<MTLDeviceNotificationName>| {
            // SAFETY: Metal passes a device and the name of what happened to it, both alive for
            // the call; the names compared with are constants of Metal.
            let gone = unsafe {
                let name = name.as_ref();
                device.as_ref().registryID() == id
                    && (name == MTLDeviceRemovalRequestedNotification
                        || name == MTLDeviceWasRemovedNotification)
            };
            if gone {
                lost.store(true, Ordering::Release);
            }
        },
    );
    let mut observer = ptr::null_mut();
    // SAFETY: the out pointer is valid, and Metal copies the block. The observer comes back
    // with a reference for the caller, on top of the one Metal keeps until it is removed.
    unsafe {
        let _devices =
            MTLCopyAllDevicesWithObserver(NonNull::from(&mut observer), RcBlock::as_ptr(&handler));
        Retained::from_raw(observer)
    }
}

/// The graphics device and the compositor. `Send + Sync`.
pub(crate) struct Gpu {
    pub(super) device: Retained<ProtocolObject<dyn MTLDevice>>,
    pub(super) queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    pipeline: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    pub(super) sampler: Retained<ProtocolObject<dyn MTLSamplerState>>,
    /// One opaque white pixel: what a colour quad samples.
    pub(super) white: Texture,
    /// The video filters' pipelines, made when the first filter is there (`filters.rs`);
    /// `None` when they did not compile.
    pub(super) effects: OnceLock<Option<super::filters::Effects>>,
    watch: Watch,
}

fn gpu_error(what: &str) -> MediaError {
    MediaError::Gpu(what.to_owned())
}

impl Gpu {
    pub(crate) fn new() -> Result<Self, MediaError> {
        autoreleasepool(|_| {
            let device = MTLCreateSystemDefaultDevice().ok_or_else(|| gpu_error("no Metal"))?;
            let queue = device
                .newCommandQueue()
                .ok_or_else(|| gpu_error("no command queue"))?;

            let library = device
                .newLibraryWithSource_options_error(ns_string!(SHADER), None)
                .map_err(|error| MediaError::Gpu(format!("the shader: {error}")))?;
            let function = |name| library.newFunctionWithName(name);
            let descriptor = MTLRenderPipelineDescriptor::new();
            descriptor.setVertexFunction(function(ns_string!("quad_vertex")).as_deref());
            descriptor.setFragmentFunction(function(ns_string!("quad_fragment")).as_deref());
            // SAFETY: index 0 is within the attachments every descriptor has.
            let color = unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) };
            color.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
            // Premultiplied alpha: the source is added over what it leaves of the destination.
            color.setBlendingEnabled(true);
            color.setSourceRGBBlendFactor(MTLBlendFactor::One);
            color.setSourceAlphaBlendFactor(MTLBlendFactor::One);
            color.setDestinationRGBBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
            color.setDestinationAlphaBlendFactor(MTLBlendFactor::OneMinusSourceAlpha);
            let pipeline = device
                .newRenderPipelineStateWithDescriptor_error(&descriptor)
                .map_err(|error| MediaError::Gpu(format!("the pipeline: {error}")))?;

            // Clamping to the edge is the default of a sampler.
            let descriptor = MTLSamplerDescriptor::new();
            descriptor.setMinFilter(MTLSamplerMinMagFilter::Linear);
            descriptor.setMagFilter(MTLSamplerMinMagFilter::Linear);
            let sampler = device
                .newSamplerStateWithDescriptor(&descriptor)
                .ok_or_else(|| gpu_error("no sampler"))?;

            // SAFETY: a valid descriptor of one pixel.
            let descriptor = unsafe {
                MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                    MTLPixelFormat::BGRA8Unorm,
                    1,
                    1,
                    false,
                )
            };
            let white = device
                .newTextureWithDescriptor(&descriptor)
                .ok_or_else(|| gpu_error("no texture"))?;
            let pixel = [0xFF_u8; 4];
            let region = MTLRegion {
                origin: MTLOrigin { x: 0, y: 0, z: 0 },
                size: MTLSize {
                    width: 1,
                    height: 1,
                    depth: 1,
                },
            };
            // SAFETY: `pixel` is the four bytes one BGRA pixel takes, and the region is the
            // texture's only pixel.
            unsafe {
                white.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                    region,
                    0,
                    NonNull::from(&pixel).cast(),
                    pixel.len(),
                );
            }

            Ok(Self {
                watch: Watch::new(&device),
                device,
                queue,
                pipeline,
                sampler,
                white: Texture(white),
                effects: OnceLock::new(),
            })
        })
    }

    /// The adapter and API, for the log: "Metal on Apple M1 Pro".
    pub(crate) fn name(&self) -> String {
        format!("Metal on {}", self.device.name())
    }

    /// Whether the device is gone: nothing is drawn with this `Gpu` any more, and whoever has
    /// it makes a new one. One atomic load.
    pub(crate) fn lost(&self) -> bool {
        self.watch.lost.load(Ordering::Acquire)
    }

    /// For tests: [`Gpu::lost`] says that the device is gone from now on.
    pub(crate) fn lose(&self) {
        self.watch.lost.store(true, Ordering::Release);
    }

    /// A BGRA render target of `size` pixels.
    pub(crate) fn canvas(&self, size: CanvasSize) -> Result<Canvas, MediaError> {
        // The descriptors are autoreleased, and the render thread has no pool of its own.
        autoreleasepool(|_| {
            // SAFETY: a valid descriptor; a size Metal cannot make is answered with no texture.
            let descriptor = unsafe {
                MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                    MTLPixelFormat::BGRA8Unorm,
                    size.width as usize,
                    size.height as usize,
                    false,
                )
            };
            descriptor.setUsage(MTLTextureUsage::RenderTarget | MTLTextureUsage::ShaderRead);
            // On the GPU only: no copy of the canvas in system memory, on any Mac.
            descriptor.setStorageMode(MTLStorageMode::Private);
            let texture = (size.width > 0 && size.height > 0)
                .then(|| self.device.newTextureWithDescriptor(&descriptor))
                .flatten()
                .ok_or_else(|| gpu_error("no texture for the canvas"))?;

            // Made once per canvas, so that a frame allocates no descriptor.
            let pass = MTLRenderPassDescriptor::new();
            // SAFETY: index 0 is within the attachments every descriptor has.
            let color = unsafe { pass.colorAttachments().objectAtIndexedSubscript(0) };
            color.setTexture(Some(&texture));
            color.setLoadAction(MTLLoadAction::Clear);
            color.setStoreAction(MTLStoreAction::Store);
            color.setClearColor(MTLClearColor {
                red: 0.0,
                green: 0.0,
                blue: 0.0,
                alpha: 1.0,
            });
            Ok(Canvas {
                texture: Texture(texture),
                pass,
                size,
            })
        })
    }

    /// Clears `target` to opaque black and draws `quads` back to front.
    pub(crate) fn compose(&self, target: &Canvas, quads: &[Quad<'_>]) {
        autoreleasepool(|_| {
            let Some(commands) = self.queue.commandBuffer() else {
                return;
            };
            let Some(encoder) = commands.renderCommandEncoderWithDescriptor(&target.pass) else {
                return;
            };
            let (width, height) = (target.size.width as f32, target.size.height as f32);
            // Canvas pixels with y down, to clip space with y up.
            let clip = |[x, y]: [f32; 2]| [x / width * 2.0 - 1.0, 1.0 - y / height * 2.0];
            for quad in quads {
                let (texture, tint) = match &quad.fill {
                    Fill::Color([red, green, blue, alpha]) => {
                        let alpha = alpha * quad.opacity;
                        (
                            &self.white,
                            [red * alpha, green * alpha, blue * alpha, alpha],
                        )
                    }
                    Fill::Texture(frame) => (&frame.texture, [quad.opacity; 4]),
                    Fill::Canvas(canvas) => (&canvas.texture, [quad.opacity; 4]),
                };
                let outline = quad.outline();
                let (width, height) = (outline.shape[0], outline.shape[1]);
                let look = [tint, outline.shape, outline.radii, outline.border];
                let local = [[0.0, 0.0], [width, 0.0], [width, height], [0.0, height]];
                let pipeline = (&*self.pipeline, &*self.sampler);
                let corners = quad.corners.map(clip);
                draw(pipeline, &encoder, texture, (corners, local), quad.uv, look);
            }
            encoder.endEncoding();
            // SAFETY: the block is alive; Metal copies it, which for a block on the heap is a
            // reference more, and calls it once for this command buffer.
            unsafe { commands.addCompletedHandler(RcBlock::as_ptr(&self.watch.completed)) };
            commands.commit();
        });
    }

    /// Draws `texture` times `tint` into the quad with these clip-space `corners` (top-left,
    /// top-right, bottom-right, bottom-left); `uv` is left, top, right, bottom.
    pub(super) fn draw(
        &self,
        encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>,
        texture: &Texture,
        corners: [[f32; 2]; 4],
        uv: [f32; 4],
        tint: [f32; 4],
    ) {
        let quad = (&*self.pipeline, &*self.sampler);
        draw(
            quad,
            encoder,
            texture,
            (corners, [[0.0; 2]; 4]),
            uv,
            plain(tint),
        );
    }

    /// The pixels of `canvas` as blue, green, red and alpha, row by row from the top. Waits for
    /// the GPU: for a screenshot, never for every frame.
    pub(crate) fn read(&self, canvas: &Canvas) -> Result<Vec<u8>, MediaError> {
        let (width, height) = (canvas.size.width as usize, canvas.size.height as usize);
        autoreleasepool(|_| {
            // A copy the CPU can read: a canvas itself is on the GPU only.
            // SAFETY: a valid descriptor; a size Metal cannot make is answered with no texture.
            let descriptor = unsafe {
                MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                    MTLPixelFormat::BGRA8Unorm,
                    width,
                    height,
                    false,
                )
            };
            let readable = self
                .device
                .newTextureWithDescriptor(&descriptor)
                .ok_or_else(|| gpu_error("no texture to read the canvas into"))?;
            let commands = self.queue.commandBuffer();
            let commands = commands.ok_or_else(|| gpu_error("no command buffer"))?;
            let blit = commands.blitCommandEncoder();
            let blit = blit.ok_or_else(|| gpu_error("no blit encoder"))?;
            // SAFETY: both textures are BGRA and of the same size.
            unsafe { blit.copyFromTexture_toTexture(&canvas.texture.0, &readable) };
            if readable.storageMode() == MTLStorageMode::Managed {
                blit.synchronizeResource(ProtocolObject::from_ref(&*readable));
            }
            blit.endEncoding();
            commands.commit();
            commands.waitUntilCompleted();

            let mut bytes = vec![0_u8; width * height * 4];
            let region = MTLRegion {
                origin: MTLOrigin { x: 0, y: 0, z: 0 },
                size: MTLSize {
                    width,
                    height,
                    depth: 1,
                },
            };
            // SAFETY: `bytes` has room for the region at four bytes a pixel.
            unsafe {
                readable.getBytes_bytesPerRow_fromRegion_mipmapLevel(
                    NonNull::from(&mut bytes[..]).cast(),
                    width * 4,
                    region,
                    0,
                );
            }
            Ok(bytes)
        })
    }

    /// A picture of `size` pixels that another renderer draws bottom row first; see [`Upright`].
    pub(super) fn upright(&self, (width, height): (u32, u32)) -> Result<Upright, MediaError> {
        let transparent = |canvas: Canvas| {
            // SAFETY: index 0 is within the attachments every descriptor has.
            let color = unsafe { canvas.pass.colorAttachments().objectAtIndexedSubscript(0) };
            color.setClearColor(MTLClearColor {
                red: 0.0,
                green: 0.0,
                blue: 0.0,
                alpha: 0.0,
            });
            canvas
        };
        let size = CanvasSize { width, height };
        let target = transparent(self.canvas(size)?);
        Ok(Upright {
            queue: self.queue.clone(),
            pipeline: self.pipeline.clone(),
            sampler: self.sampler.clone(),
            scratch: transparent(self.canvas(size)?),
            frame: Frame {
                texture: target.texture.clone(),
                size: (width, height),
            },
            target,
        })
    }
}

/// A picture that another renderer draws bottom row first, made the right way up for the
/// compositor: what `CARenderer` draws for a browser source (`browser.rs`). That renderer draws
/// into [`Upright::scratch`] on [`Upright::queue`] after [`Upright::clear`], then
/// [`Upright::finish`] copies it into [`Upright::frame`], which the compositor samples. All of
/// it goes through the one command queue, which orders it. `Send`.
pub(super) struct Upright {
    pub(super) queue: Retained<ProtocolObject<dyn MTLCommandQueue>>,
    pipeline: Retained<ProtocolObject<dyn MTLRenderPipelineState>>,
    sampler: Retained<ProtocolObject<dyn MTLSamplerState>>,
    /// What the other renderer draws into.
    pub(super) scratch: Canvas,
    /// The texture of `frame`, as a target that starts transparent.
    target: Canvas,
    pub(super) frame: Frame,
}

impl Upright {
    /// Clears the scratch texture to transparent: `CARenderer` draws over what is there.
    pub(super) fn clear(&self) {
        self.pass(&self.scratch, |_| {});
    }

    /// Copies the scratch texture into the frame, turned upside down.
    pub(super) fn finish(&self) {
        self.pass(&self.target, |encoder| {
            let quad = (&*self.pipeline, &*self.sampler);
            let flipped = [0.0, 1.0, 1.0, 0.0];
            draw(
                quad,
                encoder,
                &self.scratch.texture,
                (WHOLE, [[0.0; 2]; 4]),
                flipped,
                plain([1.0; 4]),
            );
        });
    }

    /// One render pass into `canvas`, which starts transparent. The caller has an autorelease
    /// pool.
    fn pass(
        &self,
        canvas: &Canvas,
        encode: impl FnOnce(&ProtocolObject<dyn MTLRenderCommandEncoder>),
    ) {
        let Some(commands) = self.queue.commandBuffer() else {
            return;
        };
        let Some(encoder) = commands.renderCommandEncoderWithDescriptor(&canvas.pass) else {
            return;
        };
        encode(&encoder);
        encoder.endEncoding();
        commands.commit();
    }
}

/// The shader's `Look` of a plain picture: only the tint.
fn plain(tint: [f32; 4]) -> [[f32; 4]; 4] {
    [tint, [0.0; 4], [0.0; 4], [0.0; 4]]
}

/// Draws `texture` with the compositor's pipeline and sampler into the quad with these clip-space
/// corners and these corners in the quad's own pixels; `look` is the shader's `Look`. See
/// [`Gpu::draw`].
fn draw(
    (pipeline, sampler): (
        &ProtocolObject<dyn MTLRenderPipelineState>,
        &ProtocolObject<dyn MTLSamplerState>,
    ),
    encoder: &ProtocolObject<dyn MTLRenderCommandEncoder>,
    texture: &Texture,
    (corners, local): ([[f32; 2]; 4], [[f32; 2]; 4]),
    uv: [f32; 4],
    look: [[f32; 4]; 4],
) {
    let [left, top, right, bottom] = uv;
    let uvs = [[left, top], [right, top], [right, bottom], [left, bottom]];
    // A triangle strip (top-left, top-right, bottom-left, bottom-right): each corner as
    // position, texture coordinate and place in the quad.
    let strip: [[f32; 6]; 4] = [0, 1, 3, 2].map(|corner| {
        let ([x, y], [u, v], [a, b]) = (corners[corner], uvs[corner], local[corner]);
        [x, y, u, v, a, b]
    });
    encoder.setRenderPipelineState(pipeline);
    // SAFETY: the texture, sampler and both byte ranges are alive for these calls, which
    // copy the bytes into the command buffer; the lengths are the arrays' sizes, and the
    // indices are the ones the shader declares.
    unsafe {
        encoder.setFragmentSamplerState_atIndex(Some(sampler), 0);
        encoder.setFragmentTexture_atIndex(Some(&texture.0), 0);
        encoder.setVertexBytes_length_atIndex(NonNull::from(&strip).cast(), size_of_val(&strip), 0);
        encoder.setFragmentBytes_length_atIndex(NonNull::from(&look).cast(), size_of_val(&look), 0);
        encoder.drawPrimitives_vertexStart_vertexCount(MTLPrimitiveType::TriangleStrip, 0, 4);
    }
}

/// A render target. `Send`.
pub(crate) struct Canvas {
    pub(super) texture: Texture,
    /// Clears the texture to opaque black and draws into it.
    pub(super) pass: Retained<MTLRenderPassDescriptor>,
    pub(super) size: CanvasSize,
}

// SAFETY: the descriptor is only read, by the one thread that owns the canvas at a time.
unsafe impl Send for Canvas {}

/// A captured picture on the GPU.
#[derive(Clone)]
pub(crate) struct Frame {
    pub(super) texture: Texture,
    size: (u32, u32),
}

impl Frame {
    pub(crate) fn size(&self) -> (u32, u32) {
        self.size
    }

    /// The pixels the texture has: fewer than [`Frame::size`] for a picture stored smaller.
    pub(crate) fn texture_size(&self) -> (u32, u32) {
        let texture = &self.texture.0;
        (texture.width() as u32, texture.height() as u32)
    }

    /// A picture that is made once: a texture with a copy of `width` × `height` BGRA pixels,
    /// alpha premultiplied, top row first. `size` is what the source says its size is, which
    /// is more than the texture has when the picture was stored smaller.
    ///
    /// # Safety
    /// `pixels` points to `height` rows of `bytes_per_row` bytes, each with `width` pixels.
    pub(super) unsafe fn from_pixels(
        device: &ProtocolObject<dyn MTLDevice>,
        (width, height): (usize, usize),
        pixels: NonNull<c_void>,
        bytes_per_row: usize,
        size: (u32, u32),
    ) -> Option<Self> {
        // SAFETY: a valid descriptor; a size Metal cannot make is answered with no texture.
        let descriptor = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                MTLPixelFormat::BGRA8Unorm,
                width,
                height,
                false,
            )
        };
        let texture = device.newTextureWithDescriptor(&descriptor)?;
        let region = MTLRegion {
            origin: MTLOrigin { x: 0, y: 0, z: 0 },
            size: MTLSize {
                width,
                height,
                depth: 1,
            },
        };
        // SAFETY: what the caller promises of `pixels`; the region is the whole texture.
        unsafe {
            texture.replaceRegion_mipmapLevel_withBytes_bytesPerRow(
                region,
                0,
                pixels,
                bytes_per_row,
            );
        }
        Some(Self {
            texture: Texture(texture),
            size,
        })
    }
}

/// The textures over the surfaces a buffer pool hands out again and again: each surface is
/// wrapped once, without a copy, and found again by its id.
pub(super) struct SurfaceTextures {
    /// How many surfaces the pool cycles through. A texture keeps its surface's memory, so
    /// no more than these are kept: beyond it the one used longest ago is let go.
    limit: usize,
    /// Counts the calls of [`SurfaceTextures::get`]: the clock of `known`.
    uses: u64,
    /// A surface's id, when it was used last and its texture; the one used longest ago first.
    known: Vec<(u32, u64, Frame)>,
}

impl SurfaceTextures {
    /// After this many frames without being used a surface is one its pool has dropped: ten
    /// seconds at 60 frames a second.
    const STALE: u64 = 600;

    pub(super) fn new(limit: usize) -> Self {
        Self {
            limit,
            uses: 0,
            known: Vec::with_capacity(limit),
        }
    }

    /// The texture over `surface`, which is BGRA. A texture keeps its surface alive, so an id
    /// in here is never the id of another surface. The caller has an autorelease pool.
    pub(super) fn get(
        &mut self,
        device: &ProtocolObject<dyn MTLDevice>,
        surface: &IOSurfaceRef,
    ) -> Option<Frame> {
        self.uses += 1;
        let now = self.uses;
        let stale = |(_, used, _): &(u32, u64, Frame)| now - used > Self::STALE;
        if self.known.first().is_some_and(stale) {
            self.known.remove(0);
        }
        let id = surface.id();
        if let Some(index) = self.known.iter().position(|(known, ..)| *known == id) {
            // To the end, where the most recently used is: a handful of entries to shift.
            let (_, _, frame) = self.known.remove(index);
            self.known.push((id, now, frame.clone()));
            return Some(frame);
        }
        let (width, height) = (surface.width(), surface.height());
        // SAFETY: a valid descriptor; a size Metal cannot make is answered with no texture.
        let descriptor = unsafe {
            MTLTextureDescriptor::texture2DDescriptorWithPixelFormat_width_height_mipmapped(
                MTLPixelFormat::BGRA8Unorm,
                width,
                height,
                false,
            )
        };
        descriptor.setUsage(MTLTextureUsage::ShaderRead);
        let texture = device.newTextureWithDescriptor_iosurface_plane(&descriptor, surface, 0)?;
        let frame = Frame {
            texture: Texture(texture),
            size: (width as u32, height as u32),
        };
        if self.known.len() >= self.limit {
            self.known.remove(0);
        }
        self.known.push((id, now, frame.clone()));
        Some(frame)
    }
}

#[cfg(test)]
pub(in crate::media) mod tests {
    use super::*;

    const WHOLE_PICTURE: [f32; 4] = [0.0, 0.0, 1.0, 1.0];

    /// The rectangle from (`left`, `top`), `width` × `height` canvas pixels.
    fn rectangle(left: f32, top: f32, width: f32, height: f32) -> [[f32; 2]; 4] {
        let (right, bottom) = (left + width, top + height);
        [[left, top], [right, top], [right, bottom], [left, bottom]]
    }

    /// The pixels of `canvas` as blue, green, red and alpha, row by row from the top.
    pub(in crate::media) fn pixels(gpu: &Gpu, canvas: &Canvas) -> Vec<[u8; 4]> {
        gpu.read(canvas).unwrap().as_chunks::<4>().0.to_vec()
    }

    /// What `frame` looks like drawn at its own size over black: its pixels as blue, green,
    /// red and alpha, row by row from the top, which is what the texture holds while its alpha
    /// is premultiplied.
    pub(in super::super) fn shown(gpu: &Gpu, frame: &Frame) -> Vec<[u8; 4]> {
        let (width, height) = frame.size();
        let canvas = gpu.canvas(CanvasSize { width, height }).unwrap();
        let quad = Quad {
            fill: Fill::Texture(frame),
            corners: rectangle(0.0, 0.0, width as f32, height as f32),
            uv: WHOLE_PICTURE,
            opacity: 1.0,
            shape: crate::Shape::default(),
        };
        gpu.compose(&canvas, std::slice::from_ref(&quad));
        pixels(gpu, &canvas)
    }

    pub(in super::super) fn close(pixel: [u8; 4], expected: [u8; 4]) {
        let near = |(found, expected): (&u8, &u8)| found.abs_diff(*expected) <= 1;
        let all_near = pixel.iter().zip(&expected).all(near);
        assert!(all_near, "{pixel:?} is not {expected:?}");
    }

    /// A BGRA surface of a few pixels, as a pool would hand out.
    fn surface() -> objc2_core_foundation::CFRetained<IOSurfaceRef> {
        use objc2_core_foundation::{
            CFDictionary, CFMutableDictionary, CFRetained, CFString, CFType,
        };
        use objc2_core_video::{
            CVPixelBufferCreate, CVPixelBufferGetIOSurface, kCVPixelBufferIOSurfacePropertiesKey,
            kCVPixelFormatType_32BGRA,
        };
        let attributes = CFMutableDictionary::<CFString, CFType>::empty();
        let mut buffer = std::ptr::null_mut();
        // SAFETY: the key is a constant of CoreVideo, the out pointer is valid, and the buffer
        // that comes back is owned by the caller.
        let buffer = unsafe {
            let backing = CFDictionary::<CFString, CFType>::empty();
            attributes.set(kCVPixelBufferIOSurfacePropertiesKey, &backing);
            CVPixelBufferCreate(
                None,
                8,
                8,
                kCVPixelFormatType_32BGRA,
                Some(attributes.as_opaque()),
                NonNull::from(&mut buffer),
            );
            CFRetained::from_raw(NonNull::new(buffer).expect("a pixel buffer"))
        };
        CVPixelBufferGetIOSurface(Some(&buffer)).expect("a surface")
    }

    #[test]
    fn the_surface_used_longest_ago_makes_room_and_an_unused_one_goes_by_itself() {
        let gpu = Gpu::new().expect("a Metal device");
        let surfaces = [surface(), surface(), surface()];
        let ids = surfaces.each_ref().map(|surface| surface.id());
        let mut textures = SurfaceTextures::new(2);
        let known = |textures: &SurfaceTextures| -> Vec<u32> {
            textures.known.iter().map(|(id, ..)| *id).collect()
        };
        let get = |textures: &mut SurfaceTextures, index: usize| {
            let frame = textures.get(&gpu.device, &surfaces[index]);
            assert_eq!(frame.expect("a texture").size(), (8, 8));
        };

        get(&mut textures, 0);
        get(&mut textures, 1);
        get(&mut textures, 0);
        assert_eq!(
            known(&textures),
            [ids[1], ids[0]],
            "the one used last is last"
        );
        // A third surface takes the place of the one used longest ago, not of both.
        get(&mut textures, 2);
        assert_eq!(known(&textures), [ids[0], ids[2]]);

        // A surface the pool no longer hands out is let go although there is room.
        for _ in 0..=SurfaceTextures::STALE {
            get(&mut textures, 2);
        }
        assert_eq!(known(&textures), [ids[2]]);
    }

    #[test]
    fn a_device_is_lost_when_it_is_said_to_be_and_its_removal_can_be_observed() {
        let gpu = Gpu::new().expect("a Metal device");
        assert!(!gpu.lost());
        // What `Watch::new` asks for when the device can be removed, which this one may not
        // be: Metal takes the observer and lets go of it again.
        let lost = Arc::new(AtomicBool::new(false));
        let observer = observe(gpu.device.registryID(), &lost).expect("an observer");
        // SAFETY: the observer that was just returned, removed once.
        unsafe { MTLRemoveDeviceObserver(&observer) };
        assert!(!lost.load(Ordering::Acquire), "nothing was removed");

        // A frame whose commands ran says nothing; the test's own switch does.
        let canvas = gpu
            .canvas(CanvasSize {
                width: 4,
                height: 4,
            })
            .unwrap();
        gpu.compose(&canvas, &[]);
        pixels(&gpu, &canvas);
        assert!(!gpu.lost());
        gpu.lose();
        assert!(gpu.lost());
    }

    #[test]
    fn a_shaped_quad_is_cut_to_its_corners_or_circle_and_framed_by_its_border() {
        let gpu = Gpu::new().expect("a Metal device");
        let canvas = gpu
            .canvas(CanvasSize {
                width: 40,
                height: 40,
            })
            .unwrap();
        let draw = |shape: crate::Shape| {
            let quad = Quad {
                fill: Fill::Color([1.0, 0.0, 0.0, 1.0]),
                corners: rectangle(0.0, 0.0, 40.0, 40.0),
                uv: WHOLE_PICTURE,
                opacity: 1.0,
                shape,
            };
            gpu.compose(&canvas, std::slice::from_ref(&quad));
            let pixels = pixels(&gpu, &canvas);
            move |x: usize, y: usize| pixels[y * 40 + x]
        };
        let (black, red, blue) = ([0, 0, 0, 255], [0, 0, 255, 255], [255, 0, 0, 255]);

        // Rounded by 12 pixels, with a blue border 4 pixels wide (`0xAABBGGRR`).
        let at = draw(crate::Shape {
            corner_radius: 12.0,
            border_width: 4.0,
            border_color: 0xFFFF_0000,
            ..crate::Shape::default()
        });
        close(at(0, 0), black);
        close(at(39, 39), black);
        close(at(20, 20), red);
        close(at(1, 20), blue);
        close(at(20, 38), blue);
        close(at(6, 20), red);

        // A circle cuts the corners further in; no border, no blue.
        let at = draw(crate::Shape {
            circle: true,
            ..crate::Shape::default()
        });
        close(at(5, 5), black);
        close(at(20, 20), red);
        close(at(20, 1), red);
        close(at(1, 20), red);

        // Each corner its own: only the top right and the bottom left are round.
        let at = draw(crate::Shape {
            corners: Some([0.0, 12.0, 0.0, 12.0]),
            ..crate::Shape::default()
        });
        close(at(0, 0), red);
        close(at(39, 0), black);
        close(at(39, 39), red);
        close(at(0, 39), black);

        // Half feathered: gone at the edge, whole from halfway to the middle on.
        let at = draw(crate::Shape {
            feather: 50.0,
            ..crate::Shape::default()
        });
        let level = |x| at(x, 20)[2];
        assert!(level(0) < 10 && level(0) < level(4) && level(4) < level(8));
        close(at(11, 20), red);

        // Plain is the whole square.
        let at = draw(crate::Shape::default());
        close(at(0, 0), red);
        close(at(39, 39), red);
    }

    #[test]
    fn quads_are_blended_back_to_front_where_their_corners_say() {
        let gpu = Gpu::new().expect("a Metal device");
        let color = |rgba, corners, opacity| Quad {
            fill: Fill::Color(rgba),
            corners,
            uv: WHOLE_PICTURE,
            opacity,
            shape: crate::Shape::default(),
        };

        // A picture to sample: red on the left, green on the right.
        let picture = gpu
            .canvas(CanvasSize {
                width: 2,
                height: 1,
            })
            .unwrap();
        let red = color([1.0, 0.0, 0.0, 1.0], rectangle(0.0, 0.0, 1.0, 1.0), 1.0);
        let green = color([0.0, 1.0, 0.0, 1.0], rectangle(1.0, 0.0, 1.0, 1.0), 1.0);
        gpu.compose(&picture, &[red, green]);
        close(pixels(&gpu, &picture)[0], [0, 0, 255, 255]);
        let frame = Frame {
            texture: picture.texture.clone(),
            size: (2, 1),
        };
        assert_eq!(frame.size(), (2, 1));

        let canvas = gpu
            .canvas(CanvasSize {
                width: 4,
                height: 2,
            })
            .unwrap();
        let quads = [
            // The top row: the picture mirrored, at half opacity over the black canvas.
            Quad {
                fill: Fill::Texture(&frame),
                corners: rectangle(0.0, 0.0, 4.0, 1.0),
                uv: [1.0, 0.0, 0.0, 1.0],
                opacity: 0.5,
                shape: crate::Shape::default(),
            },
            // The bottom row: blue, and half-transparent white over its right half.
            color([0.0, 0.0, 1.0, 1.0], rectangle(0.0, 1.0, 4.0, 1.0), 1.0),
            color([1.0, 1.0, 1.0, 0.5], rectangle(2.0, 1.0, 2.0, 1.0), 1.0),
        ];
        gpu.compose(&canvas, &quads);
        let drawn = pixels(&gpu, &canvas);
        // Mirrored: green is on the left. The edges clamp, so the outer pixels are pure.
        close(drawn[0], [0, 128, 0, 255]);
        close(drawn[3], [0, 0, 128, 255]);
        // In between, the two texels are mixed three to one.
        close(drawn[1], [0, 96, 32, 255]);
        close(drawn[4], [255, 0, 0, 255]);
        close(drawn[7], [255, 128, 128, 255]);

        // A canvas is cleared before it is drawn: nothing of the last frame stays.
        gpu.compose(&canvas, &[]);
        close(pixels(&gpu, &canvas)[0], [0, 0, 0, 255]);
    }
}
