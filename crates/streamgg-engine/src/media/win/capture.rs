//! A source's picture, whatever it comes from: a display or a window (`screen`), an image file
//! (`image`), a line of text (`text`), a camera or a capture card (`camera`), a web page
//! (`browser`).
//!
//! The render thread only asks for the newest picture. Finding a window, decoding a file,
//! laying out text and opening a camera take anything from a few to hundreds of milliseconds,
//! so every source starts on a thread of its own and the render thread picks up the result.

use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use windows::Win32::Graphics::Direct3D11::{ID3D11ShaderResourceView, ID3D11Texture2D};
use windows::core::Interface;

use super::browser::{self, Browser};
use super::camera::{self, Camera};
use super::gpu::Gpu;
use super::media::{self, Media};
use super::screen::{self, Screen};
use super::text::FileText;
use super::{image, text};
use crate::media::MediaError;
use crate::media::compose::SourceSpec;
use crate::{CaptureDevice, SourceId, SourceKind};

/// A source's picture on the GPU: BGRA with premultiplied alpha.
#[derive(Clone)]
pub(crate) struct Frame {
    picture: ID3D11ShaderResourceView,
    size: (u32, u32),
}

impl Frame {
    pub(super) fn new(picture: ID3D11ShaderResourceView, size: (u32, u32)) -> Self {
        Self { picture, size }
    }

    pub(crate) fn size(&self) -> (u32, u32) {
        self.size
    }

    /// The pixels the texture has: a picture is stored at its size here.
    pub(crate) fn texture_size(&self) -> (u32, u32) {
        self.size
    }

    /// The texture the picture is a view of.
    pub(super) fn texture(&self) -> Option<ID3D11Texture2D> {
        // SAFETY: asks a live view for its resource.
        unsafe { self.picture.GetResource() }.ok()?.cast().ok()
    }

    pub(super) fn picture(&self) -> &ID3D11ShaderResourceView {
        &self.picture
    }
}

/// A source that delivers.
enum Live {
    Screen(Box<Screen>),
    /// An image or a text: one picture, until the settings change.
    Still(Frame),
    Camera(Box<Camera>),
    /// A video or audio file; it opens the file on a thread of its own.
    Media(Box<Media>),
    /// A web page; it opens on the pages' thread.
    Browser(Box<Browser>),
    /// A text read from a file; it reads the file on a thread of its own.
    FileText(Box<FileText>),
}

enum State {
    /// The thread that starts the source has not answered yet.
    Starting(Receiver<Result<Live, MediaError>>),
    Live(Live),
    /// The settings name nothing to show (no file, no text, no device): there is no picture,
    /// and nothing to try again until they change.
    Blank,
    /// It did not start, or what it showed is gone.
    Ended,
}

/// The picture of one source. `Send`; dropping it ends the capture.
pub(crate) struct Capture {
    source: SourceId,
    state: State,
    /// Whether it was said how the source went: that it shows a picture, or why it ended.
    reported: bool,
}

/// What was last said about a source that does not start, so that the try every two seconds
/// says it once and not for ever.
static COMPLAINTS: Mutex<Vec<(SourceId, String)>> = Mutex::new(Vec::new());

/// Notes how the start of `source` went: an error is logged when it is news.
fn report(source: SourceId, error: Option<&MediaError>) {
    let mut complaints = COMPLAINTS.lock().unwrap_or_else(PoisonError::into_inner);
    let said = complaints.iter().position(|(known, _)| *known == source);
    let message = error.map(ToString::to_string);
    let before = said.map(|at| complaints.swap_remove(at).1);
    if let Some(message) = message {
        if before.as_ref() != Some(&message) {
            log::warn!("source {} is not shown yet: {message}", source.0);
        }
        // Sources that were removed while failing stay here; they are few and small.
        if complaints.len() < 256 {
            complaints.push((source, message));
        }
    }
}

