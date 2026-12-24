//! The clip editor: a still of the clip at the playhead, play and pause, a scrub bar, the trim's
//! start and end, and an export that copies that part into a new clip without re-encoding.
//! Renaming changes the display name only and never touches the file.
//!
//! The preview is a still the engine makes when asked for (`still`): one at a time, the latest
//! asked for next, so scrubbing and playing show what the decoder keeps up with and never stream
//! frames through the UI at frame rate (CLAUDE.md, Hard rules). Playing moves the playhead on a clock and
//! asks for a still about four times a second; there is no sound in the preview.

use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AppContext, Context, Entity, Image, InteractiveElement, IntoElement, ObjectFit, ParentElement,
    Render, SharedString, Styled, StyledImage as _, Subscription, Task, Window, div, img, px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::slider::{Slider, SliderEvent, SliderState, SliderValue};
use gpui_component::{Disableable as _, h_flex, v_flex};

use super::{Page, editor_item, still};
use crate::app::{Route, navigate};
use crate::components::error_text::error_text;
use crate::components::format::{format_bytes, format_date};
use crate::components::screen_title;
use crate::components::states::empty;
use crate::i18n::{t, t_args};
use crate::services::handle::{AppHandle, spawn_blocking};
use crate::services::library::{self, MediaItem};
use crate::theme::{CONTROL_HEIGHT, Palette};

const MILLI: i64 = 1_000_000;
/// How often a playing preview asks for a still.
const PLAY_TICK: Duration = Duration::from_millis(250);
/// The width a still is made at: the preview box, at most.
const STILL_WIDTH: u32 = 960;

enum Export {
    Idle,
    Running,
    Done(String),
    Failed(SharedString),
}

pub struct EditorView {
    item: Entity<Option<MediaItem>>,
    name: Entity<InputState>,
    /// The item the editor was filled for.
    named: Option<u32>,
    error: Option<SharedString>,
    scrub: Entity<SliderState>,
    /// How long the clip plays, once its first still said.
    duration: Option<i64>,
    playhead: i64,
    start: i64,
    /// `None`: the end of the clip.
    end: Option<i64>,
    picture: Option<Arc<Image>>,
    preview_error: Option<SharedString>,
    /// A still is being made; `wanted` is the time asked for since.
    fetching: bool,
    wanted: Option<i64>,
    playing: Option<Task<()>>,
    export: Export,
    _subscriptions: Vec<Subscription>,
}

/// `nanos` as `m:ss.t`.
fn clock(nanos: i64) -> String {
    let tenths = nanos.max(0) / (100 * MILLI);
    format!("{}:{:02}.{}", tenths / 600, tenths / 10 % 60, tenths % 10)
}

