//! What Clips and Recordings share: the title
//! row with the library switch and search, every state, paging and delete, then the clip cards or
//! the recordings table. Names and paths come from disk and are only ever shown as plain text.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, AppContext, Context, Entity, Image, InteractiveElement, IntoElement, ObjectFit,
    ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, StyledImage as _,
    Subscription, Task, Window, div, img, px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::{Input, InputState};
use gpui_component::{Disableable as _, Selectable as _, h_flex, v_flex};

use super::editor_item::{self, open_in_editor};
use super::library::{MediaLibrary, Status};
use super::{Page, still};
use crate::app::{Route, navigate};
use crate::components::confirm::{self, Confirm};
use crate::components::error_text::{error_text, media_cause_now};
use crate::components::format::{extension_of, format_bytes, format_date};
use crate::components::icon;
use crate::components::screen_title;
use crate::components::settings_mirror::SettingsMirror;
use crate::components::states::{empty, error_state, loading};
use crate::i18n::{t, t_args};
use crate::screens::go_live::save_clip;
use crate::screens::settings;
use crate::services::error::ServiceError;
use crate::services::handle::AppHandle;
use crate::services::hotkeys::HotkeyAction;
use crate::services::library::{self, MediaItem, MediaKind};
use crate::state::EngineState;
use crate::theme::{CONTROL_HEIGHT, Palette};

/// How long a clip may take to be written before the UI stops waiting for it.
const CLIP_TIMEOUT: Duration = Duration::from_secs(15);
/// Where a card's still is taken: past a fade at the very start.
const CARD_STILL_AT: i64 = 1_000_000_000;

enum ClipResult {
    Saved(String),
    /// `None`: the media engine is not running.
    Failed(Option<String>),
}

pub struct LibraryView {
    kind: MediaKind,
    library: Entity<MediaLibrary>,
    search: Entity<InputState>,
    settings: Entity<SettingsMirror>,
    delete_error: Option<SharedString>,
    /// The clip count when "Clip" was pressed, while its file is awaited.
    saving: Option<u32>,
    result: Option<ClipResult>,
    timeout: Option<Task<()>>,
    /// The cards' stills, or why there is none; made one at a time while `fetching`.
    stills: HashMap<u32, Result<Arc<Image>, SharedString>>,
    fetching: bool,
    _subscriptions: Vec<Subscription>,
}

impl LibraryView {
    pub fn new(kind: MediaKind, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let library = cx.new(|cx| MediaLibrary::new(kind, cx));
        let settings = SettingsMirror::global(cx);
        let search =
            cx.new(|cx| InputState::new(window, cx).placeholder(t(cx, "clips.search.placeholder")));
        let outputs = EngineState::global(cx).outputs.clone();
        Self {
            kind,
            _subscriptions: vec![
                cx.observe(&library, |_, _, cx| cx.notify()),
                cx.observe(&settings, |_, _, cx| cx.notify()),
                cx.observe(&search, |_, _, cx| cx.notify()),
                cx.observe(&outputs, |this, outputs, cx| {
                    // The engine reports the finished file: only then is the clip "saved".
                    if let Some(before) = this.saving {
                        let report = &outputs.read(cx).report;
                        if report.clips_saved > before {
                            this.result = Some(ClipResult::Saved(
                                report.last_clip.clone().unwrap_or_default(),
                            ));
                            this.saving = None;
                            this.timeout = None;
                        }
                    }
                    cx.notify();
                }),
            ],
            library,
            search,
            settings,
            delete_error: None,
            saving: None,
            result: None,
            timeout: None,
            stills: HashMap::new(),
            fetching: false,
        }
    }

