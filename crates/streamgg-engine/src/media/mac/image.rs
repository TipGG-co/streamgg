//! The image source: a picture file, decoded with ImageIO.

use std::path::Path;
use std::ptr::NonNull;

use objc2_core_foundation::{
    CFBoolean, CFDictionary, CFMutableDictionary, CFNumber, CFRetained, CFString, CFType, CFURL,
};
use objc2_core_graphics::{CGContext, CGImage};
use serde_json::Value;

use super::super::MediaError;
use super::super::compose::SourceSpec;
use super::gpu::{Frame, Gpu};
use super::still::{Bitmap, Device, LONGEST_SIDE, Still};

/// The source type of the scene collection format.
pub(super) const SOURCE: &str = "image_source";

// SAFETY: the declarations of `ImageIO/CGImageSource.h` and `ImageIO/CGImageProperties.h`,
// which have no binding here. An image source is a Core Foundation object; the functions that
// create or copy follow the create rule.
#[link(name = "ImageIO", kind = "framework")]
unsafe extern "C" {
    fn CGImageSourceCreateWithURL(
        url: &CFURL,
        options: Option<&CFDictionary>,
    ) -> Option<NonNull<CFType>>;
    fn CGImageSourceCopyPropertiesAtIndex(
        source: &CFType,
        index: usize,
        options: Option<&CFDictionary>,
    ) -> Option<NonNull<CFDictionary<CFString, CFType>>>;
    fn CGImageSourceCreateThumbnailAtIndex(
        source: &CFType,
        index: usize,
        options: Option<&CFDictionary>,
    ) -> Option<NonNull<CGImage>>;
    static kCGImageSourceCreateThumbnailFromImageAlways: &'static CFString;
    static kCGImageSourceCreateThumbnailWithTransform: &'static CFString;
    static kCGImageSourceThumbnailMaxPixelSize: &'static CFString;
    static kCGImagePropertyPixelWidth: &'static CFString;
    static kCGImagePropertyPixelHeight: &'static CFString;
    static kCGImagePropertyOrientation: &'static CFString;
}

/// Shows the file the settings name. A source that names none is not started.
pub(super) fn start(gpu: &Gpu, spec: &SourceSpec) -> Result<Still, MediaError> {
    let file = spec.settings.get("file").and_then(Value::as_str);
    let file = file.filter(|file| !file.is_empty()).map(str::to_owned);
    let file = file.ok_or_else(|| MediaError::Capture("the source names no file".into()))?;
    Ok(Still::start(gpu, move |device| {
        let picture = load(device, Path::new(&file), LONGEST_SIDE);
        picture
            .map(Some)
            .ok_or(format!("{file} is not a picture that can be read"))
    }))
}

