//! The dialogs over the Studio about one source: its properties, and its video filters ("Advanced
//! filters"). Both show the source live beside its settings. Every change reaches the engine at
//! once, so it shows in the picture and on the canvas; Apply keeps what was changed, and Cancel,
//! Escape and the close button put it all back.
//!
//! The dialog is part of the main window, not a window of its own: Windows draws previews in one
//! window at a time, and the source's sits beneath this one's content like the Studio's own.

use std::cell::Cell;
use std::rc::Rc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Context, DispatchPhase, Entity, FocusHandle,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, Pixels, Point, Render, Role, SharedString,
    StatefulInteractiveElement as _, Styled, Subscription, Window, div, point, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{FocusTrapElement as _, h_flex, v_flex};
use streamgg_engine::{CanvasKind, Filter, ItemId, PreviewKind, SceneId, Source};

use super::canvas::{canvas_listener, measure};
use super::engine;
use super::properties::{Changed, PropertiesPanel};
use super::source_file::{AUDIO_ONLY, draws_nothing};
use super::ui::StudioUi;
use crate::components::{ErrorLine, error_text, keyboard_stop};
use crate::i18n::{t, t_args};
use crate::preview::native_preview;
use crate::screens::mixer::FilterChain;
use crate::services::engine::EngineService;
use crate::state::EngineState;
use crate::theme::{CONTROL_HEIGHT, DISPLAY, Palette};

/// The dialog's width at first, with a picture and without one; it starts as tall as the Studio
/// lets it be.
const WIDTH: f32 = 1080.;
const WIDTH_NO_PICTURE: f32 = 560.;
/// The smallest size the corner resizes it to.
const MIN_WIDTH: f32 = 320.;
const MIN_HEIGHT: f32 = 320.;
/// The settings beside the picture; in a dialog narrower than this the picture goes on top.
const SETTINGS_WIDTH: f32 = 440.;
const SIDE_BY_SIDE: f32 = 760.;
/// A dialog that is also lower than this has room for the settings only.
const STACKED_HEIGHT: f32 = 500.;
/// The dialog keeps this far inside the Studio area.
const MARGIN: f32 = 16.;
/// How far an arrow key moves the focused title bar.
const KEY_STEP: f32 = 10.;

enum Body {
    Properties(Entity<PropertiesPanel>),
    Filters(Entity<FilterChain>),
}

pub struct SourceDialog {
    ui: Entity<StudioUi>,
    scene: SceneId,
    item: ItemId,
    canvas: CanvasKind,
    /// The source as it was when the dialog opened.
    before: Source,
    body: Body,
    /// Focused when the dialog opens, so Escape works before anything in it was clicked.
    focus: FocusHandle,
    /// What had the focus before; it gets it back.
    returns_to: Option<FocusHandle>,
    /// The Studio area the dialog floats in, as last drawn.
    area: Rc<Cell<gpui::Size<Pixels>>>,
    /// While the title bar drags the dialog: where the pointer and the dialog started.
    moving: Option<(Point<Pixels>, Point<Pixels>)>,
    /// While the corner resizes the dialog: where the pointer started and the dialog's size then.
    resizing: Option<(Point<Pixels>, gpui::Size<Pixels>)>,
    _subscriptions: [Subscription; 2],
}

/// The dialog's size in an `area`-sized Studio, the one asked for (`first` wide when `None`)
/// kept between the smallest size and the area less its margins.
fn dialog_size(
    area: gpui::Size<Pixels>,
    asked: Option<gpui::Size<Pixels>>,
    first: f32,
) -> gpui::Size<Pixels> {
    let room = gpui::size(area.width - px(2. * MARGIN), area.height - px(2. * MARGIN));
    let asked = asked.unwrap_or(gpui::size(px(first), room.height));
    let fit = |value: Pixels, least: f32, room: Pixels| value.max(px(least)).min(room).max(px(0.));
    gpui::size(
        fit(asked.width, MIN_WIDTH, room.width),
        fit(asked.height, MIN_HEIGHT, room.height),
    )
}

/// Where a `size` dialog asked to be `at` (centred when `None`) stays inside `area`.
fn dialog_origin(
    at: Option<Point<Pixels>>,
    area: gpui::Size<Pixels>,
    size: gpui::Size<Pixels>,
) -> Point<Pixels> {
    let at = at.unwrap_or(point(
        (area.width - size.width) / 2.,
        (area.height - size.height) / 2.,
    ));
    let clamp = |value: Pixels, room: Pixels| value.min(room - px(MARGIN)).max(px(MARGIN));
    point(
        clamp(at.x, area.width - size.width),
        clamp(at.y, area.height - size.height),
    )
}

