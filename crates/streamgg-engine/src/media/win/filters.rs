//! The video filters on Direct3D 11: one small pixel shader per effect, drawn over the whole of
//! an intermediate texture. The same design and maths as `mac/filters.rs`; the constants are laid
//! out by `native/filters.rs`. Written from the maths, not from another program's shaders.

use std::path::Path;

use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BUFFER_DESC, D3D11_CPU_ACCESS_WRITE, D3D11_MAP_WRITE_DISCARD,
    D3D11_MAPPED_SUBRESOURCE, D3D11_USAGE_DYNAMIC, D3D11_VIEWPORT, ID3D11BlendState, ID3D11Buffer,
    ID3D11InputLayout, ID3D11PixelShader, ID3D11ShaderResourceView, ID3D11VertexShader,
};
use windows::core::{PCSTR, s};

use super::capture::Frame;
use super::gpu::{Canvas, Gpu, bytes, compile};
use crate::CanvasSize;
use crate::media::Fill;
use crate::media::MediaError;
use crate::media::filters::{EFFECTS, Pass, ROWS};

/// Every pass samples `picture` (and a mask or a table `image`) with the compositor's sampler
/// and reads the constants of `filters::Pass`. Premultiplied in and out.
const SHADERS: &str = r"
cbuffer Constants : register(b0) {
    float4 rows[6];
};

Texture2D picture : register(t0);
Texture2D image : register(t1);
SamplerState bilinear : register(s0);

struct Varying {
    float4 position : SV_Position;
    float2 uv : TEXCOORD0;
};

// The whole target as a strip of four corners, from the vertex index alone.
Varying whole(uint index : SV_VertexID) {
    float2 uv = float2(float(index & 1), float(index >> 1));
    Varying result;
    result.position = float4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    result.uv = uv;
    return result;
}

float4 straight(float4 c) {
    return c.a > 0.0 ? float4(c.rgb / c.a, c.a) : float4(0.0, 0.0, 0.0, 0.0);
}

float4 premultiplied(float3 rgb, float alpha) {
    alpha = saturate(alpha);
    return float4(saturate(rgb) * alpha, alpha);
}

float luma(float3 c) {
    return dot(c, float3(0.2126, 0.7152, 0.0722));
}

// Gamma exponent, contrast factor around mid-grey, brightness offset.
float3 tone(float3 c, float gamma, float contrast, float brightness) {
    c = pow(max(c, 0.0), gamma);
    return (c - 0.5) * contrast + 0.5 + brightness;
}

float4 color_correction(Varying input) : SV_Target {
    float4 c = straight(picture.Sample(bilinear, input.uv) * rows[0]);
    float3 rgb = pow(max(c.rgb, 0.0), rows[5].w);
    float3 mapped = float3(dot(rows[1].xyz, rgb) + rows[1].w,
                           dot(rows[2].xyz, rgb) + rows[2].w,
                           dot(rows[3].xyz, rgb) + rows[3].w);
    mapped = mapped * rows[4].rgb + rows[5].rgb;
    return premultiplied(mapped, c.a * rows[4].a);
}

// Keyed by the distance in the (Cb, Cr) plane of BT.709; what is near the key loses its colour.
float4 chroma_key(Varying input) : SV_Target {
    float4 c = straight(picture.Sample(bilinear, input.uv) * rows[0]);
    float y = luma(c.rgb);
    float2 chroma = float2((c.b - y) / 1.8556, (c.r - y) / 1.5748);
    float distance_to_key = distance(chroma, rows[1].xy);
    float similarity = rows[1].z;
    float keep = smoothstep(similarity, similarity + rows[1].w, distance_to_key);
    float colour = smoothstep(similarity, similarity + rows[2].x, distance_to_key);
    float3 rgb = lerp(float3(y, y, y), c.rgb, colour);
    rgb = tone(rgb, rows[3].x, rows[2].z, rows[2].w);
    return premultiplied(rgb, c.a * keep * rows[2].y);
}

