//! The Scenes screen: the list of scenes, the selected scene's name and actions, the sources it
//! shows, the one transition and what a scene does on air.
//!
//! The engine keeps the scenes: every button here asks it and the screen follows the scene mirror.
//! Scene and source names come from imports or TipGG and are shown as text only.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AppContext as _, Context, ElementId, Entity, Focusable as _, InteractiveElement as _,
    IntoElement, KeyDownEvent, ParentElement, Render, SharedString,
    StatefulInteractiveElement as _, Styled, Subscription, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::{Disableable as _, Selectable as _, h_flex, v_flex};
use streamgg_engine::{CanvasKind, ItemId, Scene, SceneId, Transition, TransitionKind};

use super::{StudioRequest, open_add_source, open_in_studio};
use crate::components::confirm::{self, Confirm};
use crate::components::{DragLabel, EmptyState, ErrorLine, MonoTag, drop_line, unique_name};
use crate::components::{is_press, keyboard_stop};
use crate::i18n::{t, t_args};
use crate::screens::go_live::is_running;
use crate::screens::mixer::ui::{attempt, icon_button, panel};
use crate::services::AppHandle;
use crate::services::db::Store;
use crate::state::{EngineState, SceneMirror};
use crate::theme::{CONTROL_HEIGHT, Palette};

const TRANSITIONS: [(TransitionKind, &str); 4] = [
    (TransitionKind::Cut, "cut"),
    (TransitionKind::Fade, "fade"),
    (TransitionKind::Stinger, "stinger"),
    (TransitionKind::Move, "move"),
];

/// The "switch to this scene" shortcuts as (scene uuid, shortcut), read from the store once per
/// render rather than once per row.
fn scene_shortcuts(cx: &gpui::App) -> Vec<(String, String)> {
    use crate::services::hotkeys::HotkeyAction;
    let Some(store) = AppHandle::try_global(cx).and_then(|handle| handle.try_state::<Store>())
    else {
        return Vec::new();
    };
    let Ok(settings) = store.hotkey_settings() else {
        return Vec::new();
    };
    settings
        .bindings
        .into_iter()
        .filter_map(|binding| match binding.action {
            HotkeyAction::SwitchScene { scene } => Some((scene, binding.shortcut)),
            _ => None,
        })
        .collect()
}

