//! Cameras and capture cards through Media Foundation: a source reader on the device, with our
//! graphics device, so that decoding (a webcam's MJPEG) and the frames stay on the GPU where
//! the driver allows. A thread of the camera's own waits for each frame, converts it to BGRA
//! on the GPU and leaves it for the render thread with its capture time, and each canvas frame
//! shows the one due then: see [`pacing`](crate::media::pacing).
//!
//! shortcut: video only (a camera's microphone is an audio source of its own), no settings of
//! the device (exposure, focus), and the list does not tell a camera from a capture card.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::Value;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC,
};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFAttributes, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaBuffer,
    IMFMediaSource, IMFMediaType, IMFSample, IMFSourceReader, MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SOURCE_READER_D3D_MANAGER,
    MF_SOURCE_READER_DISCONNECT_MEDIASOURCE_ON_SHUTDOWN,
    MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED, MF_SOURCE_READERF_ENDOFSTREAM,
    MF_SOURCE_READERF_ERROR, MF_SOURCE_READERF_NATIVEMEDIATYPECHANGED, MFCreateAttributes,
    MFCreateDXGIDeviceManager, MFCreateMediaType, MFCreateSourceReaderFromMediaSource,
    MFEnumDeviceSources, MFGetSystemTime, MFMediaType_Video, MFVideoFormat_ARGB32,
    MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_I420, MFVideoFormat_IYUV,
    MFVideoFormat_L8, MFVideoFormat_MJPG, MFVideoFormat_NV12, MFVideoFormat_P010,
    MFVideoFormat_RGB24, MFVideoFormat_RGB32, MFVideoFormat_UYVY, MFVideoFormat_YUY2,
    MFVideoFormat_YV12, MFVideoFormat_YVYU,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::{GUID, Interface};

use super::MediaFoundation;
use super::capture::{Frame, decode};
use super::convert::{Converter, Space};
use crate::camera::{self, CameraChoice, CameraMode, FrameRate};
use crate::media::MediaError;
use crate::media::pacing::{STALL, Stall, WAITING, Waiting};
use crate::{CaptureDevice, Settings};

/// The source type of the scene collection format shown here.
pub(super) const CAMERA: &str = "dshow_input";

/// The first video stream of a source reader.
const STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

/// The pictures a camera has: the one the compositor samples, those that wait for their time,
/// and the one being written.
const PICTURES: usize = WAITING + 2;

/// Without a mode set by hand a camera is asked for no more than this: more costs bandwidth
/// and decoding that a part of a canvas rarely shows.
const LARGEST: (u32, u32) = (1920, 1080);

fn camera(call: &'static str) -> impl FnOnce(windows::core::Error) -> MediaError {
    move |error| MediaError::Capture(format!("{call}: {error}"))
}

/// What a camera source's settings ask for.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Wanted {
    /// The device's name; empty when the settings have only its path.
    name: String,
    /// The device's symbolic link (what [`listed`] gives), or the device path of the scene
    /// collection format, which names the same device under another interface.
    path: String,
    /// The mode set by hand.
    choice: Option<CameraChoice>,
    /// The canvas' frame rate: no use in more frames than that.
    fps: u32,
}

impl Wanted {
    /// Reads a camera source's settings. Settings that name no device ask for the first camera
    /// listed, as macOS opens the system's default one.
    pub(super) fn read(settings: &Settings, fps: u32) -> Self {
        let text = |key: &str| settings.get(key).and_then(Value::as_str).unwrap_or("");
        let id = text("video_device_id");
        // The scene collection format writes `Name:DevicePath`; a symbolic link has no colon.
        let (name, path) = match id.split_once(':') {
            Some((name, path)) => (decode(name), decode(path)),
            None => (String::new(), id.to_owned()),
        };
        Self {
            name,
            path,
            choice: camera::choice(CAMERA, settings),
            fps,
        }
    }

    /// How well a device fits: 2 when it is the device of the path, 1 when it only has the
    /// name (the same model in another port), 0 when no device was named (any fits), `None` when
    /// it is another device.
    fn fit(&self, link: &str, name: &str) -> Option<u32> {
        if self.path.is_empty() && self.name.is_empty() {
            Some(0)
        } else if !self.path.is_empty() && instance(link).eq_ignore_ascii_case(instance(&self.path))
        {
            Some(2)
        } else if !self.name.is_empty() && name == self.name {
            Some(1)
        } else {
            None
        }
    }
}

/// The part of a device path that names the device: what precedes the interface class at its
/// end (`#{...}`). Media Foundation and the scene collection format name the same camera under
/// different classes.
fn instance(path: &str) -> &str {
    path.rfind("#{").map_or(path, |class| &path[..class])
}

