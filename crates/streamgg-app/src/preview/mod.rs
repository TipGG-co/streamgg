//! The native preview: the engine draws a canvas into a native surface in the window, and no frame
//! goes through GPUI (CLAUDE.md, Hard rules).
//!
//! A view puts [`native_preview`] where the canvas goes. Its box stands for the whole canvas: the
//! engine draws the canvas over exactly that box, so what the view lays out in the same box by
//! fractions (the selection box, the safe-area guides) lands on the picture. Every frame the
//! element turns its bounds (logical pixels and the window's scale) into a [`PreviewRect`], and
//! [`PreviewRect::to_pixels`] puts it on the device pixel grid, the one definition of where the
//! picture goes. The engine is told only when the size changes. Nothing here fits or letterboxes:
//! the view's layout already did.
//!
//! The surface sits beneath GPUI's content, so what a view paints after the preview, in front of
//! it, is drawn over the picture (see the crate's `README.md`, "The native preview"):
//! - macOS: an `NSView` that gpui composites beneath its layer as a [`gpui::NativeView`]
//!   (`appkit.rs`). The engine hosts a `CAMetalLayer` in it.
//! - Windows: a child window that only says where the picture goes (`win32.rs`). The engine shows
//!   its flip-model swap chain there, in the app window's non-topmost DirectComposition target;
//!   gpui, patched to draw in the topmost one (`vendor/PATCHES.md`), cuts the box out of its
//!   content as for any [`gpui::NativeView`].
//!
//! The preview lives while its element is drawn in consecutive frames: a frame without it detaches
//! the engine and takes the surface out of the window. The surface takes no mouse input; elements
//! painted after the preview get it, and nothing behind the preview does.

use gpui::{AnyElement, App, IntoElement, RenderOnce, Window};
#[cfg(not(media))]
use gpui::{ParentElement, Styled, div};
use streamgg_engine::PreviewKind;

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod appkit;
#[cfg(windows)]
#[allow(unsafe_code)]
mod win32;

/// The preview `kind`, filling its parent's box. With `fallback`, what shows instead when the
/// engine cannot draw it: no media backend, or no surface for it in this window.
pub fn native_preview(kind: PreviewKind) -> NativePreview {
    NativePreview {
        kind,
        fallback: None,
    }
}

/// The element of [`native_preview`]. At most one of each kind is drawn at a time: the engine
/// has one preview of each kind, and a second element of that kind takes it over.
#[derive(IntoElement)]
pub struct NativePreview {
    kind: PreviewKind,
    fallback: Option<AnyElement>,
}

impl NativePreview {
    /// What shows when the engine cannot draw the preview (the Studio's hatch).
    pub fn fallback(mut self, fallback: impl IntoElement) -> Self {
        self.fallback = Some(fallback.into_any_element());
        self
    }
}

impl RenderOnce for NativePreview {
    #[cfg(media)]
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        native::render(self, window, cx)
    }

    #[cfg(not(media))]
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        div().size_full().children(self.fallback)
    }
}

#[cfg(media)]
pub use native::follow_window;

#[cfg(target_os = "macos")]
use appkit as platform;
#[cfg(windows)]
use win32 as platform;

/// Keeps `window` out of screen captures, or lets them see it again (Settings › General, off by
/// default): a display capture then shows the desktop without StreamGG on it, and the window's
/// previews go with it. Windows leaves the window out (`WDA_EXCLUDEFROMCAPTURE`), macOS stops
/// sharing it (`NSWindowSharingNone`).
pub fn set_hidden_from_capture(window: &Window, hidden: bool) {
    #[cfg(any(target_os = "macos", windows))]
    platform::set_hidden_from_capture(window, hidden);
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = (window, hidden);
}

/// Moves `window` to the point it is given, in logical pixels as the OS counts them: its
/// bottom-left corner from the bottom left of the main screen on macOS, its top-left corner from
/// the top left on Windows. The OS tells gpui of the move at once, so call it while gpui holds no
/// borrow of the app (from an async task, not inside an update). gpui moves windows only for the
/// user; the motion benchmark moves one itself (`app::bench_motion`).
pub fn window_mover(window: &Window) -> impl Fn(gpui::Point<gpui::Pixels>) + use<> {
    #[cfg(any(target_os = "macos", windows))]
    return platform::window_mover(window);
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = window;
        |_| {}
    }
}