pub struct Manager {
    pub(super) selected: Option<SceneId>,
    /// The scene name field, and the scene it was filled for.
    name: Entity<InputState>,
    name_for: Option<SceneId>,
    duration: Entity<InputState>,
    stinger: Entity<InputState>,
    /// The transition the two fields above were filled from.
    transition_seen: Option<Transition>,
    error: Option<SharedString>,
    /// What went wrong with the selected scene (rename, delete, transition, its sources), shown
    /// beside them rather than in the left rail.
    pub(super) detail_error: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

impl Manager {
    /// The scene name field, for tests.
    #[cfg(test)]
    pub fn name_input(&self) -> &Entity<InputState> {
        &self.name
    }

    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name = cx.new(|cx| InputState::new(window, cx));
        let duration = cx.new(|cx| InputState::new(window, cx));
        let stinger = cx.new(|cx| InputState::new(window, cx));
        let scenes = EngineState::global(cx).scenes.clone();
        let subscriptions = vec![
            cx.observe(&scenes, |_, _, cx| cx.notify()),
            // Enter or leaving the field commits the name; an empty or unchanged one puts the
            // stored name back.
            cx.subscribe(&name, |manager, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    manager.commit_name(cx);
                }
            }),
            cx.subscribe(&duration, |manager, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    let typed = input.read(cx).value().trim().parse::<u32>().ok();
                    manager.set_duration(typed, cx);
                }
            }),
        ];
        Self {
            selected: None,
            name,
            name_for: None,
            duration,
            stinger,
            transition_seen: None,
            error: None,
            detail_error: None,
            _subscriptions: subscriptions,
        }
    }

    fn mirror(&self, cx: &gpui::App) -> SceneMirror {
        EngineState::global(cx).scenes.read(cx).clone()
    }

    /// The selected scene: the one picked, else the one on air, else the first.
    fn current(&self, mirror: &SceneMirror) -> Option<SceneId> {
        let exists = |id: &SceneId| mirror.scenes.iter().any(|scene| scene.id == *id);
        self.selected
            .filter(exists)
            .or(Some(mirror.studio.program_scene).filter(exists))
            .or_else(|| mirror.scenes.first().map(|scene| scene.id))
    }

    fn commit_name(&mut self, cx: &mut Context<Self>) {
        let mirror = self.mirror(cx);
        let Some(scene) = self
            .current(&mirror)
            .and_then(|id| mirror.scenes.iter().find(|s| s.id == id))
        else {
            return;
        };
        let next = self.name.read(cx).value().trim().to_string();
        if !next.is_empty() && next != scene.name {
            let id = scene.id;
            self.detail_error = attempt(cx, |engine| engine.rename_scene(id, &next)).err();
        } else {
            // Emptied or unchanged: the stored name goes back into the field on the next render.
            self.name_for = None;
        }
        cx.notify();
    }

    fn set_duration(&mut self, typed: Option<u32>, cx: &mut Context<Self>) {
        let mirror = self.mirror(cx);
        let current = mirror.studio.transition.clone();
        match typed {
            Some(duration_ms) if duration_ms != current.duration_ms => {
                self.apply(
                    Transition {
                        duration_ms: duration_ms.min(10_000),
                        ..current
                    },
                    cx,
                );
            }
            _ => self.transition_seen = None,
        }
        cx.notify();
    }

    fn apply(&mut self, transition: Transition, cx: &mut Context<Self>) {
        let result: Result<(), SharedString> = attempt(cx, |engine| {
            engine.set_transition(transition);
            Ok(())
        });
        self.detail_error = result.err();
        cx.notify();
    }

    fn create_blank(&mut self, cx: &mut Context<Self>) {
        let mirror = self.mirror(cx);
        let name = unique_name(
            &t(cx, "scenes.scenes.blankName"),
            mirror.scenes.iter().map(|scene| scene.name.as_str()),
        );
        match attempt(cx, |engine| engine.create_scene(&name)) {
            Ok(id) => {
                self.selected = Some(id);
                self.error = None;
            }
            Err(error) => self.error = Some(error),
        }
        cx.notify();
    }

    /// Asks before deleting `id`; says so when it is the scene on air.
    fn ask_delete(&mut self, id: SceneId, window: &mut Window, cx: &mut Context<Self>) {
        let mirror = self.mirror(cx);
        let Some(scene) = mirror.scenes.iter().find(|scene| scene.id == id) else {
            return;
        };
        let on_air = is_running(EngineState::global(cx).outputs.read(cx).outputs.stream)
            && id == mirror.studio.program_scene;
        let spec = Confirm {
            title: t_args(
                cx,
                "scenes.scenes.confirmDelete.title",
                &[("name", &scene.name)],
            ),
            body: t(
                cx,
                if on_air {
                    "scenes.scenes.confirmDelete.bodyOnAir"
                } else {
                    "scenes.scenes.confirmDelete.body"
                },
            ),
            confirm: t(cx, "scenes.scenes.confirmDelete.confirm"),
            cancel: t(cx, "scenes.scenes.confirmDelete.cancel"),
            destructive: true,
        };
        let this = cx.entity();
        confirm::open(window, cx, spec, move |_, cx| {
            this.update(cx, |manager, cx| {
                manager.detail_error = attempt(cx, |engine| engine.delete_scene(id)).err();
                cx.notify();
            });
        });
    }

    fn duplicate(&mut self, scene: SceneId, cx: &mut Context<Self>) {
        match attempt(cx, |engine| engine.duplicate_scene(scene)) {
            Ok(id) => {
                self.selected = Some(id);
                self.error = None;
            }
            Err(error) => self.error = Some(error),
        }
        cx.notify();
    }

    fn move_scene(&mut self, scene: SceneId, to: usize, cx: &mut Context<Self>) {
        self.error = attempt(cx, |engine| engine.move_scene(scene, to as u32)).err();
        cx.notify();
    }

    fn move_item(&mut self, scene: SceneId, item: ItemId, to: usize, cx: &mut Context<Self>) {
        self.detail_error = attempt(cx, |engine| engine.move_item(scene, item, to as u32)).err();
        cx.notify();
    }

    /// Keeps the fields in step with the engine while nobody types in them.
    fn sync_fields(&mut self, mirror: &SceneMirror, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.current(mirror);
        if self.name_for != current || !self.name.read(cx).focus_handle(cx).is_focused(window) {
            let name = current
                .and_then(|id| mirror.scenes.iter().find(|scene| scene.id == id))
                .map(|scene| scene.name.clone())
                .unwrap_or_default();
            if self.name.read(cx).value() != name {
                self.name
                    .update(cx, |input, cx| input.set_value(name, window, cx));
            }
            self.name_for = current;
        }
        let transition = mirror.studio.transition.clone();
        if self.transition_seen.as_ref() != Some(&transition) {
            let duration = transition.duration_ms.to_string();
            let stored = transition
                .settings
                .get("path")
                .and_then(|path| path.as_str())
                .unwrap_or_default()
                .to_string();
            self.duration
                .update(cx, |input, cx| input.set_value(duration, window, cx));
            self.stinger
                .update(cx, |input, cx| input.set_value(stored, window, cx));
            self.transition_seen = Some(transition);
        }
    }
}

