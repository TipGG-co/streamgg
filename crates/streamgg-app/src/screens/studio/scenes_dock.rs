//! The Scenes dock. The selected scene is the one being edited: the
//! preview scene in studio mode, otherwise the program scene. Picking one goes through
//! `set_current_scene`; the engine decides whether that is preview or on air.

use std::collections::HashMap;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Entity, FocusHandle, InteractiveElement, IntoElement,
    KeyDownEvent, ParentElement, Render, SharedString, StatefulInteractiveElement as _, Styled,
    Window, div, px,
};
use gpui_component::button::Button;
use gpui_component::menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem};
use gpui_component::v_flex;
use streamgg_engine::{Engine, Error, OutputState, SceneId};

use super::dock::{RenameField, command, dock, icon_button, plain, reorder_step, row};
use super::engine;
use crate::app::{Route, navigate};
use crate::components::confirm::{self, Confirm};
use crate::components::{DragLabel, EmptyState, MonoTag, drop_line, error_text, unique_name};
use crate::i18n::{t, t_args};
use crate::screens::{scenes, studio};
use crate::state::EngineState;
use crate::theme::{CONTROL_HEIGHT, Palette};

pub struct ScenesDock {
    rows: HashMap<SceneId, FocusHandle>,
    rename: Option<RenameField<SceneId>>,
    error: Option<SharedString>,
}

impl ScenesDock {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let state = EngineState::global(cx);
        let (scenes, outputs) = (state.scenes.clone(), state.outputs.clone());
        cx.observe(&scenes, |_, _, cx| cx.notify()).detach();
        cx.observe(&outputs, |_, _, cx| cx.notify()).detach();
        Self {
            rows: HashMap::new(),
            rename: None,
            error: None,
        }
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

    fn live(cx: &App) -> bool {
        EngineState::global(cx).outputs.read(cx).outputs.stream != OutputState::Idle
    }

