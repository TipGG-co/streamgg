//! Compiles the C shim against the FFmpeg that `scripts/fetch-ffmpeg.sh` placed, links FFmpeg's
//! shared libraries, and says where programs find them at run time.

use std::env;
use std::path::{Path, PathBuf};

/// The libraries the shim calls: the muxer the first three, the media source all five.
const LIBRARIES: [&str; 5] = ["avformat", "avcodec", "avutil", "swresample", "swscale"];

fn main() {
    println!("cargo:rerun-if-env-changed=FFMPEG_DIR");
    println!("cargo:rerun-if-changed=src/shim.c");

    let os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let platform = match (os.as_str(), arch.as_str()) {
        ("macos", "aarch64") => "macos-arm64",
        ("windows", "x86_64") => "windows-x64",
        _ => panic!(
            "streamgg-ffmpeg has an FFmpeg for macOS on Apple Silicon and Windows x64 only \
             (this is {os} {arch})"
        ),
    };
    let dir = env::var_os("FFMPEG_DIR").map_or_else(
        || {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../third_party/ffmpeg/dist")
                .join(platform)
        },
        PathBuf::from,
    );
    // The fetch script writes `VERSION` last, so a folder without it is missing or incomplete.
    assert!(
        dir.join("VERSION").is_file(),
        "FFmpeg is not in {}: run scripts/fetch-ffmpeg.sh (on Windows, from Git Bash), or set \
         FFMPEG_DIR to a folder with the same layout",
        dir.display()
    );
    let dir = dir.canonicalize().expect("the FFmpeg folder exists");
    // On Windows that is a `\\?\` path, which the C compiler does not take.
    let dir = PathBuf::from(dir.to_string_lossy().trim_start_matches(r"\\?\").to_owned());
    println!("cargo:rerun-if-changed={}", dir.join("VERSION").display());

    cc::Build::new()
        .file("src/shim.c")
        .include(dir.join("include"))
        .compile("streamgg_ffmpeg_shim");

    let lib = dir.join("lib");
    if os == "windows" {
        // Windows has no rpath. Every program delay-loads the DLLs, so nothing is loaded until
        // FFmpeg is first used, and `find_libraries` in `src/lib.rs` loads them from this folder
        // (a development build) or from next to the program (a packaged one). `delayimp` is the
        // loader that makes that work.
        let bin = dir.join("bin");
        let out = PathBuf::from(env::var_os("OUT_DIR").expect("set by cargo"));
        let dlls = LIBRARIES.map(|library| {
            let dll = dll(&bin, library);
            import_library(&lib, &dll, &out.join(format!("{library}.lib")));
            dll
        });
        println!("cargo:rustc-link-search=native={}", out.display());
        println!(
            "cargo:rustc-env=STREAMGG_FFMPEG_AVFORMAT={}",
            bin.join(&dlls[0]).display()
        );
        // avformat brings avcodec and avutil; swresample and swscale are loaded by name.
        println!("cargo:rustc-env=STREAMGG_FFMPEG_DLLS={}", dlls.join(";"));
        println!("cargo:rustc-link-lib=delayimp");
        // A program that never calls FFmpeg (most tests) has nothing to delay-load: LNK4199.
        println!("cargo:rustc-link-arg=/IGNORE:4199");
        for dll in &dlls {
            // This crate's own tests. A dependent's build script does the same for its programs
            // with the list below.
            println!("cargo:rustc-link-arg=/DELAYLOAD:{dll}");
        }
        println!("cargo:delayload={}", dlls.join(";"));
    } else {
        println!("cargo:rustc-link-search=native={}", lib.display());
        // This crate's own tests. A dependent's build script does the same for its programs
        // with this value.
        println!("cargo:rustc-link-arg=-Wl,-rpath,{}", lib.display());
        println!("cargo:lib_dir={}", lib.display());
    }
    for library in LIBRARIES {
        println!("cargo:rustc-link-lib=dylib={library}");
    }
}

/// The file name of a library's DLL, which carries FFmpeg's ABI version: `avformat-63.dll`.
fn dll(bin: &Path, library: &str) -> String {
    let prefix = format!("{library}-");
    std::fs::read_dir(bin)
        .unwrap_or_else(|error| panic!("{}: {error}", bin.display()))
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .find(|name| name.starts_with(&prefix) && name.ends_with(".dll"))
        .unwrap_or_else(|| panic!("no {library} DLL in {}", bin.display()))
}

/// Makes the import library `output` for `dll` from its `.def` file in `lib`, with MSVC's
/// `lib.exe`. The import libraries that come with the FFmpeg build are made by the GNU tools,
/// and the MSVC linker cannot delay-load a DLL through one of those.
fn import_library(lib: &Path, dll: &str, output: &Path) {
    let def = lib.join(dll).with_extension("def");
    let target = env::var("TARGET").expect("set by cargo");
    let status = cc::windows_registry::find_tool(&target, "lib.exe")
        .expect("lib.exe of the MSVC build tools")
        .to_command()
        .arg("/nologo")
        .arg("/machine:x64")
        .arg(format!("/def:{}", def.display()))
        .arg(format!("/name:{dll}"))
        .arg(format!("/out:{}", output.display()))
        .status()
        .expect("lib.exe runs");
    assert!(
        status.success(),
        "lib.exe made no import library from {}",
        def.display()
    );
}