impl Render for Manager {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let mirror = self.mirror(cx);
        self.sync_fields(&mirror, window, cx);
        let selected = self
            .current(&mirror)
            .and_then(|id| mirror.scenes.iter().find(|s| s.id == id))
            .cloned();
        let count = mirror.scenes.len();
        let shortcuts = scene_shortcuts(cx);
        let program = mirror.studio.program_scene;
        let streaming = is_running(EngineState::global(cx).outputs.read(cx).outputs.stream);

        let list = mirror
            .scenes
            .iter()
            .enumerate()
            .map(|(index, scene)| {
                let id = scene.id;
                let on = Some(id) == selected.as_ref().map(|scene| scene.id);
                let tag = if id == mirror.studio.program_scene {
                    Some(t(
                        cx,
                        if streaming {
                            "scenes.scenes.onAirTag"
                        } else {
                            "scenes.scenes.program"
                        },
                    ))
                } else if Some(id) == mirror.studio.preview_scene {
                    Some(t(cx, "scenes.scenes.preview"))
                } else {
                    None
                };
                let name: SharedString = scene.name.clone().into();
                let shortcut = shortcuts
                    .iter()
                    .find(|(uuid, _)| *uuid == scene.uuid)
                    .map(|(_, shortcut)| shortcut.clone());
                let (fg, soft) = if on {
                    (p.ground, p.ground)
                } else {
                    (p.text_soft, p.text_2)
                };
                let drag_name = name.clone();
                h_flex()
                    .id(ElementId::Name(format!("scene-row-{}", id.0).into()))
                    .debug_selector(move || format!("scene-row-{}", id.0))
                    .relative()
                    .min_h(px(CONTROL_HEIGHT))
                    .border_b_1()
                    .border_color(p.surface_raised)
                    .pr(px(12.))
                    .when(on, |this| this.bg(p.text))
                    .on_drag(id, move |_, _, _, cx| {
                        cx.new(|_| DragLabel(drag_name.clone()))
                    })
                    .drag_over::<SceneId>(move |style, dragged, _, cx| {
                        let from = EngineState::global(cx)
                            .scenes
                            .read(cx)
                            .scene_position(*dragged);
                        drop_line(style, from, index, p.accent)
                    })
                    .on_drop(cx.listener(move |manager, dragged: &SceneId, _, cx| {
                        if *dragged != id {
                            manager.move_scene(*dragged, index, cx);
                        }
                    }))
                    .text_color(fg)
                    .child(
                        keyboard_stop(
                            h_flex().id(ElementId::Name(format!("scene-{}", id.0).into())),
                            SharedString::from(format!("scene-focus-{}", id.0)),
                            if on { p.ground } else { p.accent },
                            window,
                            cx,
                        )
                        .on_key_down(cx.listener(move |manager, event, _, cx| {
                            if is_press(event) {
                                manager.selected = Some(id);
                                cx.notify();
                            }
                        }))
                        .debug_selector(move || format!("scene-{}", id.0))
                        .flex_1()
                        .min_w_0()
                        .min_h(px(CONTROL_HEIGHT))
                        .gap(px(12.))
                        .pl(px(16.))
                        .cursor_pointer()
                        .when(on, |this| this.font_weight(gpui::FontWeight::SEMIBOLD))
                        .on_click(cx.listener(move |manager, _, _, cx| {
                            manager.selected = Some(id);
                            cx.notify();
                        }))
                        .child(div().flex_1().truncate().child(name.clone()))
                        .children(tag.map(|tag| {
                            div()
                                .debug_selector(move || {
                                    let on_air = streaming && id == program;
                                    format!(
                                        "scene-{}tag-{}",
                                        if on_air { "on-air-" } else { "" },
                                        id.0
                                    )
                                })
                                .child(MonoTag::new(tag, None))
                        }))
                        .children(
                            shortcut
                                .map(|key| div().text_size(px(12.)).text_color(soft).child(key)),
                        ),
                    )
                    .child(
                        icon_button(
                            ElementId::Name(format!("scene-up-{}", id.0).into()),
                            "chevron-up",
                            t_args(cx, "scenes.scenes.moveUp", &[("name", &name)]),
                        )
                        .disabled(index == 0)
                        .debug_selector(move || format!("scene-up-{}", id.0))
                        .on_click(cx.listener(move |manager, _, _, cx| {
                            manager.move_scene(id, index - 1, cx)
                        })),
                    )
                    .child(
                        icon_button(
                            ElementId::Name(format!("scene-down-{}", id.0).into()),
                            "chevron-down",
                            t_args(cx, "scenes.scenes.moveDown", &[("name", &name)]),
                        )
                        .disabled(index + 1 == count)
                        .debug_selector(move || format!("scene-down-{}", id.0))
                        .on_click(cx.listener(move |manager, _, _, cx| {
                            manager.move_scene(id, index + 1, cx)
                        })),
                    )
            })
            .collect::<Vec<_>>();

