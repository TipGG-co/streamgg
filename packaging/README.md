# Packaging

The GPUI app (`crates/streamgg-app`, binary `streamgg`) is packaged with
[cargo-packager](https://github.com/crabnebula-dev/cargo-packager) 0.11.8 (Apache-2.0 OR MIT), making the
same macOS `.app` and `.dmg`, Windows NSIS per-user installer and `streamgg://` scheme as earlier releases. The configuration is `[package.metadata.packager]` in
`crates/streamgg-app/Cargo.toml`.

```sh
cargo install cargo-packager --locked --version 0.11.8
cargo build --release -p streamgg-app
python3 scripts/third-party-notices.py   # licence notices into target/notices
cargo packager -p streamgg-app --release -f app,dmg --out-dir "$PWD/target/packages"   # macOS
cargo packager -p streamgg-app --release -f nsis --out-dir "$PWD/target/packages"      # Windows
```

A relative `--out-dir` is taken from `crates/streamgg-app`, hence `$PWD`. FFmpeg must be in `third_party/ffmpeg` (`scripts/fetch-ffmpeg.sh`): its dylibs go into
`Contents/Frameworks` (the app's rpath, `crates/streamgg-app/build.rs`), its DLLs next to `streamgg.exe`.

Licence notices: `scripts/third-party-notices.py` writes `target/notices/` (StreamGG's own
`LICENSE.md`; every crate linked for
this target with the licence files it ships, from `cargo metadata` and `cargo tree`; FFmpeg's LGPL
notice and licence files; the fonts' `OFL.txt`). The packager copies that folder to `licenses/`:
`StreamGG.app/Contents/Resources/licenses` on macOS, beside `streamgg.exe` on Windows. Packaging
fails when the folder is missing, so run the script first.

## macOS signing and notarisation

- The configuration signs ad-hoc (`signing-identity = "-"`). The release job puts the self-signed
  certificate's name there (`.github/workflows/release.yml`).
- cargo-packager always signs with the hardened runtime, which notarisation requires. `macos/entitlements.plist`
  keeps the camera, the microphone, VST3 plugins and FFmpeg's dylibs working under it; each entry says why.
- Notarisation runs when the packager finds Apple credentials in the environment: `APPLE_ID`, `APPLE_PASSWORD`
  and `APPLE_TEAM_ID`, or `APPLE_API_KEY`, `APPLE_API_ISSUER` and `APPLE_API_KEY_PATH`. The release job sets none
  yet: a Developer ID comes first. Then set `signing-identity` to it. Keep
  `com.apple.security.cs.disable-library-validation`: VST3 plugins do not load without it.

## Windows

The NSIS installer is per user (`installer-mode = "currentUser"`, `%LOCALAPPDATA%\StreamGG`). It keeps the install
folder, uninstall key (`…\Uninstall\StreamGG`), `/P /R /UPDATE` flags and publisher of earlier releases, so it
should install over a StreamGG 0.2.1 or earlier installed. Not verified on Windows yet: install 0.2.1, then this
installer, and check that one StreamGG is left. It is not
Authenticode-signed, as before.

## Update bundles

The updater (`crates/streamgg-app/src/services/updater.rs`) reads the same manifests and packages as earlier
releases: `StreamGG.app.tar.gz` on macOS and the NSIS `…-setup.exe` on Windows, each with a `.sig` minisign
signature whose trusted comment names the version (`version:X.Y.Z`). Installed apps refuse a package without it.
cargo-packager's own signer does not write it, so the release job signs with the app's `sign-update` tool
(`cargo run -p streamgg-app --features signer --bin sign-update -- <version> <package>`, key in
`STREAMGG_SIGNING_KEY` and `STREAMGG_SIGNING_KEY_PASSWORD`: the 0.1 minisign key file, unchanged),
which writes `timestamp:…\tfile:…\tversion:…`. A test signs a package with it and
checks it with the updater's own verification.
