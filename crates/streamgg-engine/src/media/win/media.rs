//! The media source's picture on Windows. Decoding and the clock are shared
//! (`media_source.rs`); this copies a decoded picture into a texture.
//!
//! shortcut: FFmpeg decodes in software here (the shim asks for hardware decoding on macOS
//! only) and every picture is copied into one texture with `UpdateSubresource`. Decode with
//! FFmpeg's D3D11VA on the engine's device, and draw its NV12 texture through `convert.rs`,
//! when a 1080p60 file costs too much CPU.
//!
//! Not compiled yet: written on macOS while the Windows machine was offline.

use std::time::Instant;

use streamgg_ffmpeg::Bgra;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device,
    ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

use super::capture::Frame;
use crate::media::MediaError;
use crate::media::compose::SourceSpec;
use crate::media::media_source::{self, Change, Video};

pub(super) const MEDIA: &str = media_source::SOURCE;

/// A running media source. `Send`.
pub(crate) struct Media {
    video: Video,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    /// The texture the pictures are copied into, and the picture over it.
    texture: Option<(ID3D11Texture2D, Frame)>,
    shown: bool,
}

impl Media {
    /// `None` when the settings name no file.
    pub(super) fn start(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        spec: &SourceSpec,
    ) -> Result<Option<Self>, MediaError> {
        Ok(Video::start(spec)?.map(|video| Self {
            video,
            device,
            context,
            texture: None,
            shown: false,
        }))
    }

    /// On the render thread, which owns the immediate context.
    pub(super) fn advance(&mut self, due: Instant) {
        match self.video.advance(due) {
            Change::Keep => {}
            Change::Clear => self.shown = false,
            Change::Show(frame) => {
                if let Some(bgra) = frame.bgra() {
                    match self.upload(&bgra) {
                        Ok(()) => self.shown = true,
                        Err(error) => log::warn!("a media picture was not shown: {error}"),
                    }
                }
            }
        }
    }

    fn upload(&mut self, bgra: &Bgra<'_>) -> windows::core::Result<()> {
        let size = (bgra.width, bgra.height);
        if self
            .texture
            .as_ref()
            .is_none_or(|(_, frame)| frame.size() != size)
        {
            self.texture = None;
            let desc = D3D11_TEXTURE2D_DESC {
                Width: size.0,
                Height: size.1,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                ..Default::default()
            };
            let (mut texture, mut view) = (None, None);
            // SAFETY: the description and the out values are locals; the view is of the
            // texture just made on the same device.
            unsafe {
                self.device
                    .CreateTexture2D(&desc, None, Some(&mut texture))?;
                let texture =
                    texture.ok_or_else(|| super::gpu::failed("no texture for the picture"))?;
                self.device
                    .CreateShaderResourceView(&texture, None, Some(&mut view))?;
                let view =
                    view.ok_or_else(|| super::gpu::failed("no view of the picture's texture"))?;
                self.texture = Some((texture, Frame::new(view, size)));
            }
        }
        let Some((texture, _)) = &self.texture else {
            return Ok(());
        };
        // SAFETY: `data` holds `height` rows of `stride` bytes with `width` BGRA pixels each,
        // which is the whole texture; the context is the render thread's, which calls this.
        unsafe {
            self.context.UpdateSubresource(
                texture,
                0,
                None,
                bgra.data.as_ptr().cast(),
                bgra.stride as u32,
                0,
            );
        }
        Ok(())
    }

    pub(super) fn frame(&self) -> Option<&Frame> {
        self.texture
            .as_ref()
            .filter(|_| self.shown)
            .map(|(_, frame)| frame)
    }

    /// Whether the file could not be opened or read on: the render thread tries again in two
    /// seconds.
    pub(super) fn ended(&self) -> bool {
        self.video.failed()
    }
}
