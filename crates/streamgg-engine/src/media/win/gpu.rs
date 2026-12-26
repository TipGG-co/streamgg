//! The Direct3D 11 device and the compositor: one textured quad per item, drawn back to front.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicI32, Ordering};

use windows::Win32::Foundation::{E_FAIL, HMODULE, LUID};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP, ID3DBlob,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_VERTEX_BUFFER,
    D3D11_BLEND_DESC, D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD,
    D3D11_BUFFER_DESC, D3D11_COLOR_WRITE_ENABLE_ALL, D3D11_CPU_ACCESS_READ, D3D11_CPU_ACCESS_WRITE,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_CULL_NONE,
    D3D11_FILL_SOLID, D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_FLOAT32_MAX, D3D11_INPUT_ELEMENT_DESC,
    D3D11_INPUT_PER_VERTEX_DATA, D3D11_MAP_READ, D3D11_MAP_WRITE_DISCARD, D3D11_MAPPED_SUBRESOURCE,
    D3D11_RASTERIZER_DESC, D3D11_SAMPLER_DESC, D3D11_SDK_VERSION, D3D11_SUBRESOURCE_DATA,
    D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC,
    D3D11_USAGE_IMMUTABLE, D3D11_USAGE_STAGING, D3D11_VIEWPORT, D3D11CreateDevice,
    ID3D11BlendState, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11InputLayout,
    ID3D11Multithread, ID3D11PixelShader, ID3D11RasterizerState, ID3D11RenderTargetView,
    ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R32G32_FLOAT,
    DXGI_FORMAT_R32G32B32A32_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{DXGI_ERROR_DEVICE_REMOVED, IDXGIDevice};
use windows::Win32::System::Com::{CO_MTA_USAGE_COOKIE, CoDecrementMTAUsage, CoIncrementMTAUsage};
use windows::core::{HRESULT, Interface, PCSTR, s};

use super::capture::Frame;
use super::os;
use crate::CanvasSize;
use crate::media::{Fill, MediaError, Outline, Quad};

/// The quads of one draw. A scene has a few items; more than this are not drawn.
const MAX_QUADS: usize = 256;

/// One shader pair draws everything: a colour is the white texture times the colour. An item's
/// rounded corners or circle and its border (`Outline`) are cut in the same pixel shader, from
/// the distance of the pixel to the outline, as in `mac/gpu.rs`; a plain picture skips that.
const SHADERS: &str = "
struct Vertex {
    float4 position : SV_Position;
    float2 uv : TEXCOORD0;
    float4 color : COLOR0;
    float2 local : TEXCOORD1;
    float4 shape : TEXCOORD2;
    float4 border : COLOR1;
    float4 radii : TEXCOORD3;
};

Vertex vertex(float2 position : POSITION, float2 uv : TEXCOORD0, float4 color : COLOR0,
              float2 local : TEXCOORD1, float4 shape : TEXCOORD2, float4 border : COLOR1,
              float4 radii : TEXCOORD3) {
    Vertex result;
    result.position = float4(position, 0.0, 1.0);
    result.uv = uv;
    result.color = color;
    result.local = local;
    result.shape = shape;
    result.border = border;
    result.radii = radii;
    return result;
}

Texture2D picture : register(t0);
SamplerState bilinear : register(s0);