float4 mask(Varying input) : SV_Target {
    float4 c = straight(picture.Sample(bilinear, input.uv) * rows[0]);
    float4 m = image.Sample(bilinear, input.uv);
    float3 rgb = c.rgb * rows[1].rgb;
    float alpha = c.a * rows[1].a;
    float mode = rows[2].x;
    if (mode < 0.5) {
        alpha *= m.a;
    } else if (mode < 1.5) {
        alpha *= luma(m.rgb);
    } else if (mode < 2.5) {
        rgb += m.rgb;
    } else if (mode < 3.5) {
        rgb *= m.rgb + (1.0 - m.a);
    } else {
        rgb -= m.rgb;
    }
    return premultiplied(rgb, alpha);
}

// An unsharp mask: the picture plus its difference from its four neighbours.
float4 sharpen(Varying input) : SV_Target {
    float2 texel = rows[1].yz;
    float4 c = picture.Sample(bilinear, input.uv) * rows[0];
    float4 around = picture.Sample(bilinear, input.uv + float2(texel.x, 0.0))
                  + picture.Sample(bilinear, input.uv - float2(texel.x, 0.0))
                  + picture.Sample(bilinear, input.uv + float2(0.0, texel.y))
                  + picture.Sample(bilinear, input.uv - float2(0.0, texel.y));
    float3 rgb = c.rgb + (4.0 * c.rgb - around.rgb * rows[0].rgb) * rows[1].x;
    return float4(clamp(rgb, 0.0, c.a), c.a);
}

// A 64-step table in 8 x 8 tiles of 64 x 64 on 512 x 512: blue picks the tile, red and green
// the place in it; two tiles are mixed for the steps of blue between them.
float4 lut(Varying input) : SV_Target {
    float4 c = straight(picture.Sample(bilinear, input.uv) * rows[0]);
    float3 rgb = saturate(c.rgb);
    float blue = rgb.b * 63.0;
    float low = floor(blue);
    float high = min(low + 1.0, 63.0);
    float2 inside = (rgb.rg * 63.0 + 0.5) / 512.0;
    float2 first = float2(fmod(low, 8.0), floor(low / 8.0)) / 8.0;
    float2 second = float2(fmod(high, 8.0), floor(high / 8.0)) / 8.0;
    float3 mapped = lerp(image.Sample(bilinear, first + inside).rgb,
                         image.Sample(bilinear, second + inside).rgb, blue - low);
    return premultiplied(lerp(rgb, mapped, rows[1].x), c.a);
}

// Scaling to the output size. rows[1]: the size of a source texel in texture coordinates, and
// the source's size in pixels.
float4 bilinear_scale(Varying input) : SV_Target {
    return picture.Sample(bilinear, input.uv);
}

// Catmull-Rom.
float cubic(float x) {
    x = abs(x);
    if (x < 1.0) {
        return (1.5 * x - 2.5) * x * x + 1.0;
    }
    return x < 2.0 ? ((-0.5 * x + 2.5) * x - 4.0) * x + 2.0 : 0.0;
}

// Lanczos with a = 3: sinc(x) sinc(x / 3).
float lanczos3(float x) {
    x = abs(x);
    if (x < 1e-5) {
        return 1.0;
    }
    if (x >= 3.0) {
        return 0.0;
    }
    float p = 3.14159265 * x;
    return 3.0 * sin(p) * sin(p / 3.0) / (p * p);
}

// The weighted sum of the 2r x 2r texels around the point, sampled at their centres. Ringing
// can leave a premultiplied colour above its alpha or below zero: it is clamped back.
float4 resample(float2 uv, int radius, bool lanczos) {
    float2 position = uv * rows[1].zw - 0.5;
    float2 base = floor(position);
    float2 f = position - base;
    float wx[6];
    float wy[6];
    [unroll] for (int i = 0; i < 6; i++) {
        float t = float(i + 1 - radius);
        wx[i] = lanczos ? lanczos3(t - f.x) : cubic(t - f.x);
        wy[i] = lanczos ? lanczos3(t - f.y) : cubic(t - f.y);
    }
    float4 sum = float4(0.0, 0.0, 0.0, 0.0);
    float total = 0.0;
    [unroll] for (int y = 0; y < 6; y++) {
        [unroll] for (int x = 0; x < 6; x++) {
            if (x < 2 * radius && y < 2 * radius) {
                float2 texel = base + float2(float(x + 1 - radius), float(y + 1 - radius)) + 0.5;
                float w = wx[x] * wy[y];
                sum += picture.SampleLevel(bilinear, texel * rows[1].xy, 0) * w;
                total += w;
            }
        }
    }
    float4 c = max(sum / total, 0.0);
    c.a = saturate(c.a);
    return float4(min(c.rgb, c.a), c.a);
}