/// The mode to open a camera in: the one its settings choose if the camera has it, otherwise the
/// largest picture within [`LARGEST`] at the highest frame rate the canvas can show.
fn choose(modes: &[CameraMode], wanted: &Wanted) -> Option<usize> {
    let by_hand = wanted.choice.as_ref();
    let by_hand = by_hand.and_then(|choice| camera::chosen(modes, choice, wanted.fps));
    if by_hand.is_some() {
        return by_hand;
    }
    let indexed = || modes.iter().enumerate();
    let fits = |mode: &CameraMode| mode.size.0 <= LARGEST.0 && mode.size.1 <= LARGEST.1;
    let area = |mode: &CameraMode| u64::from(mode.size.0) * u64::from(mode.size.1);
    let within = indexed().filter(|(_, mode)| fits(mode));
    let best = within.max_by_key(|(_, mode)| {
        let rate = camera::usefulness(mode.rate, wanted.fps);
        (area(mode), rate, mode.raw())
    });
    // A device with nothing that small: its smallest.
    let best = best.or_else(|| indexed().min_by_key(|(_, mode)| area(mode)));
    best.map(|(index, _)| index)
}

/// The name settings have for the format `subtype`.
fn format_name(subtype: &GUID) -> Option<&'static str> {
    let names = [
        (MFVideoFormat_NV12, "NV12"),
        (MFVideoFormat_YUY2, "YUY2"),
        (MFVideoFormat_MJPG, "MJPEG"),
        (MFVideoFormat_H264, "H264"),
        (MFVideoFormat_HEVC, "HEVC"),
        (MFVideoFormat_UYVY, "UYVY"),
        (MFVideoFormat_YVYU, "YVYU"),
        (MFVideoFormat_I420, "I420"),
        (MFVideoFormat_IYUV, "I420"),
        (MFVideoFormat_YV12, "YV12"),
        (MFVideoFormat_P010, "P010"),
        (MFVideoFormat_L8, "Y800"),
        (MFVideoFormat_RGB24, "RGB24"),
        (MFVideoFormat_RGB32, "XRGB"),
        (MFVideoFormat_ARGB32, "ARGB"),
    ];
    let mut named = names.into_iter().filter(|(format, _)| format == subtype);
    named.next().map(|(_, name)| name)
}

/// What the device behind `reader` delivers.
///
/// # Safety
/// `reader` is a live source reader.
unsafe fn native_modes(reader: &IMFSourceReader) -> Vec<(CameraMode, IMFMediaType)> {
    let mut native = Vec::new();
    // SAFETY: reads the types the reader lists and their attributes. The list ends with an error.
    unsafe {
        while let Ok(media) = reader.GetNativeMediaType(STREAM, native.len() as u32) {
            let size = media.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
            let rate = media.GetUINT64(&MF_MT_FRAME_RATE).unwrap_or(0);
            let subtype = media.GetGUID(&MF_MT_SUBTYPE).unwrap_or_default();
            let mode = CameraMode {
                size: ((size >> 32) as u32, size as u32),
                rate: FrameRate {
                    num: (rate >> 32) as u32,
                    den: rate as u32,
                },
                format: format_name(&subtype),
            };
            native.push((mode, media));
            if native.len() >= 1024 {
                break;
            }
        }
    }
    native
}

/// See [`crate::camera_modes`]. Opens the device to ask it, and never starts it.
pub(crate) fn camera_modes(device: &str) -> Vec<CameraMode> {
    let mut settings = Settings::new();
    settings.insert("video_device_id".into(), device.into());
    let list = || {
        let _media_foundation = MediaFoundation::start()?;
        let device = find(&Wanted::read(&settings, 0))?;
        // SAFETY: Media Foundation is started, and every interface is a live local.
        unsafe {
            let source: IMFMediaSource = device
                .ActivateObject()
                .map_err(camera("the camera did not open"))?;
            // Shut down on every way out, after the reader is gone.
            let _opened = Opened(Some(source.clone()));
            let reader = MFCreateSourceReaderFromMediaSource(&source, None)
                .map_err(camera("MFCreateSourceReaderFromMediaSource"))?;
            Ok(native_modes(&reader))
        }
    };
    let modes = list().unwrap_or_else(|error: MediaError| {
        log::warn!("the camera's modes are not known: {error}");
        Vec::new()
    });
    camera::offered(modes.into_iter().map(|(mode, _)| mode).collect())
}

/// The video capture devices of this machine. Media Foundation has to be started.
fn devices() -> Vec<IMFActivate> {
    let mut found = std::ptr::null_mut();
    let mut count = 0;
    // SAFETY: `MFEnumDeviceSources` fills `found` with `count` owned references in memory the
    // caller frees; each reference is moved out exactly once before the array is freed.
    unsafe {
        let mut attributes: Option<IMFAttributes> = None;
        if MFCreateAttributes(&mut attributes, 1).is_err() {
            return Vec::new();
        }
        let Some(attributes) = attributes else {
            return Vec::new();
        };
        let video = attributes.SetGUID(
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
        );
        let listed = video.and_then(|()| MFEnumDeviceSources(&attributes, &mut found, &mut count));
        if listed.is_err() || found.is_null() {
            return Vec::new();
        }
        let devices = (0..count as usize)
            .filter_map(|index| found.add(index).read())
            .collect();
        CoTaskMemFree(Some(found.cast()));
        devices
    }
}

