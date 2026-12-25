//! The video filters on Metal: one small fragment shader per effect, drawn over the whole of an
//! intermediate texture. The maths is in `native/filters.rs`, which lays out the constants; the
//! shaders here only apply it. Written from the maths, not from another program's shaders.

use std::path::Path;
use std::ptr::NonNull;

use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_foundation::{NSString, ns_string};
use objc2_metal::{
    MTLCommandBuffer, MTLCommandEncoder, MTLCommandQueue, MTLDevice, MTLLibrary, MTLPixelFormat,
    MTLPrimitiveType, MTLRenderCommandEncoder, MTLRenderPipelineDescriptor, MTLRenderPipelineState,
};

use super::super::Fill;
use super::super::filters::{EFFECTS, Pass};
use super::gpu::{Canvas, Frame, Gpu};
use super::still::LONGEST_SIDE;
use crate::CanvasSize;

/// Every pass samples texture 0 (and a mask or a table texture 1) with the compositor's
/// sampler and reads the constants of `filters::Pass` from buffer 0. Premultiplied in and out.
const SHADERS: &str = r"
#include <metal_stdlib>
using namespace metal;

struct Varying {
    float4 position [[position]];
    float2 uv;
};

// The whole target as a strip of four corners, from the vertex index alone.
vertex Varying whole(uint index [[vertex_id]]) {
    float2 uv = float2(float(index & 1), float(index >> 1));
    Varying out;
    out.position = float4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0);
    out.uv = uv;
    return out;
}

struct Constants {
    float4 rows[6];
};

static float4 straight(float4 c) {
    return c.a > 0.0 ? float4(c.rgb / c.a, c.a) : float4(0.0);
}

static float4 premultiplied(float3 rgb, float alpha) {
    alpha = saturate(alpha);
    return float4(saturate(rgb) * alpha, alpha);
}

static float luma(float3 c) {
    return dot(c, float3(0.2126, 0.7152, 0.0722));
}

// Gamma exponent, contrast factor around mid-grey, brightness offset.
static float3 tone(float3 c, float gamma, float contrast, float brightness) {
    c = pow(max(c, 0.0), gamma);
    return (c - 0.5) * contrast + 0.5 + brightness;
}

fragment float4 color_correction(Varying in [[stage_in]],
                                 texture2d<float> picture [[texture(0)]],
                                 sampler bilinear [[sampler(0)]],
                                 constant Constants &k [[buffer(0)]]) {
    float4 c = straight(picture.sample(bilinear, in.uv) * k.rows[0]);
    float3 rgb = pow(max(c.rgb, 0.0), k.rows[5].w);
    float3 mapped = float3(dot(k.rows[1].xyz, rgb) + k.rows[1].w,
                           dot(k.rows[2].xyz, rgb) + k.rows[2].w,
                           dot(k.rows[3].xyz, rgb) + k.rows[3].w);
    mapped = mapped * k.rows[4].rgb + k.rows[5].rgb;
    return premultiplied(mapped, c.a * k.rows[4].a);
}

// Keyed by the distance in the (Cb, Cr) plane of BT.709; what is near the key loses its colour.
fragment float4 chroma_key(Varying in [[stage_in]],
                           texture2d<float> picture [[texture(0)]],
                           sampler bilinear [[sampler(0)]],
                           constant Constants &k [[buffer(0)]]) {
    float4 c = straight(picture.sample(bilinear, in.uv) * k.rows[0]);
    float y = luma(c.rgb);
    float2 chroma = float2((c.b - y) / 1.8556, (c.r - y) / 1.5748);
    float distance_to_key = distance(chroma, k.rows[1].xy);
    float similarity = k.rows[1].z;
    float keep = smoothstep(similarity, similarity + k.rows[1].w, distance_to_key);
    float colour = smoothstep(similarity, similarity + k.rows[2].x, distance_to_key);
    float3 rgb = mix(float3(y), c.rgb, colour);
    rgb = tone(rgb, k.rows[3].x, k.rows[2].z, k.rows[2].w);
    return premultiplied(rgb, c.a * keep * k.rows[2].y);
}