float4 bicubic_scale(Varying input) : SV_Target {
    return resample(input.uv, 2, false);
}

float4 lanczos_scale(Varying input) : SV_Target {
    return resample(input.uv, 3, true);
}

// The mean of 4 x 4 bilinear taps rows[1].xy apart, centred on the point.
float4 blur(Varying input) : SV_Target {
    float4 sum = float4(0.0, 0.0, 0.0, 0.0);
    [unroll] for (int y = 0; y < 4; y++) {
        [unroll] for (int x = 0; x < 4; x++) {
            float2 offset = (float2(float(x), float(y)) - 1.5) * rows[1].xy;
            sum += picture.SampleLevel(bilinear, input.uv + offset, 0);
        }
    }
    return sum / 16.0 * rows[0];
}
";

/// The pixel shaders in the order of `filters::Effect`.
const FUNCTIONS: [PCSTR; EFFECTS] = [
    s!("color_correction"),
    s!("chroma_key"),
    s!("mask"),
    s!("sharpen"),
    s!("lut"),
    s!("bilinear_scale"),
    s!("bicubic_scale"),
    s!("lanczos_scale"),
    s!("blur"),
];

/// The filters' shaders and the buffer their constants go through.
pub(super) struct Effects {
    vertex: ID3D11VertexShader,
    pixel: [ID3D11PixelShader; EFFECTS],
    constants: ID3D11Buffer,
}

impl Effects {
    fn new(gpu: &Gpu) -> Result<Self, MediaError> {
        let failed = |call: &'static str| {
            move |error: windows::core::Error| MediaError::Gpu(format!("{call}: {error}"))
        };
        let missing = |what: &str| MediaError::Gpu(format!("no {what} for the video filters"));
        let vertex_code = compile(SHADERS, s!("whole"), s!("vs_4_0"))?;
        let mut pixel = Vec::with_capacity(EFFECTS);
        // SAFETY: the compiled code is alive for each call, and every out value is a local
        // checked before use.
        unsafe {
            let mut vertex = None;
            gpu.device
                .CreateVertexShader(bytes(&vertex_code), None, Some(&mut vertex))
                .map_err(failed("CreateVertexShader"))?;
            for entry in FUNCTIONS {
                let code = compile(SHADERS, entry, s!("ps_4_0"))?;
                let mut shader = None;
                gpu.device
                    .CreatePixelShader(bytes(&code), None, Some(&mut shader))
                    .map_err(failed("CreatePixelShader"))?;
                pixel.push(shader.ok_or_else(|| missing("pixel shader"))?);
            }
            let buffer = D3D11_BUFFER_DESC {
                ByteWidth: (ROWS * 16) as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            };
            let mut constants = None;
            gpu.device
                .CreateBuffer(&buffer, None, Some(&mut constants))
                .map_err(failed("CreateBuffer"))?;
            Ok(Self {
                vertex: vertex.ok_or_else(|| missing("vertex shader"))?,
                pixel: pixel.try_into().map_err(|_| missing("pixel shader"))?,
                constants: constants.ok_or_else(|| missing("constant buffer"))?,
            })
        }
    }
}

/// The picture in `path`, as the image source shows it.
pub(crate) fn load_image(gpu: &Gpu, path: &Path) -> Option<Frame> {
    super::image::load(&gpu.device, path).ok()
}