impl Capture {
    /// Starts showing what `spec` names, at up to `fps` frames a second. Returns at once: the
    /// source starts on a thread of its own, and [`Capture::frame`] is `None` until its first
    /// picture arrived. When it does not start, [`Capture::ended`] says so.
    pub(crate) fn start(gpu: &Gpu, spec: &SourceSpec, fps: u32) -> Result<Self, MediaError> {
        let settings = &spec.settings;
        let (device, context) = (gpu.device.clone(), gpu.context.clone());
        // The settings are read here, so that what they do not name costs no thread.
        let start: Box<dyn FnOnce() -> Result<Live, MediaError> + Send> = match spec.obs_id.as_str()
        {
            screen::DISPLAY | screen::WINDOW | screen::GAME => {
                let target = screen::target(&spec.obs_id, settings)?;
                let cursor = screen::cursor(settings);
                let client_area = screen::client_area(&spec.obs_id, settings);
                Box::new(move || {
                    let screen = Screen::start(device, &target, cursor, client_area, fps)?;
                    Ok(Live::Screen(Box::new(screen)))
                })
            }
            image::IMAGE => match image::path(settings) {
                Some(path) => Box::new(move || image::load(&device, &path).map(Live::Still)),
                None => return Ok(Self::blank(spec.id)),
            },
            text::TEXT => match text::Text::read(settings) {
                Some(text) if text.file.is_some() => {
                    let file = text.file.clone().unwrap_or_default();
                    let text = FileText::start(device, text, file)?;
                    return Ok(Self {
                        source: spec.id,
                        state: State::Live(Live::FileText(Box::new(text))),
                        reported: false,
                    });
                }
                Some(text) => Box::new(move || {
                    let picture = text.picture(&device, text.typed())?;
                    picture
                        .map(Live::Still)
                        .ok_or(MediaError::Capture("no text".into()))
                }),
                None => return Ok(Self::blank(spec.id)),
            },
            camera::CAMERA => match camera::Wanted::read(settings, fps) {
                Some(wanted) => Box::new(move || {
                    let camera = Camera::start(device, context, &wanted)?;
                    Ok(Live::Camera(Box::new(camera)))
                }),
                None => return Ok(Self::blank(spec.id)),
            },
            media::MEDIA => {
                return Ok(match Media::start(device, context, spec)? {
                    Some(media) => Self {
                        source: spec.id,
                        state: State::Live(Live::Media(Box::new(media))),
                        reported: false,
                    },
                    None => Self::blank(spec.id),
                });
            }
            browser::SOURCE => {
                return Ok(match Browser::start(device, spec, fps)? {
                    Some(browser) => Self {
                        source: spec.id,
                        state: State::Live(Live::Browser(Box::new(browser))),
                        reported: false,
                    },
                    None => Self::blank(spec.id),
                });
            }
            _ => return Err(MediaError::Unsupported("showing this kind of source")),
        };
        let (started, starting) = mpsc::channel();
        let start = move || {
            // Nobody waits for it any more when the source went away meanwhile: what started
            // is then dropped here, which ends it.
            let _ = started.send(start());
        };
        std::thread::Builder::new()
            .name("source-start".into())
            .spawn(start)
            .map_err(|error| MediaError::Capture(format!("the thread that starts it: {error}")))?;
        Ok(Self {
            source: spec.id,
            state: State::Starting(starting),
            reported: false,
        })
    }

    fn blank(source: SourceId) -> Self {
        Self {
            source,
            state: State::Blank,
            reported: false,
        }
    }

