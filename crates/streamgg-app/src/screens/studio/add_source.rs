//! "Add a source to <scene>", a popup over the Studio. Picking
//! a kind creates the source with its defaults in the working scene, centres it when its size is
//! known, selects it, and opens the properties popup for kinds that need a device, window, file
//! or address. Sources the collection already has are added as another item. Signed in to TipGG,
//! the account's widgets that have no source yet are offered too, at their own size.

use std::collections::HashSet;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, InteractiveElement, IntoElement, KeyDownEvent,
    ParentElement, PathPromptOptions, Render, SharedString, StatefulInteractiveElement as _,
    Styled, Subscription, Window, anchored, deferred, div, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{Disableable as _, h_flex, v_flex};
use serde_json::Value;
use streamgg_engine::{
    CanvasKind, Engine, Error, NewSource, SceneId, Settings, SourceId, SourceKind, TipggWidget,
};

use super::dock::icon_button;
use super::engine;
use super::source_file::FileKind;
use super::ui::{StudioUi, working_scene};
use crate::app::{Route, navigate};
use crate::components::tipgg::{SessionState, TipggSession, run_async};
use crate::components::{ErrorLine, error_text, unique_name};
use crate::i18n::{t, t_args};
use crate::screens::scenes::transform::center_on_canvas;
use crate::screens::settings;
use crate::services::AppHandle;
use crate::services::tipgg_api::{self, StreamggWidget};
use crate::services::tipgg_widgets::{WIDGET_ID_SETTING, placement};
use crate::state::EngineState;
use crate::theme::{CONTROL_HEIGHT, Palette};

/// What the picker offers: a source kind, or Music (a media source limited to audio files).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Offered {
    Kind(SourceKind),
    Music,
}

const CAPTURE: [SourceKind; 8] = [
    SourceKind::Game,
    SourceKind::Window,
    SourceKind::Display,
    SourceKind::Camera,
    SourceKind::CaptureCard,
    SourceKind::AudioInput,
    SourceKind::AudioOutput,
    SourceKind::AppAudio,
];
const CONTENT: [Offered; 6] = [
    Offered::Kind(SourceKind::Image),
    Offered::Kind(SourceKind::Media),
    Offered::Music,
    Offered::Kind(SourceKind::Text),
    Offered::Kind(SourceKind::Browser),
    Offered::Kind(SourceKind::Color),
];

/// Kinds that need a device, a window, an address or their text: the properties popup opens
/// right after.
const NEEDS_SETUP: [SourceKind; 9] = [
    SourceKind::Camera,
    SourceKind::CaptureCard,
    SourceKind::Window,
    SourceKind::Game,
    SourceKind::Display,
    SourceKind::AudioInput,
    SourceKind::AppAudio,
    SourceKind::Browser,
    SourceKind::Text,
];

/// The catalogue key of a kind, `scenes.addSource.kinds.<key>`.
fn kind_key(offered: Offered) -> &'static str {
    match offered {
        Offered::Music => "music",
        Offered::Kind(kind) => match kind {
            SourceKind::Display => "display",
            SourceKind::Window => "window",
            SourceKind::Game => "game",
            SourceKind::Camera => "camera",
            SourceKind::CaptureCard => "captureCard",
            SourceKind::Image => "image",
            SourceKind::Media => "media",
            SourceKind::Text => "text",
            SourceKind::AudioInput => "audioInput",
            SourceKind::AudioOutput => "audioOutput",
            SourceKind::AppAudio => "appAudio",
            SourceKind::Browser => "browser",
            SourceKind::Color | SourceKind::Unknown => "color",
        },
    }
}

fn file_kind(offered: Offered) -> Option<FileKind> {
    match offered {
        Offered::Music => Some(FileKind::Music),
        Offered::Kind(SourceKind::Image) => Some(FileKind::Image),
        Offered::Kind(SourceKind::Media) => Some(FileKind::Media),
        Offered::Kind(_) => None,
    }
}