impl EditorView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let item = editor_item::current(cx);
        let name = cx.new(|cx| InputState::new(window, cx));
        let scrub = cx.new(|_| SliderState::new().min(0.).max(1.).step(10.));
        Self {
            _subscriptions: vec![
                cx.observe_in(&item, window, |this, _, window, cx| this.follow(window, cx)),
                cx.subscribe_in(&name, window, |this, _, event: &InputEvent, _, cx| {
                    // Enter and leaving the field both save, as the form's submit and blur did.
                    if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                        this.rename(cx);
                    }
                }),
                cx.subscribe(&scrub, |this, _, event: &SliderEvent, cx| {
                    let (SliderEvent::Change(value) | SliderEvent::Release(value)) = event;
                    this.pause(cx);
                    this.seek((value.start() as f64 * MILLI as f64) as i64, cx);
                }),
            ],
            item,
            name,
            named: None,
            error: None,
            scrub,
            duration: None,
            playhead: 0,
            start: 0,
            end: None,
            picture: None,
            preview_error: None,
            fetching: false,
            wanted: None,
            playing: None,
            export: Export::Idle,
        }
    }

    /// Fills the editor when another item is open.
    fn follow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let open = self.item.read(cx).clone();
        if self.named != open.as_ref().map(|item| item.id) {
            self.named = open.as_ref().map(|item| item.id);
            self.error = None;
            self.duration = None;
            self.playhead = 0;
            self.start = 0;
            self.end = None;
            self.picture = None;
            self.preview_error = None;
            self.wanted = None;
            self.playing = None;
            self.export = Export::Idle;
            let name = open
                .as_ref()
                .map(|item| item.name.clone())
                .unwrap_or_default();
            self.name
                .update(cx, |input, cx| input.set_value(name, window, cx));
            if open.is_some() {
                self.request(0, cx);
            }
        }
        cx.notify();
    }

    /// Renames the display name only; the service never touches the file.
    pub fn rename(&mut self, cx: &mut Context<Self>) {
        let Some(open) = self.item.read(cx).clone() else {
            return;
        };
        let next = self.name.read(cx).value().trim().to_string();
        if next == open.name {
            return;
        }
        let Some(app) = AppHandle::try_global(cx).cloned() else {
            return;
        };
        match library::rename(&app, open.id, &next) {
            Ok(renamed) => {
                self.error = None;
                self.item.update(cx, |item, cx| {
                    *item = Some(renamed);
                    cx.notify();
                });
            }
            Err(error) => self.error = Some(error_text(cx, &error).into()),
        }
        cx.notify();
    }

    /// Where the trim ends: its end, or the end of the clip.
    fn trim_end(&self) -> i64 {
        self.end.or(self.duration).unwrap_or(0)
    }

    /// Asks for the still at `at`; while one is being made, only the latest asked for follows.
    fn request(&mut self, at: i64, cx: &mut Context<Self>) {
        if self.fetching {
            self.wanted = Some(at);
            return;
        }
        let Some(item) = self.item.read(cx).clone() else {
            return;
        };
        self.fetching = true;
        let made = still::load(item.clone(), at, STILL_WIDTH, cx);
        cx.spawn(async move |this, cx| {
            let result = made.await;
            this.update(cx, |this, cx| {
                this.fetching = false;
                if this.named != Some(item.id) {
                    return;
                }
                match result {
                    Ok(made) => {
                        if this.duration.is_none() {
                            this.duration = made.duration_nanos;
                        }
                        this.picture = Some(still::image(&made));
                        this.preview_error = None;
                    }
                    Err(error) => {
                        this.picture = None;
                        this.preview_error = Some(still::reason(cx, &item, &error));
                    }
                }
                if let Some(next) = this.wanted.take().filter(|next| *next != at) {
                    this.request(next, cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Moves the playhead to `at`, within the clip.
    pub fn seek(&mut self, at: i64, cx: &mut Context<Self>) {
        let at = self.duration.map_or(at, |length| at.min(length)).max(0);
        if at != self.playhead {
            self.playhead = at;
            self.request(at, cx);
        }
        cx.notify();
    }

    fn pause(&mut self, cx: &mut Context<Self>) {
        if self.playing.take().is_some() {
            cx.notify();
        }
    }

    /// Plays from the playhead (from the trim's start when it is at its end) to the trim's end.
    pub fn toggle_play(&mut self, cx: &mut Context<Self>) {
        if self.playing.is_some() {
            self.pause(cx);
            return;
        }
        let end = self.trim_end();
        if self.playhead >= end || self.playhead < self.start {
            self.seek(self.start, cx);
        }
        let (from, began) = (self.playhead, Instant::now());
        self.playing = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(PLAY_TICK).await;
                let more = this.update(cx, |this, cx| {
                    let at = from + began.elapsed().as_nanos() as i64;
                    let end = this.trim_end();
                    this.seek(at.min(end), cx);
                    at < end
                });
                if !matches!(more, Ok(true)) {
                    break;
                }
            }
            this.update(cx, |this, cx| {
                this.playing = None;
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// The trim starts at the playhead; an end before it goes.
    pub fn mark_start(&mut self, cx: &mut Context<Self>) {
        self.start = self.playhead;
        if self.end.is_some_and(|end| end <= self.start) {
            self.end = None;
        }
        cx.notify();
    }

    /// The trim ends at the playhead, which must be after its start.
    pub fn mark_end(&mut self, cx: &mut Context<Self>) {
        if self.playhead > self.start {
            self.end = Some(self.playhead);
            cx.notify();
        }
    }

    /// Copies the trim into a new clip in the clips folder; the library lists it once written.
    pub fn export(&mut self, cx: &mut Context<Self>) {
        let (Some(item), Some(app)) = (
            self.item.read(cx).clone(),
            AppHandle::try_global(cx).cloned(),
        ) else {
            return;
        };
        let (start, end) = (self.start, self.trim_end());
        self.export = Export::Running;
        cx.spawn(async move |this, cx| {
            let result = spawn_blocking(move || library::export(&app, item.id, start, end)).await;
            this.update(cx, |this, cx| {
                this.export = match result {
                    Ok(Ok(path)) => Export::Done(path.to_string_lossy().into_owned()),
                    Ok(Err(error)) => Export::Failed(error_text(cx, &error).into()),
                    Err(error) => Export::Failed(error.to_string().into()),
                };
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Keeps the scrub bar on the playhead and the clip's length.
    fn sync_scrub(&self, window: &mut Window, cx: &mut Context<Self>) {
        let (max, at) = (
            (self.duration.unwrap_or(MILLI) / MILLI).max(1) as f32,
            (self.playhead / MILLI) as f32,
        );
        self.scrub.update(cx, |scrub, cx| {
            if scrub.max_value() != max {
                scrub.set_max(max, window, cx);
            }
            if (scrub.value().start() - at).abs() >= 1. {
                scrub.set_value(SliderValue::Single(at), window, cx);
            }
        });
    }

    fn preview(&self, p: Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let frame = div()
            .id("editor-preview")
            .debug_selector(|| "editor-preview".into())
            .h(px(340.))
            .flex()
            .items_center()
            .justify_center()
            .bg(p.surface_raised)
            .text_color(p.text_2);
        if let Some(picture) = &self.picture {
            return frame.child(
                div()
                    .id("editor-picture")
                    .debug_selector(|| "editor-picture".into())
                    .size_full()
                    .child(
                        img(picture.clone())
                            .size_full()
                            .object_fit(ObjectFit::Contain),
                    ),
            );
        }
        match &self.preview_error {
            Some(reason) => frame.child(
                div()
                    .id("editor-preview-error")
                    .debug_selector(|| "editor-preview-error".into())
                    .max_w(px(480.))
                    .p(px(16.))
                    .child(reason.clone()),
            ),
            None => frame.child(t(cx, "clips.editor.previewLoading")),
        }
    }

    fn transport(&self, p: Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let known = self.duration.is_some();
        let end = self.trim_end();
        let button = |id: &'static str, label: SharedString| {
            Button::new(id)
                .label(label)
                .h(px(CONTROL_HEIGHT))
                .debug_selector(move || id.to_string())
        };
        v_flex()
            .gap(px(8.))
            .p(px(8.))
            .border_1()
            .border_color(p.border)
            .bg(p.surface)
            .child(
                h_flex()
                    .gap(px(12.))
                    .items_center()
                    .child(
                        div()
                            .id("editor-scrub")
                            .debug_selector(|| "editor-scrub".into())
                            .flex_1()
                            .child(
                                Slider::new(&self.scrub)
                                    .disabled(!known)
                                    .accessibility_label(t(cx, "clips.editor.trim.scrub")),
                            ),
                    )
                    .child(
                        div()
                            .id("editor-position")
                            .debug_selector(|| "editor-position".into())
                            .text_size(px(12.))
                            .text_color(p.text_2)
                            .child(t_args(
                                cx,
                                "clips.editor.trim.position",
                                &[
                                    ("at", &clock(self.playhead)),
                                    ("length", &self.duration.map(clock).unwrap_or_default()),
                                ],
                            )),
                    ),
            )
            .child(
                h_flex()
                    .gap(px(8.))
                    .items_center()
                    .child(
                        button(
                            "trim-play",
                            t(
                                cx,
                                if self.playing.is_some() {
                                    "clips.editor.trim.pause"
                                } else {
                                    "clips.editor.trim.play"
                                },
                            ),
                        )
                        .disabled(!known)
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_play(cx))),
                    )
                    .child(
                        div()
                            .id("editor-range")
                            .debug_selector(|| "editor-range".into())
                            .flex_1()
                            .text_size(px(12.))
                            .text_color(p.text_2)
                            .child(t_args(
                                cx,
                                "clips.editor.trim.range",
                                &[
                                    ("start", &clock(self.start)),
                                    ("end", &clock(end)),
                                    ("length", &clock(end - self.start)),
                                ],
                            )),
                    )
                    .child(
                        button("trim-start", t(cx, "clips.editor.trim.start"))
                            .disabled(!known)
                            .on_click(cx.listener(|this, _, _, cx| this.mark_start(cx))),
                    )
                    .child(
                        button("trim-end", t(cx, "clips.editor.trim.end"))
                            .disabled(!known || self.playhead <= self.start)
                            .on_click(cx.listener(|this, _, _, cx| this.mark_end(cx))),
                    ),
            )
    }
}

impl Render for EditorView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        if self.named != self.item.read(cx).as_ref().map(|item| item.id) {
            self.follow(window, cx);
        }
        let Some(item) = self.item.read(cx).clone() else {
            return v_flex()
                .id("clips-editor")
                .debug_selector(|| "clips-editor".into())
                .p(px(24.))
                .gap(px(16.))
                .child(screen_title(t(cx, "clips.editor.title")))
                .child(empty(
                    cx,
                    t(cx, "clips.editor.empty.title"),
                    t(cx, "clips.editor.empty.body"),
                    Some(
                        Button::new("editor-empty-action")
                            .primary()
                            .label(t(cx, "clips.editor.empty.action"))
                            .h(px(CONTROL_HEIGHT))
                            .debug_selector(|| "editor-empty-action".into())
                            .on_click(|_, _, cx| navigate(Route::Clips(Page::Library), cx))
                            .into_any_element(),
                    ),
                ))
                .into_any_element();
        };
        self.sync_scrub(window, cx);
        let dead = |id: &'static str, label: SharedString| {
            Button::new(id)
                .label(label)
                .disabled(true)
                .h(px(CONTROL_HEIGHT))
        };
        let fact = |label: SharedString, value: String| {
            h_flex()
                .gap(px(12.))
                .text_size(px(12.))
                .child(div().w(px(60.)).text_color(p.text_2).child(label))
                .child(div().flex_1().child(value))
        };
        let exporting = matches!(self.export, Export::Running);
        let export_note = match &self.export {
            Export::Idle | Export::Running => None,
            Export::Done(path) => Some((
                "editor-exported",
                p.text_2,
                t_args(cx, "clips.editor.exported", &[("path", path)]),
            )),
            Export::Failed(message) => Some((
                "editor-export-error",
                p.danger,
                t_args(cx, "clips.editor.exportError", &[("message", message)]),
            )),
        };
        h_flex()
            .id("clips-editor")
            .debug_selector(|| "clips-editor".into())
            .size_full()
            .items_start()
            .child(
                v_flex()
                    .flex_1()
                    .p(px(16.))
                    .gap(px(16.))
                    .child(screen_title(t(cx, "clips.editor.title")))
                    .child(self.preview(p, cx))
                    .child(self.transport(p, cx))
                    .child(
                        div()
                            .id("editor-note")
                            .debug_selector(|| "editor-note".into())
                            .text_size(px(12.))
                            .text_color(p.text_3)
                            .child(t(cx, "clips.editor.previewNote")),
                    ),
            )
            .child(
                v_flex()
                    .w(px(340.))
                    .h_full()
                    .border_l_1()
                    .border_color(p.border)
                    .bg(p.surface)
                    .child(
                        v_flex()
                            .gap(px(8.))
                            .p(px(12.))
                            .border_b_1()
                            .border_color(p.border)
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child(t(cx, "clips.editor.name.label")),
                            )
                            // The name comes from disk: shown and edited as text only.
                            .child(
                                div()
                                    .id("editor-name")
                                    .debug_selector(|| "editor-name".into())
                                    .child(Input::new(&self.name).min_h(px(CONTROL_HEIGHT))),
                            )
                            .children(self.error.clone().map(|message| {
                                div()
                                    .id("editor-name-error")
                                    .debug_selector(|| "editor-name-error".into())
                                    .text_color(p.danger)
                                    .child(t_args(
                                        cx,
                                        "clips.editor.name.error",
                                        &[("message", &message)],
                                    ))
                            }))
                            .child(fact(
                                t(cx, "clips.common.fileFacts.created"),
                                format_date(item.created_at),
                            ))
                            .child(fact(
                                t(cx, "clips.common.fileFacts.size"),
                                format_bytes(item.size_bytes),
                            ))
                            .child(fact(
                                t(cx, "clips.common.fileFacts.path"),
                                item.path.clone(),
                            )),
                    )
                    .child(
                        v_flex()
                            .gap(px(8.))
                            .p(px(12.))
                            .border_b_1()
                            .border_color(p.border)
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child(t(cx, "clips.editor.shape.label")),
                            )
                            .child(
                                h_flex()
                                    .gap(px(8.))
                                    .child(dead("shape-wide", t(cx, "clips.editor.shape.wide")))
                                    .child(dead(
                                        "shape-vertical",
                                        t(cx, "clips.editor.shape.vertical"),
                                    ))
                                    .child(dead(
                                        "shape-square",
                                        t(cx, "clips.editor.shape.square"),
                                    )),
                            )
                            .child(
                                div()
                                    .id("editor-unavailable")
                                    .debug_selector(|| "editor-unavailable".into())
                                    .text_size(px(12.))
                                    .text_color(p.text_3)
                                    .child(t(cx, "clips.editor.unavailable")),
                            ),
                    )
                    .child(div().flex_1())
                    .child(
                        v_flex()
                            .gap(px(8.))
                            .p(px(12.))
                            .child(
                                Button::new("export")
                                    .primary()
                                    .label(t(
                                        cx,
                                        if exporting {
                                            "clips.editor.exporting"
                                        } else {
                                            "clips.editor.export"
                                        },
                                    ))
                                    .disabled(
                                        exporting
                                            || self.duration.is_none()
                                            || self.trim_end() <= self.start,
                                    )
                                    .h(px(CONTROL_HEIGHT))
                                    .w_full()
                                    .debug_selector(|| "export".into())
                                    .on_click(cx.listener(|this, _, _, cx| this.export(cx))),
                            )
                            .children(export_note.map(|(id, color, text)| {
                                div()
                                    .id(id)
                                    .debug_selector(move || id.into())
                                    .text_size(px(12.))
                                    .text_color(color)
                                    .child(text)
                            })),
                    ),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Modifiers, TestAppContext};

    use super::clock;
    use crate::app::Route;
    use crate::components::testing::{start, window};
    use crate::screens::clips::editor_item::open_in_editor;
    use crate::screens::clips::test_support::index;
    use crate::screens::clips::{Page, editor_item};
    use crate::services::db::Store;
    use crate::services::handle::AppHandle;
    use crate::services::library::{MediaItem, MediaKind};

    fn seed(cx: &mut TestAppContext, dir: &std::path::Path) -> MediaItem {
        index(cx, dir, "clip", 1);
        cx.update(|cx| {
            let store = AppHandle::global(cx).state::<Store>();
            store
                .list_media(MediaKind::Clip, 0, 10)
                .unwrap()
                .items
                .remove(0)
        })
    }

    fn click(cx: &mut gpui::VisualTestContext, selector: &'static str) {
        let at = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector}"));
        cx.simulate_click(at.center(), Modifiers::none());
        cx.run_until_parked();
    }

    /// Runs the views until `done`, with the services' threads running too.
    fn wait(
        cx: &mut gpui::VisualTestContext,
        what: &str,
        mut done: impl FnMut(&mut gpui::VisualTestContext) -> bool,
    ) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !done(cx) {
            assert!(std::time::Instant::now() < deadline, "waited for {what}");
            std::thread::sleep(std::time::Duration::from_millis(20));
            cx.run_until_parked();
        }
    }

    /// A three-second H.264 and AAC movie from the system's encoders (the FFmpeg crate's
    /// fixture): second n red, green, blue. `None` where there is no Swift (not macOS).
    fn movie(into: &std::path::Path) -> Option<std::path::PathBuf> {
        if !cfg!(target_os = "macos") {
            return None;
        }
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../streamgg-ffmpeg/tests/fixtures/make_media.swift");
        let out = into.join("Ranked.mp4");
        let status = std::process::Command::new("swift")
            .arg(script)
            .args(["movie", out.to_str().unwrap(), "3"])
            .stderr(std::process::Stdio::null())
            .status()
            .ok()?;
        status.success().then_some(out)
    }

    #[gpui::test]
    fn a_clip_is_previewed_scrubbed_trimmed_and_exported_as_a_new_clip(cx: &mut TestAppContext) {
        let dir = start(cx, "editor-export");
        crate::screens::clips::test_support::folders(cx, &dir);
        let Some(_) = movie(&dir.join("clips")) else {
            println!("no Swift to make the movie with: skipped");
            return;
        };
        let item = cx.update(|cx| {
            let store = AppHandle::global(cx).state::<Store>();
            store.reconcile_media().unwrap();
            store
                .list_media(MediaKind::Clip, 0, 10)
                .unwrap()
                .items
                .remove(0)
        });
        cx.executor().allow_parking();
        let (_shell, cx) = window(cx, Route::Clips(Page::Library));
        cx.update(|_, cx| open_in_editor(item.clone(), cx));
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("editor-picture").is_some(),
            "the first picture is shown"
        );
        assert!(cx.debug_bounds("editor-preview-error").is_none());

        // Scrub to about 40% (1.2 s), start there, then to about 80% (2.4 s) and end there.
        let bar = cx.debug_bounds("editor-scrub").unwrap();
        let at =
            |fraction: f32| gpui::point(bar.origin.x + bar.size.width * fraction, bar.center().y);
        cx.simulate_click(at(0.4), Modifiers::none());
        cx.run_until_parked();
        click(cx, "trim-start");
        cx.simulate_click(at(0.8), Modifiers::none());
        cx.run_until_parked();
        click(cx, "trim-end");
        assert!(cx.debug_bounds("editor-picture").is_some());

        // Play and pause: the button says which it does next.
        click(cx, "trim-play");
        click(cx, "trim-play");

        click(cx, "export");
        wait(cx, "the export", |cx| {
            cx.debug_bounds("editor-exported").is_some()
                || cx.debug_bounds("editor-export-error").is_some()
        });
        assert!(
            cx.debug_bounds("editor-exported").is_some(),
            "the export is saved"
        );
        let exported = dir.join("clips").join("Ranked-clip.mp4");
        assert!(exported.is_file());
        // The copy starts at the keyframe before 1.2 s and ends near 2.4 s: shorter than the movie.
        let clips = cx.update(|_, cx| {
            AppHandle::global(cx)
                .state::<Store>()
                .list_media(MediaKind::Clip, 0, 10)
                .unwrap()
        });
        assert_eq!(clips.total, 2, "the new clip is in the library");
        let copy = clips
            .items
            .iter()
            .find(|clip| clip.path.ends_with("Ranked-clip.mp4"))
            .unwrap();
        let length = crate::services::library::still(copy, 0, 64)
            .unwrap()
            .duration_nanos
            .unwrap();
        assert!((1_000_000_000..2_000_000_000).contains(&length), "{length}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn times_read_as_minutes_seconds_and_tenths() {
        assert_eq!(clock(0), "0:00.0");
        assert_eq!(clock(1_250_000_000), "0:01.2");
        assert_eq!(clock(61_900_000_000), "1:01.9");
        assert_eq!(clock(-5), "0:00.0");
    }

    #[gpui::test]
    fn with_nothing_open_it_says_so_and_leads_back_to_the_library(cx: &mut TestAppContext) {
        let dir = start(cx, "editor-empty");
        let (_shell, cx) = window(cx, Route::Clips(Page::Editor));
        assert!(cx.debug_bounds("clips-editor").is_some());
        assert!(cx.debug_bounds("empty-state").is_some());
        assert!(cx.debug_bounds("export").is_none());
        let go = cx.debug_bounds("editor-empty-action").unwrap();
        cx.simulate_click(go.center(), Modifiers::none());
        assert!(cx.debug_bounds("clips-library").is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn a_file_that_is_no_video_says_why_there_is_no_preview_and_renames(cx: &mut TestAppContext) {
        let dir = start(cx, "editor-open");
        let item = seed(cx, &dir);
        let (_shell, cx) = window(cx, Route::Clips(Page::Library));
        cx.update(|_, cx| open_in_editor(item.clone(), cx));
        cx.run_until_parked();
        // The seeded file holds five bytes, not a video: the engine says so, in words, and
        // nothing that needs the clip's length can be used.
        assert!(
            cx.debug_bounds("editor-preview-error").is_some(),
            "a reason for the missing preview"
        );
        assert!(cx.debug_bounds("editor-picture").is_none());
        click(cx, "export");
        assert!(cx.debug_bounds("editor-exported").is_none());
        assert!(cx.debug_bounds("editor-export-error").is_none());
        assert!(cx.debug_bounds("export").is_some());
        assert!(
            cx.debug_bounds("editor-back").is_some(),
            "its own way back in the header"
        );
        assert!(
            cx.debug_bounds("header-action").is_none(),
            "no Go Live in the editor's header"
        );

        // Type a new title and leave the field: the display name changes, the file does not.
        let field = cx.debug_bounds("editor-name").unwrap();
        cx.simulate_click(field.center(), Modifiers::none());
        cx.simulate_keystrokes("secondary-a");
        cx.simulate_input("Clutch");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let open = cx
            .update(|_, cx| editor_item::current(cx).read(cx).clone())
            .unwrap();
        assert_eq!(open.name, "Clutch");
        assert!(open.path.ends_with("clip-1.mkv"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
