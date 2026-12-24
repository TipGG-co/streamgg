//! A display through DXGI Desktop Duplication: the picture the graphics card sends to the screen.
//! Unlike Windows Graphics Capture it also has a game in exclusive full screen, so it stands in
//! for a captured window while that fills its screen (`screen.rs`, `screen/fullscreen.rs`).
//!
//! Everything here runs on the render thread, and nothing waits: a frame is asked for with no
//! timeout, as the frame pool of Windows Graphics Capture is.

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{E_ACCESSDENIED, E_INVALIDARG};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_RESOURCE_MISC_GDI_COMPATIBLE,
    D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_INVALID_CALL, DXGI_ERROR_NOT_CURRENTLY_AVAILABLE,
    DXGI_ERROR_SESSION_DISCONNECTED, DXGI_ERROR_UNSUPPORTED, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_FRAME_INFO, IDXGIDevice, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
    IDXGISurface1,
};
use windows::Win32::Graphics::Gdi::{DeleteObject, HMONITOR};
use windows::Win32::UI::WindowsAndMessaging::{
    CURSOR_SHOWING, CURSORINFO, DI_NORMAL, DrawIconEx, GetCursorInfo, GetIconInfo, HCURSOR, HICON,
    ICONINFO,
};
use windows::core::Interface;

use super::capture::Frame;
use super::convert::{Converter, Space};
use super::gpu::failed;
use super::screen::fullscreen::Refusal;
use super::screen::physical;

/// Invalid calls in a row that are taken for a duplication made while the screen was still
/// changing its mode, and answered by duplicating again.
const INVALID_CALLS: u32 = 20;

/// Why a duplication is over.
pub(super) enum End {
    /// What it stood in for no longer fills the screen.
    Left,
    /// The system does not let the screen be duplicated any more.
    Failed,
}

/// A duplication of one screen that runs.
pub(super) struct Duplication {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    output: IDXGIOutput1,
    screen: HMONITOR,
    /// Where the screen is on the desktop, to place the pointer.
    origin: (i32, i32),
    /// `None` after the system took it away (a new display mode, the secure desktop of a UAC
    /// prompt), until the screen is duplicated again.
    duplication: Option<IDXGIOutputDuplication>,
    /// When to duplicate again.
    again: Instant,
    /// Invalid calls since the last picture.
    invalid: u32,
    cursor: bool,
    fps: u32,
    pictures: Option<Pictures>,
    /// Whether `pictures` holds a picture of the desktop: a new duplication's first frame can
    /// come before the desktop is in it.
    shown: bool,
    /// The pointer's shape last drawn and its hot spot, which the system only gives together
    /// with two bitmaps to free.
    pointer: Option<(HCURSOR, (i32, i32))>,
}

/// The textures of one screen size.
struct Pictures {
    size: (u32, u32),
    /// Our copy of the desktop's picture, which GDI can draw the pointer on.
    desktop: ID3D11Texture2D,
    /// The same picture without an alpha channel that means anything, as the compositor samples
    /// it. The desktop's own is whatever the game left in its back buffer, and GDI clears it
    /// where it draws.
    opaque: ID3D11Texture2D,
    frame: Frame,
    converter: Converter,
}

impl Pictures {
    fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        size: (u32, u32),
        fps: u32,
    ) -> windows::core::Result<Self> {
        let texture = |misc: u32| {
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
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                MiscFlags: misc,
                ..Default::default()
            };
            let mut texture = None;
            // SAFETY: the description and the out value are locals.
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }?;
            texture.ok_or_else(|| failed("no texture for the screen's picture"))
        };
        let desktop = texture(D3D11_RESOURCE_MISC_GDI_COMPATIBLE.0 as u32)?;
        let opaque: ID3D11Texture2D = texture(0)?;
        let mut view = None;
        // SAFETY: a texture of our device made to be sampled; the out value is a local.
        unsafe { device.CreateShaderResourceView(&opaque, None, Some(&mut view)) }?;
        let view = view.ok_or_else(|| failed("no view of the screen's picture"))?;
        Ok(Self {
            size,
            desktop,
            opaque,
            frame: Frame::new(view, size),
            // The same colours in and out: all it does is fill the alpha channel.
            converter: Converter::new(
                device,
                context,
                (size, Space::RGB),
                (size, Space::RGB),
                fps,
            )?,
        })
    }
}