        let nav = v_flex()
            .w(px(300.))
            .flex_none()
            .h_full()
            .border_r_1()
            .border_color(p.border)
            .child(
                h_flex()
                    .h(px(CONTROL_HEIGHT))
                    .px(px(16.))
                    .gap(px(12.))
                    .justify_between()
                    .border_b_1()
                    .border_color(p.border)
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(p.text_2)
                            .child(
                                t_args(cx, "scenes.scenes.count", &[("count", &count)])
                                    .to_uppercase(),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.text_2)
                            .child(t(cx, "scenes.scenes.reorderHint")),
                    ),
            )
            .child(v_flex().id("scene-list").overflow_y_scroll().children(list))
            .child(div().flex_1())
            .child(
                v_flex()
                    .gap(px(12.))
                    .p(px(16.))
                    .border_t_1()
                    .border_color(p.border)
                    .child(
                        div()
                            .text_size(px(12.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(p.text_2)
                            .child(t(cx, "scenes.scenes.add").to_uppercase()),
                    )
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .child(
                                Button::new("scene-blank")
                                    .label(t(cx, "scenes.scenes.blank"))
                                    .h(px(CONTROL_HEIGHT))
                                    .flex_1()
                                    .debug_selector(|| "scene-blank".into())
                                    .on_click(
                                        cx.listener(|manager, _, _, cx| manager.create_blank(cx)),
                                    ),
                            )
                            .children(selected.as_ref().map(|scene| {
                                let id = scene.id;
                                Button::new("scene-copy")
                                    .label(t_args(
                                        cx,
                                        "scenes.scenes.copyOf",
                                        &[("name", &scene.name)],
                                    ))
                                    .h(px(CONTROL_HEIGHT))
                                    .flex_1()
                                    .min_w_0()
                                    .debug_selector(|| "scene-copy".into())
                                    .on_click(cx.listener(move |manager, _, _, cx| {
                                        manager.duplicate(id, cx)
                                    }))
                            })),
                    )
                    .children(self.error.clone().map(ErrorLine)),
            );

        let main = match selected {
            Some(scene) => self.scene_detail(&scene, &mirror, window, cx),
            None => EmptyState::new(
                t(cx, "scenes.scenes.emptyTitle"),
                t(cx, "scenes.scenes.emptyBody"),
            )
            .into_any_element(),
        };

        h_flex()
            .id("scenes-manager")
            .debug_selector(|| "screen-scenes".into())
            .size_full()
            .items_stretch()
            .child(nav)
            .child(
                v_flex()
                    .id("scenes-main")
                    .flex_1()
                    .min_w_0()
                    .overflow_y_scroll()
                    .px(px(32.))
                    .pt(px(28.))
                    .pb(px(40.))
                    .child(main),
            )
    }
}

