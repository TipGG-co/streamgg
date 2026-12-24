//! Header slot: the scene-collection menu. Lists the engine's
//! collections and switches through the engine; below them: a new scene and the way to the scene and
//! collection screens. While on air a switch asks first, because it loads other scenes and sources
//! under the running stream or recording.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, Render, SharedString, Styled,
    Subscription, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::h_flex;
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};

use crate::app::{Route, navigate};
use crate::components::confirm::{self, Confirm};
use crate::components::error_text::error_text;
use crate::components::unique_name;
use crate::i18n::{t, t_args};
use crate::screens::go_live::is_running;
use crate::screens::scenes;
use crate::services::engine::EngineService;
use crate::services::error::ServiceError;
use crate::state::EngineState;
use crate::theme::{CONTROL_HEIGHT, Palette};

pub struct SceneCollectionSlot {
    error: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

impl SceneCollectionSlot {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let state = EngineState::global(cx);
        let (scenes, outputs) = (state.scenes.clone(), state.outputs.clone());
        Self {
            error: None,
            _subscriptions: vec![
                cx.observe(&scenes, |_, _, cx| cx.notify()),
                cx.observe(&outputs, |_, _, cx| cx.notify()),
            ],
        }
    }

    fn report(&mut self, result: Result<(), ServiceError>, cx: &mut Context<Self>) {
        self.error = result
            .err()
            .map(|error| SharedString::from(error_text(cx, &error)));
        cx.notify();
    }

    pub fn switch_to(&mut self, id: &str, cx: &mut Context<Self>) {
        let result = EngineService::global(cx)
            .with(|engine| engine.switch_collection(id))
            .map_err(ServiceError::from);
        self.report(result, cx);
    }

    /// A switch asks first while on air.
    pub fn choose(
        &mut self,
        id: String,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let outputs = EngineState::global(cx).outputs.read(cx).outputs;
        if !(is_running(outputs.stream) || is_running(outputs.recording)) {
            return self.switch_to(&id, cx);
        }
        let this = cx.entity();
        let spec = Confirm {
            title: t_args(cx, "common.header.switchTitle", &[("name", &name)]),
            body: t(cx, "common.header.switchBody"),
            confirm: t(cx, "common.header.switchConfirm"),
            cancel: t(cx, "common.header.switchCancel"),
            destructive: false,
        };
        confirm::open(window, cx, spec, move |_, cx| {
            this.update(cx, |this, cx| this.switch_to(&id, cx))
        });
    }

    pub fn new_scene(&mut self, cx: &mut Context<Self>) {
        let state = EngineState::global(cx).scenes.read(cx);
        let taken: Vec<String> = state
            .scenes
            .iter()
            .map(|scene| scene.name.clone())
            .chain(state.sources.iter().map(|source| source.name.clone()))
            .collect();
        let name = unique_name(
            &t(cx, "common.header.newSceneName"),
            taken.iter().map(String::as_str),
        );
        let result = EngineService::global(cx)
            .with(|engine| engine.create_scene(&name).map(drop))
            .map_err(ServiceError::from);
        self.report(result, cx);
    }
}

impl Render for SceneCollectionSlot {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let state = EngineState::global(cx).scenes.read(cx);
        let collections = state.collections.clone();
        let save_failed = state.save_error.is_some();
        let active = collections
            .list
            .iter()
            .find(|each| each.id == collections.active)
            .map(|each| each.name.clone());
        let this = cx.entity();
        let menu_title = t(cx, "common.header.sceneCollections");
        let label = active.clone().map_or(menu_title.clone(), Into::into);
        let current = t(cx, "common.header.current");
        let items: Vec<(String, String, bool)> = collections
            .list
            .iter()
            .map(|each| {
                (
                    each.id.clone(),
                    each.name.clone(),
                    each.id == collections.active,
                )
            })
            .collect();
        let (new_scene, manage_scenes, manage_collections) = (
            t(cx, "common.header.newScene"),
            t(cx, "common.header.manageScenes"),
            t(cx, "common.header.manageCollections"),
        );
        h_flex()
            .gap(px(8.))
            .items_center()
            .child(
                Button::new("scene-collections")
                    .label(label)
                    .h(px(CONTROL_HEIGHT))
                    .max_w(px(256.))
                    .debug_selector(|| "scene-collections".into())
                    .dropdown_menu(move |menu, _, _| {
                        let mut menu = menu;
                        for (id, name, active) in items.clone() {
                            let slot = this.clone();
                            let label = if active {
                                format!("{name} · {current}")
                            } else {
                                name.clone()
                            };
                            menu = menu.item(PopupMenuItem::new(label).checked(active).on_click(
                                move |_, window, cx| {
                                    if active {
                                        return;
                                    }
                                    let (id, name) = (id.clone(), name.clone());
                                    slot.update(cx, |slot, cx| slot.choose(id, name, window, cx));
                                },
                            ));
                        }
                        let slot_new = this.clone();
                        menu.item(PopupMenuItem::separator())
                            .item(PopupMenuItem::new(new_scene.clone()).on_click(
                                move |_, _, cx| slot_new.update(cx, |slot, cx| slot.new_scene(cx)),
                            ))
                            .item(
                                PopupMenuItem::new(manage_scenes.clone()).on_click(|_, _, cx| {
                                    navigate(Route::Scenes(scenes::Page::Scenes), cx)
                                }),
                            )
                            .item(PopupMenuItem::new(manage_collections.clone()).on_click(
                                |_, _, cx| navigate(Route::Scenes(scenes::Page::Collections), cx),
                            ))
                    }),
            )
            .children(self.error.clone().map(|error| {
                h_flex()
                    .id("collection-error")
                    .debug_selector(|| "collection-error".into())
                    .items_center()
                    .gap(px(4.))
                    .text_size(px(12.))
                    .text_color(p.danger)
                    .child(div().min_w_0().child(error))
                    .child(
                        Button::new("collection-error-dismiss")
                            .ghost()
                            .child(crate::components::icon("close", 16.))
                            .size(px(CONTROL_HEIGHT))
                            .tooltip(t(cx, "common.header.dismissError"))
                            .accessibility_label(t(cx, "common.header.dismissError"))
                            .debug_selector(|| "collection-error-dismiss".into())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.error = None;
                                cx.notify();
                            })),
                    )
            }))
            .when(save_failed, |this| {
                this.child(
                    div()
                        .id("save-failed")
                        .debug_selector(|| "save-failed".into())
                        .text_size(px(12.))
                        .text_color(p.danger)
                        .child(t(cx, "common.header.saveFailed")),
                )
            })
    }
}