/// The output of our graphics card that `screen` is connected to, and a duplication of it.
/// `E_INVALIDARG` for a rotated screen, whose picture would come sideways.
fn duplicate(
    output: &IDXGIOutput1,
    device: &ID3D11Device,
) -> windows::core::Result<(IDXGIOutputDuplication, (i32, i32))> {
    // SAFETY: calls on a live output with our live device.
    unsafe {
        let desc = output.GetDesc()?;
        if ![DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED].contains(&desc.Rotation) {
            return Err(windows::core::Error::new(E_INVALIDARG, "a rotated screen"));
        }
        let origin = (desc.DesktopCoordinates.left, desc.DesktopCoordinates.top);
        Ok((output.DuplicateOutput(device)?, origin))
    }
}

/// `screen` as an output of the graphics card `device` is on; `None` when it is connected to
/// another one (a laptop with two), which only a device there could duplicate.
fn output_of(device: &ID3D11Device, screen: HMONITOR) -> Option<IDXGIOutput1> {
    let device: IDXGIDevice = device.cast().ok()?;
    // SAFETY: asks our live device for its adapter, and that for its outputs until there are no
    // more.
    unsafe {
        let adapter = device.GetAdapter().ok()?;
        (0..)
            .map_while(|index| adapter.EnumOutputs(index).ok())
            .find(|output| output.GetDesc().is_ok_and(|desc| desc.Monitor == screen))?
            .cast()
            .ok()
    }
}

impl Duplication {
    /// Starts duplicating `screen` on `device`, with the pointer drawn in when `cursor` says so,
    /// for a canvas of `fps`. Takes a few milliseconds. An error says how long to leave the
    /// screen alone.
    pub(super) fn start(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        screen: HMONITOR,
        cursor: bool,
        fps: u32,
    ) -> Result<Self, Refusal> {
        let output = output_of(device, screen).ok_or(Refusal::Later)?;
        let (duplication, origin) = duplicate(&output, device).map_err(|error| {
            // Too many apps duplicating it, or the screen is changing its mode right now.
            if error.code() == E_INVALIDARG {
                Refusal::Later
            } else {
                Refusal::Soon
            }
        })?;
        Ok(Self {
            device: device.clone(),
            context: context.clone(),
            output,
            screen,
            origin,
            duplication: Some(duplication),
            again: Instant::now(),
            invalid: 0,
            cursor,
            fps,
            pictures: None,
            shown: false,
            pointer: None,
        })
    }

    /// The screen duplicated, as a number: what [`super::screen::fullscreen::Watch`] calls it.
    pub(super) fn screen(&self) -> usize {
        self.screen.0 as usize
    }

    /// The picture [`Duplication::advance`] took last; `None` until the first arrived.
    pub(super) fn frame(&self) -> Option<&Frame> {
        self.pictures
            .as_ref()
            .filter(|_| self.shown)
            .map(|pictures| &pictures.frame)
    }