/// Puts `source` in `scene` on the engine: centres its new item when its size is known, and
/// answers the item. In one engine call, so the item is there to place.
fn place(
    engine: &mut Engine,
    scene: SceneId,
    source: SourceId,
) -> Result<streamgg_engine::ItemId, Error> {
    let canvas = engine.snapshot().canvases.horizontal;
    let item = engine
        .scenes()
        .iter()
        .find(|each| each.id == scene)
        .and_then(|scene| scene.items.iter().find(|item| item.source == source))
        .map(|item| (item.id, item.horizontal.transform))
        .ok_or_else(|| Error::NotFound(format!("the new item of source {}", source.0)))?;
    let (id, transform) = item;
    // shortcut: a source sized by itself has no known size without the media engine, so it stays
    // where the engine put it.
    if let Some(centered) =
        center_on_canvas(transform, canvas).filter(|c| (c.x, c.y) != (transform.x, transform.y))
    {
        engine.set_item_transform(scene, id, CanvasKind::Horizontal, centered)?;
    }
    Ok(id)
}

/// The account's widgets, as far as they are known.
enum Widgets {
    /// Nobody is signed in to TipGG.
    Idle,
    Loading,
    Loaded(Vec<StreamggWidget>),
    Failed,
}

/// The catalogue key under `scenes.addSource.tipgg.kinds` (the widget's own name, camelCase).
fn widget_key(widget: TipggWidget) -> String {
    serde_json::to_value(widget)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_default()
}

pub struct AddSource {
    ui: Entity<StudioUi>,
    focus: FocusHandle,
    pick_failed: bool,
    error: Option<SharedString>,
    widgets: Widgets,
    /// Reads the list again when the window regains focus (widgets are made on TipGG, in the browser).
    _activation: Subscription,
    #[cfg(test)]
    loads: u32,
}