/// The device `wanted` names.
fn find(wanted: &Wanted) -> Result<IMFActivate, MediaError> {
    let fits = |device: &IMFActivate| {
        let (link, name) = identity(device);
        wanted.fit(&link, &name)
    };
    // The first of equals: two cameras of one model, asked for by name.
    let found = devices()
        .into_iter()
        .rev()
        .max_by_key(|device| fits(device))
        .filter(|device| fits(device).is_some());
    found.ok_or_else(|| {
        let message = format!("no camera {:?} ({:?})", wanted.name, wanted.path);
        MediaError::Capture(message)
    })
}

/// A string attribute of a device; empty when it has none.
fn string(device: &IMFActivate, key: &GUID) -> String {
    let mut text = [0_u16; 512];
    let mut length = 0;
    // SAFETY: the buffer and the length are locals; a longer string is an error.
    let read = unsafe { device.GetString(key, &mut text, Some(&mut length)) };
    match read {
        Ok(()) => String::from_utf16_lossy(&text[..(length as usize).min(text.len())]),
        Err(_) => String::new(),
    }
}

/// A device's symbolic link and name.
fn identity(device: &IMFActivate) -> (String, String) {
    (
        string(
            device,
            &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK,
        ),
        string(device, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME),
    )
}

/// The cameras and capture cards a new source could show. Listing them opens none.
pub(super) fn listed() -> Vec<CaptureDevice> {
    let Ok(_media_foundation) = MediaFoundation::start() else {
        return Vec::new();
    };
    let listed = |device: IMFActivate| {
        let (id, name) = identity(&device);
        (!id.is_empty()).then_some(CaptureDevice {
            id,
            name,
            game: false,
        })
    };
    devices().into_iter().filter_map(listed).collect()
}

/// A plain texture of one level on our device.
fn texture(
    device: &ID3D11Device,
    size: (u32, u32),
    format: DXGI_FORMAT,
    bind: u32,
) -> windows::core::Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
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
        ..Default::default()
    };
    let mut texture = None;
    // SAFETY: the description and the out value are locals.
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }?;
    texture.ok_or_else(|| super::gpu::failed("no texture for the camera"))
}

/// Turns NV12 pictures of one size into BGRA textures the compositor samples.
struct Pictures {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    size: (u32, u32),
    converter: Converter,
    textures: [ID3D11Texture2D; PICTURES],
    frames: [Frame; PICTURES],
    /// Where a frame that arrived in system memory is put on the GPU; made when one arrives.
    upload: Option<ID3D11Texture2D>,
}

