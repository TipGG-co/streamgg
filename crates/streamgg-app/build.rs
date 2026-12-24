//! Says whether this target has the media engine (the `media` cfg) and where the app finds FFmpeg's
//! libraries at run time.

fn main() {
    // The media engine's outputs use FFmpeg (ADR 0008); the engine's build script says where its
    // libraries are: a folder for the rpath on macOS, the DLLs to delay-load on Windows (the
    // `streamgg-ffmpeg` crate loads them on first use).
    // A bundled app finds the dylibs in Contents/Frameworks (`packaging/`). That rpath comes
    // first, so a packaged app never prefers the build machine's folder below.
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if os == "macos" {
        println!("cargo:rustc-link-arg=-Wl,-rpath,@executable_path/../Frameworks");
    }
    if let Some(dir) = std::env::var_os("DEP_STREAMGG_ENGINE_FFMPEG_LIB_DIR") {
        println!("cargo:rustc-link-arg=-Wl,-rpath,{}", dir.to_string_lossy());
    }
    if let Ok(dlls) = std::env::var("DEP_STREAMGG_ENGINE_FFMPEG_DELAYLOAD") {
        // A program that never calls FFmpeg (most tests) has nothing to delay-load: LNK4199.
        println!("cargo:rustc-link-arg=/IGNORE:4199");
        for dll in dlls.split(';') {
            println!("cargo:rustc-link-arg=/DELAYLOAD:{dll}");
        }
    }
    // `media`: this target has the media engine (ADR 0007). Windows and macOS; the same cfg as
    // in the engine's build script.
    println!("cargo:rustc-check-cfg=cfg(media)");
    if matches!(os.as_str(), "windows" | "macos") {
        println!("cargo:rustc-cfg=media");
    }
    if os == "windows" {
        windows_resources();
    }
}

/// The program's icon (ICON 1, the id gpui's `load_icon` takes for the windows) and its version
/// information (Properties › Details). gpui embeds the DPI
/// manifest itself (its `windows-manifest` feature).
fn windows_resources() {
    let dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let icon = dir.join("../../packaging/icons/icon.ico");
    println!("cargo:rerun-if-changed={}", icon.display());
    let number = |part: &str| std::env::var(format!("CARGO_PKG_VERSION_{part}")).unwrap();
    let numeric = format!(
        "{},{},{},0",
        number("MAJOR"),
        number("MINOR"),
        number("PATCH")
    );
    let version = std::env::var("CARGO_PKG_VERSION").unwrap();
    let rc = format!(
        r#"1 ICON "{icon}"
1 VERSIONINFO
FILEVERSION {numeric}
PRODUCTVERSION {numeric}
FILEFLAGSMASK 0x3fL
FILEFLAGS 0x0L
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904b0"
    BEGIN
      VALUE "CompanyName", "StreamGG"
      VALUE "FileDescription", "StreamGG"
      VALUE "FileVersion", "{version}"
      VALUE "InternalName", "streamgg"
      VALUE "OriginalFilename", "streamgg.exe"
      VALUE "ProductName", "StreamGG"
      VALUE "ProductVersion", "{version}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#,
        icon = icon.display().to_string().replace('\\', "\\\\"),
    );
    let out = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("streamgg.rc");
    std::fs::write(&out, rc).expect("could not write the resource script");
    embed_resource::compile_for(&out, ["streamgg"], embed_resource::NONE)
        .manifest_optional()
        .expect("could not embed the icon and version information");
}
