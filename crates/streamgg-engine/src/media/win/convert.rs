//! Colour conversion on the GPU with Direct3D 11's video processor: the canvas to NV12 for an
//! encoder, a camera's NV12 to BGRA for the compositor. It scales too, when the two sizes differ.

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_ALPHA_FILL_MODE_OPAQUE,
    D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device,
    ID3D11DeviceContext, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_RATIONAL;
use windows::core::Interface;

/// How the numbers of a picture mean colours: the bits of `D3D11_VIDEO_PROCESSOR_COLOR_SPACE`.
/// `RGB_Range` 0 is full range (bit 1), `YCbCr_Matrix` 1 is BT.709 and 0 is BT.601 (bit 2),
/// `Nominal_Range` 1 is 16-235 and 2 is 0-255 (bits 4 and 5).
#[derive(Clone, Copy)]
pub(super) struct Space(u32);

impl Space {
    /// What the compositor draws and samples.
    pub(super) const RGB: Self = Self(2 << 4);
    /// Video in high definition, and what the encoders are told they get.
    pub(super) const BT709: Self = Self(1 << 2 | 1 << 4);
    /// Video in standard definition.
    pub(super) const BT601: Self = Self(1 << 4);
}

/// The views of textures seen so far, by address and slice. A view keeps its texture alive, so
/// an address here is never another texture's; the textures come from small pools, so the same
/// few come again and again and no frame costs a new view.
struct Views<View>(Vec<(usize, u32, View)>);

impl<View: Clone> Views<View> {
    /// More than this is no pool any more: forget them all rather than keep every texture.
    const MOST: usize = 32;

    fn get(
        &mut self,
        texture: &ID3D11Texture2D,
        slice: u32,
        make: impl FnOnce() -> windows::core::Result<Option<View>>,
    ) -> windows::core::Result<View> {
        let address = texture.as_raw() as usize;
        let known = |(known, of, _): &&(usize, u32, View)| *known == address && *of == slice;
        if let Some((_, _, view)) = self.0.iter().find(known) {
            return Ok(view.clone());
        }
        let view = make()?.ok_or_else(|| super::gpu::failed("no view of the texture"))?;
        if self.0.len() >= Self::MOST {
            self.0.clear();
        }
        self.0.push((address, slice, view.clone()));
        Ok(view)
    }
}

/// One conversion, from pictures of one size and colour space to another.
pub(super) struct Converter {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    inputs: Views<ID3D11VideoProcessorInputView>,
    outputs: Views<ID3D11VideoProcessorOutputView>,
}

impl Converter {
    /// A converter of pictures `from` pixels large in the colours `input` to pictures `to`
    /// pixels large in the colours `output`, about `fps` of them a second.
    pub(super) fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        (from, input): ((u32, u32), Space),
        (to, output): ((u32, u32), Space),
        fps: u32,
    ) -> windows::core::Result<Self> {
        let rate = DXGI_RATIONAL {
            Numerator: fps.max(1),
            Denominator: 1,
        };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: from.0,
            InputHeight: from.1,
            OutputFrameRate: rate,
            OutputWidth: to.0,
            OutputHeight: to.1,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let space = |space: Space| D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: space.0 };
        // SAFETY: the device and its context are live, and the descriptions are locals that
        // outlive their calls.
        unsafe {
            let video_device: ID3D11VideoDevice = device.cast()?;
            let video_context: ID3D11VideoContext = context.cast()?;
            let enumerator = video_device.CreateVideoProcessorEnumerator(&content)?;
            let processor = video_device.CreateVideoProcessor(&enumerator, 0)?;
            video_context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &space(input));
            video_context.VideoProcessorSetOutputColorSpace(&processor, &space(output));
            // A picture without an alpha channel is opaque.
            video_context.VideoProcessorSetOutputAlphaFillMode(
                &processor,
                D3D11_VIDEO_PROCESSOR_ALPHA_FILL_MODE_OPAQUE,
                0,
            );
            // The driver's own picture "enhancements" are for films, not for a screen.
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            Ok(Self {
                video_device,
                video_context,
                enumerator,
                processor,
                inputs: Views(Vec::new()),
                outputs: Views(Vec::new()),
            })
        }
    }

    /// Reads only the top-left `size` pixels of a source, for sources whose textures are
    /// larger than their picture. Without it the whole texture is read, and scaled when it
    /// is not as large as the target.
    pub(super) fn crop(&mut self, size: (u32, u32)) {
        let picture = RECT {
            left: 0,
            top: 0,
            right: size.0 as i32,
            bottom: size.1 as i32,
        };
        // SAFETY: a setting of our own processor, with a rectangle that lives for the call.
        unsafe {
            self.video_context.VideoProcessorSetStreamSourceRect(
                &self.processor,
                0,
                true,
                Some(&picture),
            );
        }
    }

    /// Lets go of the sources seen so far: for a source that is replaced and never comes back,
    /// which its view here would keep alive.
    pub(super) fn forget_sources(&mut self) {
        self.inputs.0.clear();
    }

    /// Converts `slice` of `source` into `target`, which was made to be a render target. The
    /// GPU does it when it gets there; this only asks.
    pub(super) fn convert(
        &mut self,
        source: &ID3D11Texture2D,
        slice: u32,
        target: &ID3D11Texture2D,
    ) -> windows::core::Result<()> {
        let (device, enumerator) = (&self.video_device, &self.enumerator);
        // SAFETY: both textures belong to our device; the descriptions and out values are
        // locals. The stream description borrows the input view for the one call that reads
        // it.
        unsafe {
            let input = self.inputs.get(source, slice, || {
                let mut desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                };
                desc.Anonymous.Texture2D.ArraySlice = slice;
                let mut view = None;
                device.CreateVideoProcessorInputView(source, enumerator, &desc, Some(&mut view))?;
                Ok(view)
            })?;
            let output = self.outputs.get(target, 0, || {
                let desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    ..Default::default()
                };
                let mut view = None;
                device.CreateVideoProcessorOutputView(
                    target,
                    enumerator,
                    &desc,
                    Some(&mut view),
                )?;
                Ok(view)
            })?;
            let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                // Borrowed: `ManuallyDrop` does not release it, and `input` outlives the call.
                pInputSurface: std::mem::transmute_copy(&input),
                ..Default::default()
            };
            self.video_context
                .VideoProcessorBlt(&self.processor, &output, 0, &[stream])
        }
    }
}
