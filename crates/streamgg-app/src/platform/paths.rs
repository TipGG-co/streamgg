//! The app's folders: its identifier under the system's data folders, the same ones earlier
//! releases used, so scene collections, settings and recordings stay where they are.

use std::path::PathBuf;

/// The bundle identifier (`[package.metadata.packager]` in `Cargo.toml`).
pub const IDENTIFIER: &str = "co.streamgg.desktop";

/// Roaming app data: scene collections and the settings database.
pub fn app_data_dir() -> Option<PathBuf> {
    dirs::data_dir().map(|dir| dir.join(IDENTIFIER))
}

/// Local app data: caches such as the browser sources' WebView2 data.
#[cfg_attr(not(media), allow(dead_code))]
pub fn app_local_data_dir() -> Option<PathBuf> {
    dirs::data_local_dir().map(|dir| dir.join(IDENTIFIER))
}

/// Where recordings and clips go until the user picks a folder.
#[cfg_attr(not(media), allow(dead_code))]
pub fn media_dir() -> PathBuf {
    dirs::video_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_default()
        .join("StreamGG")
}