    /// Makes the still of the first card shown without one; each that arrives asks for the next.
    fn fetch_still(&mut self, shown: &[MediaItem], cx: &mut Context<Self>) {
        if self.fetching || self.kind != MediaKind::Clip {
            return;
        }
        let Some(item) = shown
            .iter()
            .find(|item| !self.stills.contains_key(&item.id))
            .cloned()
        else {
            return;
        };
        self.fetching = true;
        let made = still::load(item.clone(), CARD_STILL_AT, 280, cx);
        cx.spawn(async move |this, cx| {
            let made = made.await;
            this.update(cx, |this, cx| {
                let made = made
                    .map(|made| still::image(&made))
                    .map_err(|error| still::reason(cx, &item, &error));
                this.stills.insert(item.id, made);
                this.fetching = false;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn clip_key(&self, cx: &gpui::App) -> Option<String> {
        let settings = self.settings.read(cx).settings.as_ref()?;
        settings
            .hotkeys
            .bindings
            .iter()
            .find(|binding| binding.action == HotkeyAction::SaveClip)
            .map(|binding| binding.shortcut.clone())
    }

    /// Asks the clip buffer for a clip; the file is indexed when the engine reports it.
    pub fn clip(&mut self, cx: &mut Context<Self>) {
        self.result = None;
        let before = EngineState::global(cx).outputs.read(cx).report.clips_saved;
        match save_clip(cx) {
            Ok(()) => {
                self.saving = Some(before);
                self.timeout = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(CLIP_TIMEOUT).await;
                    this.update(cx, |this, cx| {
                        if this.saving.take().is_some() {
                            this.result = Some(ClipResult::Failed(Some(
                                t(cx, "common.errors.generic").to_string(),
                            )));
                            cx.notify();
                        }
                    })
                    .ok();
                }));
            }
            Err(ServiceError::MediaBackendUnavailable { .. }) => {
                self.result = Some(ClipResult::Failed(None))
            }
            Err(error) => self.result = Some(ClipResult::Failed(Some(error_text(cx, &error)))),
        }
        cx.notify();
    }

    /// Removes the entry and its file. The service refuses what it must (a file outside the
    /// configured folders) and says why.
    pub fn remove(&mut self, item: &MediaItem, cx: &mut Context<Self>) {
        self.delete_error = None;
        let Some(app) = AppHandle::try_global(cx).cloned() else {
            return;
        };
        match library::delete(&app, item.id, true) {
            Ok(()) => {
                let editor = editor_item::current(cx);
                editor.update(cx, |current, cx| {
                    if current.as_ref().is_some_and(|open| open.id == item.id) {
                        *current = None;
                        cx.notify();
                    }
                });
                self.library.update(cx, |library, cx| library.refetch(cx));
            }
            Err(error) => {
                self.delete_error = Some(t_args(
                    cx,
                    "clips.delete.failed",
                    &[("name", &item.name), ("message", &error_text(cx, &error))],
                ));
            }
        }
        cx.notify();
    }

    fn ask_delete(&mut self, item: MediaItem, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity();
        let spec = Confirm {
            title: t(
                cx,
                if item.kind == MediaKind::Recording {
                    "clips.delete.recordingTitle"
                } else {
                    "clips.delete.clipTitle"
                },
            ),
            // The name and path come from disk and are shown as text only.
            body: t_args(
                cx,
                "clips.delete.body",
                &[("name", &item.name), ("path", &item.path)],
            ),
            confirm: t(cx, "clips.delete.confirm"),
            cancel: t(cx, "clips.delete.cancel"),
            destructive: true,
        };
        confirm::open(window, cx, spec, move |_, cx| {
            this.update(cx, |this, cx| this.remove(&item, cx))
        });
    }

    fn title_row(&self, p: Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let (title, actions): (SharedString, AnyElement) = match self.kind {
            MediaKind::Clip => {
                let key = self.clip_key(cx);
                let label = if self.saving.is_some() {
                    t(cx, "clips.library.saving")
                } else if let Some(key) = &key {
                    t_args(cx, "clips.library.clipWithKey", &[("key", key)])
                } else {
                    t(cx, "clips.library.clip")
                };
                (
                    t(cx, "clips.library.title"),
                    Button::new("clip-button")
                        .primary()
                        .label(label)
                        .h(px(CONTROL_HEIGHT))
                        .disabled(self.saving.is_some())
                        .debug_selector(|| "clip-button".into())
                        .on_click(cx.listener(|this, _, _, cx| this.clip(cx)))
                        .into_any_element(),
                )
            }
            MediaKind::Recording => (
                t(cx, "clips.recordings.title"),
                // How long recordings are kept is not stored yet: the control says so, disabled.
                div()
                    .id("keep-recordings")
                    .debug_selector(|| "keep-recordings".into())
                    .text_color(p.text_3)
                    .child(format!(
                        "{}: {}",
                        t(cx, "clips.recordings.keep.label"),
                        t(cx, "clips.recordings.keep.forever")
                    ))
                    .into_any_element(),
            ),
        };
        let tab = |id: &'static str, key: &str, page: Page, current: bool| {
            Button::new(id)
                .ghost()
                .label(t(cx, key))
                .h(px(CONTROL_HEIGHT))
                .selected(current)
                .when(current, |button| {
                    button
                        .bg(p.surface_raised)
                        .border_b_2()
                        .border_color(p.accent)
                })
                .debug_selector(move || id.to_string())
                .on_click(move |_, _, cx| navigate(Route::Clips(page), cx))
        };
        h_flex()
            .gap(px(16.))
            .items_center()
            .child(screen_title(title))
            .child(
                h_flex()
                    .child(tab(
                        "tab-clips",
                        "clips.nav.clips",
                        Page::Library,
                        self.kind == MediaKind::Clip,
                    ))
                    .child(tab(
                        "tab-recordings",
                        "clips.nav.recordings",
                        Page::Recordings,
                        self.kind == MediaKind::Recording,
                    )),
            )
            .child(div().flex_1())
            .child(
                div()
                    .id("library-search")
                    .debug_selector(|| "library-search".into())
                    .w(px(280.))
                    .child(Input::new(&self.search).min_h(px(crate::theme::CONTROL_HEIGHT))),
            )
            .child(actions)
    }

    fn card(&self, item: &MediaItem, p: Palette, cx: &mut Context<Self>) -> AnyElement {
        let id = item.id;
        let open = item.clone();
        let delete = item.clone();
        v_flex()
            .id(("clip-card", id))
            .debug_selector(move || format!("clip-card-{id}"))
            .w(px(280.))
            .border_1()
            .border_color(p.border)
            .bg(p.surface)
            .child({
                let thumbnail = div()
                    .id(("clip-still", id))
                    .debug_selector(move || format!("clip-still-{id}"))
                    .h(px(158.))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .overflow_hidden()
                    .bg(p.surface_raised)
                    .text_color(p.text_2);
                match self.stills.get(&id) {
                    Some(Ok(picture)) => thumbnail.child(
                        img(picture.clone())
                            .size_full()
                            .object_fit(ObjectFit::Cover),
                    ),
                    // The reason, in words: the file is gone, holds no picture, or cannot be read.
                    Some(Err(reason)) => thumbnail
                        .p(px(12.))
                        .text_size(px(12.))
                        .child(reason.clone()),
                    None => thumbnail
                        .child(t(cx, "clips.library.card.thumbnail"))
                        .children(
                            extension_of(&item.path)
                                .map(|extension| div().text_size(px(12.)).child(extension)),
                        ),
                }
            })
            .child(
                v_flex()
                    .gap(px(4.))
                    .px(px(16.))
                    .pt(px(12.))
                    .pb(px(16.))
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(item.name.clone()),
                    )
                    .child(div().text_size(px(12.)).text_color(p.text_2).child(format!(
                        "{} · {}",
                        format_date(item.created_at),
                        format_bytes(item.size_bytes)
                    )))
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .pt(px(8.))
                            .child(
                                Button::new(("open-clip", id))
                                    .outline()
                                    .label(t(cx, "clips.library.card.open"))
                                    .h(px(CONTROL_HEIGHT))
                                    .flex_1()
                                    .debug_selector(move || format!("open-{id}"))
                                    .on_click(move |_, _, cx| open_in_editor(open.clone(), cx)),
                            )
                            .child(
                                Button::new(("delete-clip", id))
                                    .child(icon("trash", 16.).text_color(p.danger))
                                    .danger()
                                    .tooltip(t_args(
                                        cx,
                                        "clips.library.card.delete",
                                        &[("name", &item.name)],
                                    ))
                                    .accessibility_label(t_args(
                                        cx,
                                        "clips.library.card.delete",
                                        &[("name", &item.name)],
                                    ))
                                    .w(px(CONTROL_HEIGHT))
                                    .h(px(CONTROL_HEIGHT))
                                    .debug_selector(move || format!("delete-{id}"))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.ask_delete(delete.clone(), window, cx)
                                    })),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn row(
        &self,
        item: &MediaItem,
        newest: bool,
        p: Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = item.id;
        let make = item.clone();
        let delete = item.clone();
        h_flex()
            .id(("recording-row", id))
            .debug_selector(move || format!("recording-row-{id}"))
            .min_h(px(56.))
            .px(px(16.))
            .gap(px(16.))
            .items_center()
            .border_b_1()
            .border_color(p.border)
            .child(
                h_flex()
                    .flex_1()
                    .gap(px(8.))
                    .child(div().child(item.name.clone()))
                    .children(extension_of(&item.path).map(|extension| {
                        div()
                            .text_size(px(12.))
                            .text_color(p.text_2)
                            .child(extension)
                    })),
            )
            .child(
                div()
                    .w(px(180.))
                    .text_color(p.text_soft)
                    .child(format_date(item.created_at)),
            )
            .child(
                div()
                    .w(px(100.))
                    .text_color(p.text_soft)
                    .child(format_bytes(item.size_bytes)),
            )
            .child(
                h_flex()
                    .w(px(240.))
                    .gap(px(8.))
                    .child({
                        // The newest recording gets the filled action, as on the canvas.
                        let button = Button::new(("make-clip", id))
                            .label(t(cx, "clips.recordings.makeClip"))
                            .h(px(CONTROL_HEIGHT));
                        let button = if newest { button.primary() } else { button };
                        button
                            .debug_selector(move || format!("make-clip-{id}"))
                            .on_click(move |_, _, cx| open_in_editor(make.clone(), cx))
                    })
                    .child(
                        Button::new(("delete-recording", id))
                            // The button's own icon slot: before the label, in the label's colour.
                            .icon(gpui_component::Icon::empty().path("icons/trash.svg"))
                            .label(t(cx, "clips.recordings.deleteLabel"))
                            .danger()
                            .tooltip(t_args(
                                cx,
                                "clips.recordings.delete",
                                &[("name", &item.name)],
                            ))
                            .accessibility_label(t_args(
                                cx,
                                "clips.recordings.delete",
                                &[("name", &item.name)],
                            ))
                            .h(px(CONTROL_HEIGHT))
                            .debug_selector(move || format!("delete-{id}"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.ask_delete(delete.clone(), window, cx)
                            })),
                    ),
            )
            .into_any_element()
    }
}

