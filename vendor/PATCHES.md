# Patched gpui crates

Two crates of the official gpui 0.3.0 of Zed Industries (Apache-2.0, `LICENSE-APACHE` in each
folder) are copied here and patched, and the workspace `Cargo.toml` points
`[patch.crates-io]` at them. Everything else of gpui comes from crates.io unchanged. Decided by the
product owner on 2026-12-11 (the gpui crates; then the `gpui-pre` 0.3.16 snapshot, moved to official
gpui 0.3.0 with gpui-component 1.0 on 2026-12-16); recorded in ADR 0014.

| Folder | Crate | Upstream |
|---|---|---|
| `gpui_renderer_d3d11/` | `gpui_renderer_d3d11` =0.3.0 | crates.io, Zed's Direct3D 11 renderer |
| `gpui_platform_windows/` | `gpui_platform_windows` =0.3.0 | crates.io, Zed's Windows platform |

Each folder is the crate as crates.io serves it (`~/.cargo/registry/src/*/<crate>-<version>`), without
its `Cargo.lock`, plus the patches below, each a unified diff applied with `patch -p1` in `vendor/`:
`native-views.patch` (native views) and then `frame-demand.patch` (frames on demand).

## Why

The Studio's preview is the engine's native surface, and GPUI must draw the selection box, the
guides, menus and dialogs over it. gpui 0.3.0 does that with `gpui::NativeView` on macOS only: it
puts the platform view beneath its own content and cuts the element's box out of what it draws. On
Windows `NativeView::new` fails, and gpui renders into the app window's one non-topmost
DirectComposition target, which is the target the engine needs for its preview (a window has one
target of each kind), so the engine's preview could not even be attached
(`DCOMPOSITION_ERROR_WINDOW_ALREADY_COMPOSED`).

With the patch, on Windows: gpui draws into the window's **topmost** target and accepts native
views; where a native view's element is painted, the D3D11 renderer writes transparent pixels, so
what is beneath gpui's visual shows there. Beneath it are the window's child windows and its
non-topmost target, where the engine shows each preview at the place of the preview's child window
(`crates/streamgg-app/src/preview/win32.rs`). The app places that child window itself; gpui does not
move it on Windows.

## The changes

`gpui_renderer_d3d11`:

