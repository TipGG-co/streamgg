//! The app's bundled assets: the stroke icons of the StreamGG Design canvas (`assets/icons`),
//! drawn with `svg().path("icons/<name>.svg")` in the text colour.
//! Add an icon here only when a screen uses it.

use std::borrow::Cow;

use gpui::{AssetSource, SharedString};

macro_rules! icons {
    ($($name:literal),* $(,)?) => {
        &[$((concat!("icons/", $name, ".svg"), include_bytes!(concat!("../assets/icons/", $name, ".svg")))),*]
    };
}

const FILES: &[(&str, &[u8])] = icons![
    "arrow-right",
    "broadcast",
    "chart",
    "monitor",
    "overlays",
    "scissors",
    "settings",
    "tip",
    // The Studio's docks, menus and side panel.
    "check",
    "chevron",
    "chevron-down",
    "close",
    "collapse",
    "expand",
    "eye",
    "eye-off",
    "folder",
    "headphones",
    "lock",
    "lock-open",
    "plus",
    "warning",
    // The Studio's view bar and folding side panel.
    "camera",
    "keyboard",
    "panel",
    // The Mixer dock's two layouts.
    "columns",
    "rows",
    // The Mixer and Scenes screens.
    "chevron-up",
    "copy",
    "trash",
];

pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        Ok(FILES
            .iter()
            .find(|(name, _)| *name == path)
            .map(|(_, bytes)| Cow::Borrowed(*bytes)))
    }

    fn list(&self, path: &str) -> gpui::Result<Vec<SharedString>> {
        Ok(FILES
            .iter()
            .filter(|(name, _)| name.starts_with(path))
            .map(|(name, _)| (*name).into())
            .collect())
    }
}