    /// Takes the picture to show in the canvas frame due at `due`, if there is a newer one. Never
    /// waits.
    pub(crate) fn advance(&mut self, due: Instant) {
        if let State::Starting(starting) = &self.state {
            self.state = match starting.try_recv() {
                Ok(Ok(live)) => State::Live(live),
                Ok(Err(error)) => {
                    report(self.source, Some(&error));
                    State::Ended
                }
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => State::Ended,
            };
        }
        match &mut self.state {
            State::Live(Live::Screen(screen)) => screen.advance(),
            State::Live(Live::Camera(camera)) => camera.advance(due),
            State::Live(Live::Media(media)) => media.advance(due),
            State::Live(Live::Browser(browser)) => browser.advance(),
            State::Live(Live::FileText(text)) => text.advance(),
            _ => {}
        }
        if self.reported {
            return;
        }
        // A source has started when its first picture is there: a camera that opens and then
        // delivers nothing has not, and says the same thing at every new try.
        if self.frame().is_some() {
            self.reported = true;
            report(self.source, None);
        } else if let State::Live(Live::Camera(camera)) = &self.state
            && camera.ended()
        {
            self.reported = true;
            let reason = camera.failure().unwrap_or_else(|| "it ended".into());
            report(self.source, Some(&MediaError::Capture(reason)));
        } else if let State::Live(Live::FileText(text)) = &self.state
            && let Some(failure) = text.failure()
        {
            self.reported = true;
            report(self.source, Some(failure));
        }
    }

    /// The picture [`Capture::advance`] took last; `None` until the first arrived.
    pub(crate) fn frame(&self) -> Option<&Frame> {
        match &self.state {
            State::Live(Live::Screen(screen)) => screen.frame(),
            State::Live(Live::Still(frame)) => Some(frame),
            State::Live(Live::Camera(camera)) => camera.frame(),
            State::Live(Live::Media(media)) => media.frame(),
            State::Live(Live::Browser(browser)) => browser.frame(),
            State::Live(Live::FileText(text)) => text.frame(),
            _ => None,
        }
    }

    /// The size of a camera's default format, which OBS opens it at when the settings name
    /// none.
    pub(crate) fn default_size(&self) -> Option<(u32, u32)> {
        match &self.state {
            State::Live(Live::Camera(camera)) => camera.default_size(),
            _ => None,
        }
    }

    /// Whether the source is over for good: it did not start, its window closed, its display
    /// or its camera went away. The render thread then starts a new one every two seconds.
    pub(crate) fn ended(&self) -> bool {
        match &self.state {
            State::Live(Live::Screen(screen)) => screen.ended(),
            State::Live(Live::Camera(camera)) => camera.ended(),
            State::Live(Live::Media(media)) => media.ended(),
            State::Live(Live::Browser(browser)) => browser.ended(),
            State::Live(Live::FileText(text)) => text.failure().is_some(),
            State::Starting(_) | State::Live(Live::Still(_)) | State::Blank => false,
            State::Ended => true,
        }
    }
}

/// One part of a setting that joins its parts with `:` (a window, a camera): a part writes
/// `:` as `#3A`, and `#` as `#22`.
pub(super) fn encode(part: &str) -> String {
    part.replace('#', "#22").replace(':', "#3A")
}

pub(super) fn decode(part: &str) -> String {
    part.replace("#3A", ":").replace("#22", "#")
}

/// Whether sources of the type `obs_id` can be shown here.
pub(crate) fn captures(obs_id: &str) -> bool {
    matches!(
        obs_id,
        screen::DISPLAY
            | screen::WINDOW
            | screen::GAME
            | image::IMAGE
            | text::TEXT
            | camera::CAMERA
            | media::MEDIA
            | browser::SOURCE
    )
}

/// What a new source of `kind` could capture: displays, windows (a game is its window) or video
/// devices.
pub(crate) fn capture_devices(kind: SourceKind) -> Vec<CaptureDevice> {
    match kind {
        SourceKind::Display => screen::listed_displays(),
        SourceKind::Window | SourceKind::Game => screen::listed_windows(kind),
        // The system does not tell a camera from a capture card: both list every video device.
        SourceKind::Camera | SourceKind::CaptureCard => camera::listed(),
        _ => Vec::new(),
    }
}