- `src/directx_renderer.rs`
  - `DirectComposition::new`: `CreateTargetForHwnd(hwnd, true)` instead of `false` (topmost), with a
    `// SAFETY:` comment.
  - `NativeViewHole` (`#[repr(C)]`: the view's bounds and content mask) and a `native_views:
    PipelineState<NativeViewHole>` in `DirectXRenderPipelines`, made with
    `create_opaque_blend_state` (no blending) and `ShaderModule::NativeView`.
  - `upload_scene_buffers`: uploads one `NativeViewHole` per `scene.native_views`.
  - The batch loop: `PrimitiveBatch::NativeViews(range)` calls the new `draw_native_views`
    (upstream: `Ok(())`, "native views are only composited on macOS"). It draws like every
    non-quad batch, at the depth of the quads painted before it, so opaque quads painted after the
    view still cover it.
  - `shader_resources`: `ShaderModule::NativeView` and its two compiled shaders.
- `src/shaders.hlsl`: `native_view_vertex` (the box clipped to the content mask, as underlines do)
  and `native_view_fragment` (returns `float4(0, 0, 0, 0)`).
- `build.rs`: `"native_view"` added to `SHADER_MODULES` (9 modules).

`gpui_platform_windows`:

- `src/window.rs`: `WindowsWindow` implements `PlatformWindow::attach_native_view` and returns
  `Some(Box::new(()))` (upstream: the trait's default `None`). Nothing is done with the view.

The only `unsafe` this patch adds or touches is the `CreateTargetForHwnd` call (commented) and the
`unsafe fn attach_native_view` signature, which is the trait's.

## Frames on demand (`frame-demand.patch`, `gpui_platform_windows` only)

**Why:** two costs of upstream's vsync thread on Windows. It invalidates every window on every vsync (`RedrawWindow` in
`begin_vsync_thread`), so the UI thread handles one `WM_PAINT` per display refresh, 180 a second on a
180 Hz display, even when gpui has nothing to draw (it then only checks and returns). Measured on
the Windows test desktop while recording: the UI thread spent 2.7–3.5% of one core on it, and
drew 2 frames a second. gpui core already tells demand-driven platforms when a
window wants a frame (`PlatformWindow::frame_waker`, `schedule_frame`); the Windows backend did not
implement them.

- `src/window.rs`: `WindowsWindowState::frame_wanted: Arc<AtomicBool>` (starts `true`);
  `WindowsWindow` implements `frame_waker` (returns a closure that sets it) and `schedule_frame`
  (sets it).
- `src/platform.rs`: `TrackedWindow` holds the same flag. The vsync thread invalidates a window
  only when it takes the flag (`swap(false)`), when its presentability changes (it also sets the
  flag), or once every `INVALIDATE_ALL_INTERVAL` (100 ms) for every window, so a demand that did
  not reach the flag still gets a frame within 100 ms.
- `src/events.rs`: `draw_window` sets the flag when it defers a re-entrant draw (upstream relied on
  the next vsync invalidating everything), and while Direct Manipulation runs a gesture or its
  inertia, which advance only in `update`, once a frame; `handle_dm_pointer_hit_test` sets it
  when a touchpad gesture starts.
- `src/direct_manipulation.rs`: `DirectManipulationHandler::is_active` (the viewport's status is
  `RUNNING` or `INERTIA`), with the one added `unsafe` call (`GetStatus`), commented.
- `src/platform.rs` and `src/vsync.rs`: the vsync thread calls `DwmFlush` (`wait_for_vsync`) only
  when a window wants a frame, and otherwise sleeps one refresh interval (`VSyncProvider::idle`).
  Upstream calls `DwmFlush` on every refresh while any window is open, and DWM composes a frame
  for each call: with the StreamGG window open and idle, DWM used ~100% of one core (no window:
  0%); with this change ~7%.

Every patched line carries a "StreamGG patch" comment.

## Re-applying them on a gpui bump

1. Move the exact pins in `crates/streamgg-app/Cargo.toml` (`gpui`, `gpui_platform`,
   `gpui-component`; gpui-component's release names the gpui it needs) and let Cargo fetch the new
   release once (`cargo fetch`).
2. First check whether upstream gpui composites native views on Windows now (`NativeView` docs in
   `gpui/src/window/native_view.rs`, `attach_native_view` in `gpui_platform_windows/src/window.rs`,
   `PrimitiveBatch::NativeViews` in `gpui_renderer_d3d11/src/directx_renderer.rs`). If it does,
   delete those two folders and their `[patch.crates-io]` lines: that is the exit condition. If
   upstream's Windows backend implements `frame_waker` itself, drop `frame-demand.patch`.
3. Otherwise copy each crate of the new version over its folder (keep `PATCHES.md` and the patch
   files), delete its `Cargo.lock`, and run in `vendor/`: `patch -p1 < native-views.patch` and then
   `patch -p1 < frame-demand.patch`. A hunk that fails means
   upstream moved code; port the change by hand following the lists above, then regenerate the
   patch files from the pristine and the patched copies (the gpui crates' `window.rs` is in both
   gpui patches: diff pristine against native views only, then that against both).
4. Change the versions in the `[patch.crates-io]` comment if needed, build on Windows (the shaders
   are compiled with `fxc.exe` there), and check the preview on Windows: the engine's picture
   inside the box, a GPUI element drawn over it, and a dialog over the preview.

## Known limits

- `GPUI_DISABLE_DIRECT_COMPOSITION=1` (gpui's fallback for remote sessions) renders into an HWND
  swap chain without DirectComposition. Nothing cuts the box out then, and the preview is not
  visible. Not supported for the Studio.
- The engine's swap chain is not clipped to the element's content mask; gpui covers what is outside
  the box, which hides it.