impl Render for LibraryView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let library = self.library.read(cx);
        let (status, total, shown) = (library.status, library.total, library.items.len());
        let needle = self.search.read(cx).value().trim().to_lowercase();
        let query = self.search.read(cx).value().trim().to_string();
        let visible: Vec<MediaItem> = library
            .items
            .iter()
            .filter(|item| needle.is_empty() || item.name.to_lowercase().contains(&needle))
            .cloned()
            .collect();
        let more_error = library
            .more_error
            .as_ref()
            .map(|error| error_text(cx, error));
        let load_error = library.error.as_ref().map(|error| error_text(cx, error));
        let loading_more = library.loading_more;
        let all_empty = library.items.is_empty();
        // A search covers the whole library, not only the pages shown: keep paging while it is on
        // (a failed page stops it; "Retry" is then the user's).
        if !needle.is_empty() && shown < total as usize && !loading_more && more_error.is_none() {
            let library = self.library.clone();
            cx.defer(move |cx| library.update(cx, |library, cx| library.load_more(cx)));
        }
        self.fetch_still(&visible, cx);

        let dismiss = |cx: &mut Context<Self>| {
            Button::new("clip-result-dismiss")
                .ghost()
                .child(icon("close", 16.).text_color(p.text_2))
                .size(px(CONTROL_HEIGHT))
                .tooltip(t(cx, "clips.common.dismiss"))
                .accessibility_label(t(cx, "clips.common.dismiss"))
                .debug_selector(|| "clip-result-dismiss".into())
                .on_click(cx.listener(|this, _, _, cx| {
                    this.result = None;
                    cx.notify();
                }))
                .into_any_element()
        };
        let failure_dismiss =
            matches!(self.result, Some(ClipResult::Failed(_))).then(|| dismiss(cx));
        let notice: Option<AnyElement> = match &self.result {
            Some(ClipResult::Failed(None)) => Some(
                error_state(
                    cx,
                    t(cx, "clips.library.clipError.title"),
                    format!(
                        "{} {}",
                        t(cx, "clips.library.clipError.mediaBackend"),
                        media_cause_now(cx)
                    ),
                    failure_dismiss,
                )
                .into_any_element(),
            ),
            Some(ClipResult::Failed(Some(message))) => Some(
                error_state(
                    cx,
                    t(cx, "clips.library.clipError.title"),
                    t_args(cx, "clips.library.clipError.other", &[("message", message)]),
                    failure_dismiss,
                )
                .into_any_element(),
            ),
            Some(ClipResult::Saved(path)) => Some(
                h_flex()
                    .id("clip-saved")
                    .debug_selector(|| "clip-saved".into())
                    .items_center()
                    .gap(px(8.))
                    .child(div().flex_1().min_w_0().child(t_args(
                        cx,
                        "clips.library.saved",
                        &[("path", path)],
                    )))
                    .child(dismiss(cx))
                    .into_any_element(),
            ),
            None => None,
        };

        let body: AnyElement = if status == Status::Error && all_empty {
            error_state(
                cx,
                t(cx, "clips.common.loadError.title"),
                load_error.unwrap_or_default(),
                Some(
                    Button::new("retry")
                        .label(t(cx, "clips.common.loadError.retry"))
                        .h(px(CONTROL_HEIGHT))
                        .debug_selector(|| "retry".into())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.library.update(cx, |library, cx| library.refetch(cx))
                        }))
                        .into_any_element(),
                ),
            )
            .into_any_element()
        } else if status == Status::Loading {
            loading(cx, t(cx, "clips.common.loading")).into_any_element()
        } else if all_empty {
            let (title, body) = match self.kind {
                MediaKind::Clip => (
                    t(cx, "clips.library.empty.title"),
                    match self.clip_key(cx) {
                        Some(key) => {
                            t_args(cx, "clips.library.empty.bodyWithKey", &[("key", &key)])
                        }
                        None => t(cx, "clips.library.empty.body"),
                    },
                ),
                MediaKind::Recording => (
                    t(cx, "clips.recordings.empty.title"),
                    t(cx, "clips.recordings.empty.body"),
                ),
            };
            empty(cx, title, body, None).into_any_element()
        } else if visible.is_empty() {
            empty(
                cx,
                t(cx, "clips.common.noMatch.title"),
                t_args(cx, "clips.common.noMatch.body", &[("query", &query)]),
                None,
            )
            .into_any_element()
        } else if self.kind == MediaKind::Clip {
            h_flex()
                .id("clip-grid")
                .debug_selector(|| "clip-grid".into())
                .flex_wrap()
                .gap(px(20.))
                .children(visible.iter().map(|item| self.card(item, p, cx)))
                .into_any_element()
        } else {
            v_flex()
                .id("recordings")
                .debug_selector(|| "recordings".into())
                .border_1()
                .border_color(p.border)
                .bg(p.surface)
                .child(
                    h_flex()
                        .px(px(16.))
                        .py(px(12.))
                        .gap(px(16.))
                        .text_size(px(12.))
                        .text_color(p.text_2)
                        .border_b_1()
                        .border_color(p.border)
                        .child(div().flex_1().child(t(cx, "clips.recordings.columns.name")))
                        .child(
                            div()
                                .w(px(180.))
                                .child(t(cx, "clips.recordings.columns.saved")),
                        )
                        .child(
                            div()
                                .w(px(100.))
                                .child(t(cx, "clips.recordings.columns.size")),
                        )
                        .child(
                            div()
                                .w(px(240.))
                                .child(t(cx, "clips.recordings.columns.actions")),
                        ),
                )
                .children(
                    visible
                        .iter()
                        .enumerate()
                        .map(|(index, item)| self.row(item, index == 0, p, cx)),
                )
                .child(
                    h_flex()
                        .justify_between()
                        .p(px(16.))
                        .text_size(px(12.))
                        .text_color(p.text_2)
                        .child(t(cx, "clips.recordings.footer"))
                        .child(
                            Button::new("recording-settings")
                                .ghost()
                                .label(t(cx, "clips.recordings.settings"))
                                .h(px(CONTROL_HEIGHT))
                                .on_click(|_, _, cx| {
                                    navigate(Route::Settings(settings::Page::Output), cx)
                                }),
                        ),
                )
                .into_any_element()
        };

        let screen = match self.kind {
            MediaKind::Clip => "clips-library",
            MediaKind::Recording => "clips-recordings",
        };
        v_flex()
            .id(screen)
            .debug_selector(move || screen.to_string())
            .size_full()
            .overflow_y_scroll()
            .px(px(28.))
            .pt(px(24.))
            .pb(px(32.))
            .gap(px(16.))
            .child(self.title_row(p, cx))
            .children(notice)
            .children(self.delete_error.clone().map(|message| {
                div()
                    .id("delete-error")
                    .debug_selector(|| "delete-error".into())
                    .text_color(p.danger)
                    .child(message)
            }))
            .child(body)
            .when(status != Status::Loading && !all_empty, |this| {
                this.child(
                    h_flex()
                        .gap(px(16.))
                        .items_center()
                        .text_size(px(12.))
                        .text_color(p.text_2)
                        .child(t_args(
                            cx,
                            "clips.common.showing",
                            &[("shown", &shown), ("total", &total)],
                        ))
                        .children(more_error.map(|message| {
                            div()
                                .id("more-error")
                                .debug_selector(|| "more-error".into())
                                .text_color(p.danger)
                                .child(t_args(
                                    cx,
                                    "clips.common.moreFailed",
                                    &[("message", &message)],
                                ))
                        }))
                        .when(shown < total as usize, |this| {
                            let retry = self.library.read(cx).more_error.is_some();
                            this.child(
                                Button::new("show-more")
                                    .label(t(
                                        cx,
                                        if retry {
                                            "clips.common.retry"
                                        } else {
                                            "clips.common.showMore"
                                        },
                                    ))
                                    .disabled(loading_more)
                                    .h(px(CONTROL_HEIGHT))
                                    .debug_selector(|| "show-more".into())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.library.update(cx, |library, cx| library.load_more(cx))
                                    })),
                            )
                        }),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Modifiers, TestAppContext, VisualTestContext};

    use super::super::test_support::index;
    use super::{Page, Route};
    use crate::app::Router;
    use crate::components::testing::{start, window};
    use crate::screens::clips::editor_item;
    use crate::services::db::Store;
    use crate::services::handle::AppHandle;

    fn route(cx: &mut VisualTestContext) -> Route {
        cx.read(|cx| Router::global(cx).read(cx).main_route())
    }

    fn click(cx: &mut VisualTestContext, selector: &'static str) {
        let bounds = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("no {selector}"));
        cx.simulate_click(bounds.center(), Modifiers::none());
    }

    #[gpui::test]
    fn says_so_when_there_are_no_clips_or_recordings(cx: &mut TestAppContext) {
        let dir = start(cx, "clips-empty");
        let (_shell, cx) = window(cx, Route::Clips(Page::Library));
        assert!(cx.debug_bounds("clips-library").is_some());
        assert!(cx.debug_bounds("empty-state").is_some(), "no clips yet");
        assert!(cx.debug_bounds("clip-grid").is_none());
        click(cx, "tab-recordings");
        assert_eq!(route(cx), Route::Clips(Page::Recordings));
        assert!(cx.debug_bounds("clips-recordings").is_some());
        assert!(
            cx.debug_bounds("empty-state").is_some(),
            "no recordings yet"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn lists_clips_a_page_at_a_time_and_opens_one_in_the_editor(cx: &mut TestAppContext) {
        let dir = start(cx, "clips-list");
        index(cx, &dir, "clip", 30);
        let (_shell, cx) = window(cx, Route::Clips(Page::Library));
        // The whole grid on screen, so the buttons below it can be clicked.
        cx.simulate_resize(gpui::size(gpui::px(1400.), gpui::px(4000.)));
        assert!(cx.debug_bounds("clip-grid").is_some());
        assert!(
            cx.debug_bounds("clip-card-30").is_some(),
            "the newest first"
        );
        assert!(
            cx.debug_bounds("clip-card-6").is_none(),
            "24 of 30 are shown"
        );
        let more = cx.debug_bounds("show-more").expect("show more").size;
        assert_eq!(f32::from(more.height), crate::theme::CONTROL_HEIGHT);
        click(cx, "show-more");
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("show-more").is_none(),
            "nothing more to show"
        );

        click(cx, "open-30");
        assert_eq!(route(cx), Route::Clips(Page::Editor));
        assert!(cx.debug_bounds("clips-editor").is_some());
        let open = cx.update(|_, cx| editor_item::current(cx).read(cx).clone());
        assert_eq!(open.map(|item| item.name), Some("clip 30".to_string()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn deletes_after_asking_and_says_why_when_it_may_not(cx: &mut TestAppContext) {
        let dir = start(cx, "clips-delete");
        index(cx, &dir, "clip", 2);
        let (_shell, cx) = window(cx, Route::Clips(Page::Library));
        cx.run_until_parked();
        // An entry whose file lies outside the configured folders (the next reconcile would
        // forget it) cannot be deleted.
        let outside = dir.join("precious.mp4");
        std::fs::write(&outside, b"video").unwrap();
        cx.update(|_, cx| {
            let store = AppHandle::global(cx).state::<Store>();
            store
                .conn()
                .unwrap()
                .execute(
                    "UPDATE media SET path = ?1 WHERE id = 2",
                    [outside.to_string_lossy()],
                )
                .unwrap();
            AppHandle::global(cx).emit(crate::services::library::MediaLibraryChanged);
        });
        cx.run_until_parked();

        click(cx, "delete-1");
        assert!(cx.debug_bounds("confirm-ok").is_some(), "it asks first");
        click(cx, "confirm-cancel");
        assert!(cx.debug_bounds("clip-card-1").is_some(), "Keep keeps it");
        assert!(dir.join("clips/clip-1.mkv").exists());

        click(cx, "delete-1");
        click(cx, "confirm-ok");
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("clip-card-1").is_none(),
            "the entry is gone"
        );
        assert!(!dir.join("clips/clip-1.mkv").exists(), "and its file");
        assert!(cx.debug_bounds("delete-error").is_none());

        click(cx, "delete-2");
        click(cx, "confirm-ok");
        assert!(
            cx.debug_bounds("delete-error").is_some(),
            "a file outside the library folders is refused, with the reason"
        );
        assert!(outside.exists(), "and left alone");
        assert!(cx.debug_bounds("clip-card-2").is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn filters_what_is_loaded_by_name(cx: &mut TestAppContext) {
        let dir = start(cx, "clips-search");
        index(cx, &dir, "clip", 3);
        let (_shell, cx) = window(cx, Route::Clips(Page::Library));
        let field = cx.debug_bounds("library-search").expect("the search field");
        assert!(
            f32::from(field.size.height) >= crate::theme::CONTROL_HEIGHT,
            "a single-line field is as tall as the buttons beside it"
        );
        click(cx, "library-search");
        cx.simulate_input("clip 2");
        assert!(cx.debug_bounds("clip-card-2").is_some());
        assert!(
            cx.debug_bounds("clip-card-3").is_none(),
            "only the match is left"
        );
        cx.simulate_input("zzz");
        assert!(cx.debug_bounds("empty-state").is_some(), "nothing matches");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn a_search_finds_a_clip_on_a_page_not_shown_yet(cx: &mut TestAppContext) {
        let dir = start(cx, "clips-search-pages");
        index(cx, &dir, "clip", 30);
        let (_shell, cx) = window(cx, Route::Clips(Page::Library));
        cx.simulate_resize(gpui::size(gpui::px(1400.), gpui::px(4000.)));
        assert!(cx.debug_bounds("clip-card-6").is_none(), "24 of 30 shown");
        click(cx, "library-search");
        cx.simulate_input("clip 6");
        cx.run_until_parked();
        assert!(cx.debug_bounds("clip-card-6").is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn the_clip_button_says_the_media_engine_is_needed_when_there_is_none(cx: &mut TestAppContext) {
        let dir = start(cx, "clips-clip");
        let (_shell, cx) = window(cx, Route::Clips(Page::Library));
        assert!(cx.debug_bounds("error-state").is_none());
        click(cx, "clip-button");
        assert!(
            cx.debug_bounds("error-state").is_some(),
            "no replay buffer without the engine"
        );
        click(cx, "clip-result-dismiss");
        assert!(cx.debug_bounds("error-state").is_none(), "dismissed");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn lists_recordings_and_makes_a_clip_from_one(cx: &mut TestAppContext) {
        let dir = start(cx, "clips-recordings");
        index(cx, &dir, "recording", 2);
        let (_shell, cx) = window(cx, Route::Clips(Page::Recordings));
        assert!(cx.debug_bounds("recordings").is_some());
        assert!(cx.debug_bounds("recording-row-1").is_some());
        assert!(cx.debug_bounds("recording-row-2").is_some());
        // Delete is labelled like "Make a clip", with its icon before the label: wider than an
        // icon-only square.
        let delete = cx.debug_bounds("delete-1").unwrap();
        assert!(
            delete.size.width > gpui::px(crate::theme::CONTROL_HEIGHT * 1.5),
            "{delete:?}"
        );
        click(cx, "make-clip-2");
        assert_eq!(route(cx), Route::Clips(Page::Editor));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A clip opens in the editor, is renamed, found by search and deleted.
    #[gpui::test]
    fn a_clip_is_renamed_found_by_search_and_deleted(cx: &mut TestAppContext) {
        let dir = start(cx, "clips-flow");
        index(cx, &dir, "clip", 1);
        let (_shell, cx) = window(cx, Route::Clips(Page::Library));
        click(cx, "open-1");
        let field = cx.debug_bounds("editor-name").unwrap();
        cx.simulate_click(field.center(), Modifiers::none());
        cx.simulate_keystrokes("secondary-a");
        cx.simulate_input("Clutch round");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();

        click(cx, "editor-back");
        assert_eq!(route(cx), Route::Clips(Page::Library));
        click(cx, "library-search");
        cx.simulate_input("zzz");
        assert!(cx.debug_bounds("empty-state").is_some(), "nothing matches");
        assert!(cx.debug_bounds("clip-card-1").is_none());
        cx.simulate_keystrokes("secondary-a");
        cx.simulate_input("clutch");
        assert!(
            cx.debug_bounds("clip-card-1").is_some(),
            "found by its new name"
        );

        click(cx, "delete-1");
        click(cx, "confirm-ok");
        cx.run_until_parked();
        assert!(cx.debug_bounds("clip-card-1").is_none());
        assert!(
            !dir.join("clips/clip-1.mkv").exists(),
            "the file went with it"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