    /// Takes the screen's newest picture, if there is a newer one. `fills` is asked once a
    /// picture is there and before it is used: a picture taken when the window no longer fills
    /// the screen (Alt+Tab shows the desktop) is never shown.
    pub(super) fn advance(
        &mut self,
        now: Instant,
        fills: impl FnOnce() -> bool,
    ) -> Result<(), End> {
        let Some(duplication) = self.duplication.clone() else {
            if now >= self.again {
                match duplicate(&self.output, &self.device) {
                    Ok((duplication, origin)) => {
                        self.duplication = Some(duplication);
                        self.origin = origin;
                        self.shown = false;
                    }
                    // The system is not done with the screen yet.
                    Err(error)
                        if [
                            E_ACCESSDENIED,
                            DXGI_ERROR_ACCESS_LOST,
                            DXGI_ERROR_UNSUPPORTED,
                            DXGI_ERROR_NOT_CURRENTLY_AVAILABLE,
                            DXGI_ERROR_SESSION_DISCONNECTED,
                        ]
                        .contains(&error.code()) =>
                    {
                        self.again = now + Duration::from_millis(250);
                    }
                    Err(_) => return Err(End::Failed),
                }
            }
            return Ok(());
        };
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        // SAFETY: the out values are locals. No timeout: it answers at once.
        match unsafe { duplication.AcquireNextFrame(0, &mut info, &mut resource) } {
            Ok(()) => {}
            Err(error) if error.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(()),
            // Taken away: duplicated again after a moment, since a game that changes the mode
            // can take it away again at once.
            Err(error)
                if error.code() == DXGI_ERROR_ACCESS_LOST
                    || (error.code() == DXGI_ERROR_INVALID_CALL
                        && self.invalid < INVALID_CALLS) =>
            {
                self.invalid += u32::from(error.code() == DXGI_ERROR_INVALID_CALL);
                self.duplication = None;
                self.again = now + Duration::from_millis(50);
                return Ok(());
            }
            Err(_) => return Err(End::Failed),
        }
        self.invalid = 0;
        // No present time: only the pointer moved, which is news only when it is drawn in.
        let news = info.LastPresentTime != 0 || (self.cursor && self.shown);
        let copied = if !fills() {
            Err(End::Left)
        } else if news {
            self.copy(resource).map(|()| true).map_err(|_| End::Failed)
        } else {
            Ok(false)
        };
        // Held as short as possible: the system waits for it to draw the next picture.
        // SAFETY: gives back the frame acquired above.
        unsafe {
            let _ = duplication.ReleaseFrame();
        }
        if copied? {
            self.finish().map_err(|_| End::Failed)?;
        }
        Ok(())
    }