/// The picture in `file` as a texture: its first image, turned the way its metadata says it is
/// to be seen. The texture's longer side is `longest` pixels at most.
// shortcut: an animated GIF shows its first frame; play the others with their delays when the
// engine has a clock for sources.
pub(super) fn load(device: &Device, file: &Path, longest: usize) -> Option<Frame> {
    // SAFETY: the keys are constants of ImageIO, and every object is alive for the call it is
    // passed to. What `Create` and `Copy` functions return is owned here.
    unsafe {
        let url = CFURL::from_file_path(file)?;
        let source = CFRetained::from_raw(CGImageSourceCreateWithURL(&url, None)?);
        let properties = CGImageSourceCopyPropertiesAtIndex(&source, 0, None)?;
        let properties = CFRetained::from_raw(properties);
        let number = |key: &CFString| properties.get(key)?.downcast_ref::<CFNumber>()?.as_i64();
        let width = usize::try_from(number(kCGImagePropertyPixelWidth)?).ok()?;
        let height = usize::try_from(number(kCGImagePropertyPixelHeight)?).ok()?;
        // Orientations 5 to 8 are the ones on their side.
        let turned = number(kCGImagePropertyOrientation).is_some_and(|turned| turned >= 5);
        let (width, height) = if turned {
            (height, width)
        } else {
            (width, height)
        };
        let size = (u32::try_from(width).ok()?, u32::try_from(height).ok()?);

        // ImageIO's thumbnail is the whole image when it is allowed to be as large, and the
        // one way to have ImageIO apply the orientation. A larger image is stored smaller:
        // the source keeps its size, the texture has what a canvas can show of it.
        let options = CFMutableDictionary::<CFString, CFType>::empty();
        let longest = width.max(height).min(longest) as i64;
        options.set(
            kCGImageSourceCreateThumbnailFromImageAlways,
            CFBoolean::new(true),
        );
        options.set(
            kCGImageSourceCreateThumbnailWithTransform,
            CFBoolean::new(true),
        );
        options.set(
            kCGImageSourceThumbnailMaxPixelSize,
            &CFNumber::new_i64(longest),
        );
        let image = CGImageSourceCreateThumbnailAtIndex(&source, 0, Some(options.as_opaque()))?;
        let image = CFRetained::from_raw(image);

        // Drawn into the compositor's layout: BGRA, sRGB, alpha premultiplied.
        let bitmap = Bitmap::new(CGImage::width(Some(&image)), CGImage::height(Some(&image)))?;
        CGContext::draw_image(Some(bitmap.context()), bitmap.bounds(), Some(&image));
        bitmap.frame(device, size)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    use objc2_core_graphics::CGBitmapContextCreateImage;
    use serde_json::json;

    use super::super::gpu::tests::{close, shown};
    use super::*;
    use crate::{SourceId, SourceKind};

    // SAFETY: the declarations of `ImageIO/CGImageDestination.h`.
    #[link(name = "ImageIO", kind = "framework")]
    unsafe extern "C" {
        fn CGImageDestinationCreateWithURL(
            url: &CFURL,
            kind: &CFString,
            count: usize,
            options: Option<&CFDictionary>,
        ) -> Option<NonNull<CFType>>;
        fn CGImageDestinationAddImage(
            destination: &CFType,
            image: &CGImage,
            properties: Option<&CFDictionary>,
        );
        fn CGImageDestinationFinalize(destination: &CFType) -> bool;
    }

    /// A folder for a test's files, removed when the test ends.
    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let folder = format!("streamgg-{name}-{}", std::process::id());
            let folder = std::env::temp_dir().join(folder);
            std::fs::create_dir_all(&folder).expect("a folder for the test");
            Self(folder)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Writes a picture of `width` × `height` pixels as `file`, whose type the extension
    /// says. `areas` are rectangles in pixels from the top left with their straight red,
    /// green, blue and alpha; `orientation` is the EXIF orientation the file says it has.
    fn write(
        file: &Path,
        (width, height): (usize, usize),
        areas: &[([usize; 4], [f64; 4])],
        orientation: Option<i32>,
    ) {
        let bitmap = Bitmap::new(width, height).expect("a bitmap");
        for ([left, top, wide, high], [red, green, blue, alpha]) in areas {
            // The context counts from the bottom.
            let origin = CGPoint::new(*left as f64, (height - top - high) as f64);
            let area = CGRect::new(origin, CGSize::new(*wide as f64, *high as f64));
            CGContext::set_rgb_fill_color(Some(bitmap.context()), *red, *green, *blue, *alpha);
            CGContext::fill_rect(Some(bitmap.context()), area);
        }
        let image = CGBitmapContextCreateImage(Some(bitmap.context())).expect("an image");
        let kind = match file.extension().and_then(|extension| extension.to_str()) {
            Some("png") => "public.png",
            Some("jpg") => "public.jpeg",
            Some("tiff") => "public.tiff",
            Some("bmp") => "com.microsoft.bmp",
            Some("gif") => "com.compuserve.gif",
            other => panic!("no type for {other:?}"),
        };
        let properties = CFMutableDictionary::<CFString, CFType>::empty();
        // SAFETY: the key is a constant of ImageIO, every object is alive for its call, and
        // the destination that is created is owned here.
        unsafe {
            if let Some(orientation) = orientation {
                properties.set(kCGImagePropertyOrientation, &CFNumber::new_i32(orientation));
            }
            let url = CFURL::from_file_path(file).expect("a URL");
            let kind = CFString::from_str(kind);
            let destination = CGImageDestinationCreateWithURL(&url, &kind, 1, None);
            let destination = CFRetained::from_raw(destination.expect("a destination"));
            CGImageDestinationAddImage(&destination, &image, Some(properties.as_opaque()));
            assert!(
                CGImageDestinationFinalize(&destination),
                "{file:?} is written"
            );
        }
    }

    const RED: [f64; 4] = [1.0, 0.0, 0.0, 1.0];
    const GREEN: [f64; 4] = [0.0, 1.0, 0.0, 1.0];
    const BLUE: [f64; 4] = [0.0, 0.0, 1.0, 1.0];

    /// Starts the image source for `file` and waits for its picture: the frame, or `None` when
    /// the source says it has none.
    fn picture(gpu: &Gpu, file: &Path) -> Option<Frame> {
        let settings = json!({ "file": file.to_str().unwrap() });
        let spec = SourceSpec {
            id: SourceId(1),
            kind: SourceKind::Image,
            obs_id: SOURCE.into(),
            settings: settings.as_object().cloned().unwrap(),
        };
        let mut still = start(gpu, &spec).expect("the source starts");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !still.settled() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        still.advance();
        assert_eq!(still.frame().is_none(), still.ended());
        still.frame().cloned()
    }

    #[test]
    fn a_picture_keeps_its_colours_and_its_alpha_is_premultiplied() {
        let gpu = Gpu::new().expect("a Metal device");
        let folder = Folder::new("image");
        // Red and green above, blue and half-transparent red below: 4 × 2 pixels.
        let half_red = [1.0, 0.0, 0.0, 0.5];
        let areas = [
            ([0, 0, 2, 1], RED),
            ([2, 0, 2, 1], GREEN),
            ([0, 1, 2, 1], BLUE),
            ([2, 1, 2, 1], half_red),
        ];
        for name in ["picture.png", "picture.tiff"] {
            let file = folder.0.join(name);
            write(&file, (4, 2), &areas, None);
            let frame = picture(&gpu, &file).expect("a picture");
            assert_eq!(frame.size(), (4, 2));
            let pixels = shown(&gpu, &frame);
            // Blue, green, red, alpha; the top row first.
            close(pixels[0], [0, 0, 255, 255]);
            close(pixels[3], [0, 255, 0, 255]);
            close(pixels[4], [255, 0, 0, 255]);
            // Half of the red is what a premultiplied texture holds, and what it adds to black.
            close(pixels[7], [0, 0, 128, 255]);
        }
        // The types without alpha, of which one loses a little colour.
        for name in ["picture.bmp", "picture.gif", "picture.jpg"] {
            let file = folder.0.join(name);
            write(
                &file,
                (16, 16),
                &[([0, 0, 16, 8], RED), ([0, 8, 16, 8], BLUE)],
                None,
            );
            let frame = picture(&gpu, &file).expect("a picture");
            assert_eq!(frame.size(), (16, 16), "{name}");
            let pixels = shown(&gpu, &frame);
            let near = |pixel: [u8; 4], expected: [u8; 4]| {
                let far = pixel
                    .iter()
                    .zip(&expected)
                    .any(|(a, b)| a.abs_diff(*b) > 12);
                assert!(!far, "{name}: {pixel:?} is not {expected:?}");
            };
            near(pixels[16 + 8], [0, 0, 255, 255]);
            near(pixels[16 * 14 + 8], [255, 0, 0, 255]);
        }
    }

    #[test]
    fn a_picture_is_turned_the_way_its_orientation_says() {
        let gpu = Gpu::new().expect("a Metal device");
        let folder = Folder::new("orientation");
        // As stored: 4 × 2, red on the left and blue on the right, a green pixel top left.
        let stored = [
            ([0, 0, 2, 2], RED),
            ([2, 0, 2, 2], BLUE),
            ([0, 0, 1, 1], GREEN),
        ];
        let (red, green, blue) = ([0, 0, 255, 255], [0, 255, 0, 255], [255, 0, 0, 255]);
        for extension in ["tiff", "jpg"] {
            // A JPEG smears single pixels: larger there, and the corner is not looked at.
            let (scale, exact) = if extension == "jpg" {
                (16, false)
            } else {
                (1, true)
            };
            let areas = stored.map(|(area, color)| (area.map(|side| side * scale), color));
            let at = |pixels: &[[u8; 4]], width: usize, x: usize, y: usize| {
                let middle = scale / 2;
                pixels[(y * scale + middle) * width * scale + x * scale + middle]
            };
            let check = |pixel: [u8; 4], expected: [u8; 4]| {
                let far = pixel
                    .iter()
                    .zip(&expected)
                    .any(|(a, b)| a.abs_diff(*b) > 12);
                assert!(!far, "{extension}: {pixel:?} is not {expected:?}");
            };

            // 6: the stored picture is seen turned a quarter clockwise, so it stands upright,
            // 2 × 4, with what was left on top.
            let file = folder.0.join(format!("quarter.{extension}"));
            write(&file, (4 * scale, 2 * scale), &areas, Some(6));
            let frame = picture(&gpu, &file).expect("a picture");
            assert_eq!(frame.size(), ((2 * scale) as u32, (4 * scale) as u32));
            let pixels = shown(&gpu, &frame);
            check(at(&pixels, 2, 0, 1), red);
            check(at(&pixels, 2, 1, 1), red);
            check(at(&pixels, 2, 0, 3), blue);
            if exact {
                // The stored top left corner is the top right one now.
                check(at(&pixels, 2, 1, 0), green);
            }

            // 3: turned half way round.
            let file = folder.0.join(format!("half.{extension}"));
            write(&file, (4 * scale, 2 * scale), &areas, Some(3));
            let frame = picture(&gpu, &file).expect("a picture");
            assert_eq!(frame.size(), ((4 * scale) as u32, (2 * scale) as u32));
            let pixels = shown(&gpu, &frame);
            check(at(&pixels, 4, 0, 0), blue);
            check(at(&pixels, 4, 3, 0), red);
            if exact {
                check(at(&pixels, 4, 3, 1), green);
            }
        }
    }

    #[test]
    fn a_large_picture_keeps_its_size_and_a_file_that_is_no_picture_fails() {
        use objc2_metal::MTLTexture;

        let gpu = Gpu::new().expect("a Metal device");
        let folder = Folder::new("large");
        // Longer than its texture may be: stored smaller, and still as large as it is.
        let file = folder.0.join("wide.png");
        write(
            &file,
            (16, 4),
            &[([0, 0, 8, 4], RED), ([8, 0, 8, 4], BLUE)],
            None,
        );
        let frame = load(&gpu.device, &file, 8).expect("a picture");
        assert_eq!(frame.size(), (16, 4));
        assert_eq!((frame.texture.0.width(), frame.texture.0.height()), (8, 2));
        let pixels = shown(&gpu, &frame);
        close(pixels[16 + 2], [0, 0, 255, 255]);
        close(pixels[16 + 13], [255, 0, 0, 255]);

        let missing = folder.0.join("missing.png");
        assert!(picture(&gpu, &missing).is_none(), "no file, no picture");
        let text = folder.0.join("text.png");
        std::fs::write(&text, "not a picture").unwrap();
        assert!(picture(&gpu, &text).is_none(), "no picture in the file");

        let nameless = SourceSpec {
            id: SourceId(1),
            kind: SourceKind::Image,
            obs_id: SOURCE.into(),
            settings: Default::default(),
        };
        assert!(matches!(
            start(&gpu, &nameless),
            Err(MediaError::Capture(_))
        ));
    }
}