impl Gpu {
    /// Compiles the effects' shaders, on the calling thread, unless they are compiled: called
    /// on a thread of its own when the first filter is there, so that the render thread does
    /// not compile them in a frame.
    pub(crate) fn prepare_filters(&self) {
        let _ = self.effects();
    }

    /// The effects' shaders, compiled by the first call; one that comes while another thread
    /// compiles them waits for that.
    fn effects(&self) -> Option<&Effects> {
        let effects = self.effects.get_or_init(|| {
            Effects::new(self)
                .inspect_err(|error| log::warn!("no video filters: {error}"))
                .ok()
        });
        effects.as_ref()
    }

    /// Draws `passes` over `input`; see the contract in `media.rs`.
    pub(crate) fn filter(
        &self,
        input: &Fill<'_>,
        size: (u32, u32),
        passes: &[Pass<'_>],
        targets: &mut [Option<Canvas>; 2],
    ) -> Option<usize> {
        if passes.is_empty() {
            return None;
        }
        let effects = self.effects()?;
        let size = (size.0.clamp(1, 16384), size.1.clamp(1, 16384));
        for target in targets.iter_mut().take(passes.len()) {
            if !target.as_ref().is_some_and(|canvas| canvas.size == size) {
                let canvas_size = CanvasSize {
                    width: size.0,
                    height: size.1,
                };
                *target = Some(self.canvas(canvas_size).ok()?);
            }
        }
        let (mut picture, mut tint): (&ID3D11ShaderResourceView, [f32; 4]) = match input {
            Fill::Color([red, green, blue, alpha]) => (
                &self.white,
                [red * alpha, green * alpha, blue * alpha, *alpha],
            ),
            Fill::Texture(frame) => (frame.picture(), [1.0; 4]),
            Fill::Canvas(canvas) => (&canvas.picture, [1.0; 4]),
        };
        let viewport = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: size.0 as f32,
            Height: size.1 as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        let context = &self.context;
        let mut drawn = 0;
        // SAFETY: every object belongs to this device. The context is held from `Enter` to
        // `Leave`, so the state set here is the state drawn with. The mapped constant buffer is
        // `ROWS * 16` bytes, the size of `constants`.
        unsafe {
            self.lock.Enter();
            context.RSSetViewports(Some(&[viewport]));
            context.RSSetState(&self.rasterizer);
            // No blending: every pixel of the target is written.
            context.OMSetBlendState(None::<&ID3D11BlendState>, None, u32::MAX);
            context.OMSetDepthStencilState(None, 0);
            context.IASetInputLayout(None::<&ID3D11InputLayout>);
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            context.VSSetShader(&effects.vertex, None);
            context.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            context.PSSetConstantBuffers(0, Some(&[Some(effects.constants.clone())]));
            for (index, pass) in passes.iter().enumerate() {
                let Some(target) = targets[index % 2].as_ref() else {
                    break;
                };
                let mut constants = pass.constants;
                constants[0] = tint;
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                if context
                    .Map(
                        &effects.constants,
                        0,
                        D3D11_MAP_WRITE_DISCARD,
                        0,
                        Some(&mut mapped),
                    )
                    .is_err()
                {
                    break;
                }
                std::ptr::copy_nonoverlapping(
                    constants.as_ptr().cast::<u8>(),
                    mapped.pData.cast::<u8>(),
                    size_of_val(&constants),
                );
                context.Unmap(&effects.constants, 0);

                context.OMSetRenderTargets(Some(&[Some(target.target.clone())]), None);
                context.PSSetShader(&effects.pixel[pass.effect as usize], None);
                let image = pass.image.map(|image| image.picture().clone());
                context.PSSetShaderResources(0, Some(&[Some(picture.clone()), image]));
                context.Draw(4, 0);
                // The target is read by the next pass; it cannot be bound as both.
                context.PSSetShaderResources(0, Some(&[None, None]));
                context.OMSetRenderTargets(None, None);
                picture = &target.picture;
                tint = [1.0; 4];
                drawn += 1;
            }
            self.lock.Leave();
        }
        (drawn == passes.len()).then_some((passes.len() - 1) % 2)
    }
}