fragment float4 mask(Varying in [[stage_in]],
                     texture2d<float> picture [[texture(0)]],
                     texture2d<float> image [[texture(1)]],
                     sampler bilinear [[sampler(0)]],
                     constant Constants &k [[buffer(0)]]) {
    float4 c = straight(picture.sample(bilinear, in.uv) * k.rows[0]);
    float4 m = image.sample(bilinear, in.uv);
    float3 rgb = c.rgb * k.rows[1].rgb;
    float alpha = c.a * k.rows[1].a;
    float mode = k.rows[2].x;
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
fragment float4 sharpen(Varying in [[stage_in]],
                        texture2d<float> picture [[texture(0)]],
                        sampler bilinear [[sampler(0)]],
                        constant Constants &k [[buffer(0)]]) {
    float2 texel = k.rows[1].yz;
    float4 c = picture.sample(bilinear, in.uv) * k.rows[0];
    float4 around = picture.sample(bilinear, in.uv + float2(texel.x, 0.0))
                  + picture.sample(bilinear, in.uv - float2(texel.x, 0.0))
                  + picture.sample(bilinear, in.uv + float2(0.0, texel.y))
                  + picture.sample(bilinear, in.uv - float2(0.0, texel.y));
    float3 rgb = c.rgb + (4.0 * c.rgb - around.rgb * k.rows[0].rgb) * k.rows[1].x;
    return float4(clamp(rgb, 0.0, c.a), c.a);
}

// A 64-step table in 8 × 8 tiles of 64 × 64 on 512 × 512: blue picks the tile, red and green
// the place in it; two tiles are mixed for the steps of blue between them.
fragment float4 lut(Varying in [[stage_in]],
                    texture2d<float> picture [[texture(0)]],
                    texture2d<float> table [[texture(1)]],
                    sampler bilinear [[sampler(0)]],
                    constant Constants &k [[buffer(0)]]) {
    float4 c = straight(picture.sample(bilinear, in.uv) * k.rows[0]);
    float3 rgb = saturate(c.rgb);
    float blue = rgb.b * 63.0;
    float low = floor(blue);
    float high = min(low + 1.0, 63.0);
    float2 inside = (rgb.rg * 63.0 + 0.5) / 512.0;
    float2 first = float2(fmod(low, 8.0), floor(low / 8.0)) / 8.0;
    float2 second = float2(fmod(high, 8.0), floor(high / 8.0)) / 8.0;
    float3 mapped = mix(table.sample(bilinear, first + inside).rgb,
                        table.sample(bilinear, second + inside).rgb, blue - low);
    return premultiplied(mix(rgb, mapped, k.rows[1].x), c.a);
}

// Scaling to the output size. Row 1: the size of a source texel in texture coordinates, and
// the source's size in pixels.
fragment float4 bilinear_scale(Varying in [[stage_in]],
                               texture2d<float> picture [[texture(0)]],
                               sampler bilinear [[sampler(0)]]) {
    return picture.sample(bilinear, in.uv);
}

// Catmull-Rom.
static float cubic(float x) {
    x = abs(x);
    if (x < 1.0) {
        return (1.5 * x - 2.5) * x * x + 1.0;
    }
    return x < 2.0 ? ((-0.5 * x + 2.5) * x - 4.0) * x + 2.0 : 0.0;
}

// Lanczos with a = 3: sinc(x) sinc(x / 3).
static float lanczos3(float x) {
    x = abs(x);
    if (x < 1e-5) {
        return 1.0;
    }
    if (x >= 3.0) {
        return 0.0;
    }
    float p = M_PI_F * x;
    return 3.0 * sin(p) * sin(p / 3.0) / (p * p);
}

// The weighted sum of the 2r × 2r texels around the point, sampled at their centres. Ringing
// can leave a premultiplied colour above its alpha or below zero: it is clamped back.
static float4 resample(texture2d<float> picture, sampler s, float2 uv, float4 k, int radius,
                       bool lanczos) {
    float2 position = uv * k.zw - 0.5;
    float2 base = floor(position);
    float2 f = position - base;
    float wx[6];
    float wy[6];
    for (int i = 0; i < 2 * radius; i++) {
        float t = float(i + 1 - radius);
        wx[i] = lanczos ? lanczos3(t - f.x) : cubic(t - f.x);
        wy[i] = lanczos ? lanczos3(t - f.y) : cubic(t - f.y);
    }
    float4 sum = float4(0.0);
    float total = 0.0;
    for (int y = 0; y < 2 * radius; y++) {
        for (int x = 0; x < 2 * radius; x++) {
            float2 texel = base + float2(float(x + 1 - radius), float(y + 1 - radius)) + 0.5;
            float w = wx[x] * wy[y];
            sum += picture.sample(s, texel * k.xy, level(0.0)) * w;
            total += w;
        }
    }
    float4 c = max(sum / total, 0.0);
    c.a = saturate(c.a);
    return float4(min(c.rgb, c.a), c.a);
}

fragment float4 bicubic_scale(Varying in [[stage_in]],
                              texture2d<float> picture [[texture(0)]],
                              sampler bilinear [[sampler(0)]],
                              constant Constants &k [[buffer(0)]]) {
    return resample(picture, bilinear, in.uv, k.rows[1], 2, false);
}

fragment float4 lanczos_scale(Varying in [[stage_in]],
                              texture2d<float> picture [[texture(0)]],
                              sampler bilinear [[sampler(0)]],
                              constant Constants &k [[buffer(0)]]) {
    return resample(picture, bilinear, in.uv, k.rows[1], 3, true);
}

// The mean of 4 x 4 bilinear taps rows[1].xy apart, centred on the point.
fragment float4 blur(Varying in [[stage_in]],
                     texture2d<float> picture [[texture(0)]],
                     sampler bilinear [[sampler(0)]],
                     constant Constants &k [[buffer(0)]]) {
    float4 sum = float4(0.0);
    for (int y = 0; y < 4; y++) {
        for (int x = 0; x < 4; x++) {
            float2 offset = (float2(float(x), float(y)) - 1.5) * k.rows[1].xy;
            sum += picture.sample(bilinear, in.uv + offset, level(0.0));
        }
    }
    return sum / 16.0 * k.rows[0];
}
";

/// The fragment functions in the order of `filters::Effect`.
const FUNCTIONS: [&str; EFFECTS] = [
    "color_correction",
    "chroma_key",
    "mask",
    "sharpen",
    "lut",
    "bilinear_scale",
    "bicubic_scale",
    "lanczos_scale",
    "blur",
];

/// One pipeline per effect.
pub(super) struct Effects([Retained<ProtocolObject<dyn MTLRenderPipelineState>>; EFFECTS]);

impl Effects {
    fn new(gpu: &Gpu) -> Result<Self, String> {
        let device = &gpu.device;
        let library = device
            .newLibraryWithSource_options_error(ns_string!(SHADERS), None)
            .map_err(|error| format!("the filter shaders: {error}"))?;
        let vertex = library.newFunctionWithName(ns_string!("whole"));
        let mut pipelines = Vec::with_capacity(EFFECTS);
        for name in FUNCTIONS {
            let descriptor = MTLRenderPipelineDescriptor::new();
            descriptor.setVertexFunction(vertex.as_deref());
            let fragment = library.newFunctionWithName(&NSString::from_str(name));
            descriptor.setFragmentFunction(fragment.as_deref());
            // SAFETY: index 0 is within the attachments every descriptor has.
            let color = unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) };
            // Every pixel of the target is written: no blending.
            color.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
            let pipeline = device
                .newRenderPipelineStateWithDescriptor_error(&descriptor)
                .map_err(|error| format!("the {name} pipeline: {error}"))?;
            pipelines.push(pipeline);
        }
        let pipelines = pipelines
            .try_into()
            .map_err(|_| "a filter pipeline is missing")?;
        Ok(Self(pipelines))
    }
}