impl Pictures {
    fn new(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        size: (u32, u32),
        fps: u32,
    ) -> windows::core::Result<Self> {
        // High definition is BT.709; a smaller picture is BT.601 by the same convention every
        // player follows when a stream does not say.
        let space = if size.1 >= 720 {
            Space::BT709
        } else {
            Space::BT601
        };
        let mut converter =
            Converter::new(&device, &context, (size, space), (size, Space::RGB), fps)?;
        // A decoder's texture can be taller than the picture (1088 rows for 1080).
        converter.crop(size);
        let bind = (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32;
        let mut textures = Vec::with_capacity(PICTURES);
        let mut frames = Vec::with_capacity(PICTURES);
        for _ in 0..PICTURES {
            let texture = texture(&device, size, DXGI_FORMAT_B8G8R8A8_UNORM, bind)?;
            let mut view = None;
            // SAFETY: a texture of our device made to be sampled; the out value is a local.
            unsafe { device.CreateShaderResourceView(&texture, None, Some(&mut view)) }?;
            let view = view.ok_or_else(|| super::gpu::failed("no view of the camera's texture"))?;
            frames.push(Frame::new(view, size));
            textures.push(texture);
        }
        let (Ok(textures), Ok(frames)) = (textures.try_into(), frames.try_into()) else {
            return Err(super::gpu::failed("the camera's textures"));
        };
        Ok(Self {
            device,
            context,
            size,
            converter,
            textures,
            frames,
            upload: None,
        })
    }

    /// Converts the NV12 picture in `buffer` into the picture `index`.
    fn show(&mut self, buffer: &IMFMediaBuffer, index: usize) -> windows::core::Result<()> {
        // SAFETY: asks a buffer for the texture it wraps; the out value is a local.
        let on_gpu = buffer.cast::<IMFDXGIBuffer>().and_then(|surface| unsafe {
            let mut texture: Option<ID3D11Texture2D> = None;
            surface.GetResource(&ID3D11Texture2D::IID, (&raw mut texture).cast())?;
            let texture = texture.ok_or_else(|| super::gpu::failed("the buffer has no texture"))?;
            Ok((texture, surface.GetSubresourceIndex()?))
        });
        let (source, slice) = match on_gpu {
            Ok(source) => source,
            // The driver delivers to system memory: one copy to the GPU.
            Err(_) => (self.uploaded(buffer)?, 0),
        };
        self.converter
            .convert(&source, slice, &self.textures[index])
    }

    /// Puts the NV12 picture `buffer` holds in system memory on the GPU.
    fn uploaded(&mut self, buffer: &IMFMediaBuffer) -> windows::core::Result<ID3D11Texture2D> {
        let (width, height) = self.size;
        let upload = match &self.upload {
            Some(upload) => upload.clone(),
            None => {
                // A video processor reads only textures made as a render target, for a decoder
                // or with no binding at all ("CreateVideoProcessorInputView" on Microsoft Learn);
                // of one that is only sampled it says `E_INVALIDARG`.
                let bind = D3D11_BIND_RENDER_TARGET.0 as u32;
                let upload = texture(&self.device, self.size, DXGI_FORMAT_NV12, bind)?;
                self.upload.insert(upload).clone()
            }
        };
        // SAFETY: the buffer is locked while its memory is read, and it is read only when it
        // is as long as the two planes that `UpdateSubresource` copies: `height` rows of
        // luma and half as many of chroma, `width` bytes each.
        unsafe {
            let mut bytes = std::ptr::null_mut();
            let mut length = 0;
            buffer.Lock(&mut bytes, None, Some(&mut length))?;
            let planes = width as usize * height as usize * 3 / 2;
            if length as usize >= planes {
                self.context
                    .UpdateSubresource(&upload, 0, None, bytes.cast(), width, 0);
            }
            buffer.Unlock()?;
            if (length as usize) < planes {
                return Err(super::gpu::failed(
                    "the camera's buffer is shorter than its picture",
                ));
            }
        }
        Ok(upload)
    }
}

/// Which of a camera's pictures is which, between its thread and the render thread.
#[derive(Default)]
struct Slots {
    /// The complete pictures not shown yet, and which of the camera's each is.
    waiting: Waiting<(usize, Frame)>,
    /// The one the compositor samples: not written to.
    shown: Option<usize>,
    /// Why the camera delivers no more.
    failure: Option<String>,
}

#[derive(Default)]
struct Shared {
    slots: Mutex<Slots>,
    /// Frames delivered so far, for the stall check.
    delivered: AtomicU64,
    /// The camera delivers no more: it was unplugged, taken by another app, or failed.
    ended: AtomicBool,
    /// The source is gone: the camera's thread is to end, and its end is no failure.
    stop: AtomicBool,
}

impl Shared {
    fn slots(&self) -> std::sync::MutexGuard<'_, Slots> {
        self.slots.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The camera's side: waits for frames and converts them.
struct Reader {
    reader: IMFSourceReader,
    pictures: Pictures,
    /// About how many frames a second the camera delivers.
    fps: u32,
    shared: Arc<Shared>,
    _media_foundation: MediaFoundation,
}

// SAFETY: Media Foundation and Direct3D 11 objects are free-threaded and the device context is
// protected; the reader is used by one thread at a time (it is moved, never shared).
unsafe impl Send for Reader {}

impl Reader {
    /// Waits for the camera's next frame and shows it. An error when the camera delivers no
    /// more.
    fn step(&mut self) -> Result<(), String> {
        let failed =
            |call: &'static str| move |error: windows::core::Error| format!("{call}: {error}");
        let mut flags = 0;
        let mut sample: Option<IMFSample> = None;
        // SAFETY: a blocking read with out values that are locals. Shutting the source down
        // ends the wait with an error. A device that never answers is noticed by the render
        // thread (`Camera::ended`), which then drops this camera and with that shuts it down.
        unsafe {
            self.reader
                .ReadSample(STREAM, 0, None, Some(&mut flags), None, Some(&mut sample))
                .map_err(failed("ReadSample"))?;
        }
        let has = |flag: i32| flags & flag as u32 != 0;
        if has(MF_SOURCE_READERF_ERROR.0) || has(MF_SOURCE_READERF_ENDOFSTREAM.0) {
            return Err("the device stopped delivering".into());
        }
        // The format is another one now (a decoder knows its picture only at the first frame;
        // a capture card follows its input): pictures of the size it has from here on.
        if has(MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0)
            || has(MF_SOURCE_READERF_NATIVEMEDIATYPECHANGED.0)
        {
            // SAFETY: reads the type the reader delivers now.
            let size = unsafe { frame_size(&self.reader) }.map_err(failed("the new format"))?;
            if size != self.pictures.size {
                let (device, context) = (&self.pictures.device, &self.pictures.context);
                self.pictures = Pictures::new(device.clone(), context.clone(), size, self.fps)
                    .map_err(failed("pictures of the new size"))?;
                // The picture on screen stays until the first of the new ones is there.
                let mut slots = self.shared.slots();
                (slots.waiting, slots.shown) = (Waiting::default(), None);
            }
        }
        // A gap in the stream comes without a sample.
        let Some(sample) = sample else {
            return Ok(());
        };
        // Neither one that waits nor the one on screen: there is always one.
        let free = {
            let slots = self.shared.slots();
            let taken = |index: &usize| {
                Some(*index) == slots.shown || slots.waiting.frames().any(|(at, _)| at == index)
            };
            (0..PICTURES).find(|index| !taken(index)).unwrap_or(0)
        };
        // SAFETY: reads the time of a sample just received.
        let time = unsafe { sample.GetSampleTime() }.ok();
        // SAFETY: reads the first buffer of a sample just received.
        let buffer = unsafe { sample.GetBufferByIndex(0) }.map_err(failed("GetBufferByIndex"))?;
        self.pictures
            .show(&buffer, free)
            .map_err(failed("the conversion of a frame"))?;
        let picture = self.pictures.frames[free].clone();
        let (ago, now) = (time.map_or(Duration::ZERO, captured_ago), Instant::now());
        let mut slots = self.shared.slots();
        slots.waiting.arrived((free, picture), ago, now);
        self.shared.delivered.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Shows frames until the camera delivers no more or the source is dropped.
    fn run(mut self) {
        while !self.shared.stop.load(Ordering::Relaxed) {
            if let Err(reason) = self.step() {
                // Said by the source that shows this camera, once.
                if !self.shared.stop.load(Ordering::Relaxed) {
                    self.shared.slots().failure = Some(reason);
                }
                break;
            }
        }
        self.shared.ended.store(true, Ordering::Relaxed);
    }
}

/// How long ago a sample of time `time` was captured. A camera's sample times are on Media
/// Foundation's clock, [`MFGetSystemTime`], in 100 ns units. Zero when the time is not a recent
/// one of that clock: the frame then counts as captured when it arrived.
fn captured_ago(time: i64) -> Duration {
    // SAFETY: no arguments, no state.
    let now = unsafe { MFGetSystemTime() };
    ago(now, time)
}

/// `time` seen at `now`, both in 100 ns: how long before, when that is under a second.
fn ago(now: i64, time: i64) -> Duration {
    let ago = u64::try_from(now.saturating_sub(time))
        .map(|ago| Duration::from_nanos(ago.saturating_mul(100)));
    ago.ok()
        .filter(|ago| *ago < Duration::from_secs(1))
        .unwrap_or_default()
}

/// What ends a camera: its source, which is shut down, and its thread, which that wakes.
struct Stopper(IMFMediaSource, JoinHandle<()>);

// SAFETY: a Media Foundation source is free-threaded.
unsafe impl Send for Stopper {}

impl Stopper {
    fn stop(self) {
        // SAFETY: shuts down a live source; a read that waits on it returns with an error.
        unsafe {
            let _ = self.0.Shutdown();
        }
        let _ = self.1.join();
    }
}

/// The size of the pictures a reader delivers, cut to even numbers: NV12 has whole chroma
/// samples only for those.
///
/// # Safety
/// `reader` is a live source reader.
unsafe fn frame_size(reader: &IMFSourceReader) -> windows::core::Result<(u32, u32)> {
    // SAFETY: reads an attribute of the reader's current type.
    let size = unsafe {
        reader
            .GetCurrentMediaType(STREAM)
            .and_then(|media| media.GetUINT64(&MF_MT_FRAME_SIZE))
    }?;
    let size = ((size >> 32) as u32 & !1, size as u32 & !1);
    if size.0 == 0 || size.1 == 0 {
        return Err(super::gpu::failed("the camera says no picture size"));
    }
    Ok(size)
}

/// A camera that is open. Its first picture comes when the device has started, which takes
/// from a fraction of a second to a few.
pub(super) struct Camera {
    shared: Arc<Shared>,
    /// The picture [`Camera::advance`] took last.
    current: Option<Frame>,
    stopper: Option<Stopper>,
    stall: Stall,
    /// The size of the format the device had before a mode was chosen: its default, which
    /// OBS's "Device Default" resolution opens.
    default_size: Option<(u32, u32)>,
}

impl Camera {
    /// Opens the device `wanted` names. Takes tens to hundreds of milliseconds; the frames
    /// come later, on the camera's own thread.
    pub(super) fn start(
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        wanted: &Wanted,
    ) -> Result<Self, MediaError> {
        let media_foundation = MediaFoundation::start()?;
        let activate = find(wanted)?;
        let missing = |what: &'static str| MediaError::Capture(format!("no {what}"));
        // SAFETY: Media Foundation is started and stays so. Every pointer handed over is a
        // live local or interface, and every out value is checked.
        unsafe {
            // Privacy settings that keep apps from the camera, or another app that holds
            // it, fail here or at the first frame.
            let source: IMFMediaSource = activate
                .ActivateObject()
                .map_err(camera("the camera did not open"))?;
            // From here every way out shuts the source down, which turns the camera off.
            let opened = Opened(Some(source.clone()));

            let mut token = 0;
            let mut manager: Option<IMFDXGIDeviceManager> = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)
                .map_err(camera("MFCreateDXGIDeviceManager"))?;
            let manager = manager.ok_or_else(|| missing("device manager"))?;
            manager
                .ResetDevice(&device, token)
                .map_err(camera("ResetDevice"))?;
            let mut attributes: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attributes, 3).map_err(camera("MFCreateAttributes"))?;
            let attributes = attributes.ok_or_else(|| missing("attributes"))?;
            // Decoders and converters of the reader work on our device, and it may convert
            // between any two formats.
            attributes
                .SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, &manager)
                .and_then(|()| {
                    attributes.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)
                })
                .and_then(|()| {
                    attributes.SetUINT32(&MF_SOURCE_READER_DISCONNECT_MEDIASOURCE_ON_SHUTDOWN, 1)
                })
                .map_err(camera("the reader's attributes"))?;
            let reader = MFCreateSourceReaderFromMediaSource(&source, &attributes)
                .map_err(camera("MFCreateSourceReaderFromMediaSource"))?;

