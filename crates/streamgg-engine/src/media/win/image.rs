//! An image file as a texture: decoded once by the Windows Imaging Component, which reads PNG,
//! JPEG, BMP, GIF and whatever else has a codec installed (WebP on a current Windows).
//!
//! shortcut: an animated GIF shows its first frame, and a photo is not turned by its EXIF
//! orientation. Add both when someone misses them.

use std::path::{Path, PathBuf};

use serde_json::Value;
use windows::Win32::Foundation::GENERIC_READ;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_IMMUTABLE, ID3D11Device,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICBitmapSource, IWICImagingFactory,
    WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::HSTRING;

use super::capture::Frame;
use crate::Settings;
use crate::media::MediaError;

/// The source type of the scene collection format shown here.
pub(super) const IMAGE: &str = "image_source";

/// The longest side a texture can have (Direct3D feature level 11).
pub(super) const LONGEST_SIDE: u32 = 16384;

/// A picture in system memory, on its way to a texture.
pub(super) struct Pixels {
    pub size: (u32, u32),
    /// Rows from the top, four bytes a pixel: blue, green, red, alpha; the colours multiplied
    /// by the alpha.
    pub bgra: Vec<u8>,
}

/// The file an image source shows; `None` when its settings name none.
pub(super) fn path(settings: &Settings) -> Option<PathBuf> {
    let file = settings.get("file").and_then(Value::as_str)?;
    (!file.is_empty()).then(|| PathBuf::from(file))
}

fn image(call: &'static str) -> impl FnOnce(windows::core::Error) -> MediaError {
    move |error| MediaError::Capture(format!("{call}: {error}"))
}

/// The Windows Imaging Component, for the calling thread.
pub(super) fn imaging() -> Result<IWICImagingFactory, MediaError> {
    // SAFETY: creates a system COM object; the engine keeps the multithreaded apartment alive.
    unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) }
        .map_err(image("the Windows Imaging Component"))
}

/// Copies what `source` holds out as premultiplied BGRA.
pub(super) fn pixels(
    imaging: &IWICImagingFactory,
    source: &IWICBitmapSource,
) -> Result<Pixels, MediaError> {
    // SAFETY: the out values are locals, and the buffer handed to `CopyPixels` is as long as
    // the stride times the height it is told.
    unsafe {
        let converter = imaging
            .CreateFormatConverter()
            .map_err(image("CreateFormatConverter"))?;
        converter
            .Initialize(
                source,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )
            .map_err(image("IWICFormatConverter::Initialize"))?;
        let (mut width, mut height) = (0, 0);
        converter
            .GetSize(&mut width, &mut height)
            .map_err(image("GetSize"))?;
        if width == 0 || height == 0 || width > LONGEST_SIDE || height > LONGEST_SIDE {
            let message = format!("a picture of {width}x{height} pixels cannot be shown");
            return Err(MediaError::Capture(message));
        }
        let mut bgra = vec![0; width as usize * height as usize * 4];
        converter
            .CopyPixels(std::ptr::null(), width * 4, &mut bgra)
            .map_err(image("CopyPixels"))?;
        Ok(Pixels {
            size: (width, height),
            bgra,
        })
    }
}

/// Decodes the image in `path`.
pub(super) fn decode(path: &Path) -> Result<Pixels, MediaError> {
    // Asked first: a file that is not there is tried again every two seconds, and this costs
    // far less than a decoder that finds it out.
    if let Err(error) = std::fs::metadata(path) {
        let message = format!("{}: {error}", path.display());
        return Err(MediaError::Capture(message));
    }
    let imaging = imaging()?;
    // SAFETY: the file name is a NUL-terminated string that outlives the call.
    unsafe {
        let decoder = imaging
            .CreateDecoderFromFilename(
                &HSTRING::from(path),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )
            .map_err(image("the file is no picture Windows can read"))?;
        let frame = decoder.GetFrame(0).map_err(image("GetFrame"))?;
        pixels(&imaging, &frame.into())
    }
}