/// Whether anyone can see `window`: open, not minimised and, on macOS, not wholly hidden (another
/// Space, behind other windows, a locked screen). The rule the previews pause by; the meters
/// follow it too.
pub fn window_seen(window: &Window) -> bool {
    #[cfg(any(target_os = "macos", windows))]
    return platform::window_seen(window);
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = window;
        true
    }
}

/// [`set_hidden_from_capture`] for every open window of the app: call it when the setting
/// changes, and pass each window opened later to `set_hidden_from_capture` as it opens.
pub fn set_all_hidden_from_capture(hidden: bool, cx: &mut App) {
    for handle in cx.windows() {
        let _ = handle.update(cx, |_, window, _| set_hidden_from_capture(window, hidden));
    }
}

/// Whether Settings › General keeps the app's windows out of screen captures. Off when the
/// settings cannot be read.
pub fn hide_from_capture(cx: &App) -> bool {
    crate::services::AppHandle::try_global(cx)
        .and_then(|app| app.try_state::<crate::services::db::Store>())
        .and_then(|store| store.settings().ok())
        .is_some_and(|settings| settings.general.hide_from_capture)
}

/// Applies Settings › General › hide from capture to every open window whenever it is saved.
/// Each window applies [`hide_from_capture`] itself as it opens (`app::router`).
pub fn follow_capture_setting(cx: &mut App) {
    use crate::services::settings::{SectionSettings, SettingsChanged};
    let Some(events) = crate::services::AppHandle::try_global(cx).map(|app| app.events().clone())
    else {
        return;
    };
    cx.subscribe(&events, |_, event: &SettingsChanged, cx| {
        if let SectionSettings::General(general) = &event.0 {
            set_all_hidden_from_capture(general.hide_from_capture, cx);
        }
    })
    .detach();
}

