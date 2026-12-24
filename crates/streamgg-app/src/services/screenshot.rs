//! Screenshots of the programme: named here, read back and written by the engine (off the
//! render and UI threads), and announced with [`ScreenshotSaved`] when the files are there.

use std::path::PathBuf;

use crate::services::AppHandle;
use crate::services::engine::EngineService;
use crate::services::error::ServiceError;
use crate::services::handle;
use crate::services::settings::recording_folder;

/// The files a screenshot wrote (the programme first, then the vertical canvas while it runs),
/// or the engine's reason there are none.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenshotSaved(pub Result<Vec<PathBuf>, String>);

impl gpui::EventEmitter<ScreenshotSaved> for crate::services::ServiceEvents {}

/// The file name a screenshot taken at `now` gets, before `.png`.
pub fn stem(now: jiff::civil::DateTime) -> String {
    now.strftime("Screenshot %Y-%m-%d %H-%M-%S").to_string()
}

/// Saves the programme into the recording folder. Returns once the engine has the request;
/// [`ScreenshotSaved`] follows when the files are written. Fails at once without the media
/// backend.
pub fn take(app: &AppHandle) -> Result<(), ServiceError> {
    let folder = recording_folder(app);
    let stem = stem(jiff::ZonedDateTime::now().datetime());
    let written = app
        .state::<EngineService>()
        .with(|engine| engine.take_screenshot(folder, stem))?;
    let app = app.clone();
    handle::spawn_blocking(move || {
        let saved = match written.recv() {
            Ok(saved) => saved.map_err(|error| error.to_string()),
            Err(_) => Err("the screenshot was not written".to_owned()),
        };
        if let Err(error) = &saved {
            log::warn!("no screenshot: {error}");
        }
        app.emit(ScreenshotSaved(saved));
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_screenshot_is_named_after_the_moment_it_was_taken() {
        let now = jiff::civil::date(2026, 12, 20).at(9, 5, 7, 0);
        assert_eq!(stem(now), "Screenshot 2026-12-20 09-05-07");
    }
}