/// Puts `pixels` on the GPU.
pub(super) fn upload(device: &ID3D11Device, pixels: &Pixels) -> Result<Frame, MediaError> {
    let (width, height) = pixels.size;
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        // Never written again.
        Usage: D3D11_USAGE_IMMUTABLE,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        ..Default::default()
    };
    let content = D3D11_SUBRESOURCE_DATA {
        pSysMem: pixels.bgra.as_ptr().cast(),
        SysMemPitch: width * 4,
        SysMemSlicePitch: 0,
    };
    let missing = || MediaError::Capture("no texture for the picture".into());
    if pixels.bgra.len() < width as usize * height as usize * 4 {
        return Err(missing());
    }
    let mut texture = None;
    let mut view = None;
    // SAFETY: `content` points at `height` rows of `width * 4` bytes (checked above), which
    // Direct3D copies before the call returns; the out values are locals.
    unsafe {
        device
            .CreateTexture2D(&desc, Some(&content), Some(&mut texture))
            .map_err(image("CreateTexture2D"))?;
        device
            .CreateShaderResourceView(&texture.ok_or_else(missing)?, None, Some(&mut view))
            .map_err(image("CreateShaderResourceView"))?;
    }
    Ok(Frame::new(view.ok_or_else(missing)?, pixels.size))
}

/// Decodes the image in `path` and puts it on the GPU.
pub(super) fn load(device: &ID3D11Device, path: &Path) -> Result<Frame, MediaError> {
    upload(device, &decode(path)?)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::media::win::gpu::Apartment;

    /// A PNG of two by two pixels: opaque red, opaque green in the first row; opaque blue and
    /// white of which half shows through (alpha 128) in the second.
    const PNG: [u8; 76] = [
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x02, 0x08, 0x06, 0x00, 0x00, 0x00, 0x72,
        0xB6, 0x0D, 0x24, 0x00, 0x00, 0x00, 0x13, 0x49, 0x44, 0x41, 0x54, 0x78, 0xDA, 0x63, 0xF8,
        0xCF, 0xC0, 0xF0, 0x1F, 0x0C, 0x81, 0x34, 0x08, 0x34, 0x00, 0x00, 0x49, 0x49, 0x09, 0x78,
        0x9C, 0x51, 0x17, 0x92, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60,
        0x82,
    ];

    #[test]
    fn settings_without_a_file_show_nothing() {
        let read = |settings: serde_json::Value| path(settings.as_object().unwrap());
        assert_eq!(read(json!({})), None);
        assert_eq!(read(json!({ "file": "" })), None);
        let file = r"C:\pictures\logo.png";
        assert_eq!(read(json!({ "file": file })), Some(PathBuf::from(file)));
    }

    #[test]
    fn a_picture_is_decoded_top_down_with_its_colours_under_its_alpha() {
        let _apartment = Apartment::enter().unwrap();
        let name = format!("streamgg-image-{}.png", std::process::id());
        let file = std::env::temp_dir().join(name);
        std::fs::write(&file, PNG).unwrap();
        let decoded = decode(&file);
        std::fs::remove_file(&file).unwrap();
        let decoded = decoded.unwrap();
        assert_eq!(decoded.size, (2, 2));
        // Blue, green, red, alpha.
        let (red, green, blue) = ([0, 0, 255, 255], [0, 255, 0, 255], [255, 0, 0, 255]);
        // White at alpha 128 is 128 in every channel.
        let veiled_white = [128, 128, 128, 128];
        assert_eq!(decoded.bgra, [red, green, blue, veiled_white].concat());
    }

    #[test]
    fn a_file_that_is_missing_or_no_picture_is_an_error() {
        let _apartment = Apartment::enter().unwrap();
        let missing = std::env::temp_dir().join("streamgg-no-such-picture.png");
        assert!(matches!(decode(&missing), Err(MediaError::Capture(_))));
        let name = format!("streamgg-text-{}.png", std::process::id());
        let file = std::env::temp_dir().join(name);
        std::fs::write(&file, b"not a picture").unwrap();
        let decoded = decode(&file);
        std::fs::remove_file(&file).unwrap();
        assert!(matches!(decoded, Err(MediaError::Capture(_))));
    }
}