/// The picture in `path`, as the image source shows it.
pub(crate) fn load_image(gpu: &Gpu, path: &Path) -> Option<Frame> {
    autoreleasepool(|_| super::image::load(&gpu.device, path, LONGEST_SIDE))
}

impl Gpu {
    /// Compiles the effects' pipelines, on the calling thread, unless they are compiled:
    /// called on a thread of its own when the first filter is there, so that the render
    /// thread does not compile them in a frame.
    pub(crate) fn prepare_filters(&self) {
        let _ = self.effects();
    }

    /// The effects' pipelines, compiled by the first call; one that comes while another
    /// thread compiles them waits for that.
    fn effects(&self) -> Option<&Effects> {
        let effects = self.effects.get_or_init(|| {
            autoreleasepool(|_| Effects::new(self))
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
        let size = CanvasSize {
            width: size.0.clamp(1, 16384),
            height: size.1.clamp(1, 16384),
        };
        for target in targets.iter_mut().take(passes.len()) {
            if !target.as_ref().is_some_and(|canvas| canvas.size == size) {
                *target = Some(self.canvas(size).ok()?);
            }
        }
        let (mut picture, mut tint) = match input {
            Fill::Color([red, green, blue, alpha]) => (
                &self.white,
                [red * alpha, green * alpha, blue * alpha, *alpha],
            ),
            Fill::Texture(frame) => (&frame.texture, [1.0; 4]),
            Fill::Canvas(canvas) => (&canvas.texture, [1.0; 4]),
        };
        autoreleasepool(|_| {
            let commands = self.queue.commandBuffer()?;
            for (index, pass) in passes.iter().enumerate() {
                let target = targets[index % 2].as_ref()?;
                let encoder = commands.renderCommandEncoderWithDescriptor(&target.pass)?;
                encoder.setRenderPipelineState(&effects.0[pass.effect as usize]);
                let mut constants = pass.constants;
                constants[0] = tint;
                // SAFETY: the textures, the sampler and the constants are alive for these
                // calls, which copy the bytes into the command buffer; the indices are the
                // ones the shaders declare.
                unsafe {
                    encoder.setFragmentSamplerState_atIndex(Some(&self.sampler), 0);
                    encoder.setFragmentTexture_atIndex(Some(&picture.0), 0);
                    if let Some(image) = pass.image {
                        encoder.setFragmentTexture_atIndex(Some(&image.texture.0), 1);
                    }
                    encoder.setFragmentBytes_length_atIndex(
                        NonNull::from(&constants).cast(),
                        size_of_val(&constants),
                        0,
                    );
                    encoder.drawPrimitives_vertexStart_vertexCount(
                        MTLPrimitiveType::TriangleStrip,
                        0,
                        4,
                    );
                }
                encoder.endEncoding();
                picture = &target.texture;
                tint = [1.0; 4];
            }
            commands.commit();
            Some((passes.len() - 1) % 2)
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::super::super::filters::{Crop, LUMA, VideoFilter, crop, scale, video_filters};
    use super::super::super::{Quad, compose};
    use super::super::gpu::tests::{close, pixels};
    use super::*;
    use crate::{Filter, FilterId, FilterKind, ScaleFilter, Settings};

    fn filter(kind: FilterKind, settings: Value) -> Filter {
        Filter {
            id: FilterId(1),
            name: "filter".into(),
            kind,
            obs_id: String::new(),
            enabled: true,
            settings: settings.as_object().cloned().unwrap(),
            raw: Settings::new(),
            plugin: None,
        }
    }

    /// A texture of `width` × `height` straight colours, row by row from the top.
    fn texture(gpu: &Gpu, (width, height): (usize, usize), colors: &[[f32; 4]]) -> Frame {
        assert_eq!(colors.len(), width * height);
        let bytes: Vec<u8> = colors
            .iter()
            .flat_map(|[red, green, blue, alpha]| {
                let byte = |value: f32| (value * alpha * 255.0).round() as u8;
                [
                    byte(*blue),
                    byte(*green),
                    byte(*red),
                    (alpha * 255.0).round() as u8,
                ]
            })
            .collect();
        // SAFETY: `bytes` is `height` rows of `width * 4` bytes.
        unsafe {
            Frame::from_pixels(
                &gpu.device,
                (width, height),
                NonNull::from(&bytes[..]).cast(),
                width * 4,
                (width as u32, height as u32),
            )
        }
        .expect("a texture")
    }

    /// Runs the filters `kind` with `settings` over `input` of `size` and reads the result
    /// back as blue, green, red and alpha bytes, premultiplied.
    fn run(
        gpu: &Gpu,
        input: &Fill<'_>,
        size: (u32, u32),
        filters: &[VideoFilter],
        image: Option<&Frame>,
    ) -> Vec<[u8; 4]> {
        let passes: Vec<_> = filters
            .iter()
            .filter_map(|filter| filter.pass(size, image))
            .collect();
        let mut targets = [None, None];
        let index = gpu.filter(input, size, &passes, &mut targets);
        pixels(gpu, result(&targets, index))
    }

    /// The texture a filter chain left its result in.
    fn result(targets: &[Option<Canvas>; 2], index: Option<usize>) -> &Canvas {
        targets[index.expect("the chain was drawn")]
            .as_ref()
            .expect("a target")
    }

    /// The straight colour a shader sees of `color` once it is stored in 8-bit premultiplied.
    fn stored(color: [f32; 4]) -> [f32; 4] {
        let [blue, green, red, alpha] = bytes(color).map(|byte| f32::from(byte) / 255.0);
        [red / alpha, green / alpha, blue / alpha, alpha]
    }

    fn one(kind: FilterKind, settings: Value) -> Vec<VideoFilter> {
        video_filters(&[filter(kind, settings)])
    }

    /// A straight colour as premultiplied blue, green, red and alpha bytes.
    fn bytes([red, green, blue, alpha]: [f32; 4]) -> [u8; 4] {
        let byte = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
        [
            byte(blue * alpha),
            byte(green * alpha),
            byte(red * alpha),
            byte(alpha),
        ]
    }

    /// Within two steps: the shaders work in floats on 8-bit textures.
    fn near(pixel: [u8; 4], expected: [u8; 4]) {
        let all = pixel.iter().zip(expected).all(|(a, b)| a.abs_diff(b) <= 2);
        assert!(all, "{pixel:?} is not {expected:?}");
    }

    const SOME: [[f32; 4]; 4] = [
        [0.2, 0.5, 0.9, 1.0],
        [1.0, 0.0, 0.0, 1.0],
        [0.6, 0.6, 0.6, 0.5],
        [0.1, 0.8, 0.3, 1.0],
    ];

    #[test]
    fn each_scale_pass_draws_at_the_target_size_and_keeps_flat_colour_and_an_edge_in_place() {
        let gpu = Gpu::new().expect("a Metal device");
        let (black, white) = ([0.0, 0.0, 0.0, 1.0], [1.0; 4]);
        let colors: Vec<_> = (0..8).map(|x| if x < 4 { black } else { white }).collect();
        let picture = texture(&gpu, (8, 1), &colors);
        let from = CanvasSize {
            width: 8,
            height: 1,
        };
        for filter in [
            ScaleFilter::Bilinear,
            ScaleFilter::Bicubic,
            ScaleFilter::Lanczos,
        ] {
            let mut targets = [None, None];
            let passes = [scale(filter, from)];
            let index = gpu.filter(&Fill::Texture(&picture), (4, 1), &passes, &mut targets);
            let drawn = pixels(&gpu, result(&targets, index));
            assert_eq!(drawn.len(), 4, "{filter:?}");
            near(drawn[0], bytes(black));
            near(drawn[3], bytes(white));
            // The edge stays between the second and the third pixel; ringing is clamped.
            assert!(
                drawn[1][0] < 64 && drawn[2][0] > 192,
                "{filter:?}: {drawn:?}"
            );
        }
    }

    #[test]
    fn colour_correction_without_settings_is_the_identity_and_each_setting_moves_its_way() {
        let gpu = Gpu::new().expect("a Metal device");
        let picture = texture(&gpu, (2, 2), &SOME);
        let input = Fill::Texture(&picture);
        let plain = run(
            &gpu,
            &input,
            (2, 2),
            &one(FilterKind::ColorCorrection, json!({})),
            None,
        );
        for (pixel, color) in plain.iter().zip(SOME) {
            near(*pixel, bytes(color));
        }

        let settings = [
            json!({ "brightness": 0.2 }),
            json!({ "contrast": 1.5 }),
            json!({ "gamma": -1.0 }),
            json!({ "saturation": -1.0 }),
            json!({ "hue_shift": 90.0 }),
            json!({ "opacity": 40 }),
            json!({ "color_multiply": 0xFF80_FFFF_u32, "color_add": 0x0000_0040 }),
        ];
        for settings in settings {
            let filters = one(FilterKind::ColorCorrection, settings.clone());
            let VideoFilter::Color(color) = &filters[0] else {
                unreachable!()
            };
            let drawn = run(&gpu, &input, (2, 2), &filters, None);
            for (pixel, straight) in drawn.iter().zip(SOME) {
                near(*pixel, bytes(color.apply(stored(straight))));
            }
            assert_ne!(drawn, plain, "{settings} changed nothing");
        }
        // Brightness raises every channel; saturation -1 makes red grey.
        let brighter = run(
            &gpu,
            &input,
            (2, 2),
            &one(FilterKind::ColorCorrection, json!({ "brightness": 0.2 })),
            None,
        );
        assert!(
            brighter[0]
                .iter()
                .zip(plain[0])
                .take(3)
                .all(|(a, b)| *a > b)
        );
        let grey = run(
            &gpu,
            &input,
            (2, 2),
            &one(FilterKind::ColorCorrection, json!({ "saturation": -1.0 })),
            None,
        );
        let red_luma = (LUMA[0] * 255.0).round() as u8;
        near(grey[1], [red_luma, red_luma, red_luma, 255]);
    }

    #[test]
    fn a_colour_source_is_filtered_like_a_picture() {
        let gpu = Gpu::new().expect("a Metal device");
        let input = Fill::Color([0.0, 0.0, 1.0, 1.0]);
        let filters = one(
            FilterKind::ColorCorrection,
            json!({ "color_add": 0x0000_00FF }),
        );
        let drawn = run(&gpu, &input, (3, 2), &filters, None);
        assert_eq!(drawn.len(), 6);
        // Blue, plus red.
        near(drawn[5], [255, 0, 255, 255]);
    }

    #[test]
    fn chroma_key_removes_the_key_colour_and_keeps_the_others() {
        let gpu = Gpu::new().expect("a Metal device");
        let colors = [
            [0.0, 1.0, 0.0, 1.0],
            [1.0, 0.0, 0.0, 1.0],
            [1.0, 1.0, 1.0, 1.0],
            [0.0, 0.0, 1.0, 1.0],
        ];
        let picture = texture(&gpu, (2, 2), &colors);
        let input = Fill::Texture(&picture);
        let green = run(
            &gpu,
            &input,
            (2, 2),
            &one(FilterKind::ChromaKey, json!({})),
            None,
        );
        near(green[0], [0, 0, 0, 0]);
        near(green[1], bytes(colors[1]));
        near(green[2], bytes(colors[2]));
        near(green[3], bytes(colors[3]));

        let blue = one(FilterKind::ChromaKey, json!({ "key_color_type": "blue" }));
        let keyed = run(&gpu, &input, (2, 2), &blue, None);
        near(keyed[3], [0, 0, 0, 0]);
        near(keyed[0], bytes(colors[0]));

        // A green with some red is near the key: kept in part, and greyer than it was.
        let greenish = texture(&gpu, (1, 1), &[[0.35, 0.9, 0.2, 1.0]]);
        let input = Fill::Texture(&greenish);
        let wide = json!({ "similarity": 150, "smoothness": 300, "spill": 400 });
        let drawn = run(
            &gpu,
            &input,
            (1, 1),
            &one(FilterKind::ChromaKey, wide),
            None,
        )[0];
        assert!(
            drawn[3] > 10 && drawn[3] < 245,
            "{drawn:?} is not partly kept"
        );
        let [blue, green, red, alpha] = drawn.map(f32::from);
        let saturation = (green - red.min(blue)) / alpha;
        assert!(saturation < 0.7, "{drawn:?} kept its green");
    }

    #[test]
    fn sharpen_leaves_a_flat_picture_as_it_is_and_lifts_an_edge() {
        let gpu = Gpu::new().expect("a Metal device");
        let flat = texture(&gpu, (3, 3), &[[0.4, 0.5, 0.6, 1.0]; 9]);
        let filters = one(FilterKind::Sharpen, json!({ "sharpness": 1.0 }));
        let drawn = run(&gpu, &Fill::Texture(&flat), (3, 3), &filters, None);
        for pixel in drawn {
            near(pixel, bytes([0.4, 0.5, 0.6, 1.0]));
        }
        let mut edge = [[0.5, 0.5, 0.5, 1.0]; 9];
        edge[4] = [0.6, 0.6, 0.6, 1.0];
        let picture = texture(&gpu, (3, 3), &edge);
        let filters = one(FilterKind::Sharpen, json!({ "sharpness": 0.5 }));
        let drawn = run(&gpu, &Fill::Texture(&picture), (3, 3), &filters, None);
        // The bright middle gets brighter, its neighbours darker.
        assert!(drawn[4][0] > 153 + 10, "{:?}", drawn[4]);
        assert!(drawn[1][0] < 128 - 10, "{:?}", drawn[1]);
    }

    /// The identity table: blue picks the tile, red and green the place in it.
    fn identity_table(gpu: &Gpu, change: impl Fn([f32; 3]) -> [f32; 3]) -> Frame {
        let mut colors = Vec::with_capacity(512 * 512);
        for y in 0..512 {
            for x in 0..512 {
                let blue = (y / 64 * 8 + x / 64) as f32 / 63.0;
                let [red, green, blue] =
                    change([(x % 64) as f32 / 63.0, (y % 64) as f32 / 63.0, blue]);
                colors.push([red, green, blue, 1.0]);
            }
        }
        texture(gpu, (512, 512), &colors)
    }

    #[test]
    fn an_identity_table_changes_nothing_and_a_known_table_maps_a_known_colour() {
        let gpu = Gpu::new().expect("a Metal device");
        let picture = texture(&gpu, (2, 2), &SOME);
        let input = Fill::Texture(&picture);
        let lut = |amount: f32| {
            [VideoFilter::Lut {
                path: String::new(),
                amount,
            }]
        };
        let table = identity_table(&gpu, |rgb| rgb);
        let drawn = run(&gpu, &input, (2, 2), &lut(1.0), Some(&table));
        for (pixel, color) in drawn.iter().zip(SOME) {
            near(*pixel, bytes(color));
        }

        // A table that swaps red and blue, used fully and by half.
        let swapped = identity_table(&gpu, |[red, green, blue]| [blue, green, red]);
        let drawn = run(&gpu, &input, (2, 2), &lut(1.0), Some(&swapped));
        let [red, green, blue, alpha] = SOME[0];
        near(drawn[0], bytes([blue, green, red, alpha]));
        let drawn = run(&gpu, &input, (2, 2), &lut(0.5), Some(&swapped));
        let half = (red + blue) / 2.0;
        near(drawn[0], bytes([half, green, half, alpha]));
    }

    #[test]
    fn a_mask_cuts_the_alpha_by_the_images_alpha_or_luminance() {
        let gpu = Gpu::new().expect("a Metal device");
        let input = Fill::Color([1.0, 0.5, 0.0, 1.0]);
        // Left half shows, right half does not; in luminance: white and black.
        let image = texture(&gpu, (2, 1), &[[1.0, 1.0, 1.0, 1.0], [0.0, 0.0, 0.0, 0.0]]);
        let mask = |settings: Value| {
            let mut settings = settings;
            settings["image_path"] = "/mask.png".into();
            one(FilterKind::Mask, settings)
        };
        let drawn = run(&gpu, &input, (2, 1), &mask(json!({})), Some(&image));
        near(drawn[0], bytes([1.0, 0.5, 0.0, 1.0]));
        near(drawn[1], [0, 0, 0, 0]);

        let luminance = json!({ "type": "mask_color_filter.effect", "opacity": 50 });
        let drawn = run(&gpu, &input, (2, 1), &mask(luminance), Some(&image));
        near(drawn[0], bytes([1.0, 0.5, 0.0, 0.5]));
        near(drawn[1], [0, 0, 0, 0]);
        // Without its image a mask does nothing at all.
        assert!(mask(json!({}))[0].pass((2, 1), None).is_none());
    }

    #[test]
    fn filters_run_in_order_over_two_targets() {
        let gpu = Gpu::new().expect("a Metal device");
        let input = Fill::Color([0.5, 0.5, 0.5, 1.0]);
        let filters = video_filters(&[
            filter(FilterKind::ColorCorrection, json!({ "brightness": 0.25 })),
            filter(FilterKind::ColorCorrection, json!({ "saturation": -1.0 })),
            filter(
                FilterKind::ColorCorrection,
                json!({ "color_multiply": 0xFF00_00FF_u32 }),
            ),
        ]);
        let drawn = run(&gpu, &input, (2, 2), &filters, None);
        near(drawn[0], bytes([0.75, 0.0, 0.0, 1.0]));
    }

    #[test]
    fn a_crop_filter_makes_the_source_smaller_and_shows_what_is_left() {
        let gpu = Gpu::new().expect("a Metal device");
        // Four columns: red, green, blue, white.
        let columns = [
            [1.0, 0.0, 0.0, 1.0],
            [0.0, 1.0, 0.0, 1.0],
            [0.0, 0.0, 1.0, 1.0],
            [1.0, 1.0, 1.0, 1.0],
        ];
        let picture = texture(&gpu, (4, 1), &columns);
        let filters = [VideoFilter::Crop(Crop::read(
            json!({ "left": 1, "right": 1 }).as_object().unwrap(),
        ))];
        let cut = crop(&filters, (4, 1));
        assert_eq!(cut, [1, 0, 1, 0]);
        let layout = compose::Layout {
            pos: (0.0, 0.0),
            rotation: 0.0,
            scale: (1.0, 1.0),
            alignment: 5,
            bounds: None,
            crop: cut,
            shape: crate::Shape::default(),
        };
        let placed = compose::place(&layout, (4, 1)).expect("something shows");
        // Two pixels wide now.
        assert_eq!(placed.corners[2], [2.0, 1.0]);
        let canvas = gpu
            .canvas(CanvasSize {
                width: 3,
                height: 1,
            })
            .unwrap();
        let quad = Quad {
            fill: Fill::Texture(&picture),
            corners: placed.corners,
            uv: placed.uv,
            opacity: 1.0,
            shape: crate::Shape::default(),
        };
        gpu.compose(&canvas, &[quad]);
        let drawn = pixels(&gpu, &canvas);
        close(drawn[0], [0, 255, 0, 255]);
        close(drawn[1], [255, 0, 0, 255]);
        close(drawn[2], [0, 0, 0, 255]);
    }

    /// What two filters cost on a 1080p picture, the GPU's time included: each chain is waited
    /// for. Run with `cargo test --release -p streamgg-engine --lib cost_of_two -- --ignored
    /// --nocapture`.
    #[test]
    #[ignore = "a measurement; run in release mode"]
    fn cost_of_two_filters_on_1080p() {
        use objc2_metal::{MTLCommandBuffer, MTLCommandQueue};
        let gpu = Gpu::new().expect("a Metal device");
        let filters = video_filters(&[
            filter(
                FilterKind::ColorCorrection,
                json!({ "saturation": 0.5, "gamma": 0.2 }),
            ),
            filter(FilterKind::Sharpen, json!({ "sharpness": 0.3 })),
        ]);
        let size = (1920, 1080);
        let passes: Vec<_> = filters.iter().filter_map(|f| f.pass(size, None)).collect();
        let input = Fill::Color([0.2, 0.3, 0.4, 1.0]);
        let mut targets = [None, None];
        let wait = || {
            let commands = gpu.queue.commandBuffer().unwrap();
            commands.commit();
            commands.waitUntilCompleted();
        };
        gpu.filter(&input, size, &passes, &mut targets);
        wait();
        let runs = 300;
        let started = std::time::Instant::now();
        for _ in 0..runs {
            gpu.filter(&input, size, &passes, &mut targets);
            wait();
        }
        let each = started.elapsed().as_secs_f64() * 1000.0 / f64::from(runs);
        println!("two filters on 1080p: {each:.3} ms a frame, GPU included");
    }
}