impl AddSource {
    pub fn new(ui: Entity<StudioUi>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        let handle = focus.clone();
        window.defer(cx, move |window, cx| window.focus(&handle, cx));
        let activation = cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                this.load_widgets(cx);
            }
        });
        let mut this = Self {
            ui,
            focus,
            pick_failed: false,
            error: None,
            widgets: Widgets::Idle,
            _activation: activation,
            #[cfg(test)]
            loads: 0,
        };
        this.load_widgets(cx);
        this
    }

    /// Asks TipGG for the account's widgets while someone is signed in. Nothing from one account
    /// is kept for the next: the list lives as long as the popup. A list on screen stays while it
    /// is read again, and a failed re-read keeps it.
    fn load_widgets(&mut self, cx: &mut Context<Self>) {
        let signed_in = TipggSession::global(cx).read(cx).state() == SessionState::SignedIn;
        let Some(app) = AppHandle::try_global(cx).cloned().filter(|_| signed_in) else {
            self.widgets = Widgets::Idle;
            return;
        };
        if !matches!(self.widgets, Widgets::Loaded(_)) {
            self.widgets = Widgets::Loading;
        }
        // Tests feed the list with `set_widgets` (see `settings::tipgg::WidgetsModel::load`).
        if cfg!(test) {
            #[cfg(test)]
            {
                self.loads += 1;
            }
            return;
        }
        let answer = run_async(async move { tipgg_api::list_widgets(&app).await });
        cx.spawn(async move |this, cx| {
            let answer = answer.await;
            this.update(cx, |this, cx| {
                match answer {
                    Ok(Ok(widgets)) => this.widgets = Widgets::Loaded(widgets),
                    _ if matches!(this.widgets, Widgets::Loaded(_)) => {}
                    _ => this.widgets = Widgets::Failed,
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Creates the source of an account widget in the working scene at the widget's own size,
    /// centred (`services::tipgg_widgets::placement`), and selects it.
    fn create_widget(
        &mut self,
        widget: &StreamggWidget,
        kind: TipggWidget,
        cx: &mut Context<Self>,
    ) {
        let mirror = EngineState::global(cx).scenes.read(cx);
        let Some(scene) = working_scene(mirror).map(|scene| scene.id) else {
            return;
        };
        let taken: Vec<&str> = mirror
            .scenes
            .iter()
            .map(|s| s.name.as_str())
            .chain(mirror.sources.iter().map(|s| s.name.as_str()))
            .collect();
        let name = unique_name(
            &t(
                cx,
                &format!("scenes.addSource.tipgg.kinds.{}", widget_key(kind)),
            ),
            taken,
        );
        let frame = Some((widget.frame.width, widget.frame.height));
        let id = widget.id.clone();
        let created = self.run(cx, move |engine| {
            let canvas = engine.snapshot().canvases.horizontal;
            let (settings, at) = placement(&id, frame, canvas);
            let new = NewSource {
                kind: SourceKind::Browser,
                name,
                settings,
                tipgg_widget: Some(kind),
            };
            let source = engine.create_source(Some(scene), new)?;
            let item = place(engine, scene, source)?;
            if let Some(at) = at {
                engine.set_item_transform(scene, item, CanvasKind::Horizontal, at)?;
            }
            Ok(item)
        });
        if let Some(item) = created {
            self.added(scene, item, false, cx);
        }
    }

    #[cfg(test)]
    pub fn set_widgets(&mut self, widgets: Vec<StreamggWidget>, cx: &mut Context<Self>) {
        self.widgets = Widgets::Loaded(widgets);
        cx.notify();
    }

    fn close(&self, cx: &mut App) {
        self.ui.update(cx, |ui, cx| {
            ui.adding = false;
            cx.notify();
        });
    }

    fn run<T>(
        &mut self,
        cx: &mut Context<Self>,
        op: impl FnOnce(&mut Engine) -> Result<T, Error>,
    ) -> Option<T> {
        let result = engine(cx, op);
        self.error = result.as_ref().err().map(|error| error_text(cx, error));
        cx.notify();
        result.ok()
    }

    /// Selects the new item, closes the popup, and opens the properties popup when asked.
    fn added(
        &mut self,
        scene: SceneId,
        item: streamgg_engine::ItemId,
        setup: bool,
        cx: &mut Context<Self>,
    ) {
        self.ui.update(cx, |ui, cx| {
            ui.adding = false;
            ui.select(Some((scene, item)));
            if setup {
                ui.properties = Some(false);
            }
            cx.notify();
        });
    }

    fn create(&mut self, offered: Offered, settings: Settings, cx: &mut Context<Self>) {
        let mirror = EngineState::global(cx).scenes.read(cx);
        let Some(scene) = working_scene(mirror).map(|scene| scene.id) else {
            return;
        };
        let taken: Vec<&str> = mirror
            .scenes
            .iter()
            .map(|s| s.name.as_str())
            .chain(mirror.sources.iter().map(|s| s.name.as_str()))
            .collect();
        let name = unique_name(
            &t(cx, &format!("scenes.addSource.kinds.{}", kind_key(offered))),
            taken,
        );
        let kind = match offered {
            Offered::Music => SourceKind::Media,
            Offered::Kind(kind) => kind,
        };
        let new = NewSource {
            kind,
            name,
            settings,
            tipgg_widget: None,
        };
        let created = self.run(cx, |engine| {
            let source = engine.create_source(Some(scene), new)?;
            place(engine, scene, source)
        });
        if let Some(item) = created {
            #[cfg(target_os = "macos")]
            crate::platform::media_access::request_for(cx, kind);
            self.added(scene, item, NEEDS_SETUP.contains(&kind), cx);
        }
    }

    /// A tile pressed: a file source starts from its file (the system's open panel first, nothing
    /// is created when it is cancelled); every other kind is created with its defaults.
    fn pick(&mut self, offered: Offered, cx: &mut Context<Self>) {
        let Some(file) = file_kind(offered) else {
            self.create(offered, Settings::new(), cx);
            return;
        };
        self.pick_failed = false;
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            let picked = paths.await;
            this.update(cx, |this, cx| {
                let path = match picked {
                    Ok(Ok(Some(paths))) => paths
                        .first()
                        .and_then(|path| path.to_str())
                        .map(str::to_string),
                    Ok(Ok(None)) => return,
                    _ => None,
                };
                // shortcut: gpui's open panel takes no file-type filter, so a file the engine
                // cannot open is refused here instead of being hidden there.
                let Some(path) = path.filter(|path| file.accepts(path)) else {
                    this.pick_failed = true;
                    cx.notify();
                    return;
                };
                let mut settings = Settings::new();
                if file == FileKind::Image {
                    settings.insert("file".into(), Value::String(path));
                } else {
                    settings.insert("local_file".into(), Value::String(path));
                    if file == FileKind::Music {
                        settings.insert("looping".into(), Value::Bool(true));
                    }
                }
                this.create(offered, settings, cx);
            })
            .ok();
        })
        .detach();
    }

    /// Adds another item of a source the collection already has.
    fn reuse(&mut self, source: SourceId, cx: &mut Context<Self>) {
        let mirror = EngineState::global(cx).scenes.read(cx);
        let Some(scene) = working_scene(mirror).map(|scene| scene.id) else {
            return;
        };
        let added = self.run(cx, |engine| {
            engine.add_item(scene, source)?;
            place(engine, scene, source)
        });
        if let Some(item) = added {
            self.added(scene, item, false, cx);
        }
    }

    fn tile(
        &self,
        id: SharedString,
        label: SharedString,
        tag: Option<SharedString>,
        tipgg: bool,
        disabled: bool,
        cx: &App,
    ) -> Button {
        let p = Palette::global(cx);
        let selector = id.to_string();
        Button::new(gpui::ElementId::Name(id))
            .outline()
            .debug_selector(move || selector.clone())
            .w(px(190.))
            .h(px(48.))
            .disabled(disabled)
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .gap(px(8.))
                    // Names can come from imports or TipGG: text only.
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(label),
                    )
                    .children(tag.map(|tag| {
                        div()
                            .font_family(crate::theme::MONO)
                            .text_size(px(12.))
                            .text_color(if tipgg && !disabled {
                                p.accent
                            } else {
                                p.text_3
                            })
                            .child(tag)
                    })),
            )
    }

    fn group(
        title: SharedString,
        note: Option<SharedString>,
        tipgg: bool,
        tiles: Vec<AnyElement>,
        cx: &App,
    ) -> impl IntoElement + use<> {
        let p = Palette::global(cx);
        v_flex()
            .gap(px(12.))
            .mt(px(16.))
            .child(
                h_flex()
                    .gap(px(12.))
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(if tipgg { p.accent } else { p.text_2 })
                            .child(title.to_uppercase()),
                    )
                    .children(
                        note.map(|note| div().text_size(px(13.)).text_color(p.text_2).child(note)),
                    ),
            )
            .when(!tiles.is_empty(), |this| {
                this.child(h_flex().flex_wrap().gap(px(8.)).children(tiles))
            })
    }
}