/// The chain with the video filters of `before` and the audio filters of `now`, which this dialog
/// does not touch: the Mixer may have changed them meanwhile. A filter of an unknown kind counts
/// as video, as in the list.
fn restored(before: Vec<Filter>, now: Vec<Filter>) -> Vec<Filter> {
    let is_audio = |filter: &Filter| filter.kind.is_audio() == Some(true);
    let mut audio = now.into_iter().filter(is_audio);
    let mut chain: Vec<Filter> = before
        .into_iter()
        .filter_map(|filter| match is_audio(&filter) {
            true => audio.next(),
            false => Some(filter),
        })
        .collect();
    chain.extend(audio);
    chain
}

impl SourceDialog {
    /// The properties of `source`, which `item` of `scene` shows, or with `filters` its video
    /// filters; a source that draws nothing has none, and opens its properties.
    pub fn new(
        ui: Entity<StudioUi>,
        (scene, item): (SceneId, ItemId),
        canvas: CanvasKind,
        source: Source,
        filters: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let scenes = EngineState::global(cx).scenes.clone();
        let mirror = cx.observe(&scenes, |_, _, cx| cx.notify());
        let (body, shown) = if filters && !draws_nothing(source.kind, &source.settings) {
            let chain = cx.new(|cx| FilterChain::new(source.id, false, false, window, cx));
            let shown = cx.observe(&chain, |_, _, cx| cx.notify());
            (Body::Filters(chain), shown)
        } else {
            // The picture has the shape set here.
            let _ = engine(cx, |engine| {
                engine.show_shape(Some((scene, item, canvas)));
                Ok(())
            });
            let panel = cx.new(|cx| {
                PropertiesPanel::new(ui.clone(), scene, item, canvas, &source, window, cx)
            });
            let shown = cx.observe(&panel, |_, _, cx| cx.notify());
            (Body::Properties(panel), shown)
        };
        // The mirror can be a moment behind the engine; Cancel goes back to what the engine had.
        let now = EngineService::global(cx).with(|engine| {
            let mut sources = engine.sources().iter();
            Ok(sources.find(|each| each.id == source.id).cloned())
        });
        let before = now.ok().flatten().unwrap_or(source);
        let returns_to = window.focused(cx);
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        Self {
            ui,
            scene,
            item,
            canvas,
            before,
            body,
            focus,
            returns_to,
            area: Rc::default(),
            moving: None,
            resizing: None,
            _subscriptions: [mirror, shown],
        }
    }

    /// The item the dialog is about.
    pub fn target(&self) -> (SceneId, ItemId) {
        (self.scene, self.item)
    }

    fn source(&self, cx: &App) -> Option<Source> {
        let mirror = EngineState::global(cx).scenes.read(cx);
        let mut sources = mirror.sources.iter();
        sources.find(|each| each.id == self.before.id).cloned()
    }

