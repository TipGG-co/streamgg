# streamgg-app

The StreamGG desktop app on GPUI and gpui-component (ADR 0014). This file gives the patterns the code follows and lists what works differently from what one might expect. The rules in the root `CLAUDE.md` apply in full.

## Build, run, test

```sh
cargo build -p streamgg-app
cargo clippy -p streamgg-app --all-targets -- -D warnings
cargo test -p streamgg-app
cargo run -p streamgg-app        # the app, binary `streamgg`
```

- FFmpeg (for the engine): `third_party/ffmpeg` (a symlink to another worktree's copy works), or `FFMPEG_DIR=<…>/third_party/ffmpeg/dist/macos-arm64`.
- To run the app without touching your own scene collections and settings, start it with `HOME=<temp dir>` on macOS. The app's data folders are `co.streamgg.desktop` under the system's app data folders, the same as earlier releases, so an install over 0.2.1 or earlier keeps its settings, collections and keychain items.
- macOS: gpui's Metal shaders are compiled at start-up (`runtime_shaders` in `Cargo.toml`), because compiling them at build time needs Xcode's Metal Toolchain.
- Windows: `cargo clippy -p streamgg-app` also lints the engine. On `main` the engine has one Windows-only dead-code warning (`fill` in `media/bitstream.rs`), so lint the app with `--no-deps` there until that is fixed.
- Pinned dependencies: `gpui` is Zed's official `gpui` =0.3.0, the platform crate `gpui_platform` =0.3.0, and `gpui-component` =1.1.0 (`longbridge/gpui-kit`). Use Context7 `/websites/rs_gpui` for the API, but the source in `~/.cargo/registry` is the truth. Do not add any other Zed crate (many are GPL), and ask before adding any other dependency.

## Where things are

| Part | Where (`src/`) |
|---|---|
| Start-up and quit | `lib.rs` `run()`: app, engine, media backend, main window, quit hooks (also run on SIGTERM, SIGINT and console Ctrl+C: `platform/termination.rs`) |
| Windows and navigation | `app/shell.rs` (root view of every window), `app/router.rs` (`navigate`), `app/route.rs` (`Route`, `Chrome`, `ChildWindow`); `bench_motion` (`STREAMGG_BENCH_WINDOWS`) in `app/bench.rs` |
| Screens | `screens/<x>/mod.rs`: `Page` (one variant per route, with `path()` and `chrome()`); the screen's view and its sub-views beside it |
| Nav rail, header, status bar, notices | `app/nav_rail.rs`, `app/header.rs` (`HeaderSlots`; a screen fills the slots), `app/status_bar.rs`, `app/notices.rs` |
| Components and icons | `components/`; icons in `assets/icons/<name>.svg` + `assets.rs` (`svg().path("icons/<name>.svg")`), platform logos in `assets/platforms` |
| Engine mirrors | `state/`: one gpui entity per engine domain (`SceneMirror`, `OutputMirror`) |
| UI copy | `i18n.rs` (`t`, `t_args`); the catalogues in `i18n/{en,id,ms,fil,vi,th,pt-BR,es,ja,ko,zh-Hans,zh-Hant}` of this crate |
| Theme | `theme.rs` (`Palette`, mapped onto gpui-component's theme) |
| Reduced motion | `platform/motion.rs`: the OS setting on gpui's `App::reduce_motion`, which gpui's and gpui-component's animations read; the Mixer's meters then paint 4 times a second |
| Services | `services/<x>.rs`; a view calls `EngineService::global(cx).with(…)` for one engine operation, anything more (validation, keychain, several steps) is in a service with its error handling. Engine operations return `streamgg_engine::Error`; each service keeps its own typed error (`thiserror`) |
| Platform glue | `platform/`: app menu, media access, single instance, global hotkeys, folders |
| Native preview | `preview/` |
| Update signing | `src/bin/sign-update.rs` + `release_signing.rs` (feature `signer`) |
| Icons, Info.plist, DMG background | `packaging/` |

## The state pattern

The engine stays the source of truth. `services::engine::start` opens it and forwards every change set to the UI thread over a channel. There, `state::apply` hands the set to each mirror, then `services::engine_changed` calls the services that follow the engine (hotkeys, decks, live chat, TipGG widgets).

- A mirror is a plain struct in `state/<domain>.rs` with `new(&Snapshot)` and `apply(&ChangeSet) -> bool`. `apply` skips sets at or below its revision and returns true when the set touched it; only then does the entity notify.
- Reading: `EngineState::global(cx).scenes.read(cx)`. A view that shows mirror data observes the entity (`cx.observe(&entity, |_, _, cx| cx.notify())`) or is rendered by a view that does.
- Writing: never into a mirror. Call the engine: `EngineService::global(cx).with(|engine| engine.create_scene(name))`. The change comes back through the mirror. Show the `Err` to the user and do not change the UI yourself.
- A new domain (meters, stats, TipGG account…) is a new entity. Engine data goes in `state/`; service data is a gpui entity or global owned by its service. Data that changes about 30 times a second (meters) is painted once per panel and never stored per sample.

## Add a view

A screen's page is a `Page` variant. A screen's view reads its page from the router on every render (`Router::route_in(window, cx)`), so moving between pages of one screen keeps its view and its state; the Studio's docks stay mounted that way.

1. In `screens/<x>/mod.rs`, replace the placeholder in `render` with the screen. Split sub-views into files in the same folder (`screens/<x>/library.rs`…), each a `Render` view (stateful) or a `RenderOnce` element (stateless).
2. To put controls in the header, set the slots once when the view is built: `header.update(cx, |slots, cx| { slots.after = Some(controls.into()); cx.notify() })`. The shell clears them when another screen is shown.
3. To navigate, call `app::navigate(Route::Clips(clips::Page::Editor), cx)`. The router picks the window: Settings, the Mixer and detached Chat and Tips open in windows of their own (`Chrome::Window`), everything else shows in the main window.
4. Use gpui-component's controls (`Button`, inputs, lists, dialogs) before writing one. Every control is 44 px tall, radius 0, and keyboard operable; give icon-only buttons a tooltip and an accessibility label.
5. Untrusted text (chat, tips, names from TipGG) goes into elements as plain strings, never parsed as markup.

## Add a gpui test

Test a view in the module that defines it. Look elements up with `debug_selector`, which is recorded in debug builds of tests:

```rust
#[cfg(test)]
mod tests {
    use gpui::{Modifiers, TestAppContext};

    #[gpui::test]
    fn adds_a_scene(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!("streamgg-app-scenes-{}", std::process::id()));
        cx.update(|cx| {
            crate::app::init(cx);
            crate::i18n::init(crate::i18n::Locale::En, cx);
            crate::services::engine::start(dir.clone(), cx).unwrap();
        });
        let (_shell, cx) = cx.add_window_view(crate::app::Shell::new);
        let add = cx.debug_bounds("add-scene").unwrap(); // `.debug_selector(|| "add-scene".into())` on the button
        cx.simulate_click(add.center(), Modifiers::none());
        cx.run_until_parked(); // let the change set reach the mirror
        // assert on EngineState::global(cx).scenes or on what is drawn
        let _ = std::fs::remove_dir_all(dir);
    }
}
```

`app::tests::opens_the_main_window_and_switches_screens` is the worked example.

## The native preview

In `preview/`. The picture is the engine's native surface and never goes through gpui (CLAUDE.md, Hard rules); gpui draws above it.

```rust
use crate::preview::native_preview;
use streamgg_engine::PreviewKind;

div().relative().w(canvas_width).h(canvas_height) // the box that stands for the whole canvas
    .child(native_preview(PreviewKind::Horizontal).fallback(hatch)) // fills the box
    .child(selection_box.absolute().inset_0())    // painted after: drawn over the picture, gets the mouse
```

- The box is the canvas: lay it out with the canvas' shape; the engine fills it exactly. Place the selection box and guides in the same box by fractions of it.
- `PreviewKind::Source(id)` is the exception: it shows one source with its filters, fitted into a box of any shape on black, whether or not a scene shows it, and runs the source only while the element is drawn. The engine refuses a source without a picture (the fallback shows). The Studio's source dialogs (`screens/studio/source_dialog.rs`: properties, advanced filters) show it beside their settings; what they change reaches the engine at once, and Cancel puts it back with `Engine::restore_source`. In Properties the picture also has the item's shape (`Engine::show_shape`).
- While an item is cropped (`screens/studio/crop.rs`), `Engine::show_uncropped` has the preview of that canvas show all of its source. The outputs and the Program preview keep the crop the item has; never lift the item's own crop for an editing view, which viewers would see.
- Every frame the element turns its bounds (logical pixels, the window's scale) into the engine's `PreviewRect`, and `to_pixels` puts it on the device pixel grid. The engine hears of a new size only; moves cost nothing.
- The preview lives while its element is drawn in consecutive frames (`window.use_keyed_state`, one per kind and per source). A frame without it detaches the engine and takes the surface out of the window, so switching pages hides it. One element per kind at a time.
- `fallback` shows when there is no media backend or the engine refuses the preview (the Studio's hatch with `studio.preview.noBackend`).
- Mouse: the surface never takes it. Elements painted after the preview get it; elements behind it (its parents) do not, so put the canvas' handlers on an element painted after it.
- Hide from capture (Settings › General): `preview::set_hidden_from_capture(window, hidden)` keeps one window out of screen captures (`WDA_EXCLUDEFROMCAPTURE`, `NSWindowSharingNone`), its previews included; `preview::set_all_hidden_from_capture(hidden, cx)` does it for every open window. Call the latter when the setting changes and the former for each window as it opens. Checked on 2026-12-11 on macOS and Windows: a capture of the window gets nothing of it.
- `follow_window` (called by the media pump) pauses the previews while their window is hidden or minimised, and on macOS while it is not on screen at all; `STREAMGG_BENCH_PREVIEW=1` keeps them drawing behind a lock screen and reports their size and frames on stderr once a second.

How the picture sits beneath gpui, per OS:

- **macOS:** an empty `NSView` shown through `gpui::NativeView` (`preview/appkit.rs`). gpui puts it beneath its own view, places it over the element's box every frame (clipped to the content mask, in points), cuts the box out of its Metal layer and hides the view in a frame that does not draw it. The engine hosts its `CAMetalLayer` in the view.
- **Windows:** gpui 0.3.0 has no native views there, so two gpui crates are patched (`vendor/PATCHES.md`, ADR 0014): gpui draws into the window's topmost DirectComposition target and cuts the box of a `gpui::NativeView` out of its content. `preview/win32.rs` makes an empty, disabled child window, places it on the element's box in device pixels and hands it to gpui as the native view; the engine shows its flip-model swap chain in the window's non-topmost target at that child's place, which is beneath gpui's content and shows through the cut. Not supported: `GPUI_DISABLE_DIRECT_COMPOSITION`.

Checked on 2026-12-11: macOS 2x (two previews 1120 × 630 device pixels at 60 fps, a gpui box drawn over each, the preview paused while the window was minimised) and Windows at 96 dpi on the test desktop (two previews at 60 fps with a gpui box over each, a resize from 560 × 315 to 400 × 225 and back, one preview detached and re-attached, paused while minimised). Windows above 100 % scaling is not checked yet: it is the same scale-factor path as macOS 2x.

## UI copy

```rust
use crate::i18n::{t, t_args};
t(cx, "clips.common.noMatch.title")
t_args(cx, "common.header.tipggLiveTips", &[("count", &3)])
```

- Keys are `namespace.path`, the namespace being the catalogue's file name (`common`, `studio`, `goLive`, `scenes`, `mixer`, `settings`, `clips`, `overlays`, `tipControl`, `firstRun`, `tipgg`). The JSON is in `i18n/{en,id}` of this crate. A missing key is logged and shows as the key, and the test `has_the_same_keys_in_every_catalogue` fails.
- Supported message syntax: `{name}`, `{n, plural, =0 {…} one {…} other {…}}` with `#` (only English matches `one`; other languages write `=1`), and `{x, select, … other {…}}`. Rich-text tags (`<link>…</link>`) are dropped and their text kept; a screen that needs a link inside a message splits it itself. Numbers are printed without thousands separators.
- The locale is the system's (`Locale::system()`). Settings applies Settings › General › Language with `i18n::init(locale, cx)`.
- Never hard-code UI copy. Brand marks ("GG") are not copy.

## End-to-end coverage

The app's behaviour is covered by gpui tests, except where it needs the media backend, a device, the network or a restart, which gpui tests do not have:

- Covered: first run; every screen opens and the nav rail switches them, Settings in its own window, Escape closes it; scenes (add, rename, on air, reorder by buttons, keys and drag and drop, duplicate, delete, transition); sources (add, hide, lock, move with arrows and pointer, properties, a source that cannot run); studio mode; the vertical canvas; the mixer (mute, volume, monitoring, filters add/bypass/reorder/remove, plugins listed, added, failed and restarted); collections (create, switch, rename, delete, OBS import, a file that is not one); settings (switches, choices, hide from capture, plugin folders, hotkeys record/refuse/clear/reset, reset all, updates not configured); go live (no destination, add and remove a platform, custom server, countdown cancel); clips (editor rename, search, delete, a recording made into a clip); TipGG signed out on every screen; the preview rectangle; the unclean-exit notice; first run not shown again.
- Not covered by a gpui test: recording to a file and finding it under Recordings, a live stream with its recap, a server that is not there, the replay buffer saving a clip, display/camera/microphone captures (the engine's `native_record`, `native_outputs`, `native_devices` cover the engine side; the app side was checked by hand on macOS); an unknown link (routes are typed, there are none); the whole app in another language (the catalogue test checks both have every key); an update check that cannot reach its server; what is kept across a restart (settings, hotkeys, collection, stream key, recordings).

## Different from what one might expect

- The status bar and the header tick while the window is drawn; gpui does not draw a window macOS reports as covered or behind the lock screen, so their numbers stand still there (the engine keeps working).
- Light theme: the design defines dark only.
- Fonts are the Latin subsets of the design's typefaces; other scripts fall back to the system's fonts. The subsets hold every character of the `en` and `id` catalogues except `∞` (the Mixer's "−∞ dB"), which the system's font draws.
