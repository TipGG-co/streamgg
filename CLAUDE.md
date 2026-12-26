# CLAUDE.md

Guidance for AI agents (and people) working in this repository. Keep this file lean: it loads into
every session. `ARCHITECTURE.md` explains the design; the patterns the app's code follows are in
`crates/streamgg-app/README.md`. Read that one before changing the app.

This is **StreamGG Desktop**: a native live-streaming studio in Rust. The UI is GPUI in one process,
the media engine is our own on the OS media APIs, and TipGG supplies accounts, tips, widgets and
overlays. Windows first (10 22H2+ / 11, x64), macOS second (13+). **Being light to run is a product
requirement**, not a nice-to-have.

## Commands

| Task | Command | Notes |
|---|---|---|
| Fetch FFmpeg | `scripts/fetch-ffmpeg.sh` | Once, before the first build. On Windows from Git Bash. |
| Run the app | `cargo run -p streamgg-app` | On macOS, `HOME=<temp dir>` keeps your own settings and scenes out of it. |
| Format | `cargo fmt --all` | CI runs it with `--check`. |
| Fast check | `cargo clippy -p <crate> --all-targets -- -D warnings` | Use this to check a change before running tests. |
| App tests | `cargo test -p streamgg-app` | Draws the real views; no window opens. |
| One engine test | `cargo test -p streamgg-engine --test native_record` | See Testing. |
| Engine tests as CI | `CI=1 scripts/test-engine.sh` | macOS, about 5 minutes. Retries a test that a stall of the machine failed. |
| Everything | `cargo test --workspace` | Slow. |
| Licences | `cargo deny check bans licenses sources` | Run it after any dependency change. |

## Architecture in one screen

- **`streamgg-engine`** owns capture, compositing, encoding, audio and outputs, and is the **source of
  truth** for scenes, sources, outputs and audio.
- **`streamgg-app`** calls the engine through `EngineService`. The engine answers with change sets,
  which update the mirrors in `src/state/`; views observe those. Never write to a mirror.
- **`streamgg-ffmpeg`** is the only crate that calls FFmpeg: muxing, RTMP(S) and reading media files.
- **Previews** are native surfaces the engine draws beneath GPUI's content.
- **Services** (`src/services/`) hold everything else: settings (SQLite), keychain, TipGG, platforms,
  live chat, decks, updater.

## Hard rules

1. **Video frames never go through the UI renderer.** No frame or thumbnail streams in the UI. Meters
   are painted once per panel from a batched frame (about 30 Hz), never one element per sample.
2. **Pay only for what is used.** Browser sources, VST hosts, the vertical canvas and capture plugins
   load on first use and unload afterwards, never at start-up.
3. **One UI process, no WebView for app UI.** The only WebViews are the engine's off-screen pages, one
   per running browser source. Only Settings, the Mixer and the detached Chat and Tips panels get
   windows of their own. A VST3 plugin's window is the plugin's, in its host process.
4. **One engine.** No second capture, compositing or encoding path, and no OS media API calls outside
   `streamgg-engine`. Prefer hardware encoders; the OS software encoder is the fallback.
5. **Secrets live in the OS keychain only:** TipGG tokens, overlay tokens and stream keys never reach
   SQLite, JSON, logs or crash reports.
6. **Untrusted text is plain text.** Nothing from TipGG, a chat or a browser source is parsed as markup.
7. **Sign-in happens in the system browser,** never in an embedded page. StreamGG only receives
   confirmed tips; it never creates one or decides whether one succeeded.
8. **No GPL.** Do not add libobs, x264 or any GPL dependency, and do not copy or port OBS code.
   FFmpeg stays an LGPL build, dynamically linked.
9. **`unsafe` only at the platform edge,** each block with a `// SAFETY:` comment: `streamgg-ffmpeg`,
   the engine's `media/win*`, `media/mac*` and `media/plugin/*`, and in the app `preview/{appkit,win32}.rs` and
   `platform/{media_access,keyboard,motion,termination}.rs`.
10. **`vendor/` is patched upstream code.** Change it only as `vendor/PATCHES.md` describes.
11. **Plugin code runs in a host process only** (`media/plugin.rs`), never in the app, and only from the
    user's plugin folders: a scene collection can come from someone else.
12. Never disable code signing, notarisation or update-signature checks. Telemetry is opt-in.
13. **Ask before adding a dependency.**

## Conventions

- English for code, comments, docs and commit messages.
- Commit messages and pull request titles follow Conventional Commits: `fix(engine): …`. `CONTRIBUTING.md` lists
  the types.
- UI copy comes from the catalogues in `crates/streamgg-app/i18n/` through `i18n::t`, never hard-coded.
  A new key goes into every locale; a test checks that.
- Library errors use `thiserror`; each service has its own typed error.
- UI: gpui-component controls first, colours from `theme.rs`, radius 0, controls 44 px tall, fully
  keyboard operable. Status is never shown by colour alone. `live` red means on air and nothing else.
- Every screen handles its loading, empty, error, disabled, offline and signed-out states.
- Scene collections are JSON in the OBS-compatible format; settings changes need a migration.
- "ADR 00NN" in a comment names an internal decision record that is not in this repository.

## Testing

- App behaviour: `#[gpui::test]` next to the code, against the real engine and an in-memory settings
  store. A feature is not done until one uses it.
- Engine: `crates/streamgg-engine/tests/native_*` start the real engine; on Windows they need a
  signed-in desktop session. `native_devices` opens a real camera and microphone, only with
  `STREAMGG_TEST_DEVICES=1`. `CONTRIBUTING.md` lists the other variables.

## Where things live

| Path | What |
|---|---|
| `crates/streamgg-app/src/app/` | Start-up, router, windows, header, nav rail, status bar |
| `crates/streamgg-app/src/screens/` | One folder per screen |
| `crates/streamgg-app/src/state/` | Mirrors of the engine's state |
| `crates/streamgg-app/src/services/` | Settings, keychain, TipGG, platforms, chat, decks, updater |
| `crates/streamgg-app/src/preview/` | The native preview in a GPUI window |
| `crates/streamgg-engine/src/media/` | The native engine: capture, compositing, encoders, outputs |
| `crates/streamgg-engine/src/media/plugin.rs` | VST3 plugins: their host processes and the mixer's side |
| `crates/streamgg-ffmpeg/src/shim.c` | The only code that sees FFmpeg's structs |
| `integrations/streamdeck/` | Stream Deck plugin (its own npm package) |
| `packaging/` | Icons, installers and signing |
