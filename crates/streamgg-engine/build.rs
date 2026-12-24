//! Says whether this target has the media engine (the `media` cfg) and where programs find
//! FFmpeg's libraries at run time (the engine's outputs).

use std::env;
use std::path::Path;

fn main() {
    // `media`: this target has the media engine (ADR 0007). Windows and macOS; a build for
    // another system has no media backend.
    println!("cargo:rustc-check-cfg=cfg(media)");
    let os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if matches!(os.as_str(), "windows" | "macos") {
        println!("cargo:rustc-cfg=media");
    }
    ffmpeg();
}

/// FFmpeg's libraries, from the build script of `streamgg-ffmpeg`: on macOS the folder of its
/// dylibs, on Windows the DLLs every program delay-loads. This crate's own tests get them here, and
/// the shell's build script does the same for the app with the values passed on.
fn ffmpeg() {
    if let Some(dir) = env::var_os("DEP_STREAMGG_FFMPEG_LIB_DIR") {
        let dir = Path::new(&dir);
        println!("cargo:rustc-link-arg=-Wl,-rpath,{}", dir.display());
        println!("cargo:ffmpeg_lib_dir={}", dir.display());
    }
    if let Ok(dlls) = env::var("DEP_STREAMGG_FFMPEG_DELAYLOAD") {
        // A program that never calls FFmpeg (most tests) has nothing to delay-load: LNK4199.
        println!("cargo:rustc-link-arg=/IGNORE:4199");
        for dll in dlls.split(';') {
            println!("cargo:rustc-link-arg=/DELAYLOAD:{dll}");
        }
        println!("cargo:ffmpeg_delayload={dlls}");
    }
}
