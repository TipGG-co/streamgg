//! "Add a source to <scene>", a popup over the Studio: a grid of tiles and a panel about the
//! selected one. Adding a kind creates the source with its defaults in the working scene, centres
//! it when its size is known, selects it, and opens the properties popup for kinds that need a
//! device, window, file or address. Sources the collection already has are added as another item.
//! Signed in to TipGG, the account's widgets that have no source yet are offered too, at their
//! own size.

use std::collections::HashSet;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, FocusHandle, InteractiveElement, IntoElement,
    KeyDownEvent, MouseButton, ParentElement, PathPromptOptions, Pixels, Render, ScrollHandle,
    SharedString, StatefulInteractiveElement as _, Styled, Subscription, Window, anchored,
    deferred, div, px, relative,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{Disableable as _, h_flex, v_flex};
use serde_json::Value;
use streamgg_engine::{
    CanvasKind, Engine, Error, NewSource, SceneId, Settings, Source, SourceId, SourceKind,
    TipggWidget, kind_supported,
};

use super::dock::icon_button;
use super::engine;
use super::source_file::FileKind;
use super::ui::{StudioUi, working_scene};
use crate::app::{Route, navigate};
use crate::components::tipgg::{SessionState, TipggSession, run_async};
use crate::components::{ErrorLine, error_text, icon, unique_name};
use crate::i18n::{t, t_args};
use crate::screens::scenes::transform::center_on_canvas;
use crate::screens::settings;
use crate::services::AppHandle;
use crate::services::tipgg_api::{self, StreamggWidget};
use crate::services::tipgg_widgets::{WIDGET_ID_SETTING, placement};
use crate::state::{EngineState, SceneMirror};
use crate::theme::{CONTROL_HEIGHT, Palette};

/// What the picker offers: a source kind, or Music (a media source limited to audio files).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Offered {
    Kind(SourceKind),
    Music,
}

/// Where a source typically sits on the canvas, as the detail panel draws it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Spot {
    Full,
    Window,
    Corner,
    Top,
    Side,
    Bottom,
    Center,
    /// Heard, not seen.
    Sound,
}

impl Spot {
    /// The shape's left, top, width and height, as fractions of the canvas.
    fn area(self) -> Option<(f32, f32, f32, f32)> {
        Some(match self {
            Self::Full => (0.02, 0.03, 0.96, 0.94),
            Self::Window => (0.14, 0.12, 0.72, 0.76),
            Self::Corner => (0.04, 0.60, 0.30, 0.35),
            Self::Top => (0.30, 0.07, 0.40, 0.28),
            Self::Side => (0.68, 0.10, 0.28, 0.80),
            Self::Bottom => (0.04, 0.78, 0.92, 0.17),
            Self::Center => (0.28, 0.26, 0.44, 0.48),
            Self::Sound => return None,
        })
    }
}

/// A tile of the General section: what it adds, its copy (`scenes.addSource.kinds.<key>` and
/// `kindHelp.<key>`), its icon and where it sits on the canvas.
struct General {
    offered: Offered,
    key: &'static str,
    icon: &'static str,
    spot: Spot,
}

const fn general(offered: Offered, key: &'static str, icon: &'static str, spot: Spot) -> General {
    General {
        offered,
        key,
        icon,
        spot,
    }
}

const fn kind(kind: SourceKind, key: &'static str, icon: &'static str, spot: Spot) -> General {
    general(Offered::Kind(kind), key, icon, spot)
}

/// The General section, in order. A kind joins the picker with a line here.
const GENERAL: &[General] = &[
    kind(SourceKind::Game, "game", "game", Spot::Full),
    kind(SourceKind::Window, "window", "window", Spot::Window),
    kind(SourceKind::Display, "display", "monitor", Spot::Full),
    kind(SourceKind::Camera, "camera", "camera", Spot::Corner),
    kind(
        SourceKind::CaptureCard,
        "captureCard",
        "capture-card",
        Spot::Full,
    ),
    kind(SourceKind::AudioInput, "audioInput", "mic", Spot::Sound),
    kind(
        SourceKind::AudioOutput,
        "audioOutput",
        "headphones",
        Spot::Sound,
    ),
    kind(SourceKind::AppAudio, "appAudio", "app-audio", Spot::Sound),
    kind(SourceKind::Image, "image", "image", Spot::Center),
    kind(SourceKind::Media, "media", "play", Spot::Window),
    general(Offered::Music, "music", "music", Spot::Sound),
    kind(SourceKind::Text, "text", "text", Spot::Bottom),
    kind(SourceKind::Browser, "browser", "globe", Spot::Window),
    kind(SourceKind::Color, "color", "color", Spot::Full),
];

