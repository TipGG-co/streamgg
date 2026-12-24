//! First run, step 4: pick a starting layout and build it. "Open the studio" creates
//! the scenes and capture sources through the engine's own operations; a failure is shown here and
//! first run stays unfinished.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, Context, Entity, FocusHandle, InteractiveElement, IntoElement, KeyDownEvent,
    ParentElement, Render, SharedString, StatefulInteractiveElement, Styled, Subscription, Window,
    div, px, relative,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::{Disableable as _, h_flex, v_flex};
use streamgg_engine::{CanvasSize, TipggWidget};

use super::build::{LayoutId, SourceKey, WidgetPick, build_layout, plan, preview_boxes};
use super::frame::{finish, frame};
use super::{Page, Route};
use crate::app::navigate;
use crate::components::error_text::error_text;
use crate::components::icon;
use crate::components::keyboard::{is_press, keyboard_stop};
use crate::components::tipgg::{SessionState, TipggSession, run_async};
use crate::i18n::{t, t_args};
use crate::screens::scenes;
use crate::services::engine::EngineService;
use crate::services::handle::AppHandle;
use crate::services::tipgg_api::{self, StreamggWidget};
use crate::services::tipgg_auth::TipggAuth;
use crate::services::tipgg_config;
use crate::state::EngineState;
use crate::theme::{CONTROL_HEIGHT, Palette};

const FALLBACK: CanvasSize = CanvasSize {
    width: 1920,
    height: 1080,
};

/// The widgets offered here, with the TipGG kind each one is.
const OFFERED: [(&str, &str); 4] = [
    ("alert", "tip_alert"),
    ("goal", "tip_goal"),
    ("chat", "live_chat"),
    ("ticker", "activity_feed"),
];

/// The layouts, then "Import my setup" (OBS or Streamlabs) as the last choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Layout(LayoutId),
    Import,
}

const CHOICES: [Choice; 5] = [
    Choice::Layout(LayoutId::Game),
    Choice::Layout(LayoutId::Chat),
    Choice::Layout(LayoutId::Phone),
    Choice::Layout(LayoutId::Blank),
    Choice::Import,
];

impl Choice {
    fn key(self) -> &'static str {
        match self {
            Self::Layout(id) => id.key(),
            Self::Import => "import",
        }
    }
}

enum Widgets {
    /// Nobody to ask: signed out, or no sign-in service.
    Idle,
    Loading,
    Failed,
    Loaded(Vec<StreamggWidget>),
}

pub struct Layout {
    session: Entity<TipggSession>,
    pick: Choice,
    /// The offered widgets the user ticked off.
    skipped: Vec<&'static str>,
    widgets: Widgets,
    building: bool,
    failure: Option<SharedString>,
    focus: FocusHandle,
    _subscription: Subscription,
}