#[cfg(all(test, media))]
thread_local! {
    /// The previews that live now, for tests: without a media backend the engine has none, but
    /// each is made and dropped as with one.
    static SHOWN: std::cell::RefCell<Vec<PreviewKind>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Whether the preview `kind` lives in this thread's windows.
#[cfg(all(test, media))]
pub fn is_shown(kind: PreviewKind) -> bool {
    SHOWN.with_borrow(|shown| shown.contains(&kind))
}

#[cfg(media)]
mod native {
    use std::cell::RefCell;
    use std::rc::{Rc, Weak};
    use std::time::{Duration, Instant};

    use gpui::{
        App, Bounds, ElementId, InteractiveElement, IntoElement, ParentElement, Pixels, Styled,
        Window, canvas, div,
    };
    use streamgg_engine::{Engine, PixelRect, PreviewKind, PreviewRect};

    use super::NativePreview;
    #[cfg(target_os = "macos")]
    use super::appkit as platform;
    #[cfg(windows)]
    use super::win32 as platform;
    use crate::services::engine::EngineService;

    thread_local! {
        /// The windows that show a preview, for [`follow_window`]. UI thread only.
        static HOSTS: RefCell<Vec<Weak<platform::Host>>> = RefCell::default();
    }

    /// A preview that its element shows: the surface, and the size in device pixels the engine
    /// draws it at once attached.
    struct Shown {
        kind: PreviewKind,
        engine: Option<EngineService>,
        surface: Option<platform::Surface>,
        /// Kept for [`follow_window`] while this preview lives.
        _host: Option<Rc<platform::Host>>,
        size: Option<(u32, u32)>,
        /// The engine could not draw the preview; the element shows its fallback until it goes.
        failed: bool,
    }

    impl Shown {
        fn new(kind: PreviewKind, window: &mut Window, cx: &mut App) -> Self {
            // Without a media backend nothing is put in the window: the fallback shows.
            let engine = cx
                .try_global::<EngineService>()
                .filter(|engine| {
                    engine
                        .with(|engine| Ok(engine.media_running()))
                        .unwrap_or(false)
                })
                .cloned();
            let surface = engine
                .as_ref()
                .and_then(|_| platform::Surface::new(window, cx));
            if engine.is_some() && surface.is_none() {
                log::warn!("the window has no place for the {kind:?} preview");
            }
            #[cfg(test)]
            super::SHOWN.with_borrow_mut(|shown| shown.push(kind));
            let host = surface.as_ref().map(|surface| Rc::new(surface.host()));
            if let Some(host) = &host {
                HOSTS.with_borrow_mut(|hosts| hosts.push(Rc::downgrade(host)));
            }
            Self {
                kind,
                failed: surface.is_none(),
                engine,
                surface,
                _host: host,
                size: None,
            }
        }

        /// Shows the preview at `rect`, or moves it there; an empty rectangle detaches it. Returns
        /// whether the engine refused it just now.
        fn place(&mut self, rect: PreviewRect) -> bool {
            let (Some(engine), Some(surface)) = (&self.engine, &self.surface) else {
                return false;
            };
            if self.failed {
                return false;
            }
            let pixels = rect.to_pixels();
            if let Some(pixels) = pixels {
                // Placed before the engine attaches, which reads where the surface is on Windows.
                surface.place(pixels);
            }
            let kind = self.kind;
            match step(self.size, pixels) {
                Step::Attach(size) => {
                    let attached =
                        engine.with(|engine| engine.attach_preview(kind, surface.native(), size));
                    if let Err(error) = attached {
                        log::warn!("the {kind:?} preview cannot be shown: {error}");
                        self.failed = true;
                        return true;
                    }
                    self.size = Some(size);
                }
                Step::Resize(size) => {
                    self.size = Some(size);
                    let _ = engine.with(|engine| {
                        engine.resize_preview(kind, size);
                        Ok(())
                    });
                }
                Step::Detach => self.detach(),
                Step::Keep => {}
            }
            false
        }

        /// Stops the engine drawing into the surface. The surface may go after this.
        fn detach(&mut self) {
            if let (Some(engine), Some(_)) = (&self.engine, self.size.take()) {
                let _ = engine.with(|engine| {
                    engine.detach_preview(self.kind);
                    Ok(())
                });
            }
        }
    }

    impl Drop for Shown {
        fn drop(&mut self) {
            // The engine lets go of the surface first; the surface leaves the window after.
            self.detach();
            #[cfg(test)]
            super::SHOWN.with_borrow_mut(|shown| {
                let at = shown.iter().position(|kind| *kind == self.kind);
                shown.remove(at.expect("it was put there when it was made"));
            });
        }
    }

    /// What the engine hears when a preview it draws at `drawn` (`None`: not attached) has the
    /// box `pixels` on the device pixel grid (`None`: an empty box). A box that only moves is
    /// nothing to the engine: the surface moves, the picture's size stays.
    #[derive(Debug, PartialEq)]
    pub(super) enum Step {
        Attach((u32, u32)),
        Resize((u32, u32)),
        Detach,
        Keep,
    }

    pub(super) fn step(drawn: Option<(u32, u32)>, pixels: Option<PixelRect>) -> Step {
        match (drawn, pixels.map(|pixels| (pixels.width, pixels.height))) {
            (None, Some(size)) => Step::Attach(size),
            (Some(known), Some(size)) if known != size => Step::Resize(size),
            (Some(_), None) => Step::Detach,
            _ => Step::Keep,
        }
    }

    /// The key of a preview's state in the window: one per kind, and one per source.
    fn key(kind: PreviewKind) -> ElementId {
        ElementId::from(match kind {
            PreviewKind::Program => "native-preview-program",
            PreviewKind::Horizontal => "native-preview-horizontal",
            PreviewKind::Vertical => "native-preview-vertical",
            PreviewKind::Source(id) => return ("native-preview-source", id.0).into(),
        })
    }

    pub(super) fn render(
        preview: NativePreview,
        window: &mut Window,
        cx: &mut App,
    ) -> impl IntoElement {
        let NativePreview { kind, fallback } = preview;
        let shown =
            window.use_keyed_state(key(kind), cx, |window, cx| Shown::new(kind, window, cx));
        if shown.read(cx).failed {
            return div().size_full().children(fallback);
        }
        let surface = shown
            .read(cx)
            .surface
            .as_ref()
            .map(platform::Surface::element);
        let report = shown.clone();
        div()
            .size_full()
            .relative()
            .children(surface)
            .child(
                canvas(
                    move |bounds: Bounds<Pixels>, window, cx| {
                        let rect = PreviewRect {
                            x: bounds.origin.x.into(),
                            y: bounds.origin.y.into(),
                            width: bounds.size.width.into(),
                            height: bounds.size.height.into(),
                            scale: window.scale_factor().into(),
                        };
                        if report.update(cx, |shown, _| shown.place(rect)) {
                            // The fallback replaces the surface from the next frame on.
                            window.refresh();
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
            // The surface never takes the mouse: what the view paints after the preview does.
            .child(div().absolute().top_0().left_0().size_full().occlude())
    }

    /// Stops drawing the previews while nobody can see their window and starts them again: a
    /// preview costs a render pass per frame whether or not it is looked at. Called on every beat
    /// of the media pump, on the UI thread.
    ///
    /// Nobody sees a window that is minimised or hidden, and none that the OS reports as not on
    /// screen at all (macOS): wholly behind other windows (a game in front), on another Space, or
    /// behind the lock screen. `STREAMGG_BENCH_PREVIEW` keeps the previews drawing in that last
    /// group, so they can be measured on a machine whose screen is locked.
    pub fn follow_window(engine: &mut Engine, _cx: &App) {
        let seen = HOSTS.with_borrow_mut(|hosts| {
            hosts.retain(|host| host.strong_count() > 0);
            // Without a preview there is nothing to pause, and a new one starts drawing at once.
            hosts.is_empty()
                || hosts
                    .iter()
                    .filter_map(Weak::upgrade)
                    .any(|host| host.seen(bench()))
        });
        engine.pause_previews(!seen);
        report(engine);
    }

    /// Whether `STREAMGG_BENCH_PREVIEW` is set. Local only, off by default.
    fn bench() -> bool {
        thread_local! {
            static ON: bool = std::env::var_os("STREAMGG_BENCH_PREVIEW").is_some();
        }
        ON.with(|on| *on)
    }

    /// With `STREAMGG_BENCH_PREVIEW` set, reports once a second on stderr what the engine drew for
    /// each preview: its size in device pixels and the frames of that second. For the benchmark,
    /// and for checking a preview where nobody can look at the screen.
    fn report(engine: &Engine) {
        const KINDS: [PreviewKind; 3] = [
            PreviewKind::Program,
            PreviewKind::Horizontal,
            PreviewKind::Vertical,
        ];
        thread_local! {
            static LAST: RefCell<(Option<Instant>, [u64; 3])> = const { RefCell::new((None, [0; 3])) };
        }
        if !bench() {
            return;
        }
        LAST.with_borrow_mut(|(at, frames)| {
            if at.is_some_and(|at| at.elapsed() < Duration::from_secs(1)) {
                return;
            }
            *at = Some(Instant::now());
            for (kind, drawn) in KINDS.iter().zip(frames) {
                // `None` while detached or paused: a pause keeps the count, a new preview starts
                // its own from zero.
                if let Some(stats) = engine.preview_stats(*kind) {
                    let (width, height) = stats.size;
                    let fresh = stats.frames.checked_sub(*drawn).unwrap_or(stats.frames);
                    eprintln!(
                        "streamgg-bench preview={kind:?} size={width}x{height} frames={fresh}"
                    );
                    *drawn = stats.frames;
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use gpui::{
        Context, InteractiveElement, IntoElement, ParentElement, Render, Styled, TestAppContext,
        Window, div,
    };
    use streamgg_engine::PreviewKind;

    /// Ports `nativePreview.test.tsx`: the engine hears of a box when it appears and again only
    /// when its size changes, not when it moves; an empty box detaches the preview.
    #[cfg(media)]
    #[test]
    fn the_engine_hears_of_a_new_size_once_and_of_a_move_never() {
        use super::native::{Step, step};
        use streamgg_engine::PixelRect;

        let at = |x, y, width, height| {
            Some(PixelRect {
                x,
                y,
                width,
                height,
            })
        };
        assert_eq!(
            step(None, at(177, 136, 1920, 1080)),
            Step::Attach((1920, 1080))
        );
        assert_eq!(
            step(Some((1920, 1080)), at(177, 136, 1920, 1080)),
            Step::Keep
        );
        assert_eq!(
            step(Some((1920, 1080)), at(177, -600, 1920, 1080)),
            Step::Keep
        );
        assert_eq!(
            step(Some((1920, 1080)), at(177, 40, 1600, 900)),
            Step::Resize((1600, 900))
        );
        assert_eq!(step(Some((1600, 900)), None), Step::Detach);
        assert_eq!(step(None, None), Step::Keep);
    }

    struct Stage;

    impl Render for Stage {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let hatch = div().size_full().debug_selector(|| "no-preview".into());
            div()
                .size_full()
                .child(super::native_preview(PreviewKind::Horizontal).fallback(hatch))
        }
    }

    /// Ports "keeps the placeholder and asks for nothing without a media backend": no engine, so
    /// no surface is made and the caller's fallback shows.
    #[gpui::test]
    fn shows_the_fallback_without_a_media_backend(cx: &mut TestAppContext) {
        let (_stage, cx) = cx.add_window_view(|_, _| Stage);
        cx.run_until_parked();
        assert!(cx.debug_bounds("no-preview").is_some());
    }
}