/// The icon and usual place of a TipGG widget.
fn widget_art(widget: TipggWidget) -> (&'static str, Spot) {
    match widget {
        TipggWidget::TipAlert => ("bell", Spot::Top),
        TipggWidget::Goal => ("flag", Spot::Bottom),
        TipggWidget::RecentTips => ("list", Spot::Side),
        TipggWidget::LiveChat => ("chat", Spot::Side),
        TipggWidget::Mediashare => ("mediashare", Spot::Center),
        TipggWidget::Poll => ("chart", Spot::Side),
        TipggWidget::Marathon => ("timer", Spot::Top),
        TipggWidget::SpinWheel => ("wheel", Spot::Center),
        TipggWidget::RunningText => ("ticker", Spot::Bottom),
        TipggWidget::Soundboard => ("pads", Spot::Sound),
        TipggWidget::Leaderboard => ("trophy", Spot::Side),
        TipggWidget::QrCode => ("qr", Spot::Corner),
    }
}

/// What a tile adds.
#[derive(Debug, Clone, PartialEq)]
enum Choice {
    General(Offered),
    /// Another item of a source the collection has.
    Reuse(SourceId),
    /// A widget of the TipGG account, by its id there.
    Widget(String),
}

/// A tile of the grid and what the detail panel says about it.
struct Tile {
    choice: Choice,
    selector: String,
    name: SharedString,
    icon: &'static str,
    spot: Spot,
    help: Option<SharedString>,
    tag: Option<SharedString>,
    /// Why it cannot be added now.
    blocked: Option<SharedString>,
}