impl Layout {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let session = TipggSession::global(cx);
        let mut layout = Self {
            _subscription: cx.observe(&session, |this: &mut Layout, _, cx| {
                if matches!(this.widgets, Widgets::Idle) {
                    this.fetch(cx);
                }
                cx.notify();
            }),
            session,
            pick: Choice::Layout(LayoutId::Game),
            skipped: Vec::new(),
            widgets: Widgets::Idle,
            building: false,
            failure: None,
            focus: cx.focus_handle(),
        };
        layout.fetch(cx);
        layout
    }

    /// The account's widgets, read while signed in. Nothing from one account stays for the next.
    fn fetch(&mut self, cx: &mut Context<Self>) {
        if self.session.read(cx).state() != SessionState::SignedIn {
            return;
        }
        let Some(app) = AppHandle::try_global(cx).cloned() else {
            return;
        };
        if app.try_state::<TipggAuth>().is_none() {
            return;
        }
        self.widgets = Widgets::Loading;
        let answer = run_async(async move { tipgg_api::list_widgets(&app).await });
        cx.spawn(async move |this, cx| {
            let result = answer.await;
            this.update(cx, |this, cx| {
                this.set_widgets(result.ok().and_then(Result::ok), cx);
            })
            .ok();
        })
        .detach();
    }

    pub fn set_widgets(&mut self, widgets: Option<Vec<StreamggWidget>>, cx: &mut Context<Self>) {
        self.widgets = widgets.map_or(Widgets::Failed, Widgets::Loaded);
        cx.notify();
    }

    /// The account's widget for an offered kind, when it has an overlay link and so can be placed.
    fn linked(&self, kind: &str) -> Option<&StreamggWidget> {
        match &self.widgets {
            Widgets::Loaded(all) => all
                .iter()
                .find(|widget| widget.kind == kind && widget.overlay_token.is_some()),
            _ => None,
        }
    }

    fn picked(&self) -> Vec<(&'static str, &StreamggWidget)> {
        OFFERED
            .iter()
            .filter(|(offered, _)| !self.skipped.contains(offered))
            .filter_map(|(offered, kind)| self.linked(kind).map(|widget| (*offered, widget)))
            .collect()
    }

    /// Builds the layout and opens the studio; "Import my setup" goes on to the collections.
    pub fn open(&mut self, cx: &mut Context<Self>) {
        let Choice::Layout(id) = self.pick else {
            match finish(cx) {
                Some(message) => self.failure = Some(message.into()),
                None => navigate(Route::Scenes(scenes::Page::Collections), cx),
            }
            return cx.notify();
        };
        let words = |key: &str| t(cx, &format!("firstRun.layout.names.{key}")).to_string();
        let picks: Vec<WidgetPick> = self
            .picked()
            .into_iter()
            .filter_map(|(offered, widget)| {
                Some(WidgetPick {
                    id: widget.id.clone(),
                    frame: Some((widget.frame.width, widget.frame.height)),
                    widget: TipggWidget::from_tipgg_kind(&widget.kind)?,
                    name: t(cx, &format!("firstRun.layout.widgets.{offered}.name")).to_string(),
                })
            })
            .collect();
        let canvas = EngineState::global(cx).scenes.read(cx).canvases.horizontal;
        let canvas = if canvas.width == 0 { FALLBACK } else { canvas };
        self.building = true;
        self.failure = None;
        // Words first, then the engine: the closure holds the engine's lock while it builds.
        let names: Vec<(String, String)> = [
            "starting",
            "brb",
            "ending",
            "cameraOnly",
            "gameplay",
            "chatting",
            "phoneGame",
            "scene",
            "game",
            "camera",
            "phoneScreen",
        ]
        .iter()
        .map(|key| (key.to_string(), words(key)))
        .collect();
        cx.notify();
        // Off the UI thread, so "Building your scenes…" stays alive while the engine builds.
        let service = EngineService::global(cx).clone();
        let built = cx.background_executor().spawn(async move {
            let name = |key: &str| {
                names
                    .iter()
                    .find(|(k, _)| k == key)
                    .map(|(_, v)| v.clone())
                    .unwrap_or_default()
            };
            service.with(|engine| build_layout(engine, id, canvas, &name, &picks))
        });
        cx.spawn(async move |this, cx| {
            let built = built.await;
            this.update(cx, |this, cx| this.built(id, built, cx)).ok();
        })
        .detach();
    }

    fn built(
        &mut self,
        id: LayoutId,
        built: Result<(), streamgg_engine::Error>,
        cx: &mut Context<Self>,
    ) {
        // Only macOS asks for the camera and microphone here.
        #[cfg(not(target_os = "macos"))]
        let _ = id;
        // A failed build may still have made some of the sources.
        #[cfg(target_os = "macos")]
        crate::platform::media_access::request_for_all(
            cx,
            plan(id)
                .iter()
                .flat_map(|scene| scene.items.iter().map(|(source, _)| source.kind())),
        );
        let outcome = match built {
            Err(error) => Err(error_text(cx, &error.into())),
            Ok(()) => match finish(cx) {
                Some(message) => Err(message),
                None => Ok(()),
            },
        };
        self.building = false;
        match outcome {
            Ok(()) => navigate(Route::HOME, cx),
            Err(message) => {
                self.failure = Some(t_args(
                    cx,
                    "firstRun.layout.failed",
                    &[("message", &message)],
                ))
            }
        }
        cx.notify();
    }

    fn toggle_widget(&mut self, offered: &'static str, cx: &mut Context<Self>) {
        match self.skipped.iter().position(|skipped| *skipped == offered) {
            Some(at) => {
                self.skipped.remove(at);
            }
            None => self.skipped.push(offered),
        }
        cx.notify();
    }

    fn arrow(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let step: isize = match event.keystroke.key.as_str() {
            "right" | "down" => 1,
            "left" | "up" => -1,
            _ => return,
        };
        let at = CHOICES
            .iter()
            .position(|choice| *choice == self.pick)
            .unwrap_or(0) as isize;
        self.pick = CHOICES[(at + step).rem_euclid(CHOICES.len() as isize) as usize];
        cx.notify();
    }

    fn card(
        &self,
        choice: Choice,
        p: Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let on = choice == self.pick;
        let key = choice.key();
        let boxes = match choice {
            Choice::Layout(id) => preview_boxes(id),
            Choice::Import => Vec::new(),
        };
        let scenes = match choice {
            Choice::Layout(id) => Some(plan(id).len()),
            Choice::Import => None,
        };
        let card = v_flex()
            .id(SharedString::from(format!("layout-{key}")))
            .debug_selector(move || format!("layout-{key}"))
            .w(px(240.))
            .flex_none()
            .border_1()
            .border_color(if on { p.accent } else { p.border })
            .bg(p.surface)
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.pick = choice;
                cx.notify();
            }))
            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                if is_press(event) {
                    this.pick = choice;
                    cx.notify();
                }
            }))
            .child(
                div()
                    .relative()
                    .h(px(135.))
                    .w_full()
                    .bg(p.ground)
                    .when(choice == Choice::Import, |this| {
                        this.flex()
                            .items_center()
                            .justify_center()
                            .text_color(p.text_2)
                            .child(t(cx, "firstRun.layout.boxes.import"))
                    })
                    .children(boxes.into_iter().map(|(source, at)| {
                        let label = if source == SourceKey::Camera && at.w < 1. {
                            "cam"
                        } else {
                            source.key()
                        };
                        div()
                            .absolute()
                            .left(relative(at.l as f32))
                            .top(relative(at.t as f32))
                            .w(relative(at.w as f32))
                            .h(relative(at.h as f32))
                            .border_1()
                            .border_color(if at.w == 1. {
                                gpui::transparent_black()
                            } else {
                                p.border_strong
                            })
                            .when(source == SourceKey::Camera, |this| {
                                this.bg(p.surface_raised)
                            })
                            .overflow_hidden()
                            // A small box (cam, phone) is only a few dozen px: its label sits centred.
                            .map(|this| {
                                if at.w < 1. {
                                    this.flex().items_center().justify_center().p(px(2.))
                                } else {
                                    this.p(px(8.))
                                }
                            })
                            .font_family(crate::theme::MONO)
                            .text_size(px(10.))
                            .text_color(p.text_2)
                            .child(t(cx, &format!("firstRun.layout.boxes.{label}")))
                    })),
            )
            .child(
                v_flex()
                    .gap(px(4.))
                    .p(px(16.))
                    .min_h(px(88.))
                    .child(
                        h_flex()
                            .justify_between()
                            .child(
                                div()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child(t(cx, &format!("firstRun.layout.layouts.{key}.name"))),
                            )
                            .child(
                                div().text_size(px(12.)).text_color(p.text_2).child(
                                    if on {
                                        Some(t(cx, "firstRun.layout.selected"))
                                    } else {
                                        scenes.map(|count| {
                                            t_args(
                                                cx,
                                                "firstRun.layout.scenes",
                                                &[("count", &count)],
                                            )
                                        })
                                    }
                                    .unwrap_or_default(),
                                ),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.text_2)
                            .child(t(cx, &format!("firstRun.layout.layouts.{key}.note"))),
                    ),
            );
        keyboard_stop(card, format!("layout-{key}-stop"), p.accent, window, cx).into_any_element()
    }
}

