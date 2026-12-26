//! The app's bundled assets: the stroke icons of the StreamGG Design canvas (`assets/icons`),
//! drawn with `svg().path("icons/<name>.svg")` in the text colour.
//! Add an icon here only when a screen uses it.
//!
//! `assets/platforms` holds the streaming platforms' own logos, in their own colours: draw them with
//! `img()`. The shapes are from Simple Icons 16.41.0 (CC0), Restream's is redrawn from its
//! website; the logos stay their owners' trademarks.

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
    // The same as `chevron`, under the name gpui-component's submenus ask for.
    "chevron-right",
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
    "dual-output",
    "studio-mode",
    "phone",
    "landscape",
    "both-canvases",
    "reflow",
    "sliders",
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
    "corners",
    "info",
    // With `plus`, the steps gpui-component's number input draws.
    "minus",
    "shape-circle",
    "shape-rounded",
    "shape-square",
    "trash",
    // The Add source dialog's tiles.
    "app-audio",
    "bell",
    "capture-card",
    "chat",
    "color",
    "flag",
    "game",
    "globe",
    "image",
    "list",
    "mediashare",
    "mic",
    // The Studio's setup cards.
    "network",
    "pending",
    "music",
    "pads",
    "play",
    "qr",
    "text",
    "ticker",
    "timer",
    "trophy",
    "wheel",
    "window",
];

macro_rules! platforms {
    ($($name:literal),* $(,)?) => {
        &[$((concat!("platforms/", $name, ".svg"), include_bytes!(concat!("../assets/platforms/", $name, ".svg")))),*]
    };
}

const PLATFORMS: &[(&str, &[u8])] = platforms![
    "facebook", "kick", "restream", "tiktok", "twitch", "youtube"
];

pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        Ok(FILES
            .iter()
            .chain(PLATFORMS)
            .find(|(name, _)| *name == path)
            .map(|(_, bytes)| Cow::Borrowed(*bytes)))
    }

    fn list(&self, path: &str) -> gpui::Result<Vec<SharedString>> {
        Ok(FILES
            .iter()
            .chain(PLATFORMS)
            .filter(|(name, _)| name.starts_with(path))
            .map(|(name, _)| (*name).into())
            .collect())
    }
}