/// Room for a name on two lines.
const TILE_HEIGHT: f32 = 56.;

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
    /// The picked tile; see [`Self::selected_at`].
    selected: Option<Choice>,
    scroll: ScrollHandle,
    /// The arrows moved the selection: scroll it into sight on the next draw.
    reveal: bool,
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
        let focus = cx.focus_handle().tab_stop(true);
        let handle = focus.clone();
        window.defer(cx, move |window, cx| window.focus(&handle, cx));
        let activation = cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                this.load_widgets(cx);
            }
        });
        let kind = ui.update(cx, |ui, _| ui.adding_kind.take());
        let mut this = Self {
            ui,
            focus,
            selected: kind.map(|kind| Choice::General(Offered::Kind(kind))),
            scroll: ScrollHandle::new(),
            reveal: kind.is_some(),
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
        let Some(tile) = GENERAL.iter().find(|tile| tile.offered == offered) else {
            return;
        };
        let name = unique_name(
            &t(cx, &format!("scenes.addSource.kinds.{}", tile.key)),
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

    /// A file source starts from its file (the system's open panel first, nothing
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

    /// The tiles of the three sections: the sources the scene does not show yet, General, and the
    /// TipGG widgets.
    fn sections(&self, cx: &App) -> [Vec<Tile>; 3] {
        let mirror = EngineState::global(cx).scenes.read(cx);
        let Some(scene) = working_scene(mirror) else {
            return Default::default();
        };
        let in_scene: HashSet<SourceId> = scene.items.iter().map(|item| item.source).collect();
        let kinds_in_scene: HashSet<SourceKind> = mirror
            .sources
            .iter()
            .filter(|s| in_scene.contains(&s.id))
            .map(|s| s.kind)
            .collect();
        let in_scene_tag = t(cx, "scenes.addSource.inScene");

        let general = GENERAL
            .iter()
            .map(|tile| {
                let key = tile.key;
                let (there, supported) = match tile.offered {
                    Offered::Music => (false, true),
                    Offered::Kind(kind) => (kinds_in_scene.contains(&kind), kind_supported(kind)),
                };
                Tile {
                    choice: Choice::General(tile.offered),
                    selector: format!("kind-{key}"),
                    name: t(cx, &format!("scenes.addSource.kinds.{key}")),
                    icon: tile.icon,
                    spot: tile.spot,
                    help: Some(t(cx, &format!("scenes.addSource.kindHelp.{key}"))),
                    tag: there.then(|| in_scene_tag.clone()),
                    // Only application audio depends on the system's version.
                    blocked: (!supported).then(|| t(cx, "scenes.addSource.needsWindows11")),
                }
            })
            .collect();

        // A source the collection already has, as the tile that adds another item of it.
        let existing = |source: &Source| {
            let there = in_scene.contains(&source.id);
            let (icon, spot) = match source.tipgg_widget {
                Some(kind) => widget_art(kind),
                None => GENERAL
                    .iter()
                    .find(|tile| tile.offered == Offered::Kind(source.kind))
                    .map_or(("overlays", Spot::Center), |tile| (tile.icon, tile.spot)),
            };
            Tile {
                choice: Choice::Reuse(source.id),
                selector: format!("reuse-{}", source.id.0),
                // Names can come from imports or TipGG: text only.
                name: source.name.clone().into(),
                icon,
                spot,
                help: Some(t(cx, "scenes.addSource.existingHelp")),
                tag: there.then(|| in_scene_tag.clone()),
                blocked: there.then(|| t(cx, "scenes.addSource.inSceneHelp")),
            }
        };
        let mut widgets: Vec<Tile> = mirror
            .sources
            .iter()
            .filter(|source| source.tipgg_widget.is_some())
            .map(existing)
            .collect();
        widgets.extend(self.missing(mirror).map(|widget| {
            let kind = TipggWidget::from_tipgg_kind(&widget.kind);
            let (icon, spot) = kind.map_or(("tip", Spot::Center), widget_art);
            let key = kind.map(widget_key);
            Tile {
                choice: Choice::Widget(widget.id.clone()),
                selector: format!("widget-{}", widget.id),
                name: match &key {
                    Some(key) => t(cx, &format!("scenes.addSource.tipgg.kinds.{key}")),
                    // A kind this build does not know: TipGG's own word, as text.
                    None => widget.kind.clone().into(),
                },
                icon,
                spot,
                help: key.map(|key| t(cx, &format!("scenes.addSource.tipgg.help.{key}"))),
                tag: None,
                blocked: if kind.is_none() {
                    Some(t(cx, "scenes.addSource.tipgg.unknownKind"))
                } else {
                    widget
                        .overlay_token
                        .is_none()
                        .then(|| t(cx, "scenes.addSource.tipgg.needsLink"))
                },
            }
        }));
        let others = mirror
            .sources
            .iter()
            .filter(|source| source.tipgg_widget.is_none() && !in_scene.contains(&source.id))
            .map(existing)
            .collect();
        [others, general, widgets]
    }

    /// The account widgets with no source yet. A source names its widget by id; one without
    /// (imported) matches by kind.
    fn missing<'a>(&'a self, mirror: &'a SceneMirror) -> impl Iterator<Item = &'a StreamggWidget> {
        let widgets = match &self.widgets {
            Widgets::Loaded(widgets) => widgets.as_slice(),
            _ => &[],
        };
        widgets.iter().filter(|widget| {
            let local = TipggWidget::from_tipgg_kind(&widget.kind);
            !mirror
                .sources
                .iter()
                .filter(|source| source.tipgg_widget.is_some())
                .any(|source| {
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
    }

    /// Where the selected tile is among `tiles`: the first one until another is picked, and when
    /// the picked one is gone.
    fn selected_at<'a>(&self, mut tiles: impl Iterator<Item = &'a Tile>) -> usize {
        tiles
            .position(|tile| Some(&tile.choice) == self.selected.as_ref())
            .unwrap_or(0)
    }

    /// Adds what the selected tile stands for. Nothing for a tile that cannot be used now.
    fn add(&mut self, cx: &mut Context<Self>) {
        let mut tiles: Vec<Tile> = self.sections(cx).into_iter().flatten().collect();
        if tiles.is_empty() {
            return;
        }
        let tile = tiles.swap_remove(self.selected_at(tiles.iter()));
        if tile.blocked.is_some() {
            return;
        }
        match tile.choice {
            Choice::General(offered) => self.pick(offered, cx),
            Choice::Reuse(source) => self.reuse(source, cx),
            Choice::Widget(id) => {
                let mirror = EngineState::global(cx).scenes.read(cx);
                let widget = self.missing(mirror).find(|widget| widget.id == id).cloned();
                if let Some(widget) = widget
                    && let Some(kind) = TipggWidget::from_tipgg_kind(&widget.kind)
                {
                    self.create_widget(&widget, kind, cx);
                }
            }
        }
    }

    /// Escape closes the popup. The arrows move through the grid, and Enter adds the selected
    /// tile while the grid has the keyboard (a focused button is pressed by Enter itself).
    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        match key {
            "escape" => self.close(cx),
            _ if event.keystroke.modifiers.modified() => return,
            "enter" if self.focus.is_focused(window) => self.add(cx),
            "up" | "down" | "left" | "right" => {
                let sections = self.sections(cx);
                let tiles = || sections.iter().flatten();
                let lengths = sections.each_ref().map(Vec::len);
                let at = step(lengths, self.selected_at(tiles()), key);
                let Some(tile) = tiles().nth(at) else {
                    return;
                };
                self.selected = Some(tile.choice.clone());
                self.reveal = true;
                window.focus(&self.focus, cx);
                cx.notify();
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    fn tile(&self, tile: &Tile, selected: bool, cx: &mut Context<Self>) -> AnyElement {
        let p = *Palette::global(cx);
        let selector = tile.selector.clone();
        let blocked = tile.blocked.is_some();
        let choice = tile.choice.clone();
        let label: SharedString = match &tile.blocked {
            Some(reason) => format!("{}, {reason}", tile.name).into(),
            None => tile.name.clone(),
        };
        // Not `disabled`: a tile that cannot be used is still selected, to read why.
        Button::new(gpui::ElementId::Name(tile.selector.clone().into()))
            .outline()
            .tab_stop(false)
            .aria_selected(selected)
            .accessibility_label(label)
            .debug_selector(move || selector.clone())
            .w_full()
            .min_w_0()
            .h(px(TILE_HEIGHT))
            .px(px(12.))
            // The thicker border says "selected" without colour.
            .when(selected, |this| this.border_2().border_color(p.accent))
            .child(
                h_flex()
                    .w_full()
                    .gap(px(10.))
                    .when(blocked, |this| this.text_color(p.text_3))
                    .child(icon(tile.icon, 20.))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .items_start()
                            .child(
                                div()
                                    .w_full()
                                    .whitespace_normal()
                                    .line_clamp(if tile.tag.is_some() { 1 } else { 2 })
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child(tile.name.clone()),
                            )
                            .children(tile.tag.clone().map(|tag| {
                                div()
                                    .font_family(crate::theme::MONO)
                                    .text_size(px(11.))
                                    .text_color(p.text_3)
                                    .child(tag)
                            })),
                    ),
            )
            .when(blocked, |this| {
                this.child(
                    div()
                        .absolute()
                        .top(px(3.))
                        .right(px(3.))
                        .text_color(p.text_3)
                        .child(icon("lock", 12.)),
                )
            })
            // On the press, not the release: the tile answers at once.
            .on_mouse_down(
                MouseButton::Left,
                cx.listener({
                    let choice = choice.clone();
                    move |this, _, _, cx| {
                        this.selected = Some(choice.clone());
                        cx.notify();
                    }
                }),
            )
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                // The press focused the button; the keys belong to the grid.
                window.focus(&this.focus, cx);
                this.selected = Some(choice.clone());
                if event.click_count() == 2 {
                    this.add(cx);
                }
                cx.notify();
            }))
            .into_any_element()
    }

    /// What TipGG has to say under the widget tiles: signed out, loading, failed, empty, or a
    /// widget without its link.
    fn tipgg_state(&self, widgets: &[Tile], cx: &mut Context<Self>) -> Option<AnyElement> {
        let p = *Palette::global(cx);
        let needs_link = self
            .missing(EngineState::global(cx).scenes.read(cx))
            .any(|widget| widget.overlay_token.is_none());
        let open_studio = |id: &'static str, label: SharedString| {
            Button::new(id)
                .label(label)
                .h(px(CONTROL_HEIGHT))
                .on_click(|_, _, cx| {
                    if let (Some(url), Some(app)) = (
                        crate::services::tipgg_config::studio_url(),
                        AppHandle::try_global(cx),
                    ) {
                        app.open_url(url.as_str());
                    }
                })
        };
        let empty = matches!(self.widgets, Widgets::Loaded(_)) && widgets.is_empty();
        match self.widgets {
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
                            .h(px(CONTROL_HEIGHT))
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
        }
    }
}

impl Render for AddSource {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let mirror = EngineState::global(cx).scenes.read(cx);
        let Some(scene_name) = working_scene(mirror).map(|scene| scene.name.clone()) else {
            return div().into_any_element();
        };
        let sections = self.sections(cx);
        let [others, general, widgets] = &sections;
        let selected = self.selected_at(sections.iter().flatten());
        // General is never empty, so there is always a selected tile.
        let Some(detail) = sections.iter().flatten().nth(selected) else {
            return div().into_any_element();
        };
        let viewport = window.viewport_size();
        let width = px(860.).min(viewport.width - px(48.));
        let detail_width = px(340.).min(width * 0.4);

        // The list's direct children are headings and rows of two tiles, so that the arrow keys
        // can scroll the selected row into sight.
        let mut list: Vec<AnyElement> = Vec::new();
        let mut at = 0;
        let mut selected_row = 0;
        let mut grid = |list: &mut Vec<AnyElement>, tiles: &[Tile], cx: &mut Context<Self>| {
            for row in tiles.chunks(2) {
                if (at..at + row.len()).contains(&selected) {
                    // The first row comes with its heading.
                    selected_row = if at == 0 { 0 } else { list.len() };
                }
                let mut line = div().grid().grid_cols(2).flex_none().gap(px(8.));
                for tile in row {
                    line = line.child(self.tile(tile, at == selected, cx));
                    at += 1;
                }
                list.push(line.into_any_element());
            }
        };
        if !others.is_empty() {
            list.push(heading(
                t(cx, "scenes.addSource.groups.existing"),
                None,
                false,
                cx,
            ));
            grid(&mut list, others, cx);
        }
        list.push(heading(
            t(cx, "scenes.addSource.groups.general"),
            None,
            false,
            cx,
        ));
        grid(&mut list, general, cx);
        list.push(heading(
            t(cx, "scenes.addSource.tipgg.title"),
            Some(t(cx, "scenes.addSource.tipgg.note")),
            true,
            cx,
        ));
        grid(&mut list, widgets, cx);
        list.extend(self.tipgg_state(widgets, cx));
        list.push(
            div()
                .flex_none()
                .mt(px(8.))
                .text_size(px(12.))
                .text_color(p.text_2)
                .child(t(cx, "scenes.addSource.hint"))
                .into_any_element(),
        );
        if std::mem::take(&mut self.reveal) {
            self.scroll.scroll_to_item(selected_row);
        }

        let title = t(cx, "scenes.addSource.title");
        let to_scene = t_args(cx, "scenes.addSource.toScene", &[("scene", &scene_name)]);

        let dialog = v_flex()
            .id("add-source")
            .debug_selector(|| "add-source-dialog".into())
            .track_focus(&self.focus)
            .w(width)
            .h(px(680.).min(viewport.height - px(48.)))
            .bg(p.surface)
            .border_1()
            .border_color(p.border_strong)
            .child(
                h_flex()
                    .flex_none()
                    .gap(px(16.))
                    .px(px(20.))
                    .py(px(12.))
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
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(p.text_2)
                                    .child(to_scene),
                            ),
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
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_stretch()
                    .child(
                        v_flex()
                            .id("add-source-body")
                            .debug_selector(|| "add-source-list".into())
                            .track_scroll(&self.scroll)
                            .overflow_y_scroll()
                            .flex_1()
                            .min_w_0()
                            .gap(px(8.))
                            .px(px(20.))
                            .py(px(12.))
                            .children(list),
                    )
                    .child(detail_panel(detail, detail_width, viewport.height, cx)),
            )
            .child(
                h_flex()
                    .flex_none()
                    .justify_end()
                    .px(px(20.))
                    .py(px(12.))
                    .border_t_1()
                    .border_color(p.border)
                    .child(
                        Button::new("add-source-add")
                            .primary()
                            .label(t(cx, "scenes.addSource.add"))
                            .debug_selector(|| "add-source-add".into())
                            .h(px(CONTROL_HEIGHT))
                            .min_w(px(120.))
                            .disabled(detail.blocked.is_some())
                            .on_click(cx.listener(|this, _, _, cx| this.add(cx))),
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
            .on_key_down(cx.listener(Self::key_down))
            .on_click(cx.listener(|this, _, _, cx| this.close(cx)))
            .child(dialog.on_click(|_, _, cx| cx.stop_propagation()));
        deferred(anchored().position(gpui::Point::default()).child(overlay))
            .with_priority(1)
            .into_any_element()
    }
}

/// The tile an arrow key leads to from tile `at`, in a grid of two columns whose sections, of
/// `lengths` tiles, each start a new row.
fn step(lengths: [usize; 3], at: usize, key: &str) -> usize {
    // Each row as its first tile and its number of tiles.
    let mut rows = Vec::new();
    let mut total = 0;
    for length in lengths {
        rows.extend(
            (0..length)
                .step_by(2)
                .map(|first| (total + first, (length - first).min(2))),
        );
        total += length;
    }
    let Some(row) = rows.iter().position(|(first, len)| at < first + len) else {
        return 0;
    };
    let column = at - rows[row].0;
    let to_row = |row: usize| {
        let (first, len) = rows[row];
        first + column.min(len - 1)
    };
    match key {
        "left" => at.saturating_sub(1),
        "right" => (at + 1).min(total - 1),
        "up" => to_row(row.saturating_sub(1)),
        "down" => to_row((row + 1).min(rows.len() - 1)),
        _ => at,
    }
}

fn heading(title: SharedString, note: Option<SharedString>, tipgg: bool, cx: &App) -> AnyElement {
    let p = Palette::global(cx);
    v_flex()
        .flex_none()
        .pt(px(4.))
        .gap(px(2.))
        .child(
            div()
                .text_size(px(12.))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(if tipgg { p.accent } else { p.text_2 })
                .child(title.to_uppercase()),
        )
        .children(note.map(|note| div().text_size(px(12.)).text_color(p.text_2).child(note)))
        .into_any_element()
}

/// The selected tile: where it sits on the canvas, its name, what it does, and why it cannot be
/// added when it cannot.
fn detail_panel(
    tile: &Tile,
    width: Pixels,
    window_height: Pixels,
    cx: &App,
) -> impl IntoElement + use<> {
    let p = Palette::global(cx);
    // Smaller in a short window, so the text stays in sight.
    let art_width = (width - px(33.)).min(window_height * 0.36);
    v_flex()
        // A new id per tile, so each one starts unscrolled.
        .id(SharedString::from(format!("detail-{}", tile.selector)))
        .debug_selector(|| "add-source-detail".into())
        .flex_none()
        .w(width)
        .overflow_y_scroll()
        .border_l_1()
        .border_color(p.border)
        .p(px(16.))
        .gap(px(12.))
        .child(illustration(tile.icon, tile.spot, art_width, p))
        .child(
            div()
                .flex_none()
                .text_size(px(18.))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child(tile.name.clone()),
        )
        .children(
            tile.help
                .clone()
                .map(|help| div().flex_none().text_color(p.text_2).child(help)),
        )
        .children(tile.blocked.clone().map(|reason| {
            h_flex()
                .flex_none()
                .items_start()
                .gap(px(8.))
                .debug_selector(|| "add-source-blocked".into())
                .child(icon("warning", 16.).text_color(p.pending))
                .child(div().flex_1().min_w_0().child(reason))
        }))
}

/// A 16:9 canvas with the kind's icon on a plain shape where such a source typically sits. A
/// sound has no place on the canvas: it shows as level bars under its icon.
fn illustration(
    name: &'static str,
    spot: Spot,
    width: Pixels,
    p: &Palette,
) -> impl IntoElement + use<> {
    let height = width * 9. / 16.;
    let canvas = div()
        .flex_none()
        .mx_auto()
        .relative()
        .w(width)
        .h(height)
        .bg(p.ground)
        .border_1()
        .border_color(p.border_strong);
    let Some((x, y, w, h)) = spot.area() else {
        const BARS: [f32; 9] = [0.10, 0.18, 0.28, 0.16, 0.34, 0.22, 0.30, 0.14, 0.08];
        return canvas.child(
            v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap(px(12.))
                .text_color(p.accent)
                .child(icon(name, 32.))
                .child(
                    h_flex()
                        .h(height * 0.34)
                        .items_end()
                        .gap(px(4.))
                        .children(BARS.map(|bar| div().w(px(8.)).h(height * bar).bg(p.accent_dim))),
                ),
        );
    };
    canvas.child(
        div()
            .absolute()
            .left(relative(x))
            .top(relative(y))
            .w(relative(w))
            .h(relative(h))
            .flex()
            .items_center()
            .justify_center()
            .bg(p.accent_tint)
            .border_1()
            .border_color(p.accent)
            .text_color(p.accent)
            .child(icon(name, (f32::from(height) * h * 0.6).min(32.))),
    )
}

#[cfg(test)]
mod tests {
    use gpui::{
        AppContext as _, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, ScrollDelta,
        ScrollEvent, TestAppContext, VisualTestContext, point, size,
    };

    use super::*;
    use crate::components::testing::{start, window};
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

    fn popup(
        cx: &mut TestAppContext,
    ) -> (Entity<StudioUi>, Entity<AddSource>, &mut VisualTestContext) {
        let ui = cx.update(|cx| {
            cx.new(|_| StudioUi {
                adding: true,
                ..StudioUi::default()
            })
        });
        let (popup, cx) = cx.add_window_view(|window, cx| AddSource::new(ui.clone(), window, cx));
        cx.run_until_parked();
        (ui, popup, cx)
    }

    fn click(cx: &mut VisualTestContext, selector: &'static str) {
        let bounds = cx.debug_bounds(selector).expect(selector);
        cx.simulate_click(bounds.center(), Modifiers::none());
        cx.run_until_parked();
    }

    /// Scrolls the tiles to their end, where the widgets are.
    fn scroll_down(cx: &mut VisualTestContext) {
        let list = cx.debug_bounds("add-source-list").expect("the tiles");
        cx.simulate_event(ScrollEvent {
            position: list.center(),
            delta: ScrollDelta::Pixels(point(px(0.), px(-4000.))),
            ..Default::default()
        });
        cx.run_until_parked();
    }

    fn sources(cx: &mut VisualTestContext) -> Vec<Source> {
        cx.update(|_, cx| EngineState::global(cx).scenes.read(cx).sources.clone())
    }

    /// The selected tile's name and why it cannot be added.
    fn selected(
        popup: &Entity<AddSource>,
        cx: &mut VisualTestContext,
    ) -> (SharedString, Option<SharedString>) {
        popup.read_with(cx, |popup, cx| {
            let sections = popup.sections(cx);
            let at = popup.selected_at(sections.iter().flatten());
            let tile = sections.iter().flatten().nth(at).expect("a tile");
            (tile.name.clone(), tile.blocked.clone())
        })
    }

    #[gpui::test]
    fn a_click_selects_a_tile_and_add_adds_it(cx: &mut TestAppContext) {
        let dir = start(cx, "add-select");
        let (ui, popup, cx) = popup(cx);
        assert_eq!(selected(&popup, cx).0, "Game", "the first tile");

        click(cx, "kind-color");
        assert_eq!(selected(&popup, cx).0, "Color");
        assert_eq!(sources(cx).len(), 0, "a click only selects");
        assert!(ui.read_with(cx, |ui, _| ui.adding));

        click(cx, "add-source-add");
        assert_eq!(sources(cx)[0].kind, SourceKind::Color);
        assert!(!ui.read_with(cx, |ui, _| ui.adding));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn a_double_click_adds_the_tile(cx: &mut TestAppContext) {
        let dir = start(cx, "add-double");
        let (ui, _popup, cx) = popup(cx);
        let position = cx.debug_bounds("kind-color").expect("the tile").center();
        for click_count in [1, 2] {
            cx.simulate_event(MouseDownEvent {
                position,
                button: MouseButton::Left,
                click_count,
                ..Default::default()
            });
            cx.simulate_event(MouseUpEvent {
                position,
                button: MouseButton::Left,
                click_count,
                ..Default::default()
            });
            cx.run_until_parked();
        }
        assert_eq!(sources(cx).len(), 1, "one source for the two clicks");
        assert!(!ui.read_with(cx, |ui, _| ui.adding));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// What the user made before comes first, in tiles as wide as the rest.
    #[gpui::test]
    fn sources_the_scene_does_not_show_come_first(cx: &mut TestAppContext) {
        let dir = start(cx, "add-existing");
        let (_ui, popup, cx) = popup(cx);
        click(cx, "kind-color");
        click(cx, "add-source-add");
        let color = sources(cx)[0].id;
        let reuse: &'static str = format!("reuse-{}", color.0).leak();
        assert!(cx.debug_bounds(reuse).is_none(), "the scene shows it");

        cx.update(|_, cx| {
            let scenes = EngineState::global(cx).scenes.clone();
            scenes.update(cx, |mirror, cx| {
                for scene in &mut mirror.scenes {
                    scene.items.clear();
                }
                cx.notify();
            });
            popup.update(cx, |_, cx| cx.notify());
        });
        cx.run_until_parked();
        let tile = cx.debug_bounds(reuse).expect("the source's tile");
        let general = cx.debug_bounds("kind-window").expect("a new kind");
        assert!(tile.bottom() <= general.top(), "{tile:?} {general:?}");
        assert_eq!(tile.size.width, general.size.width);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// In the smallest main window: the arrows reach a tile below the fold and scroll it into
    /// sight, Add stays in sight, Enter adds and Escape closes.
    #[gpui::test]
    fn the_keyboard_picks_adds_and_closes(cx: &mut TestAppContext) {
        let dir = start(cx, "add-keys");
        let (ui, popup, cx) = popup(cx);
        cx.simulate_resize(size(px(720.), px(480.)));
        cx.run_until_parked();
        let add = cx.debug_bounds("add-source-add").expect("Add");
        assert!(
            add.bottom() <= px(480.) && add.right() <= px(720.),
            "{add:?}"
        );

        cx.simulate_keystrokes("right down down down down down down");
        cx.run_until_parked();
        assert_eq!(selected(&popup, cx).0, "Color");
        let list = cx.debug_bounds("add-source-list").expect("the tiles");
        let tile = cx.debug_bounds("kind-color").expect("the tile");
        assert!(
            tile.top() >= list.top() && tile.bottom() <= list.bottom(),
            "{tile:?} {list:?}"
        );

        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sources(cx)[0].kind, SourceKind::Color);
        assert!(!ui.read_with(cx, |ui, _| ui.adding));

        ui.update(cx, |ui, _| ui.adding = true);
        cx.simulate_keystrokes("escape");
        assert!(!ui.read_with(cx, |ui, _| ui.adding));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Opened over the Studio, as in the app: nothing above the popup takes its keys.
    #[gpui::test]
    fn the_keys_work_over_the_studio(cx: &mut TestAppContext) {
        let dir = start(cx, "add-keys-studio");
        let (_shell, cx) = window(cx, Route::HOME);
        cx.update(|_, cx| crate::screens::scenes::open_add_source(cx));
        for _ in 0..3 {
            cx.run_until_parked();
            cx.update(|window, _| window.refresh());
        }
        assert!(cx.debug_bounds("add-source-dialog").is_some());
        // From Game: two rows down and one right is Camera.
        cx.simulate_keystrokes("down right enter");
        cx.run_until_parked();
        assert_eq!(sources(cx)[0].kind, SourceKind::Camera);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn a_widget_without_a_link_says_why_and_is_not_added(cx: &mut TestAppContext) {
        let dir = start(cx, "add-no-link");
        let (ui, popup, cx) = popup(cx);
        popup.update(cx, |popup, cx| {
            popup.set_widgets(vec![widget("w2", "tip_goal", false)], cx)
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("add-source-blocked").is_none());

        scroll_down(cx);
        click(cx, "widget-w2");
        let (name, why) = selected(&popup, cx);
        assert_eq!(name, "Tip Goal");
        assert_eq!(
            why,
            Some(cx.update(|_, cx| t(cx, "scenes.addSource.tipgg.needsLink")))
        );
        assert!(cx.debug_bounds("add-source-blocked").is_some());

        click(cx, "add-source-add");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert_eq!(sources(cx).len(), 0);
        assert!(ui.read_with(cx, |ui, _| ui.adding));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_arrows_move_through_two_columns_across_sections() {
        // Three tiles, then one, then none: rows [0 1] [2] [3].
        let step = |at, key| step([3, 1, 0], at, key);
        assert_eq!(step(0, "left"), 0);
        assert_eq!(step(0, "right"), 1);
        assert_eq!(step(1, "down"), 2, "the short row");
        assert_eq!(step(2, "down"), 3, "the next section");
        assert_eq!(step(3, "up"), 2);
        assert_eq!(step(3, "right"), 3);
        assert_eq!(step(3, "down"), 3);
        assert_eq!(step(1, "up"), 1);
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
        scroll_down(cx);
        click(cx, "widget-w1");
        click(cx, "add-source-add");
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

        scroll_down(cx);
        let sign_in = cx
            .debug_bounds("widgets-sign-in")
            .expect("the sign-in button");
        assert_eq!(sign_in.size.height, gpui::px(44.));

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
        click(cx, "kind-text");
        click(cx, "add-source-add");
        assert_eq!(asked(cx), vec![]);
        click(cx, "kind-camera");
        click(cx, "add-source-add");
        assert_eq!(asked(cx), vec![Media::Camera]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