// How far the point `p` is outside the outline, in pixels; negative inside. An ellipse's is
// its implicit function over the length of its gradient, close enough near the edge.
float outside(float2 p, float2 size, float4 radii) {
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

float4 pixel(Vertex input) : SV_Target {
    float4 c = picture.Sample(bilinear, input.uv) * input.color;
    if (all(input.shape == 0.0)) {
        return c;
    }
    float d = outside(input.local, input.shape.xy, input.radii);
    if (input.shape.z > 0.0) {
        c = lerp(c, input.border, saturate(d + input.shape.z + 0.5));
    }
    if (input.shape.w > 1.0) {
        return c * smoothstep(0.0, input.shape.w, -d);
    }
    return c * saturate(0.5 - d);
}
";

#[repr(C)]
#[derive(Clone, Copy)]
struct Vertex {
    /// Clip space.
    position: [f32; 2],
    uv: [f32; 2],
    /// Premultiplied; multiplied into the texture.
    color: [f32; 4],
    /// Target pixels from the quad's top-left corner, along its edges.
    local: [f32; 2],
    /// `Outline`, the same at every corner.
    shape: [f32; 4],
    border: [f32; 4],
    radii: [f32; 4],
}

/// The graphics device and the compositor. `Send + Sync`: Direct3D 11 objects are free-threaded
/// and the device context is protected (`SetMultithreadProtected`).
pub(crate) struct Gpu {
    pub(super) device: ID3D11Device,
    pub(super) context: ID3D11DeviceContext,
    /// Holds the context over a run of calls: Windows Graphics Capture and Media Foundation use
    /// the same context from their own threads.
    pub(super) lock: ID3D11Multithread,
    name: String,
    /// The adapter the device is on, for finding its encoders.
    pub(super) adapter: LUID,
    vertex_shader: ID3D11VertexShader,
    pixel_shader: ID3D11PixelShader,
    layout: ID3D11InputLayout,
    vertices: ID3D11Buffer,
    pub(super) sampler: ID3D11SamplerState,
    blend: ID3D11BlendState,
    pub(super) rasterizer: ID3D11RasterizerState,
    /// One white pixel: what a colour fill samples.
    pub(super) white: ID3D11ShaderResourceView,
    /// The video filters' shaders, compiled on first use (`filters.rs`); `None` when they did
    /// not compile.
    pub(super) effects: OnceLock<Option<super::filters::Effects>>,
    /// Why the device stopped working (the driver was replaced, the adapter went away): a
    /// failed `HRESULT`, or 0 while it works.
    lost: AtomicI32,
    // Last: released after everything above.
    _apartment: Apartment,
}

/// Keeps COM's multithreaded apartment alive, for the threads of the engine that never
/// initialised COM themselves. Holds the address of a `CO_MTA_USAGE_COOKIE`.
pub(super) struct Apartment(usize);

impl Apartment {
    pub(super) fn enter() -> windows::core::Result<Self> {
        // SAFETY: no pointers. The cookie is given back once, in `drop`.
        let cookie = unsafe { CoIncrementMTAUsage() }?;
        Ok(Self(cookie.0 as usize))
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: the cookie `CoIncrementMTAUsage` returned in `enter`, given back once.
        unsafe {
            let _ = CoDecrementMTAUsage(CO_MTA_USAGE_COOKIE(self.0 as *mut _));
        }
    }
}

/// A render target. `Send`.
pub(crate) struct Canvas {
    pub(super) texture: ID3D11Texture2D,
    pub(super) target: ID3D11RenderTargetView,
    pub(super) picture: ID3D11ShaderResourceView,
    pub(super) size: (u32, u32),
}

/// A failure the system did not report as one: an out value that stayed empty after a call
/// that succeeded, or a value nothing can be done with. Not `Error::empty()`, which is `S_OK`
/// and reads "the operation completed successfully".
pub(super) fn failed(what: &str) -> windows::core::Error {
    windows::core::Error::new(E_FAIL, what)
}

/// Compiles the function `entry` of the HLSL `source` for the shader model `target`.
pub(super) fn compile(source: &str, entry: PCSTR, target: PCSTR) -> Result<ID3DBlob, MediaError> {
    let mut code = None;
    let mut errors = None;
    // SAFETY: the source is `source.len()` readable bytes, the names are NUL-terminated
    // literals and both out pointers are valid for the call.
    let compiled = unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            None,
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    match (compiled, code) {
        (Ok(()), Some(code)) => Ok(code),
        (result, _) => {
            // SAFETY: a blob's pointer is valid for its size while the blob lives.
            let log = errors.map(|errors: ID3DBlob| unsafe {
                let text = std::slice::from_raw_parts(
                    errors.GetBufferPointer().cast::<u8>(),
                    errors.GetBufferSize(),
                );
                String::from_utf8_lossy(text).into_owned()
            });
            Err(MediaError::Gpu(format!(
                "the shaders did not compile: {:?} {}",
                result.err(),
                log.unwrap_or_default()
            )))
        }
    }
}

/// The bytes of a compiled shader.
pub(super) fn bytes(blob: &ID3DBlob) -> &[u8] {
    // SAFETY: a blob's pointer is valid for its size while the blob lives.
    unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize()) }
}

/// What `D3D11_TEXTURE2D_DESC` is for a plain texture of one level.
fn texture_desc(size: (u32, u32), format: DXGI_FORMAT, bind: u32) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: size.0,
        Height: size.1,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    }
}