    /// Keeps every change, with what is typed but not yet sent. A refused one keeps the dialog
    /// open with the reason.
    fn apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let done = match &self.body {
            Body::Properties(panel) => panel.update(cx, |panel, cx| panel.apply(cx)),
            Body::Filters(chain) => chain.update(cx, |chain, cx| chain.apply(cx)),
        };
        if done {
            self.close(window, cx);
        }
    }

    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.put_back(cx);
        self.close(window, cx);
    }

    /// Puts back everything the dialog changed, in one step.
    pub fn put_back(&mut self, cx: &mut Context<Self>) {
        Self::end_shape(cx);
        let changed = match &self.body {
            Body::Properties(panel) => panel.update(cx, |panel, _| panel.discard()),
            Body::Filters(chain) => {
                chain.update(cx, |chain, _| chain.discard());
                Changed::default()
            }
        };
        let (scene, item, before) = (self.scene, self.item, self.before.clone());
        // Each on its own: one that is refused (the vertical canvas was turned off meanwhile)
        // leaves the others to go back.
        let placed = changed.transform.map_or(Ok(()), |(canvas, transform)| {
            engine(cx, |engine| {
                engine.set_item_transform(scene, item, canvas, transform)
            })
        });
        let shaped = changed.shape.map_or(Ok(()), |shape| {
            engine(cx, |engine| engine.set_item_shape(scene, item, shape))
        });
        let restored = engine(cx, |engine| {
            let mut sources = engine.sources().iter();
            let Some(now) = sources.find(|each| each.id == before.id).cloned() else {
                return Ok(());
            };
            // The mixer stays usable behind the dialog: its volume, its filters and a name given
            // there are not ours.
            let mut back = now.clone();
            if let Some(name) = changed.name {
                back.name = name;
            }
            back.settings = before.settings;
            back.filters = restored(before.filters, back.filters);
            if changed.channel_lost {
                back.audio = before.audio;
            }
            if back == now {
                return Ok(());
            }
            engine.restore_source(back)
        });
        if let Err(error) = placed.and(shaped).and(restored) {
            let error = error_text(cx, &error);
            self.ui.update(cx, |ui, _| ui.error = Some(error));
        }
    }

    fn end_shape(cx: &App) {
        let _ = engine(cx, |engine| {
            engine.show_shape(None);
            Ok(())
        });
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        Self::end_shape(cx);
        self.ui.update(cx, |ui, cx| {
            ui.properties = None;
            cx.notify();
        });
        if let Some(focus) = self.returns_to.take() {
            window.focus(&focus, cx);
        }
    }

    /// Moves the dialog to `at` in the Studio area; it stays there for the next one too.
    fn move_to(&mut self, at: Point<Pixels>, cx: &mut Context<Self>) {
        let at = dialog_origin(Some(at), self.area.get(), self.size(cx));
        self.ui.update(cx, |ui, cx| {
            ui.properties_at = Some(at);
            cx.notify();
        });
    }

    /// Resizes the dialog to `size`; the next one opens at that size too.
    fn resize_to(&mut self, size: gpui::Size<Pixels>, cx: &mut Context<Self>) {
        let size = dialog_size(self.area.get(), Some(size), WIDTH);
        self.ui.update(cx, |ui, cx| {
            ui.properties_size = Some(size);
            cx.notify();
        });
    }

    fn size(&self, cx: &App) -> gpui::Size<Pixels> {
        let first = if draws_nothing(self.before.kind, &self.before.settings) {
            WIDTH_NO_PICTURE
        } else {
            WIDTH
        };
        dialog_size(self.area.get(), self.ui.read(cx).properties_size, first)
    }

    /// Where the dialog is now in the Studio area.
    fn origin(&self, cx: &App) -> Point<Pixels> {
        let at = self.ui.read(cx).properties_at;
        dialog_origin(at, self.area.get(), self.size(cx))
    }

    /// The source live, on black; why there is no picture where there is none.
    fn picture(&self, cx: &App) -> gpui::Div {
        let engine = EngineState::global(cx);
        let id = self.before.id;
        let cannot_run = engine.scenes.read(cx).unavailable_sources.contains(&id);
        let why = if engine.outputs.read(cx).media_backend {
            "studio.properties.noPicture"
        } else {
            "studio.preview.noBackend"
        };
        let nothing = div()
            .debug_selector(|| "source-preview-none".into())
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .p(px(16.))
            .text_size(px(12.))
            .text_center()
            .text_color(gpui::white().opacity(0.8))
            .child(t(cx, why));
        div()
            .debug_selector(|| "source-preview".into())
            .relative()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .overflow_hidden()
            .bg(gpui::black())
            .child(div().absolute().inset_0().child(if cannot_run {
                nothing.into_any_element()
            } else {
                native_preview(PreviewKind::Source(id))
                    .fallback(nothing)
                    .into_any_element()
            }))
    }

    /// The picture and the settings: side by side, or the picture on top in a narrow dialog.
    fn content(&self, source: &Source, size: gpui::Size<Pixels>, cx: &App) -> gpui::Div {
        let p = Palette::global(cx);
        let settings = v_flex()
            .id("properties-body")
            .debug_selector(|| "properties-body".into())
            .min_h_0()
            .min_w_0()
            .overflow_y_scroll()
            .px(px(20.))
            .py(px(16.))
            .child(match &self.body {
                Body::Properties(panel) => panel.clone().into_any_element(),
                Body::Filters(chain) => chain.clone().into_any_element(),
            });
        let content = div().flex().flex_1().min_h_0();
        let small = size.width < px(SIDE_BY_SIDE) && size.height < px(STACKED_HEIGHT);
        if small || draws_nothing(source.kind, &source.settings) {
            return content.child(settings.flex_1());
        }
        let picture = match self.body {
            Body::Properties(_) => v_flex().child(self.picture(cx)).child(
                div()
                    .flex_none()
                    .px(px(16.))
                    .py(px(8.))
                    .text_size(px(12.))
                    .text_color(p.text_2)
                    .child(t(cx, "studio.properties.pictureNote")),
            ),
            Body::Filters(_) => v_flex()
                .p(px(16.))
                .child(self.picture(cx).border_1().border_color(p.border)),
        };
        if size.width < px(SIDE_BY_SIDE) {
            return content
                .flex_col()
                .child(
                    picture
                        .flex_none()
                        .h(size.height * 0.35)
                        .border_b_1()
                        .border_color(p.border),
                )
                .child(settings.flex_1());
        }
        let picture = picture.flex_1().min_w_0().min_h_0().h_full();
        let settings = settings.flex_none().w(px(SETTINGS_WIDTH)).h_full();
        match self.body {
            Body::Properties(_) => content
                .child(picture.border_r_1().border_color(p.border))
                .child(settings),
            Body::Filters(_) => content.child(settings.pr_0()).child(picture),
        }
    }

    /// While the title bar drags the dialog or the corner resizes it, every move and the release
    /// count, wherever the pointer is.
    fn pointer(&self, cx: &Context<Self>) -> Option<impl IntoElement + use<>> {
        (self.moving.is_some() || self.resizing.is_some()).then(|| {
            let this = cx.entity().downgrade();
            canvas_listener(move |window| {
                let moved = this.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                    if phase != DispatchPhase::Bubble {
                        return;
                    }
                    moved
                        .update(cx, |dialog, cx| {
                            if event.pressed_button != Some(MouseButton::Left) {
                                (dialog.moving, dialog.resizing) = (None, None);
                                cx.notify();
                                return;
                            }
                            if let Some((pointer, from)) = dialog.moving {
                                dialog.move_to(from + (event.position - pointer), cx);
                            } else if let Some((pointer, from)) = dialog.resizing {
                                let by = event.position - pointer;
                                let size = gpui::size(from.width + by.x, from.height + by.y);
                                dialog.resize_to(size, cx);
                            }
                        })
                        .ok();
                });
                let released = this.clone();
                window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
                    if phase == DispatchPhase::Bubble {
                        released
                            .update(cx, |dialog, cx| {
                                (dialog.moving, dialog.resizing) = (None, None);
                                cx.notify();
                            })
                            .ok();
                    }
                });
            })
        })
    }

    fn title_bar(
        &self,
        title: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let p = *Palette::global(cx);
        let origin = self.origin(cx);
        let scene = {
            let mirror = EngineState::global(cx).scenes.read(cx);
            let mut scenes = mirror.scenes.iter();
            scenes.find(|scene| scene.id == self.scene)
        }
        .map(|scene| scene.name.clone())
        .unwrap_or_default();
        // The filters are the source's own, the same wherever it shows.
        let place = matches!(self.body, Body::Properties(_)).then(|| {
            let key = match self.canvas {
                CanvasKind::Horizontal => "studio.properties.inHorizontal",
                CanvasKind::Vertical => "studio.properties.inVertical",
            };
            t_args(cx, key, &[("scene", &scene)])
        });
        let bar = h_flex()
            .id("properties-title")
            .debug_selector(|| "properties-title".into())
            .flex_none()
            .gap(px(16.))
            .px(px(20.))
            .py(px(12.))
            .bg(p.surface)
            .border_b_1()
            .border_color(p.border)
            .cursor(gpui::CursorStyle::OpenHand)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |dialog, event: &MouseDownEvent, _, cx| {
                    dialog.moving = Some((event.position, origin));
                    cx.notify();
                }),
            )
            // Focused, the arrow keys move the dialog 10px.
            .on_key_down(cx.listener(move |dialog, event: &KeyDownEvent, _, cx| {
                let keystroke = &event.keystroke;
                if keystroke.modifiers.modified() {
                    return;
                }
                let step = px(KEY_STEP);
                let by = match keystroke.key.as_str() {
                    "left" => point(-step, px(0.)),
                    "right" => point(step, px(0.)),
                    "up" => point(px(0.), -step),
                    "down" => point(px(0.), step),
                    _ => return,
                };
                cx.stop_propagation();
                dialog.move_to(origin + by, cx);
            }));
        keyboard_stop(bar, "properties-title", p.accent, window, cx)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .font_family(DISPLAY)
                            .text_size(px(20.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .truncate()
                            .child(title),
                    )
                    .children(
                        place.map(|place| div().text_color(p.text_2).truncate().child(place)),
                    ),
            )
            .child(
                super::dock::icon_button(
                    "close-properties",
                    "close",
                    t(cx, "studio.properties.close"),
                )
                .debug_selector(|| "close-properties".into())
                .on_click(cx.listener(|dialog, _, window, cx| dialog.cancel(window, cx))),
            )
    }

    /// Cancel and Apply, which wrap rather than leave a narrow dialog.
    fn footer(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let p = *Palette::global(cx);
        let (error, removes) = match &self.body {
            Body::Properties(panel) => (panel.read(cx).error(), true),
            // The chain shows its own errors, beside its filters.
            Body::Filters(_) => (None, false),
        };
        // A source that only sounds has nothing here to reset.
        let reset = match &self.body {
            Body::Properties(panel) if !AUDIO_ONLY.contains(&self.before.kind) => {
                Some(panel.clone())
            }
            _ => None,
        };
        let label = |key: &str| t(cx, &format!("scenes.sourceProperties.{key}"));
        h_flex()
            .flex_none()
            .flex_wrap()
            .gap(px(8.))
            .px(px(20.))
            .py(px(12.))
            .border_t_1()
            .border_color(p.border)
            .children(reset.map(|panel| {
                Button::new("reset")
                    .debug_selector(|| "properties-reset".into())
                    .label(t(cx, "studio.properties.reset"))
                    .h(px(CONTROL_HEIGHT))
                    .on_click(move |_, window, cx| {
                        panel.update(cx, |panel, cx| panel.reset(window, cx));
                    })
            }))
            .when(removes, |this| {
                this.child(
                    Button::new("remove-item")
                        .debug_selector(|| "remove-item".into())
                        .danger()
                        // A fixed label: a long name would push the buttons out of the footer; the
                        // confirm names it.
                        .label(t(cx, "studio.properties.remove"))
                        .h(px(CONTROL_HEIGHT))
                        .on_click(cx.listener(|dialog, _, _, cx| {
                            // The Studio opens the confirmation (`StudioUi::removing`).
                            let target = dialog.target();
                            dialog.ui.update(cx, |ui, cx| {
                                ui.removing = Some(target);
                                cx.notify();
                            });
                        })),
                )
            })
            .child(div().flex_1().min_w_0().children(error.map(ErrorLine)))
            .child(
                Button::new("cancel-properties")
                    .debug_selector(|| "cancel-properties".into())
                    .label(label("cancel"))
                    .h(px(CONTROL_HEIGHT))
                    .on_click(cx.listener(|dialog, _, window, cx| dialog.cancel(window, cx))),
            )
            .child(
                Button::new("apply-properties")
                    .debug_selector(|| "apply-properties".into())
                    .primary()
                    .label(label("properties.apply"))
                    .h(px(CONTROL_HEIGHT))
                    .on_click(cx.listener(|dialog, _, window, cx| dialog.apply(window, cx))),
            )
    }

    /// The bottom-right corner, which resizes the dialog.
    fn corner(size: gpui::Size<Pixels>, cx: &Context<Self>) -> impl IntoElement + use<> {
        div()
            .id("properties-resize")
            .debug_selector(|| "properties-resize".into())
            .absolute()
            .right_0()
            .bottom_0()
            .size(px(16.))
            .cursor(gpui::CursorStyle::ResizeUpLeftDownRight)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |dialog, event: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    dialog.resizing = Some((event.position, size));
                    cx.notify();
                }),
            )
    }
}