    /// Copies the desktop's picture into ours, made (again) when the screen's size changes.
    fn copy(&mut self, desktop: Option<IDXGIResource>) -> windows::core::Result<()> {
        let desktop: ID3D11Texture2D = desktop.ok_or_else(|| failed("no picture"))?.cast()?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: asks a live texture for its description; the out value is a local.
        unsafe { desktop.GetDesc(&mut desc) };
        // What `DuplicateOutput` always delivers, also for a screen in HDR.
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            return Err(failed("the screen's picture is not BGRA"));
        }
        let size = (desc.Width, desc.Height);
        if self.pictures.as_ref().is_none_or(|have| have.size != size) {
            self.shown = false;
            self.pictures = None;
            self.pictures = Some(Pictures::new(&self.device, &self.context, size, self.fps)?);
        }
        let pictures = self
            .pictures
            .as_ref()
            .ok_or_else(|| failed("no pictures"))?;
        // SAFETY: two live textures of our device with the same size and format; the render
        // thread is the one that calls this and draws with the context.
        unsafe { self.context.CopyResource(&pictures.desktop, &desktop) };
        Ok(())
    }

    /// Makes the copy the picture that is shown: with the pointer, and opaque.
    fn finish(&mut self) -> windows::core::Result<()> {
        if self.cursor {
            // A pointer that cannot be drawn leaves the picture without it.
            let _ = self.draw_pointer();
        }
        let pictures = self
            .pictures
            .as_mut()
            .ok_or_else(|| failed("no pictures"))?;
        pictures
            .converter
            .convert(&pictures.desktop, 0, &pictures.opaque)?;
        self.shown = true;
        Ok(())
    }

    /// Draws the mouse pointer on our copy of the desktop: a duplication leaves it out.
    ///
    /// shortcut: drawn with GDI, which costs a round trip to the texture for every picture that
    /// shows a pointer (a game in play hides it); draw the shape `GetFramePointerShape` gives as
    /// a quad of the compositor if that ever shows in the frame times.
    fn draw_pointer(&mut self) -> windows::core::Result<()> {
        let Some(pictures) = self.pictures.as_ref() else {
            return Ok(());
        };
        let mut info = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: the structure says its size and is a local. In physical pixels, as the
        // screen's place on the desktop is.
        physical(|| unsafe { GetCursorInfo(&mut info) })?;
        if info.flags.0 & CURSOR_SHOWING.0 == 0 || info.hCursor.is_invalid() {
            return Ok(());
        }
        let icon = HICON(info.hCursor.0);
        let hot = match self.pointer {
            Some((shape, hot)) if shape == info.hCursor => hot,
            _ => {
                let mut shape = ICONINFO::default();
                // SAFETY: the out value is a local; the two bitmaps it comes with are ours to
                // free, and are freed here.
                unsafe {
                    GetIconInfo(icon, &mut shape)?;
                    let _ = DeleteObject(shape.hbmMask.into());
                    let _ = DeleteObject(shape.hbmColor.into());
                }
                let hot = (shape.xHotspot as i32, shape.yHotspot as i32);
                self.pointer = Some((info.hCursor, hot));
                hot
            }
        };
        let x = info.ptScreenPos.x - self.origin.0 - hot.0;
        let y = info.ptScreenPos.y - self.origin.1 - hot.1;
        // On another screen (a pointer is 256 pixels at most): nothing to draw.
        let (width, height) = (pictures.size.0 as i32, pictures.size.1 as i32);
        if x >= width || y >= height || x + 256 <= 0 || y + 256 <= 0 {
            return Ok(());
        }
        let surface: IDXGISurface1 = pictures.desktop.cast()?;
        // SAFETY: the texture was made for GDI to draw on; its device context is given back
        // before anything else uses the texture, on the one thread that uses the device's
        // context.
        unsafe {
            let dc = surface.GetDC(false)?;
            let drawn = DrawIconEx(dc, x, y, icon, 0, 0, 0, None, DI_NORMAL);
            surface.ReleaseDC(None).and(drawn)
        }
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint};

    use super::super::gpu::Gpu;
    use super::*;

    #[test]
    fn the_primary_screen_is_duplicated_with_the_pointer() {
        let gpu = Gpu::new().unwrap();
        // SAFETY: no pointers. The primary display is the one at the origin.
        let screen = unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) };
        // Not in a remote session, on a CI runner, or with the screen on another graphics card.
        let Ok(mut duplication) = Duplication::start(&gpu.device, &gpu.context, screen, true, 60)
        else {
            return eprintln!("skipped: the screen cannot be duplicated here");
        };
        assert_eq!(duplication.screen(), screen.0 as usize);
        // The first picture comes at once, also of a still screen.
        let deadline = Instant::now() + Duration::from_secs(3);
        while duplication.frame().is_none() && Instant::now() < deadline {
            let advanced = duplication.advance(Instant::now(), || true);
            // A hosted runner's screen can start and then be lost before its first picture.
            if advanced.is_err() && std::env::var_os("CI").is_some() {
                return eprintln!("skipped: the screen was lost before its first picture");
            }
            assert!(advanced.is_ok());
            std::thread::sleep(Duration::from_millis(10));
        }
        let (width, height) = duplication.frame().expect("a picture").size();
        assert!(width > 0 && height > 0);
        // What it stood in for left: the picture just taken is not used.
        let left = (0..300).any(|_| {
            std::thread::sleep(Duration::from_millis(10));
            matches!(
                duplication.advance(Instant::now(), || false),
                Err(End::Left)
            )
        });
        // A still screen delivers nothing more, and then nothing is asked.
        if !left {
            eprintln!("the screen did not change: leaving it was not seen");
        }
    }
}