impl Manager {
    /// The selected scene's name, its actions, its sources, the transition and the on-air panel.
    fn scene_detail(
        &mut self,
        scene: &Scene,
        mirror: &SceneMirror,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let p = *Palette::global(cx);
        let id = scene.id;
        let only = mirror.scenes.len() == 1;
        let shown = id
            == mirror
                .studio
                .preview_scene
                .unwrap_or(mirror.studio.program_scene);
        let in_studio_mode = mirror.studio.preview_scene.is_some();

        let reasons: Vec<SharedString> = [
            shown.then(|| {
                t(
                    cx,
                    if in_studio_mode {
                        "scenes.scenes.alreadyInPreview"
                    } else {
                        "scenes.scenes.alreadyOnAir"
                    },
                )
            }),
            only.then(|| t(cx, "scenes.scenes.lastScene")),
        ]
        .into_iter()
        .flatten()
        .collect();

        let actions = h_flex()
            .flex_wrap()
            .gap(px(8.))
            .child(
                Button::new("scene-on-air")
                    .primary()
                    .label(t(
                        cx,
                        if in_studio_mode {
                            "scenes.scenes.showInPreview"
                        } else {
                            "scenes.scenes.goOnAir"
                        },
                    ))
                    .h(px(CONTROL_HEIGHT))
                    .disabled(shown)
                    .debug_selector(|| "scene-on-air".into())
                    .on_click(cx.listener(move |manager, _, _, cx| {
                        manager.detail_error =
                            attempt(cx, |engine| engine.set_current_scene(id)).err();
                        cx.notify();
                    })),
            )
            .child(
                Button::new("scene-duplicate")
                    .icon(gpui_component::Icon::empty().path("icons/copy.svg"))
                    .label(t(cx, "scenes.scenes.duplicate"))
                    .h(px(CONTROL_HEIGHT))
                    .debug_selector(|| "scene-duplicate".into())
                    .on_click(cx.listener(move |manager, _, _, cx| manager.duplicate(id, cx))),
            )
            .child(
                Button::new("scene-delete")
                    .danger()
                    .icon(gpui_component::Icon::empty().path("icons/trash.svg"))
                    .label(t(cx, "scenes.scenes.delete"))
                    .h(px(CONTROL_HEIGHT))
                    .disabled(only)
                    .debug_selector(|| "scene-delete".into())
                    .on_click(cx.listener(move |manager, _, window, cx| {
                        manager.ask_delete(id, window, cx)
                    })),
            );

        let rename = v_flex()
            .gap(px(8.))
            .child(
                div()
                    .text_size(px(12.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(p.text_2)
                    .child(t(cx, "scenes.scenes.rename").to_uppercase()),
            )
            .child(
                div()
                    .w(px(320.))
                    .max_w_full()
                    .capture_key_down(cx.listener(|manager, event: &KeyDownEvent, window, cx| {
                        // Escape puts the stored name back and keeps the field.
                        if event.keystroke.key == "escape" {
                            cx.stop_propagation();
                            manager.name_for = None;
                            manager.sync_fields(&manager.mirror(cx), window, cx);
                        }
                    }))
                    .child(
                        Input::new(&self.name)
                            .aria_label(t(cx, "scenes.scenes.rename"))
                            .min_h(px(CONTROL_HEIGHT)),
                    ),
            );

        let sources = self.sources_panel(scene, mirror, cx);
        let transition = self.transition_panel(mirror, cx);

        v_flex()
            .gap(px(24.))
            .child(
                v_flex()
                    .gap(px(8.))
                    .child(
                        h_flex()
                            .flex_wrap()
                            .items_end()
                            .justify_between()
                            .gap(px(12.))
                            .child(rename)
                            .child(actions),
                    )
                    .children(
                        reasons.into_iter().map(|reason| {
                            div().text_size(px(12.)).text_color(p.text_2).child(reason)
                        }),
                    )
                    .children(self.detail_error.clone().map(|error| {
                        div()
                            .debug_selector(|| "detail-error".into())
                            .child(ErrorLine(error))
                    })),
            )
            .child(
                h_flex()
                    .flex_wrap()
                    .items_start()
                    .gap(px(20.))
                    .child(sources.flex_1().min_w(px(440.)))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w(px(320.))
                            .gap(px(20.))
                            .child(transition),
                    ),
            )
            .into_any_element()
    }

    /// The sources the scene shows, with the canvas size.
    fn sources_panel(
        &mut self,
        scene: &Scene,
        mirror: &SceneMirror,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let p = *Palette::global(cx);
        let scene_id = scene.id;
        let canvas = mirror.canvases.horizontal;
        let count = scene.items.len();
        let rows: Vec<_> = scene
            .items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                let source = mirror
                    .sources
                    .iter()
                    .find(|source| source.id == item.source)?;
                let item_id = item.id;
                let name: SharedString = source.name.clone().into();
                let drag_name = name.clone();
                let visible = item.horizontal.visible;
                let locked = item.locked;
                let unavailable = mirror.unavailable_sources.contains(&source.id);
                let scenes_with = mirror
                    .scenes
                    .iter()
                    .filter(|each| {
                        each.items
                            .iter()
                            .any(|candidate| candidate.source == source.id)
                    })
                    .count();
                Some(
                    h_flex()
                        .id(ElementId::Name(format!("item-{}", item_id.0).into()))
                        .debug_selector(move || format!("item-{}", item_id.0))
                        .min_h(px(44.))
                        .gap(px(16.))
                        .items_center()
                        .border_t_1()
                        .border_color(p.border)
                        .on_drag(item_id, move |_, _, _, cx| {
                            cx.new(|_| DragLabel(drag_name.clone()))
                        })
                        .drag_over::<ItemId>(move |style, dragged, _, cx| {
                            let from = EngineState::global(cx)
                                .scenes
                                .read(cx)
                                .item_position(scene_id, *dragged);
                            drop_line(style, from, index, p.accent)
                        })
                        .on_drop(cx.listener(move |manager, dragged: &ItemId, _, cx| {
                            if *dragged != item_id {
                                manager.move_item(scene_id, *dragged, index, cx);
                            }
                        }))
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .gap(px(8.))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(div().truncate().child(name.clone()))
                                .when(source.tipgg_widget.is_some(), |this| {
                                    this.child(MonoTag::new("TipGG", None))
                                })
                                .when(unavailable, |this| {
                                    let source = source.id;
                                    this.child(
                                        div()
                                            .debug_selector(move || {
                                                format!("unavailable-{}", source.0)
                                            })
                                            .child(MonoTag::new(
                                                t(cx, "common.sourceUnavailable.tag"),
                                                Some(p.pending),
                                            )),
                                    )
                                })
                                .when(!visible, |this| {
                                    this.child(MonoTag::new(t(cx, "scenes.scenes.hidden"), None))
                                }),
                        )
                        .child(div().text_size(px(12.)).text_color(p.text_2).child(t(
                            cx,
                            if scenes_with > 1 {
                                "scenes.scenes.shared"
                            } else {
                                "scenes.scenes.thisSceneOnly"
                            },
                        )))
                        .child(
                            h_flex()
                                .child({
                                    let button = icon_button(
                                        ElementId::Name(format!("visible-{}", item_id.0).into()),
                                        if visible { "eye" } else { "eye-off" },
                                        t_args(cx, "scenes.scenes.visibility", &[("name", &name)]),
                                    )
                                    .debug_selector(move || format!("visible-{}", item_id.0))
                                    .on_click(cx.listener(move |manager, _, _, cx| {
                                        manager.detail_error = attempt(cx, |engine| {
                                            engine.set_item_visible(
                                                scene_id,
                                                item_id,
                                                CanvasKind::Horizontal,
                                                !visible,
                                            )
                                        })
                                        .err();
                                        cx.notify();
                                    }));
                                    // The pressed state is also in the icon; the selected style marks it.
                                    if visible {
                                        button.selected(true)
                                    } else {
                                        button
                                    }
                                })
                                .child({
                                    let button = icon_button(
                                        ElementId::Name(format!("lock-{}", item_id.0).into()),
                                        if locked { "lock" } else { "lock-open" },
                                        t_args(cx, "scenes.scenes.lockItem", &[("name", &name)]),
                                    )
                                    .debug_selector(move || format!("lock-{}", item_id.0))
                                    .on_click(cx.listener(move |manager, _, _, cx| {
                                        manager.detail_error = attempt(cx, |engine| {
                                            engine.set_item_locked(scene_id, item_id, !locked)
                                        })
                                        .err();
                                        cx.notify();
                                    }));
                                    if locked {
                                        button.selected(true)
                                    } else {
                                        button
                                    }
                                })
                                .child(
                                    icon_button(
                                        ElementId::Name(format!("item-up-{}", item_id.0).into()),
                                        "chevron-up",
                                        t_args(cx, "scenes.scenes.moveItemUp", &[("name", &name)]),
                                    )
                                    .disabled(index == 0)
                                    .debug_selector(move || format!("item-up-{}", item_id.0))
                                    .on_click(cx.listener(
                                        move |manager, _, _, cx| {
                                            manager.move_item(scene_id, item_id, index - 1, cx)
                                        },
                                    )),
                                )
                                .child(
                                    icon_button(
                                        ElementId::Name(format!("item-down-{}", item_id.0).into()),
                                        "chevron-down",
                                        t_args(
                                            cx,
                                            "scenes.scenes.moveItemDown",
                                            &[("name", &name)],
                                        ),
                                    )
                                    .disabled(index + 1 == count)
                                    .debug_selector(move || format!("item-down-{}", item_id.0))
                                    .on_click(cx.listener(
                                        move |manager, _, _, cx| {
                                            manager.move_item(scene_id, item_id, index + 1, cx)
                                        },
                                    )),
                                ),
                        )
                        .child(
                            Button::new(ElementId::Name(format!("edit-{}", item_id.0).into()))
                                .link()
                                .label(t(cx, "scenes.scenes.editShort"))
                                .accessibility_label(t_args(
                                    cx,
                                    "scenes.scenes.edit",
                                    &[("name", &name)],
                                ))
                                .debug_selector(move || format!("edit-{}", item_id.0))
                                .on_click(move |_, _, cx| {
                                    open_in_studio(
                                        StudioRequest::Properties(Some((scene_id, item_id))),
                                        cx,
                                    )
                                }),
                        ),
                )
            })
            .collect();

        let heading = |text: SharedString| {
            div()
                .text_size(px(12.))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(p.text_2)
                .child(text.to_uppercase())
        };
        v_flex().gap(px(20.)).child(
            panel(cx)
                .child(
                    h_flex()
                        .justify_between()
                        .px(px(16.))
                        .py(px(12.))
                        .child(heading(SharedString::from(format!(
                            "{} {}",
                            t(cx, "scenes.scenes.sourcesTitle"),
                            count
                        ))))
                        .child(
                            h_flex()
                                .gap(px(12.))
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(p.text_2)
                                        .child(format!("{}×{}", canvas.width, canvas.height)),
                                )
                                .child(
                                    Button::new("scene-add-source")
                                        .link()
                                        .label(t(cx, "scenes.scenes.addSource"))
                                        .debug_selector(|| "scene-add-source".into())
                                        .on_click(|_, _, cx| open_add_source(cx)),
                                ),
                        ),
                )
                .child(if rows.is_empty() {
                    div()
                        .border_t_1()
                        .border_color(p.border)
                        .py(px(16.))
                        .child(
                            EmptyState::new(
                                t(cx, "scenes.scenes.noItemsTitle"),
                                t(cx, "scenes.scenes.noItemsBody"),
                            )
                            .action(
                                Button::new("scene-add-first-source")
                                    .link()
                                    .label(t(cx, "scenes.scenes.addFirstSource"))
                                    .on_click(|_, _, cx| open_add_source(cx)),
                            ),
                        )
                        .into_any_element()
                } else {
                    v_flex()
                        .px(px(16.))
                        .pb(px(8.))
                        .children(rows)
                        .into_any_element()
                })
                .child(
                    div()
                        .border_t_1()
                        .border_color(p.border)
                        .px(px(16.))
                        .py(px(12.))
                        .text_size(px(12.))
                        .text_color(p.text_2)
                        .child(t(cx, "scenes.scenes.sharedNote")),
                ),
        )
    }

    /// The one transition the engine uses between scenes (kind, length and, for a stinger, its video).
    fn transition_panel(
        &mut self,
        mirror: &SceneMirror,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let p = *Palette::global(cx);
        let current = mirror.studio.transition.clone();
        let stored = current
            .settings
            .get("path")
            .and_then(|path| path.as_str())
            .unwrap_or_default()
            .to_string();
        let typed = self.stinger.read(cx).value().trim().to_string();
        let choices: Vec<(&'static str, SharedString)> = TRANSITIONS
            .iter()
            .map(|(_, key)| {
                (
                    *key,
                    t(cx, &format!("scenes.scenes.transition.kinds.{key}")),
                )
            })
            .collect();
        let on = TRANSITIONS
            .iter()
            .find(|(kind, _)| *kind == current.kind)
            .map_or("fade", |(_, key)| *key);
        let manager = cx.entity();
        let cut = current.kind == TransitionKind::Cut;
        let for_pick = current.clone();

        panel(cx)
            .child(
                div()
                    .px(px(16.))
                    .py(px(12.))
                    .text_size(px(12.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(p.text_2)
                    .child(t(cx, "scenes.scenes.transition.title").to_uppercase()),
            )
            .child(
                v_flex()
                    .gap(px(12.))
                    .px(px(16.))
                    .pt(px(12.))
                    .pb(px(16.))
                    .border_t_1()
                    .border_color(p.border)
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.text_2)
                            .child(t(cx, "scenes.scenes.transition.note")),
                    )
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(t(cx, "scenes.scenes.transition.kind")),
                    )
                    .child(crate::screens::mixer::ui::segmented(
                        "transition",
                        &choices,
                        on,
                        {
                            let manager = manager.clone();
                            move |key, _, cx| {
                                let kind = TRANSITIONS
                                    .iter()
                                    .find(|(_, each)| *each == key)
                                    .map_or(TransitionKind::Fade, |(kind, _)| *kind);
                                let next = Transition {
                                    kind,
                                    ..for_pick.clone()
                                };
                                manager.update(cx, |manager, cx| manager.apply(next, cx));
                            }
                        },
                    ))
                    .child(
                        v_flex()
                            .gap(px(4.))
                            .w(px(160.))
                            .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(format!(
                                "{} (ms)",
                                t(cx, "scenes.scenes.transition.duration")
                            )))
                            .child(
                                Input::new(&self.duration)
                                    .aria_label(t(cx, "scenes.scenes.transition.duration"))
                                    .disabled(cut)
                                    .min_h(px(CONTROL_HEIGHT)),
                            )
                            .when(cut, |this| {
                                this.child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(p.text_2)
                                        .child(t(cx, "scenes.scenes.transition.cutIsInstant")),
                                )
                            }),
                    )
                    .when(current.kind == TransitionKind::Stinger, |this| {
                        let unchanged = typed == stored;
                        let apply = current.clone();
                        this.child(
                            v_flex()
                                .gap(px(8.))
                                .p(px(12.))
                                .border_1()
                                .border_color(p.border_strong)
                                .child(
                                    div()
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .child(t(cx, "scenes.scenes.transition.stingerPath")),
                                )
                                .child(
                                    Input::new(&self.stinger)
                                        .aria_label(t(cx, "scenes.scenes.transition.stingerPath"))
                                        .min_h(px(CONTROL_HEIGHT)),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.))
                                        .text_color(p.text_2)
                                        .child(t(cx, "scenes.scenes.transition.stingerHelp")),
                                )
                                .child(
                                    h_flex()
                                        .gap(px(8.))
                                        .items_center()
                                        .child(
                                            Button::new("stinger-apply")
                                                .label(t(cx, "scenes.scenes.transition.apply"))
                                                .h(px(CONTROL_HEIGHT))
                                                .disabled(unchanged)
                                                .debug_selector(|| "stinger-apply".into())
                                                .on_click(cx.listener(move |manager, _, _, cx| {
                                                    let path = manager
                                                        .stinger
                                                        .read(cx)
                                                        .value()
                                                        .trim()
                                                        .to_string();
                                                    let mut settings = apply.settings.clone();
                                                    settings.insert("path".into(), path.into());
                                                    manager.apply(
                                                        Transition {
                                                            settings,
                                                            ..apply.clone()
                                                        },
                                                        cx,
                                                    );
                                                })),
                                        )
                                        .when(unchanged, |this| {
                                            this.child(
                                                div()
                                                    .text_size(px(12.))
                                                    .text_color(p.text_2)
                                                    .child(t(cx, "scenes.hints.unchanged")),
                                            )
                                        }),
                                ),
                        )
                    }),
            )
            .into_any_element()
    }
}
