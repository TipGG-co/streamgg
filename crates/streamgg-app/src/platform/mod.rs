//! Platform glue outside the engine: folders, the macOS app menu, the camera and microphone
//! permission of macOS, one running instance, the system browser, global hotkeys, the OS's reduce
//! motion setting, a clean quit when the system ends the app, the tray icon and launching at login. Unsafe code here only where CLAUDE.md
//! allows it.

pub mod app_menu;
pub mod browser;
pub mod hotkeys;
pub mod keyboard;
pub mod login_item;
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
pub mod media_access;
#[allow(unsafe_code)]
pub mod motion;
pub mod paths;
pub mod single_instance;
#[allow(unsafe_code)]
pub mod termination;
pub mod tray;