            let native = native_modes(&reader);
            let default_size = reader
                .GetCurrentMediaType(STREAM)
                .and_then(|media| media.GetUINT64(&MF_MT_FRAME_SIZE))
                .ok()
                .map(|size| ((size >> 32) as u32, size as u32))
                .filter(|(width, height)| *width > 0 && *height > 0);
            let modes: Vec<CameraMode> = native.iter().map(|(mode, _)| *mode).collect();
            let chosen = choose(&modes, wanted).ok_or_else(|| missing("video from the device"))?;
            let (mode, media) = &native[chosen];
            reader
                .SetCurrentMediaType(STREAM, None, media)
                .map_err(camera("the camera's mode"))?;
            // Whatever the device sends, the reader hands out NV12.
            let output = MFCreateMediaType().map_err(camera("MFCreateMediaType"))?;
            output
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .and_then(|()| output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12))
                .and_then(|()| reader.SetCurrentMediaType(STREAM, None, &output))
                .map_err(camera("NV12 from the camera"))?;
            let size = frame_size(&reader).map_err(camera("the camera's picture size"))?;

            let fps = (mode.rate.hundredths() / 100).clamp(1, 240);
            let pictures = Pictures::new(device, context, size, fps)
                .map_err(camera("the camera's pictures"))?;
            let shared = Arc::new(Shared::default());
            let reader = Reader {
                reader,
                pictures,
                fps,
                shared: Arc::clone(&shared),
                _media_foundation: media_foundation,
            };
            // The frames are waited for on the camera's thread, never here: a device that
            // opens and then delivers nothing (a capture card without a signal) would hold
            // this thread, and the camera with it, after its source is long gone.
            let thread = std::thread::Builder::new()
                .name("camera".into())
                .spawn(move || reader.run())
                .map_err(|error| MediaError::Capture(format!("the camera's thread: {error}")))?;
            let source = opened.release().ok_or_else(|| missing("camera"))?;
            Ok(Self {
                shared,
                current: None,
                stopper: Some(Stopper(source, thread)),
                stall: Stall::new(Instant::now()),
                default_size,
            })
        }
    }

    pub(super) fn default_size(&self) -> Option<(u32, u32)> {
        self.default_size
    }

    /// Takes the picture to show in the canvas frame due at `due`, if there is a newer one.
    /// Never waits.
    pub(super) fn advance(&mut self, due: Instant) {
        let delivered = self.shared.delivered.load(Ordering::Relaxed);
        self.stall.saw(delivered, Instant::now());
        let mut slots = self.shared.slots();
        if let Some((index, picture)) = slots.waiting.due(due) {
            slots.shown = Some(index);
            self.current = Some(picture);
        }
    }

    pub(super) fn frame(&self) -> Option<&Frame> {
        self.current.as_ref()
    }

    /// Whether the camera delivers no more: it ended, or it stalled (see [`Stall`]), after
    /// which the render thread starts it again.
    pub(super) fn ended(&self) -> bool {
        self.shared.ended.load(Ordering::Relaxed) || self.stall.stalled(Instant::now())
    }

    /// Why the camera delivers no more, once it has ended by itself or stalled.
    pub(super) fn failure(&self) -> Option<String> {
        let stalled = || format!("it delivered no picture for {} seconds", STALL.as_secs());
        let failure = self.shared.slots().failure.clone();
        failure.or_else(|| self.stall.stalled(Instant::now()).then(stalled))
    }
}