impl Gpu {
    pub(crate) fn new() -> Result<Self, MediaError> {
        let gpu = |call: &'static str| {
            move |error: windows::core::Error| MediaError::Gpu(format!("{call}: {error}"))
        };
        let missing = |what: &'static str| MediaError::Gpu(format!("no {what}"));
        // First, and released by its own drop on every way out below.
        let apartment = Apartment::enter().map_err(gpu("CoIncrementMTAUsage"))?;
        // SAFETY: plain Direct3D 11 set-up. Every pointer handed over is a valid local for the
        // call, every out value is checked before use, and the descriptions outlive their calls.
        unsafe {
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                // BGRA for the capture and the swap chains, video for the encoder.
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(gpu("D3D11CreateDevice"))?;
            let device: ID3D11Device = device.ok_or_else(|| missing("device"))?;
            let context: ID3D11DeviceContext = context.ok_or_else(|| missing("device context"))?;
            let lock: ID3D11Multithread = context.cast().map_err(gpu("ID3D11Multithread"))?;
            let _ = lock.SetMultithreadProtected(true);

            let dxgi: IDXGIDevice = device.cast().map_err(gpu("IDXGIDevice"))?;
            let adapter = dxgi.GetAdapter().map_err(gpu("IDXGIDevice::GetAdapter"))?;
            let adapter = adapter.GetDesc().map_err(gpu("IDXGIAdapter::GetDesc"))?;
            let length = adapter.Description.iter().position(|unit| *unit == 0);
            let model = String::from_utf16_lossy(&adapter.Description[..length.unwrap_or(0)]);

            let vertex_code = compile(SHADERS, s!("vertex"), s!("vs_4_0"))?;
            let pixel_code = compile(SHADERS, s!("pixel"), s!("ps_4_0"))?;
            let mut vertex_shader = None;
            let mut pixel_shader = None;
            device
                .CreateVertexShader(bytes(&vertex_code), None, Some(&mut vertex_shader))
                .map_err(gpu("CreateVertexShader"))?;
            device
                .CreatePixelShader(bytes(&pixel_code), None, Some(&mut pixel_shader))
                .map_err(gpu("CreatePixelShader"))?;

            let element =
                |name: PCSTR, format: DXGI_FORMAT, offset: u32| D3D11_INPUT_ELEMENT_DESC {
                    SemanticName: name,
                    SemanticIndex: 0,
                    Format: format,
                    InputSlot: 0,
                    AlignedByteOffset: offset,
                    InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                    InstanceDataStepRate: 0,
                };
            let elements = [
                element(s!("POSITION"), DXGI_FORMAT_R32G32_FLOAT, 0),
                element(s!("TEXCOORD"), DXGI_FORMAT_R32G32_FLOAT, 8),
                element(s!("COLOR"), DXGI_FORMAT_R32G32B32A32_FLOAT, 16),
                D3D11_INPUT_ELEMENT_DESC {
                    SemanticIndex: 1,
                    ..element(s!("TEXCOORD"), DXGI_FORMAT_R32G32_FLOAT, 32)
                },
                D3D11_INPUT_ELEMENT_DESC {
                    SemanticIndex: 2,
                    ..element(s!("TEXCOORD"), DXGI_FORMAT_R32G32B32A32_FLOAT, 40)
                },
                D3D11_INPUT_ELEMENT_DESC {
                    SemanticIndex: 1,
                    ..element(s!("COLOR"), DXGI_FORMAT_R32G32B32A32_FLOAT, 56)
                },
                D3D11_INPUT_ELEMENT_DESC {
                    SemanticIndex: 3,
                    ..element(s!("TEXCOORD"), DXGI_FORMAT_R32G32B32A32_FLOAT, 72)
                },
            ];
            let mut layout = None;
            device
                .CreateInputLayout(&elements, bytes(&vertex_code), Some(&mut layout))
                .map_err(gpu("CreateInputLayout"))?;

            let buffer = D3D11_BUFFER_DESC {
                ByteWidth: (MAX_QUADS * 4 * size_of::<Vertex>()) as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_VERTEX_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            };
            let mut vertices = None;
            device
                .CreateBuffer(&buffer, None, Some(&mut vertices))
                .map_err(gpu("CreateBuffer"))?;

            let sampling = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxAnisotropy: 1,
                MaxLOD: D3D11_FLOAT32_MAX,
                ..Default::default()
            };
            let mut sampler = None;
            device
                .CreateSamplerState(&sampling, Some(&mut sampler))
                .map_err(gpu("CreateSamplerState"))?;