impl Render for AddSource {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let mirror = EngineState::global(cx).scenes.read(cx).clone();
        let Some(scene) = working_scene(&mirror) else {
            return div().into_any_element();
        };
        let in_scene: HashSet<SourceId> = scene.items.iter().map(|item| item.source).collect();
        let kinds_in_scene: HashSet<SourceKind> = mirror
            .sources
            .iter()
            .filter(|s| in_scene.contains(&s.id))
            .map(|s| s.kind)
            .collect();
        let in_scene_tag = t(cx, "scenes.addSource.inScene");

        let tipgg_sources: Vec<_> = mirror
            .sources
            .iter()
            .filter(|source| source.tipgg_widget.is_some())
            .collect();
        // Account widgets with no source yet. A source names its widget by id; one without
        // (imported) matches by kind.
        let missing: Vec<StreamggWidget> = match &self.widgets {
            Widgets::Loaded(widgets) => widgets
                .iter()
                .filter(|widget| {
                    let local = TipggWidget::from_tipgg_kind(&widget.kind);
                    !tipgg_sources.iter().any(|source| {
                        match source
                            .settings
                            .get(WIDGET_ID_SETTING)
                            .and_then(Value::as_str)
                        {
                            Some(id) => id == widget.id,
                            None => source.tipgg_widget == local,
                        }
                    })
                })
                .cloned()
                .collect(),
            _ => Vec::new(),
        };
        let needs_link = missing.iter().any(|widget| widget.overlay_token.is_none());
        let mut widgets: Vec<AnyElement> = tipgg_sources
            .iter()
            .map(|source| {
                let (id, there) = (source.id, in_scene.contains(&source.id));
                let tag = if there {
                    in_scene_tag.clone()
                } else {
                    "TipGG".into()
                };
                self.tile(
                    format!("reuse-{}", id.0).into(),
                    source.name.clone().into(),
                    Some(tag),
                    true,
                    there,
                    cx,
                )
                .on_click(cx.listener(move |this, _, _, cx| this.reuse(id, cx)))
                .into_any_element()
            })
            .collect();
        for widget in &missing {
            let kind = TipggWidget::from_tipgg_kind(&widget.kind);
            let label: SharedString = match kind {
                Some(kind) => t(
                    cx,
                    &format!("scenes.addSource.tipgg.kinds.{}", widget_key(kind)),
                ),
                // A kind this build does not know: TipGG's own word, as text.
                None => widget.kind.clone().into(),
            };
            let linked = widget.overlay_token.is_some();
            let pressed = widget.clone();
            widgets.push(
                self.tile(
                    format!("widget-{}", widget.id).into(),
                    label,
                    Some("TipGG".into()),
                    true,
                    kind.is_none() || !linked,
                    cx,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(kind) = kind {
                        this.create_widget(&pressed, kind, cx);
                    }
                }))
                .into_any_element(),
            );
        }
        let open_studio = |id: &'static str, label: SharedString| {
            Button::new(id).label(label).on_click(|_, _, cx| {
                if let (Some(url), Some(app)) = (
                    crate::services::tipgg_config::studio_url(),
                    AppHandle::try_global(cx),
                ) {
                    app.open_url(url.as_str());
                }
            })
        };
        let empty = matches!(self.widgets, Widgets::Loaded(_)) && widgets.is_empty();
        let tipgg_state: Option<AnyElement> = match self.widgets {
            Widgets::Idle => Some(
                v_flex()
                    .mt(px(12.))
                    .gap(px(8.))
                    .items_start()
                    .child(
                        div()
                            .text_size(px(13.))
                            .text_color(p.text_2)
                            .child(t(cx, "scenes.addSource.tipgg.signedOutBody")),
                    )
                    .child(
                        Button::new("widgets-sign-in")
                            .primary()
                            .label(t(cx, "scenes.addSource.tipgg.signedOutTitle"))
                            .debug_selector(|| "widgets-sign-in".into())
                            .h(px(CONTROL_HEIGHT))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.close(cx);
                                navigate(Route::Settings(settings::Page::Tipgg), cx);
                            })),
                    )
                    .into_any_element(),
            ),
            Widgets::Loading => Some(
                div()
                    .mt(px(8.))
                    .text_size(px(12.))
                    .text_color(p.text_2)
                    .child(t(cx, "scenes.addSource.tipgg.loading"))
                    .into_any_element(),
            ),
            Widgets::Failed => Some(
                v_flex()
                    .mt(px(12.))
                    .gap(px(8.))
                    .debug_selector(|| "widgets-failed".into())
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(t(cx, "scenes.addSource.tipgg.errorTitle")),
                    )
                    .child(
                        div()
                            .text_color(p.text_2)
                            .child(t(cx, "scenes.addSource.tipgg.errorBody")),
                    )
                    .child(
                        Button::new("widgets-retry")
                            .label(t(cx, "scenes.addSource.tipgg.retry"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.load_widgets(cx);
                                cx.notify();
                            })),
                    )
                    .into_any_element(),
            ),
            Widgets::Loaded(_) if empty => Some(
                v_flex()
                    .mt(px(12.))
                    .gap(px(8.))
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(t(cx, "scenes.addSource.tipgg.emptyTitle")),
                    )
                    .child(
                        div()
                            .text_color(p.text_2)
                            .child(t(cx, "scenes.addSource.tipgg.emptyBody")),
                    )
                    .child(open_studio(
                        "widgets-open-studio",
                        t(cx, "scenes.addSource.tipgg.openStudio"),
                    ))
                    .into_any_element(),
            ),
            Widgets::Loaded(_) => needs_link.then(|| {
                h_flex()
                    .mt(px(8.))
                    .flex_wrap()
                    .gap(px(16.))
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.text_2)
                            .child(t(cx, "scenes.addSource.tipgg.needsLink")),
                    )
                    .child(open_studio(
                        "widgets-make-link",
                        t(cx, "scenes.addSource.tipgg.makeLink"),
                    ))
                    .into_any_element()
            }),
        };
        let others: Vec<AnyElement> = mirror
            .sources
            .iter()
            .filter(|source| source.tipgg_widget.is_none() && !in_scene.contains(&source.id))
            .map(|source| {
                let id = source.id;
                self.tile(
                    format!("reuse-{}", id.0).into(),
                    source.name.clone().into(),
                    None,
                    false,
                    false,
                    cx,
                )
                .on_click(cx.listener(move |this, _, _, cx| this.reuse(id, cx)))
                .into_any_element()
            })
            .collect();
        let kind_tile = |this: &Self, offered: Offered, cx: &mut Context<Self>| {
            let key = kind_key(offered);
            let tag = match offered {
                Offered::Kind(kind) if kinds_in_scene.contains(&kind) => Some(in_scene_tag.clone()),
                _ => None,
            };
            this.tile(
                format!("kind-{key}").into(),
                t(cx, &format!("scenes.addSource.kinds.{key}")),
                tag,
                false,
                false,
                cx,
            )
            .tooltip(t(cx, &format!("scenes.addSource.kindHelp.{key}")))
            .on_click(cx.listener(move |this, _, _, cx| this.pick(offered, cx)))
            .into_any_element()
        };
        let capture: Vec<_> = CAPTURE
            .iter()
            .map(|kind| kind_tile(self, Offered::Kind(*kind), cx))
            .collect();
        let content: Vec<_> = CONTENT
            .iter()
            .map(|offered| kind_tile(self, *offered, cx))
            .collect();
        let viewport = window.viewport_size();
        let title = t(cx, "scenes.addSource.title");
        let to_scene = t_args(cx, "scenes.addSource.toScene", &[("scene", &scene.name)]);

        let dialog = v_flex()
            .id("add-source")
            .debug_selector(|| "add-source-dialog".into())
            .track_focus(&self.focus)
            .w(px(860.))
            .max_w(viewport.width - px(48.))
            .max_h(viewport.height - px(48.))
            .bg(p.surface)
            .border_1()
            .border_color(p.border_strong)
            .child(
                h_flex()
                    .flex_none()
                    .gap(px(16.))
                    .px(px(20.))
                    .py(px(16.))
                    .border_b_1()
                    .border_color(p.border)
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap(px(8.))
                            .child(
                                div()
                                    .text_size(px(20.))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child(title),
                            )
                            .child(div().text_color(p.text_2).child(to_scene)),
                    )
                    .child(
                        icon_button("close-add-source", "close", t(cx, "scenes.addSource.close"))
                            .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
                    ),
            )
            // Errors under the header, in sight however far the list is scrolled.
            .when(self.pick_failed || self.error.is_some(), |this| {
                this.child(
                    v_flex()
                        .flex_none()
                        .px(px(20.))
                        .pt(px(12.))
                        .debug_selector(|| "add-source-error".into())
                        .when(self.pick_failed, |this| {
                            this.child(ErrorLine(t(cx, "scenes.addSource.files.failed")))
                        })
                        .children(self.error.clone().map(ErrorLine)),
                )
            })
            .child(
                v_flex()
                    .id("add-source-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px(px(20.))
                    .pt(px(8.))
                    .pb(px(20.))
                    .child(Self::group(
                        t(cx, "scenes.addSource.tipgg.title"),
                        Some(t(cx, "scenes.addSource.tipgg.note")),
                        true,
                        widgets,
                        cx,
                    ))
                    .children(tipgg_state)
                    .when(!others.is_empty(), |this| {
                        this.child(Self::group(
                            t(cx, "scenes.addSource.groups.existing"),
                            None,
                            false,
                            others,
                            cx,
                        ))
                    })
                    .child(Self::group(
                        t(cx, "scenes.addSource.groups.capture"),
                        None,
                        false,
                        capture,
                        cx,
                    ))
                    .child(Self::group(
                        t(cx, "scenes.addSource.groups.content"),
                        None,
                        false,
                        content,
                        cx,
                    ))
                    .child(
                        div()
                            .mt(px(16.))
                            .text_size(px(13.))
                            .text_color(p.text_2)
                            .child(t(cx, "scenes.addSource.hint")),
                    ),
            );

        let overlay = div()
            .id("add-source-backdrop")
            .w(viewport.width)
            .h(viewport.height)
            .occlude()
            .bg(gpui::black().opacity(0.6))
            .flex()
            .items_center()
            .justify_center()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    this.close(cx);
                }
            }))
            .on_click(cx.listener(|this, _, _, cx| this.close(cx)))
            .child(dialog.on_click(|_, _, cx| cx.stop_propagation()));
        deferred(anchored().position(gpui::Point::default()).child(overlay))
            .with_priority(1)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use gpui::{AppContext as _, Modifiers, TestAppContext};

    use super::*;
    use crate::components::testing::start;
    use crate::services::tipgg_api::WidgetFrame;

    fn widget(id: &str, kind: &str, linked: bool) -> StreamggWidget {
        StreamggWidget {
            id: id.into(),
            kind: kind.into(),
            frame: WidgetFrame {
                width: 640,
                height: 360,
            },
            overlay_token: linked.then(|| "token".into()),
        }
    }

    #[gpui::test]
    fn adds_an_account_widget_at_its_own_size_and_offers_only_those_with_a_link(
        cx: &mut TestAppContext,
    ) {
        let dir = start(cx, "add-widget");
        let ui = cx.update(|cx| cx.new(|_| StudioUi::default()));
        let (popup, cx) = cx.add_window_view(|window, cx| AddSource::new(ui, window, cx));
        popup.update(cx, |popup, cx| {
            popup.set_widgets(
                vec![
                    widget("w1", "tip_alert", true),
                    widget("w2", "tip_goal", false),
                ],
                cx,
            )
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("widget-w2").is_some());
        let tile = cx
            .debug_bounds("widget-w1")
            .expect("the linked widget is offered");
        cx.simulate_click(tile.center(), Modifiers::none());
        cx.run_until_parked();
        let added = cx.update(|_, cx| {
            EngineState::global(cx)
                .scenes
                .read(cx)
                .sources
                .iter()
                .any(|source| {
                    source.tipgg_widget == Some(TipggWidget::TipAlert)
                        && source
                            .settings
                            .get(WIDGET_ID_SETTING)
                            .and_then(Value::as_str)
                            == Some("w1")
                })
        });
        assert!(added, "the tip alert is a source with its widget id");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Signed out of TipGG the popup offers the sign-in, and an error stays at the top, above
    /// the groups, however long the list is.
    #[gpui::test]
    fn signed_out_offers_the_sign_in_and_errors_sit_at_the_top(cx: &mut TestAppContext) {
        let dir = start(cx, "add-signed-out");
        let ui = cx.update(|cx| {
            cx.new(|_| StudioUi {
                adding: true,
                ..StudioUi::default()
            })
        });
        let (popup, cx) = cx.add_window_view(|window, cx| AddSource::new(ui.clone(), window, cx));
        cx.run_until_parked();
        let sign_in = cx
            .debug_bounds("widgets-sign-in")
            .expect("the sign-in button");
        assert_eq!(sign_in.size.height, gpui::px(44.));

        popup.update(cx, |popup, cx| {
            popup.error = Some("Could not add the source.".into());
            cx.notify();
        });
        cx.run_until_parked();
        let error = cx.debug_bounds("add-source-error").expect("the error");
        let first_group = cx.debug_bounds("kind-display").expect("a capture tile");
        assert!(
            error.bottom() <= first_group.top(),
            "{error:?} {first_group:?}"
        );

        cx.simulate_click(sign_in.center(), Modifiers::none());
        cx.run_until_parked();
        assert!(!ui.read_with(cx, |ui, _| ui.adding), "the popup gives way");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The widgets are made on TipGG in the browser: coming back to the window reads the list
    /// again, with no polling, and the list on screen stays while it does.
    #[gpui::test]
    fn reads_the_widgets_again_when_the_window_regains_focus(cx: &mut TestAppContext) {
        use crate::components::tipgg::TipggSession;
        use crate::services::tipgg_auth::{AccountStatus, TipggAccount};

        let dir = start(cx, "add-widgets-focus");
        let session = cx.update(TipggSession::global);
        session.update(cx, |session, cx| {
            session.account = Some(TipggAccount {
                status: AccountStatus::SignedIn,
                handle: Some("raka".into()),
                display_name: None,
                page_url: None,
                page_published: false,
                pairing: None,
                sign_in_failure: None,
                offline: false,
            });
            cx.notify();
        });
        let ui = cx.update(|cx| cx.new(|_| StudioUi::default()));
        let (popup, cx) = cx.add_window_view(|window, cx| AddSource::new(ui, window, cx));
        let loads = |popup: &Entity<AddSource>, cx: &mut gpui::VisualTestContext| {
            popup.read_with(cx, |popup, _| popup.loads)
        };
        assert_eq!(loads(&popup, cx), 1, "opening reads the list");
        popup.update(cx, |popup, cx| {
            popup.set_widgets(vec![widget("w1", "tip_alert", true)], cx)
        });
        cx.run_until_parked();

        // Another window takes the focus: nothing is read while this one is behind.
        cx.update(|_, cx| {
            cx.open_window(gpui::WindowOptions::default(), |_, cx| {
                cx.new(|_| gpui::Empty)
            })
            .detach();
        });
        cx.run_until_parked();
        assert_eq!(loads(&popup, cx), 1);

        // Back in this window: read once more, and the tile stays while it is read.
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        assert_eq!(loads(&popup, cx), 2);
        assert!(cx.debug_bounds("widget-w1").is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// macOS asks for the camera when a camera source is added (only the request is recorded in a
    /// test), and asks nothing for a source that needs no device.
    #[cfg(target_os = "macos")]
    #[gpui::test]
    fn adding_a_camera_asks_for_the_camera(cx: &mut TestAppContext) {
        use crate::platform::media_access::{Asked, Media};

        let dir = start(cx, "add-camera");
        let ui = cx.update(|cx| cx.new(|_| StudioUi::default()));
        let (_popup, cx) = cx.add_window_view(|window, cx| AddSource::new(ui, window, cx));
        cx.run_until_parked();
        let asked = |cx: &mut gpui::VisualTestContext| {
            cx.update(|_, cx| cx.try_global::<Asked>().map(|asked| asked.0.clone()))
                .unwrap_or_default()
        };
        let text = cx.debug_bounds("kind-text").expect("the text tile");
        cx.simulate_click(text.center(), Modifiers::none());
        cx.run_until_parked();
        assert_eq!(asked(cx), vec![]);
        let camera = cx.debug_bounds("kind-camera").expect("the camera tile");
        cx.simulate_click(camera.center(), Modifiers::none());
        cx.run_until_parked();
        assert_eq!(asked(cx), vec![Media::Camera]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