impl Drop for Camera {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        let Some(stopper) = self.stopper.take() else {
            return;
        };
        // Turning a camera off takes a moment, and this is the render thread: a thread of
        // its own does it. What it gets is moved back out if that thread does not start.
        let stopper = Mutex::new(Some(stopper));
        let stopper = Arc::new(stopper);
        let handed = Arc::clone(&stopper);
        let stop = move || {
            let taken = handed.lock().unwrap_or_else(PoisonError::into_inner).take();
            if let Some(stopper) = taken {
                stopper.stop();
            }
        };
        if std::thread::Builder::new()
            .name("camera-stop".into())
            .spawn(stop)
            .is_err()
        {
            let left = stopper
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some(stopper) = left {
                stopper.stop();
            }
        }
    }
}

/// A source that was opened: shut down again unless it is released to a [`Camera`].
struct Opened(Option<IMFMediaSource>);

impl Opened {
    fn release(mut self) -> Option<IMFMediaSource> {
        self.0.take()
    }
}

impl Drop for Opened {
    fn drop(&mut self) {
        if let Some(source) = &self.0 {
            // SAFETY: shuts down the source this opened; nothing else uses it any more.
            unsafe {
                let _ = source.Shutdown();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_USAGE_STAGING,
    };
    use windows::Win32::Media::MediaFoundation::MFCreateMemoryBuffer;

    use super::*;
    use crate::media::win::gpu::Gpu;

    /// A frame as a driver delivers it to system memory, through the copy to the GPU and the
    /// conversion a camera's frames get: the path a camera takes, without a camera.
    #[test]
    #[ignore = "needs a graphics device: run it in a desktop session"]
    fn a_frame_in_system_memory_becomes_the_picture_the_compositor_samples() {
        let gpu = Gpu::new().unwrap();
        let _media_foundation = MediaFoundation::start().unwrap();
        let (width, height) = (64_usize, 48_usize);
        // Standard definition, so BT.601 in limited range: red on the left, blue on the
        // right in the upper half; white on the left, black on the right in the lower.
        let (red, blue, white, black) = (
            (81, 90, 240),
            (41, 240, 110),
            (235, 128, 128),
            (16, 128, 128),
        );
        let colour = |x: usize, y: usize| match (x < width / 2, y < height / 2) {
            (true, true) => red,
            (false, true) => blue,
            (true, false) => white,
            (false, false) => black,
        };
        let mut nv12 = vec![0_u8; width * height * 3 / 2];
        for y in 0..height {
            for x in 0..width {
                let (luma, cb, cr) = colour(x, y);
                nv12[y * width + x] = luma;
                let chroma = width * height + (y / 2) * width + (x / 2) * 2;
                nv12[chroma] = cb;
                nv12[chroma + 1] = cr;
            }
        }
        let size = (width as u32, height as u32);
        let mut pictures =
            Pictures::new(gpu.device.clone(), gpu.context.clone(), size, 30).unwrap();
        // SAFETY: test code: a buffer of the length written, a staging texture of the size
        // read, mapped while it is read.
        let pixel = unsafe {
            let buffer = MFCreateMemoryBuffer(nv12.len() as u32).unwrap();
            let mut bytes = std::ptr::null_mut();
            buffer.Lock(&mut bytes, None, None).unwrap();
            std::ptr::copy_nonoverlapping(nv12.as_ptr(), bytes, nv12.len());
            buffer.Unlock().unwrap();
            buffer.SetCurrentLength(nv12.len() as u32).unwrap();
            pictures.show(&buffer, 0).unwrap();

            let mut desc = D3D11_TEXTURE2D_DESC::default();
            pictures.textures[0].GetDesc(&mut desc);
            desc.Usage = D3D11_USAGE_STAGING;
            desc.BindFlags = 0;
            desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
            let mut copy = None;
            gpu.device
                .CreateTexture2D(&desc, None, Some(&mut copy))
                .unwrap();
            let copy = copy.unwrap();
            gpu.context.CopyResource(&copy, &pictures.textures[0]);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            gpu.context
                .Map(&copy, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .unwrap();
            let data = mapped.pData.cast::<u8>();
            let pitch = mapped.RowPitch as usize;
            let pixel = move |x: usize, y: usize| {
                let at = data.add(y * pitch + x * 4);
                // Red, green, blue, alpha of a BGRA pixel.
                [*at.add(2), *at.add(1), *at, *at.add(3)]
            };
            let read = [pixel(8, 8), pixel(56, 8), pixel(8, 40), pixel(56, 40)];
            gpu.context.Unmap(&copy, 0);
            read
        };
        let near = |seen: [u8; 4], wanted: [u8; 4]| {
            seen.iter()
                .zip(wanted)
                .all(|(seen, wanted)| seen.abs_diff(wanted) <= 6)
        };
        let wanted = [
            [255, 0, 0, 255],
            [0, 0, 255, 255],
            [255, 255, 255, 255],
            [0, 0, 0, 255],
        ];
        for (seen, wanted) in pixel.into_iter().zip(wanted) {
            assert!(near(seen, wanted), "{pixel:?} is not {wanted:?}");
        }
    }

    const LINK: &str = r"\\?\usb#vid_046d&pid_085e&mi_00#7&1a2b3c4d&0&0000#{e5323777-f976-4f5b-9b55-b94699c46e44}\global";

    fn read(settings: serde_json::Value) -> Wanted {
        Wanted::read(settings.as_object().unwrap(), 60)
    }

    #[test]
    fn a_sample_time_off_the_clock_counts_as_captured_on_arrival() {
        let second = 10_000_000;
        assert_eq!(
            ago(5 * second, 5 * second - 340_000),
            Duration::from_millis(34)
        );
        assert_eq!(ago(5 * second, 6 * second), Duration::ZERO, "in the future");
        assert_eq!(ago(5 * second, 0), Duration::ZERO, "not this clock's");
        assert_eq!(ago(5 * second, i64::MIN), Duration::ZERO);
        // SAFETY: no arguments, no state.
        let now = unsafe { MFGetSystemTime() };
        let measured = captured_ago(now - 400_000);
        assert!(
            (Duration::from_millis(40)..Duration::from_millis(60)).contains(&measured),
            "{measured:?}"
        );
    }

    #[test]
    fn a_device_is_named_by_its_link_or_by_name_and_path() {
        // No device named: any camera fits, and the first listed is taken.
        let any = read(json!({}));
        assert_eq!(read(json!({ "video_device_id": "" })), any.clone());
        assert_eq!(any.fit(LINK, "Any name"), Some(0));
        // What the list gives: the symbolic link as it is.
        let ours = read(json!({ "video_device_id": LINK }));
        assert_eq!((ours.name.as_str(), ours.path.as_str()), ("", LINK));
        assert_eq!(ours.fit(&LINK.to_uppercase(), "Any name"), Some(2));
        assert_eq!(
            ours.fit(r"\\?\usb#vid_0000#1#{e5323777}\global", "Any name"),
            None
        );

        // The scene collection format: the name, then the path of the same device under the
        // interface class of another API, with `#` and `:` written out.
        let path = r"\\?\usb#22vid_046d&pid_085e&mi_00#227&1a2b3c4d&0&0000#22{65e8773d-8f56-11d0-a3b9-00a0c9223196}\global";
        let theirs = read(json!({ "video_device_id": format!("Cam#3A HD:{path}") }));
        assert_eq!(theirs.name, "Cam: HD");
        assert!(theirs.path.starts_with(r"\\?\usb#vid_046d"));
        assert_eq!(theirs.fit(LINK, "Renamed"), Some(2));
        // The same model in another port.
        let other_port = r"\\?\usb#vid_046d&pid_085e&mi_00#8&99&0&0000#{e5323777}\global";
        assert_eq!(theirs.fit(other_port, "Cam: HD"), Some(1));
        assert_eq!(theirs.fit(other_port, "Another"), None);
    }

    #[test]
    fn a_device_opens_in_the_mode_chosen_or_the_largest_the_canvas_can_use() {
        let mode = |width, height, num, format| CameraMode {
            size: (width, height),
            rate: FrameRate { num, den: 1 },
            format: Some(format),
        };
        let modes = [
            mode(640, 480, 30, "YUY2"),
            mode(1280, 720, 60, "MJPEG"),
            mode(1920, 1080, 30, "MJPEG"),
            mode(1920, 1080, 30, "NV12"),
            mode(1920, 1080, 60, "MJPEG"),
            mode(3840, 2160, 30, "MJPEG"),
        ];
        let wanted = |fps, resolution: Option<&str>| {
            let settings = json!({ "res_type": 1, "resolution": resolution });
            Wanted::read(settings.as_object().unwrap(), fps)
        };
        // Not above 1920x1080, and as fast as the canvas.
        assert_eq!(choose(&modes, &wanted(60, None)), Some(4));
        // A canvas of 30 has no use for 60; of two alike, the one with nothing to decode.
        assert_eq!(choose(&modes, &wanted(30, None)), Some(3));
        assert_eq!(choose(&modes, &wanted(60, Some("3840x2160"))), Some(5));
        // A size the camera does not have: as if nothing was set.
        assert_eq!(choose(&modes, &wanted(60, Some("800x600"))), Some(4));
        // Only larger modes: the smallest of them.
        assert_eq!(choose(&modes[5..], &wanted(60, None)), Some(0));
        assert_eq!(choose(&[], &wanted(60, None)), None);
        // 59.94 counts as 60.
        let mut ntsc = [mode(1280, 720, 30, "NV12"), mode(1280, 720, 0, "NV12")];
        ntsc[1].rate = FrameRate {
            num: 60000,
            den: 1001,
        };
        assert_eq!(choose(&ntsc, &wanted(60, None)), Some(1));
    }
}