            // Premultiplied alpha: the source as it is, over what its alpha leaves of the target.
            let mut blending = D3D11_BLEND_DESC::default();
            let over = &mut blending.RenderTarget[0];
            over.BlendEnable = true.into();
            over.SrcBlend = D3D11_BLEND_ONE;
            over.DestBlend = D3D11_BLEND_INV_SRC_ALPHA;
            over.BlendOp = D3D11_BLEND_OP_ADD;
            over.SrcBlendAlpha = D3D11_BLEND_ONE;
            over.DestBlendAlpha = D3D11_BLEND_INV_SRC_ALPHA;
            over.BlendOpAlpha = D3D11_BLEND_OP_ADD;
            over.RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8;
            let mut blend = None;
            device
                .CreateBlendState(&blending, Some(&mut blend))
                .map_err(gpu("CreateBlendState"))?;

            let filling = D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                // A mirrored item is wound the other way round.
                CullMode: D3D11_CULL_NONE,
                DepthClipEnable: true.into(),
                ..Default::default()
            };
            let mut rasterizer = None;
            device
                .CreateRasterizerState(&filling, Some(&mut rasterizer))
                .map_err(gpu("CreateRasterizerState"))?;

            let mut pixel = texture_desc(
                (1, 1),
                DXGI_FORMAT_B8G8R8A8_UNORM,
                D3D11_BIND_SHADER_RESOURCE.0 as u32,
            );
            pixel.Usage = D3D11_USAGE_IMMUTABLE;
            let opaque_white = [0xFF_u8; 4];
            let content = D3D11_SUBRESOURCE_DATA {
                pSysMem: opaque_white.as_ptr().cast(),
                SysMemPitch: 4,
                SysMemSlicePitch: 4,
            };
            let mut texture = None;
            device
                .CreateTexture2D(&pixel, Some(&content), Some(&mut texture))
                .map_err(gpu("CreateTexture2D"))?;
            let texture = texture.ok_or_else(|| missing("texture"))?;
            let mut white = None;
            device
                .CreateShaderResourceView(&texture, None, Some(&mut white))
                .map_err(gpu("CreateShaderResourceView"))?;

            Ok(Self {
                device,
                context,
                lock,
                name: format!("Direct3D 11 on {model}"),
                adapter: adapter.AdapterLuid,
                vertex_shader: vertex_shader.ok_or_else(|| missing("vertex shader"))?,
                pixel_shader: pixel_shader.ok_or_else(|| missing("pixel shader"))?,
                layout: layout.ok_or_else(|| missing("input layout"))?,
                vertices: vertices.ok_or_else(|| missing("vertex buffer"))?,
                sampler: sampler.ok_or_else(|| missing("sampler"))?,
                blend: blend.ok_or_else(|| missing("blend state"))?,
                rasterizer: rasterizer.ok_or_else(|| missing("rasterizer state"))?,
                white: white.ok_or_else(|| missing("texture view"))?,
                effects: OnceLock::new(),
                lost: AtomicI32::new(0),
                _apartment: apartment,
            })
        }
    }

    /// The adapter and API, for the log: "Direct3D 11 on NVIDIA GeForce …".
    pub(crate) fn name(&self) -> String {
        self.name.clone()
    }

    /// A BGRA render target of `size` pixels.
    pub(crate) fn canvas(&self, size: CanvasSize) -> Result<Canvas, MediaError> {
        let size = (size.width.max(1), size.height.max(1));
        let bind = D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0;
        let desc = texture_desc(size, DXGI_FORMAT_B8G8R8A8_UNORM, bind as u32);
        let missing = || MediaError::Gpu("no canvas".into());
        // SAFETY: the description and the out pointers are valid locals for each call.
        unsafe {
            let mut texture = None;
            self.device
                .CreateTexture2D(&desc, None, Some(&mut texture))
                .map_err(os("CreateTexture2D"))?;
            let texture = texture.ok_or_else(missing)?;
            let mut target = None;
            self.device
                .CreateRenderTargetView(&texture, None, Some(&mut target))
                .map_err(os("CreateRenderTargetView"))?;
            let mut picture = None;
            self.device
                .CreateShaderResourceView(&texture, None, Some(&mut picture))
                .map_err(os("CreateShaderResourceView"))?;
            Ok(Canvas {
                texture,
                target: target.ok_or_else(missing)?,
                picture: picture.ok_or_else(missing)?,
                size,
            })
        }
    }

    /// The pixels of `canvas` as blue, green, red and alpha, row by row from the top. Waits for
    /// the GPU: for a screenshot, never for every frame.
    pub(crate) fn read(&self, canvas: &Canvas) -> Result<Vec<u8>, MediaError> {
        let (width, height) = canvas.size;
        let mut desc = texture_desc(canvas.size, DXGI_FORMAT_B8G8R8A8_UNORM, 0);
        desc.Usage = D3D11_USAGE_STAGING;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        let row = width as usize * 4;
        // SAFETY: the description and the out pointers are valid locals for each call. The
        // context is held from `Enter` to `Leave`. A mapped staging texture is `height` rows
        // `RowPitch` bytes apart, each at least `row` bytes long, until `Unmap`.
        unsafe {
            let mut staging = None;
            self.device
                .CreateTexture2D(&desc, None, Some(&mut staging))
                .map_err(os("CreateTexture2D"))?;
            let staging: ID3D11Texture2D = staging
                .ok_or_else(|| MediaError::Gpu("no texture to read the canvas into".into()))?;
            self.lock.Enter();
            self.context.CopyResource(&staging, &canvas.texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            let read = self
                .context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map(|()| {
                    let mut bytes = Vec::with_capacity(row * height as usize);
                    for y in 0..height as usize {
                        let start = mapped.pData.cast::<u8>().add(y * mapped.RowPitch as usize);
                        bytes.extend_from_slice(std::slice::from_raw_parts(start, row));
                    }
                    self.context.Unmap(&staging, 0);
                    bytes
                });
            self.lock.Leave();
            read.map_err(os("ID3D11DeviceContext::Map"))
        }
    }

    /// Clears `target` to opaque black and draws `quads` back to front.
    pub(crate) fn compose(&self, target: &Canvas, quads: &[Quad<'_>]) {
        self.draw(&target.target, target.size, quads.iter().map(Into::into));
    }

    /// Whether the device is gone: the driver was replaced or reset, or the adapter went away.
    /// Nothing is drawn with this `Gpu` any more then, and whoever has it makes a new one. The
    /// render thread asks once a frame: a device that is gone draws nothing and says so nowhere
    /// else.
    pub(crate) fn lost(&self) -> bool {
        // SAFETY: reads the device's state.
        if let Err(error) = unsafe { self.device.GetDeviceRemovedReason() } {
            self.report_lost(error.code());
        }
        self.removed().is_some()
    }

    /// For tests: [`Gpu::lost`] says that the device is gone from now on.
    pub(crate) fn lose(&self) {
        self.report_lost(DXGI_ERROR_DEVICE_REMOVED);
    }

    /// Why the device is gone, as far as [`Gpu::lost`] or a present has found it so; `None`
    /// while it works.
    pub(super) fn removed(&self) -> Option<HRESULT> {
        let reason = self.lost.load(Ordering::Relaxed);
        (reason != 0).then_some(HRESULT(reason))
    }

    /// Notes that the device is gone, and says so the first time. The render thread then makes
    /// a new `Gpu` and everything on it (`render`).
    pub(super) fn report_lost(&self, reason: HRESULT) {
        let first = self
            .lost
            .compare_exchange(0, reason.0, Ordering::Relaxed, Ordering::Relaxed);
        if first.is_ok() {
            log::error!("the graphics device is gone ({reason:?})");
        }
    }

    /// Clears `target`, `size` pixels, to opaque black and draws `layers` back to front.
    pub(super) fn draw<'a>(
        &self,
        target: &ID3D11RenderTargetView,
        size: (u32, u32),
        layers: impl ExactSizeIterator<Item = Layer<'a>> + Clone,
    ) {
        let context = &self.context;
        let count = layers.len().min(MAX_QUADS);
        let (width, height) = (size.0 as f32, size.1 as f32);
        let viewport = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: width,
            Height: height,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        // SAFETY: every object belongs to this device. The context is held from `Enter` to
        // `Leave`, so the state set here is the state drawn with. The mapped vertex buffer is
        // `MAX_QUADS * 4` vertices long and `count` is at most `MAX_QUADS`.
        unsafe {
            self.lock.Enter();
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            let filled = count > 0
                && context
                    .Map(
                        &self.vertices,
                        0,
                        D3D11_MAP_WRITE_DISCARD,
                        0,
                        Some(&mut mapped),
                    )
                    .is_ok();
            if filled {
                let vertices =
                    std::slice::from_raw_parts_mut(mapped.pData.cast::<[Vertex; 4]>(), count);
                for (layer, out) in layers.clone().zip(vertices) {
                    let [left, top, right, bottom] = layer.uv;
                    // A strip: top-left, top-right, bottom-left, bottom-right.
                    let corners = [0, 1, 3, 2].map(|corner| layer.corners[corner]);
                    let uvs = [[left, top], [right, top], [left, bottom], [right, bottom]];
                    let Outline {
                        shape,
                        radii,
                        border,
                    } = layer.outline;
                    let (w, h) = (shape[0], shape[1]);
                    let local = [[0.0, 0.0], [w, 0.0], [0.0, h], [w, h]];
                    *out = std::array::from_fn(|index| Vertex {
                        position: [
                            corners[index][0] / width * 2.0 - 1.0,
                            1.0 - corners[index][1] / height * 2.0,
                        ],
                        uv: uvs[index],
                        color: layer.color,
                        local: local[index],
                        shape,
                        border,
                        radii,
                    });
                }
                context.Unmap(&self.vertices, 0);
            }

            context.OMSetRenderTargets(Some(&[Some(target.clone())]), None);
            context.ClearRenderTargetView(target, &[0.0, 0.0, 0.0, 1.0]);
            if filled {
                context.RSSetViewports(Some(&[viewport]));
                context.RSSetState(&self.rasterizer);
                context.OMSetBlendState(&self.blend, None, u32::MAX);
                context.OMSetDepthStencilState(None, 0);
                context.IASetInputLayout(&self.layout);
                context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
                let buffer = Some(self.vertices.clone());
                let stride = size_of::<Vertex>() as u32;
                context.IASetVertexBuffers(0, 1, Some(&buffer), Some(&stride), Some(&0));
                context.VSSetShader(&self.vertex_shader, None);
                context.PSSetShader(&self.pixel_shader, None);
                context.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
                for (index, layer) in layers.take(count).enumerate() {
                    let picture = layer.picture.unwrap_or(&self.white);
                    context.PSSetShaderResources(0, Some(&[Some(picture.clone())]));
                    context.Draw(4, index as u32 * 4);
                }
                // A bound picture stays referenced: the capture could not take its frame back.
                context.PSSetShaderResources(0, Some(&[None]));
            }
            // A canvas cannot be read (preview, encoder) while it is the render target.
            context.OMSetRenderTargets(None, None);
            self.lock.Leave();
        }
    }
}