impl Render for SourceDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let Some(source) = self.source(cx) else {
            return div().into_any_element();
        };
        let key = match self.body {
            Body::Properties(_) => "studio.properties.title",
            Body::Filters(_) => "scenes.filters.advanced",
        };
        let title = t_args(cx, key, &[("name", &source.name)]);
        let (size, origin) = (self.size(cx), self.origin(cx));
        let dialog: AnyElement = v_flex()
            .id("properties")
            .debug_selector(|| "properties".into())
            .role(Role::Dialog)
            .aria_label(title.clone())
            .occlude()
            .absolute()
            .left(origin.x)
            .top(origin.y)
            .w(size.width)
            .h(size.height)
            .bg(p.ground)
            .border_1()
            .border_color(p.border_strong)
            .shadow_lg()
            .on_key_down(cx.listener(|dialog, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    dialog.cancel(window, cx);
                }
            }))
            .child(self.title_bar(title, window, cx))
            .child(self.content(&source, size, cx))
            .child(self.footer(cx))
            .child(Self::corner(size, cx))
            .focus_trap("properties-trap", &self.focus)
            .into_any_element();
        div()
            .absolute()
            .inset_0()
            // The Studio waits behind the dialog, in sight.
            .occlude()
            .bg(gpui::black().opacity(0.4))
            .child(measure(&self.area))
            .child(dialog)
            .children(self.pointer(cx))
            .into_any_element()
    }
}