impl Render for Layout {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let state = self.session.read(cx).state();
        let signed_in = state == SessionState::SignedIn;
        let picked = self.picked().len();
        let cards: Vec<AnyElement> = CHOICES
            .iter()
            .map(|choice| self.card(*choice, p, window, cx))
            .collect();
        let widget_rows: Vec<AnyElement> = OFFERED
            .iter()
            .map(|(offered, kind)| {
                let usable = self.linked(kind).is_some();
                let on = usable && !self.skipped.contains(offered);
                let offered = *offered;
                let row = h_flex()
                    .id(SharedString::from(format!("widget-{offered}")))
                    .debug_selector(move || format!("widget-{offered}"))
                    .gap(px(12.))
                    .px(px(16.))
                    .py(px(12.))
                    .items_center()
                    .border_1()
                    .border_color(p.border)
                    .bg(p.surface)
                    .when(usable, |this| {
                        this.cursor_pointer()
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.toggle_widget(offered, cx)),
                            )
                            .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                                if is_press(event) {
                                    this.toggle_widget(offered, cx);
                                }
                            }))
                    })
                    .child(
                        div()
                            .size(px(20.))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .border_1()
                            .border_color(if on { p.accent } else { p.border_strong })
                            .bg(if on { p.accent } else { p.ground })
                            .text_color(p.on_accent)
                            .when(on, |this| this.child(icon("check", 14.))),
                    )
                    .child(
                        v_flex()
                            .child(
                                div().child(t(
                                    cx,
                                    &format!("firstRun.layout.widgets.{offered}.name"),
                                )),
                            )
                            .child(div().text_size(px(12.)).text_color(p.text_2).child(
                                if usable {
                                    t(cx, &format!("firstRun.layout.widgets.{offered}.note"))
                                } else {
                                    t(cx, "firstRun.layout.widgets.notLinked")
                                },
                            )),
                    );
                if usable {
                    keyboard_stop(row, format!("widget-{offered}-stop"), p.accent, window, cx)
                        .into_any_element()
                } else {
                    row.into_any_element()
                }
            })
            .collect();
        let reason = match (&self.widgets, signed_in) {
            (_, false) => "firstRun.layout.widgets.signedOut",
            (Widgets::Idle | Widgets::Loading, _) => "firstRun.layout.widgets.loading",
            (Widgets::Failed, _) => "firstRun.layout.widgets.failed",
            (Widgets::Loaded(_), _) => "firstRun.layout.widgets.help",
        };
        let no_alert = signed_in
            && matches!(self.widgets, Widgets::Loaded(_))
            && self.linked("tip_alert").is_none();
        let summary = if self.building {
            t(cx, "firstRun.layout.building")
        } else {
            match self.pick {
                Choice::Import => t(cx, "firstRun.layout.importSummary"),
                Choice::Layout(id) => t_args(
                    cx,
                    "firstRun.layout.summary",
                    &[
                        (
                            "layout",
                            &t(cx, &format!("firstRun.layout.layouts.{}.name", id.key())),
                        ),
                        (
                            "scenes",
                            &t_args(cx, "firstRun.layout.scenes", &[("count", &plan(id).len())]),
                        ),
                        ("widgets", &picked),
                    ],
                ),
            }
        };
        let content = [
            v_flex()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(30.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(t(cx, "firstRun.layout.heading")),
                )
                .child(
                    div()
                        .text_color(p.text_2)
                        .child(t(cx, "firstRun.layout.body")),
                )
                .into_any_element(),
            h_flex()
                .id("layout-choices")
                .debug_selector(|| "layout-choices".into())
                .track_focus(&self.focus)
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| this.arrow(event, cx)))
                .flex_wrap()
                .items_stretch()
                .content_start()
                .gap(px(16.))
                .children(cards)
                .into_any_element(),
            if self.pick == Choice::Import {
                div().into_any_element()
            } else {
                v_flex()
                    .id("layout-widgets")
                    .debug_selector(|| "layout-widgets".into())
                    .gap(px(8.))
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(t(cx, "firstRun.layout.widgets.title")),
                    )
                    .child(h_flex().flex_wrap().gap(px(8.)).children(widget_rows))
                    .child(
                        div()
                            .id("layout-widgets-reason")
                            .debug_selector(|| "layout-widgets-reason".into())
                            .text_size(px(12.))
                            .text_color(p.text_2)
                            .child(t(cx, reason)),
                    )
                    .when(no_alert, |this| {
                        this.child(
                            h_flex()
                                .gap(px(12.))
                                .items_center()
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .child(t(cx, "firstRun.layout.widgets.noAlert")),
                                )
                                .child(
                                    Button::new("open-studio")
                                        .label(t(cx, "firstRun.layout.widgets.openStudio"))
                                        .h(px(CONTROL_HEIGHT))
                                        .on_click(|_, _, cx| {
                                            if let Some(url) = tipgg_config::studio_url() {
                                                crate::platform::browser::open(url.as_str(), cx);
                                            }
                                        }),
                                ),
                        )
                    })
                    .into_any_element()
            },
            h_flex()
                .gap(px(16.))
                .flex_wrap()
                .items_center()
                .child(
                    Button::new("layout-back")
                        .label(t(cx, "firstRun.layout.back"))
                        .h(px(CONTROL_HEIGHT))
                        .debug_selector(|| "layout-back".into())
                        .on_click(|_, _, cx| navigate(Route::FirstRun(Page::AutoSetup), cx)),
                )
                .child(
                    div()
                        .id("layout-summary")
                        .debug_selector(|| "layout-summary".into())
                        .flex_1()
                        .min_w(px(160.))
                        .text_color(p.text_2)
                        .child(summary),
                )
                .child(
                    Button::new("layout-open")
                        .primary()
                        .label(t(
                            cx,
                            if self.pick == Choice::Import {
                                "firstRun.layout.import"
                            } else {
                                "firstRun.layout.open"
                            },
                        ))
                        .h(px(CONTROL_HEIGHT))
                        .disabled(self.building)
                        .debug_selector(|| "layout-open".into())
                        .on_click(cx.listener(|this, _, _, cx| this.open(cx))),
                )
                .into_any_element(),
            div()
                .children(self.failure.clone().map(|message| {
                    div()
                        .id("layout-failure")
                        .debug_selector(|| "layout-failure".into())
                        .text_color(p.danger)
                        .child(message)
                }))
                .into_any_element(),
        ];
        frame(3, t(cx, "firstRun.layout.skip"), content, cx)
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Modifiers, TestAppContext};

    use super::*;
    use crate::app::{Route, Router};
    use crate::components::testing::start;
    use crate::services::db::Store;
    use crate::services::tipgg_api::WidgetFrame;

    fn widget(id: &str, kind: &str, linked: bool) -> StreamggWidget {
        StreamggWidget {
            id: id.into(),
            kind: kind.into(),
            frame: WidgetFrame {
                width: 640,
                height: 360,
            },
            overlay_token: linked.then(|| "token".to_string()),
        }
    }

    #[gpui::test]
    fn builds_the_picked_layout_in_the_engine_and_opens_the_studio(cx: &mut TestAppContext) {
        let dir = start(cx, "layout-build");
        let (layout, cx) = cx.add_window_view(|_, cx| Layout::new(cx));
        // The whole page on screen, so the buttons at its end can be clicked.
        cx.simulate_resize(gpui::size(px(1400.), px(3000.)));
        assert!(
            cx.debug_bounds("layout-game").is_some() && cx.debug_bounds("layout-import").is_some()
        );
        assert!(cx.debug_bounds("layout-widgets").is_some());
        let chat = cx.debug_bounds("layout-chat").unwrap();
        cx.simulate_click(chat.center(), Modifiers::none());
        assert_eq!(
            layout.read_with(cx, |layout, _| layout.pick),
            Choice::Layout(LayoutId::Chat)
        );

        let open = cx.debug_bounds("layout-open").unwrap();
        cx.simulate_click(open.center(), Modifiers::none());
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(50));
        cx.run_until_parked();
        let names: Vec<String> = cx.read(|cx| {
            EngineState::global(cx)
                .scenes
                .read(cx)
                .scenes
                .iter()
                .map(|scene| scene.name.clone())
                .collect()
        });
        assert_eq!(
            names,
            ["Starting soon", "Just chatting", "Be right back", "Ending"]
        );
        assert_eq!(
            cx.read(|cx| Router::global(cx).read(cx).main_route()),
            Route::HOME
        );
        assert!(cx.update(|_, cx| {
            AppHandle::global(cx)
                .state::<Store>()
                .settings()
                .unwrap()
                .general
                .first_run_completed
        }));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn only_widgets_with_an_overlay_link_are_placed_and_they_can_be_ticked_off(
        cx: &mut TestAppContext,
    ) {
        let dir = start(cx, "layout-widgets");
        let (layout, cx) = cx.add_window_view(|_, cx| Layout::new(cx));
        // The whole page on screen, so the buttons at its end can be clicked.
        cx.simulate_resize(gpui::size(px(1400.), px(3000.)));
        layout.update(cx, |layout, cx| {
            layout.set_widgets(
                Some(vec![
                    widget("w1", "tip_alert", true),
                    widget("w2", "tip_goal", false),
                ]),
                cx,
            )
        });
        cx.run_until_parked();
        assert_eq!(
            layout.read_with(cx, |layout, _| layout.picked().len()),
            1,
            "the goal has no overlay link yet"
        );
        let alert = cx.debug_bounds("widget-alert").unwrap();
        cx.simulate_click(alert.center(), Modifiers::none());
        assert_eq!(
            layout.read_with(cx, |layout, _| layout.picked().len()),
            0,
            "ticked off"
        );
        let goal = cx.debug_bounds("widget-goal").unwrap();
        cx.simulate_click(goal.center(), Modifiers::none());
        assert_eq!(
            layout.read_with(cx, |layout, _| layout.picked().len()),
            0,
            "an unlinked widget cannot be picked"
        );

        cx.simulate_click(alert.center(), Modifiers::none());
        let game = cx.debug_bounds("layout-game").unwrap();
        cx.simulate_click(game.center(), Modifiers::none());
        let open = cx.debug_bounds("layout-open").unwrap();
        cx.simulate_click(open.center(), Modifiers::none());
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(50));
        cx.run_until_parked();
        let placed = cx.read(|cx| {
            EngineState::global(cx)
                .scenes
                .read(cx)
                .sources
                .iter()
                .any(|source| source.name == "Tip Alert")
        });
        assert!(placed, "the alert is a source of the main scene");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn the_choices_are_keyboard_stops_that_space_picks(cx: &mut TestAppContext) {
        let dir = start(cx, "layout-tab");
        let (layout, cx) = cx.add_window_view(|_, cx| Layout::new(cx));
        cx.simulate_resize(gpui::size(px(1400.), px(3000.)));
        let first = layout.read_with(cx, |layout, _| layout.pick);
        // The cards come first in the Tab order: within a few presses one other than the
        // picked one has the focus, and Space picks it.
        for _ in 0..6 {
            cx.update(|window, cx| window.focus_next(cx));
            cx.simulate_keystrokes("space");
            if layout.read_with(cx, |layout, _| layout.pick) != first {
                break;
            }
        }
        assert_ne!(layout.read_with(cx, |layout, _| layout.pick), first);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn the_arrow_keys_move_the_choice_and_import_goes_on_to_the_collections(
        cx: &mut TestAppContext,
    ) {
        let dir = start(cx, "layout-arrows");
        let (layout, cx) = cx.add_window_view(|_, cx| Layout::new(cx));
        // The whole page on screen, so the buttons at its end can be clicked.
        cx.simulate_resize(gpui::size(px(1400.), px(3000.)));
        layout.update(cx, |layout, cx| {
            for _ in 0..4 {
                layout.arrow(
                    &KeyDownEvent {
                        keystroke: gpui::Keystroke::parse("right").unwrap(),
                        is_held: false,
                        prefer_character_input: false,
                    },
                    cx,
                );
            }
            assert_eq!(layout.pick, Choice::Import);
            layout.arrow(
                &KeyDownEvent {
                    keystroke: gpui::Keystroke::parse("right").unwrap(),
                    is_held: false,
                    prefer_character_input: false,
                },
                cx,
            );
            assert_eq!(layout.pick, Choice::Layout(LayoutId::Game), "it wraps");
            layout.pick = Choice::Import;
            cx.notify();
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("layout-widgets").is_none(),
            "no widgets to place when importing"
        );
        let open = cx.debug_bounds("layout-open").unwrap();
        cx.simulate_click(open.center(), Modifiers::none());
        assert_eq!(
            cx.read(|cx| Router::global(cx).read(cx).main_route()),
            Route::Scenes(scenes::Page::Collections)
        );
        let scenes = cx.read(|cx| EngineState::global(cx).scenes.read(cx).scenes.len());
        assert_eq!(scenes, 1, "nothing was built");
        let _ = std::fs::remove_dir_all(dir);
    }
}