/// One quad as the compositor draws it.
#[derive(Clone, Copy)]
pub(super) struct Layer<'a> {
    /// `None` is a plain colour.
    pub picture: Option<&'a ID3D11ShaderResourceView>,
    /// Target pixels, y down: top-left, top-right, bottom-right, bottom-left.
    pub corners: [[f32; 2]; 4],
    /// Left, top, right, bottom.
    pub uv: [f32; 4],
    /// Premultiplied; multiplied into the picture.
    pub color: [f32; 4],
    /// Its corners and border; all zero for a plain picture.
    pub outline: Outline,
}

impl<'a> From<&Quad<'a>> for Layer<'a> {
    fn from(quad: &Quad<'a>) -> Self {
        let opacity = quad.opacity.clamp(0.0, 1.0);
        let (picture, color) = match &quad.fill {
            Fill::Color([red, green, blue, alpha]) => {
                let alpha = alpha * opacity;
                (None, [red * alpha, green * alpha, blue * alpha, alpha])
            }
            // A frame is premultiplied already.
            Fill::Texture(frame) => (Some(Frame::picture(frame)), [opacity; 4]),
            Fill::Canvas(canvas) => (Some(&canvas.picture), [opacity; 4]),
        };
        Layer {
            picture,
            corners: quad.corners,
            uv: quad.uv,
            color,
            outline: quad.outline(),
        }
    }
}