    /// Why the scene cannot be deleted, as a catalogue key: the engine keeps one scene, and the
    /// one on air cannot go while live.
    fn delete_blocked(id: SceneId, cx: &App) -> Option<&'static str> {
        let mirror = EngineState::global(cx).scenes.read(cx);
        if mirror.scenes.len() == 1 {
            Some("studio.scenes.cannotDeleteLast")
        } else if Self::live(cx) && id == mirror.studio.program_scene {
            Some("studio.scenes.cannotDeleteOnAir")
        } else {
            None
        }
    }

    fn start_rename(&mut self, id: SceneId, window: &mut Window, cx: &mut Context<Self>) {
        let name = EngineState::global(cx)
            .scenes
            .read(cx)
            .scenes
            .iter()
            .find(|s| s.id == id)
            .map(|s| s.name.clone());
        if let Some(name) = name {
            self.rename = Some(RenameField::new(id, &name, window, cx, Self::renamed));
            cx.notify();
        }
    }

    fn renamed(
        &mut self,
        id: SceneId,
        name: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.rename.as_ref().is_none_or(|field| field.target != id) {
            return;
        }
        self.rename = None;
        if let Some(name) = name {
            self.run(cx, |engine| engine.rename_scene(id, &name));
        }
        if let Some(focus) = self.rows.get(&id) {
            window.focus(focus, cx);
        }
        cx.notify();
    }

    fn cancel_rename(&mut self, id: SceneId, window: &mut Window, cx: &mut Context<Self>) {
        self.renamed(id, None, window, cx);
    }

    fn move_scene(&mut self, id: SceneId, step: isize, cx: &mut Context<Self>) {
        let mirror = EngineState::global(cx).scenes.read(cx);
        let Some(at) = mirror.scenes.iter().position(|scene| scene.id == id) else {
            return;
        };
        let to = at as isize + step;
        if to < 0 || to as usize >= mirror.scenes.len() {
            return;
        }
        self.run(cx, |engine| engine.move_scene(id, to as u32));
    }

    fn key(
        &mut self,
        id: SceneId,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let keystroke = &event.keystroke;
        if let Some(step) = reorder_step(keystroke) {
            self.move_scene(id, step, cx);
        } else if plain(keystroke, "f2") {
            self.start_rename(id, window, cx);
        } else if plain(keystroke, "delete") {
            match Self::delete_blocked(id, cx) {
                // Say why rather than doing nothing silently.
                Some(reason) => self.error = Some(t(cx, reason)),
                None => self.ask_delete(id, window, cx),
            }
        } else if command(keystroke, "d") {
            self.run(cx, |engine| engine.duplicate_scene(id));
        } else if plain(keystroke, "enter") || plain(keystroke, "space") {
            self.run(cx, |engine| engine.set_current_scene(id));
        } else {
            return;
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// Makes the scene current first, then goes where the menu item points.
    fn go(&mut self, id: SceneId, route: Route, studio_mode: bool, cx: &mut Context<Self>) {
        if self
            .run(cx, |engine| engine.set_current_scene(id))
            .is_none()
        {
            return;
        }
        if studio_mode {
            self.run(cx, |engine| {
                if engine.snapshot().studio.preview_scene.is_none() {
                    engine.set_studio_mode(true);
                }
                Ok(())
            });
        }
        crate::state::catch_up(cx);
        navigate(route, cx);
    }

    fn add(&mut self, cx: &mut Context<Self>) {
        let mirror = EngineState::global(cx).scenes.read(cx);
        let taken = mirror
            .scenes
            .iter()
            .map(|s| s.name.as_str())
            .chain(mirror.sources.iter().map(|s| s.name.as_str()));
        let name = unique_name(&t(cx, "studio.scenes.newName"), taken.collect::<Vec<_>>());
        self.run(cx, |engine| engine.create_scene(&name));
    }

    fn menu(
        this: &Entity<Self>,
        id: SceneId,
        menu: PopupMenu,
        cx: &mut Context<PopupMenu>,
    ) -> PopupMenu {
        let mirror = EngineState::global(cx).scenes.read(cx);
        let Some(index) = mirror.scenes.iter().position(|scene| scene.id == id) else {
            return menu;
        };
        let (name, last) = (mirror.scenes[index].name.clone(), mirror.scenes.len() - 1);
        let blocked = Self::delete_blocked(id, cx);
        let on = |f: fn(&mut Self, SceneId, usize, &mut Window, &mut Context<Self>)| {
            let this = this.clone();
            move |_: &gpui::ClickEvent, window: &mut Window, cx: &mut App| {
                this.update(cx, |dock, cx| f(dock, id, index, window, cx));
            }
        };
        menu.label(name.to_uppercase())
            .item(PopupMenuItem::new(t(cx, "studio.menu.rename")).on_click(on(
                |dock, id, _, window, cx| dock.start_rename(id, window, cx),
            )))
            .item(
                PopupMenuItem::new(t(cx, "studio.menu.duplicate")).on_click(on(
                    |dock, id, _, _, cx| {
                        dock.run(cx, |engine| engine.duplicate_scene(id));
                    },
                )),
            )
            .separator()
            .item(
                PopupMenuItem::new(t(cx, "studio.menu.moveUp"))
                    .disabled(index == 0)
                    .on_click(on(|dock, id, _, _, cx| dock.move_scene(id, -1, cx))),
            )
            .item(
                PopupMenuItem::new(t(cx, "studio.menu.moveDown"))
                    .disabled(index == last)
                    .on_click(on(|dock, id, _, _, cx| dock.move_scene(id, 1, cx))),
            )
            .separator()
            .item(
                PopupMenuItem::new(t(cx, "studio.menu.editVertical")).on_click(on(
                    |dock, id, _, _, cx| {
                        dock.go(id, Route::Studio(studio::Page::Vertical), false, cx)
                    },
                )),
            )
            .item(
                PopupMenuItem::new(t(cx, "studio.scenes.openStudioMode")).on_click(on(
                    |dock, id, _, _, cx| dock.go(id, Route::Studio(studio::Page::Mode), true, cx),
                )),
            )
            .item(
                PopupMenuItem::new(t(cx, "studio.scenes.manageAll")).on_click(on(
                    |_, _, _, _, cx| navigate(Route::Scenes(scenes::Page::Scenes), cx),
                )),
            )
            .separator()
            .item(
                // Disabled, the row says why instead of what it would do.
                PopupMenuItem::new(match blocked {
                    Some(reason) => t(cx, reason),
                    None => t_args(cx, "studio.scenes.delete", &[("name", &name)]),
                })
                .danger()
                .disabled(blocked.is_some())
                .on_click(on(|dock, id, _, window, cx| {
                    dock.ask_delete(id, window, cx)
                })),
            )
    }

    fn ask_delete(&mut self, id: SceneId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(name) = EngineState::global(cx)
            .scenes
            .read(cx)
            .scenes
            .iter()
            .find(|s| s.id == id)
            .map(|scene| scene.name.clone())
        else {
            return;
        };
        let spec = Confirm {
            title: t_args(cx, "scenes.scenes.confirmDelete.title", &[("name", &name)]),
            body: t(cx, "scenes.scenes.confirmDelete.body"),
            confirm: t(cx, "scenes.scenes.confirmDelete.confirm"),
            cancel: t(cx, "scenes.scenes.confirmDelete.cancel"),
            destructive: true,
        };
        let this = cx.entity().downgrade();
        confirm::open(window, cx, spec, move |_, cx| {
            this.update(cx, |dock, cx| {
                dock.run(cx, |engine| engine.delete_scene(id));
            })
            .ok();
        });
    }
}

impl Render for ScenesDock {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let mirror = EngineState::global(cx).scenes.read(cx).clone();
        let live = Self::live(cx);
        let studio = mirror.studio.clone();
        let selected = studio.preview_scene.unwrap_or(studio.program_scene);
        let this = cx.entity();
        self.rows
            .retain(|id, _| mirror.scenes.iter().any(|scene| scene.id == *id));
        let _ = window;

        let rows = mirror.scenes.iter().enumerate().map(|(index, scene)| {
            let id = scene.id;
            let drag_name: SharedString = scene.name.clone().into();
            let focus = self
                .rows
                .entry(id)
                .or_insert_with(|| cx.focus_handle().tab_stop(true))
                .clone();
            // Off air and outside studio mode nobody sees the edited scene yet: PREVIEW.
            let tag = if id == studio.program_scene {
                Some(if live {
                    "studio.scenes.onAir"
                } else if studio.preview_scene.is_some() {
                    "studio.scenes.program"
                } else {
                    "studio.scenes.preview"
                })
            } else if Some(id) == studio.preview_scene {
                Some("studio.scenes.preview")
            } else {
                None
            };
            let is_selected = id == selected;
            let renaming = self.rename.as_ref().filter(|field| field.target == id);
            let body = match renaming {
                Some(field) => field
                    .render(
                        t_args(cx, "studio.scenes.renameLabel", &[("name", &scene.name)]),
                        cx,
                        Self::cancel_rename,
                    )
                    .into_any_element(),
                None => div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .justify_between()
                    .gap(px(8.))
                    .pl(px(16.))
                    .pr(px(4.))
                    .h_full()
                    .when(is_selected, |this| {
                        // The mono ON AIR tag says it is live; `live` red is for the LIVE badge.
                        this.bg(p.text)
                            .text_color(p.ground)
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                    })
                    .when(!is_selected, |this| this.text_color(p.text_soft))
                    .child(div().truncate().child(scene.name.clone()))
                    .children(tag.map(|key| MonoTag::new(t(cx, key), None)))
                    .into_any_element(),
            };
            let menu_owner = this.clone();
            row(
                gpui::ElementId::Name(format!("scene-{}", id.0).into()),
                false,
                cx,
            )
            .debug_selector(move || format!("scene-{}", id.0))
            .track_focus(&focus)
            .cursor_pointer()
            .on_click(cx.listener(move |dock, _, _, cx| {
                dock.run(cx, |engine| engine.set_current_scene(id));
            }))
            .on_key_down(
                cx.listener(move |dock, event, window, cx| dock.key(id, event, window, cx)),
            )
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
            .on_drop(cx.listener(move |dock, dragged: &SceneId, _, cx| {
                if *dragged != id {
                    let dragged = *dragged;
                    dock.run(cx, |engine| engine.move_scene(dragged, index as u32));
                }
            }))
            .child(body)
            .context_menu(move |menu, _, cx| Self::menu(&menu_owner, id, menu, cx))
        });

        let body = if mirror.scenes.is_empty() {
            EmptyState::new(
                t(cx, "studio.scenes.emptyTitle"),
                t(cx, "studio.scenes.emptyBody"),
            )
            .action(
                Button::new("manage-scenes")
                    .label(t(cx, "studio.scenes.manage"))
                    .debug_selector(|| "manage-scenes".into())
                    .h(px(CONTROL_HEIGHT))
                    .on_click(|_, _, cx| navigate(Route::Scenes(scenes::Page::Scenes), cx)),
            )
            .into_any_element()
        } else {
            v_flex().children(rows).into_any_element()
        };
        let add = (!live).then(|| {
            icon_button("add-scene", "plus", t(cx, "studio.scenes.add"))
                .debug_selector(|| "add-scene".into())
                .on_click(cx.listener(|dock, _, _, cx| dock.add(cx)))
                .into_any_element()
        });
        div().h_full().flex_1().min_w_0().child(dock(
            "scenes-dock",
            t(cx, "studio.scenes.title"),
            add,
            self.error.clone(),
            body,
            cx,
        ))
    }
}
