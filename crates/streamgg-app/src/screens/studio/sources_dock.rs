//! The Sources dock: the working scene's items, front-most first.
//! Select, hide, lock and reorder go through the engine; "hidden" is the item's visibility on the
//! canvas being edited. Folders only organise the list: a folder's row stands where its first item
//! is (an empty folder at the top), its items are indented under it and collapse with it.

use std::collections::HashMap;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Context, DragMoveEvent, Entity, FocusHandle,
    InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Render, SharedString,
    StatefulInteractiveElement as _, Styled, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem};
use gpui_component::{Disableable as _, Icon, h_flex, v_flex};
use streamgg_engine::{CanvasKind, Engine, Error, Folder, FolderId, ItemId, Scene, SceneId};

use super::dock::{RenameField, command, dock, icon_button, plain, reorder_step, row};
use super::folder_drag::{Dragged, Drop, moves_to, plan_drop};
use super::source_tools::{ask_remove, duplicate, open_properties, source_menu, start_rename};
use super::ui::{StudioUi, shown_on, working_scene};
use super::{Page, engine};
use crate::app::{Route, Router};
use crate::components::{DragLabel, EmptyState, MonoTag, error_text, icon, unique_name};
use crate::i18n::{t, t_args};
use crate::state::EngineState;
use crate::theme::{CONTROL_HEIGHT, Palette};

/// A row a drop can land on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Item {
        index: usize,
        folder: Option<FolderId>,
    },
    /// A folder's row: its first item's index, `None` for an empty folder.
    Folder {
        folder: FolderId,
        first: Option<usize>,
    },
    /// The end of the list, while dragging.
    End,
}

impl Target {
    /// Where a drop on the upper or lower half of the row lands.
    fn drop(self, upper: bool, count: usize) -> Drop {
        match self {
            // A row's halves drop before and after it, in the row's own folder.
            Self::Item { index, folder } => Drop {
                gap: Some(if upper { index } else { index + 1 }),
                folder,
            },
            // The upper half drops above the folder, the lower half into it at the top; an empty
            // folder takes it as is.
            Self::Folder {
                folder,
                first: Some(first),
            } => Drop {
                gap: Some(first),
                folder: (!upper).then_some(folder),
            },
            Self::Folder {
                folder,
                first: None,
            } => Drop {
                gap: None,
                folder: Some(folder),
            },
            Self::End => Drop {
                gap: Some(count),
                folder: None,
            },
        }
    }
}

pub struct SourcesDock {
    ui: Entity<StudioUi>,
    items: HashMap<ItemId, FocusHandle>,
    folders: HashMap<FolderId, FocusHandle>,
    rename: Option<RenameField<ItemId>>,
    rename_folder: Option<RenameField<FolderId>>,
    /// The drop hint while dragging: the row under the pointer and whether its upper half.
    hint: Option<(Target, bool)>,
    error: Option<SharedString>,
}

impl SourcesDock {
    pub fn new(ui: Entity<StudioUi>, cx: &mut Context<Self>) -> Self {
        let state = EngineState::global(cx);
        let scenes = state.scenes.clone();
        cx.observe(&scenes, |_, _, cx| cx.notify()).detach();
        cx.observe(&ui, |_, _, cx| cx.notify()).detach();
        Self {
            ui,
            items: HashMap::new(),
            folders: HashMap::new(),
            rename: None,
            rename_folder: None,
            hint: None,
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

    fn page(window: &Window, cx: &App) -> Page {
        match Router::route_in(window, cx) {
            Route::Studio(page) => page,
            _ => Page::Main,
        }
    }

    fn scene(cx: &App) -> Option<Scene> {
        working_scene(EngineState::global(cx).scenes.read(cx)).cloned()
    }

    /// Commits a drop through the engine, which owns the order and the folders.
    fn commit(&mut self, dragged: Dragged, drop: Drop, cx: &mut Context<Self>) {
        let Some(scene) = Self::scene(cx) else { return };
        let pairs: Vec<_> = scene
            .items
            .iter()
            .map(|item| (item.id, item.folder))
            .collect();
        let Some(plan) = plan_drop(&pairs, dragged, drop) else {
            return;
        };
        let id = scene.id;
        match dragged {
            Dragged::Item(item) => {
                let joins = pairs
                    .iter()
                    .find(|(each, _)| *each == item)
                    .map(|(_, f)| *f)
                    != Some(plan.folder);
                if joins
                    && self
                        .run(cx, |engine| engine.set_item_folder(id, item, plan.folder))
                        .is_none()
                {
                    return;
                }
                // Joining a folder moves the item next to its members, so the position goes after.
                if drop.gap.is_some() || !joins {
                    let to = plan
                        .order
                        .iter()
                        .position(|each| *each == item)
                        .unwrap_or(0) as u32;
                    self.run(cx, |engine| engine.move_item(id, item, to));
                }
            }
            Dragged::Folder(_) => {
                let current: Vec<_> = pairs.iter().map(|(item, _)| *item).collect();
                for (item, to) in moves_to(&current, &plan.order) {
                    if self
                        .run(cx, |engine| engine.move_item(id, item, to))
                        .is_none()
                    {
                        return;
                    }
                }
            }
        }
    }

    /// Moves a folder with its items above the row before it or below the row after it.
    fn move_folder(&mut self, folder: FolderId, up: bool, cx: &mut Context<Self>) {
        let Some(scene) = Self::scene(cx) else { return };
        let items = &scene.items;
        let first = items.iter().position(|item| item.folder == Some(folder));
        let last = items.iter().rposition(|item| item.folder == Some(folder));
        let (Some(first), Some(last)) = (first, last) else {
            return;
        };
        let next = if up {
            first.checked_sub(1).and_then(|at| items.get(at))
        } else {
            items.get(last + 1)
        };
        let Some(next) = next else { return };
        let gap = match (up, next.folder) {
            (true, Some(other)) => items
                .iter()
                .position(|item| item.folder == Some(other))
                .unwrap_or(first - 1),
            (true, None) => first - 1,
            (false, Some(other)) => items
                .iter()
                .rposition(|item| item.folder == Some(other))
                .map_or(last + 2, |at| at + 1),
            (false, None) => last + 2,
        };
        self.commit(
            Dragged::Folder(folder),
            Drop {
                gap: Some(gap),
                folder: None,
            },
            cx,
        );
    }

    fn add_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(scene) = Self::scene(cx) else { return };
        let name = unique_name(
            &t(cx, "studio.sources.newFolder"),
            scene
                .folders
                .iter()
                .map(|f| f.name.as_str())
                .collect::<Vec<_>>(),
        );
        let id = scene.id;
        if let Some(folder) = self.run(cx, |engine| engine.add_folder(id, &name)) {
            self.rename_folder = Some(RenameField::new(
                folder,
                &name,
                window,
                cx,
                Self::folder_renamed,
            ));
        }
    }

    fn renamed(
        &mut self,
        item: ItemId,
        name: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .rename
            .as_ref()
            .is_none_or(|field| field.target != item)
        {
            return;
        }
        self.rename = None;
        self.ui.update(cx, |ui, _| ui.renaming = None);
        let source = Self::scene(cx).and_then(|scene| {
            scene
                .items
                .iter()
                .find(|each| each.id == item)
                .map(|each| each.source)
        });
        if let (Some(name), Some(source)) = (name, source) {
            self.run(cx, |engine| engine.rename_source(source, &name));
        }
        if let Some(focus) = self.items.get(&item) {
            window.focus(focus, cx);
        }
        cx.notify();
    }

    fn cancel_rename(&mut self, item: ItemId, window: &mut Window, cx: &mut Context<Self>) {
        self.renamed(item, None, window, cx);
    }

    fn folder_renamed(
        &mut self,
        folder: FolderId,
        name: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self
            .rename_folder
            .as_ref()
            .is_none_or(|field| field.target != folder)
        {
            return;
        }
        self.rename_folder = None;
        if let (Some(name), Some(scene)) = (name, Self::scene(cx)) {
            self.run(cx, |engine| engine.rename_folder(scene.id, folder, &name));
        }
        if let Some(focus) = self.folders.get(&folder) {
            window.focus(focus, cx);
        }
        cx.notify();
    }

    fn cancel_folder_rename(
        &mut self,
        folder: FolderId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.folder_renamed(folder, None, window, cx);
    }

    fn start_folder_rename(
        &mut self,
        folder: FolderId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = Self::scene(cx).and_then(|scene| {
            scene
                .folders
                .iter()
                .find(|f| f.id == folder)
                .map(|f| f.name.clone())
        });
        if let Some(name) = name {
            self.rename_folder = Some(RenameField::new(
                folder,
                &name,
                window,
                cx,
                Self::folder_renamed,
            ));
            cx.notify();
        }
    }

    fn item_key(
        &mut self,
        scene: SceneId,
        item: ItemId,
        index: usize,
        event: &KeyDownEvent,
        cx: &mut Context<Self>,
    ) {
        let keystroke = &event.keystroke;
        let ui = self.ui.clone();
        if let Some(step) = reorder_step(keystroke) {
            let count = Self::scene(cx).map_or(0, |scene| scene.items.len());
            let to = index as isize + step;
            if to >= 0 && (to as usize) < count {
                self.run(cx, |engine| engine.move_item(scene, item, to as u32));
            }
        } else if plain(keystroke, "delete") || plain(keystroke, "backspace") {
            ask_remove(&ui, scene, item, cx);
        } else if command(keystroke, "d") {
            duplicate(&ui, scene, item, cx);
        } else if plain(keystroke, "f2") {
            start_rename(&ui, scene, item, cx);
        } else if plain(keystroke, "enter") || plain(keystroke, "space") {
            self.ui.update(cx, |ui, cx| {
                ui.select(Some((scene, item)));
                cx.notify();
            });
        } else {
            return;
        }
        cx.stop_propagation();
    }

    fn folder_key(
        &mut self,
        scene: SceneId,
        folder: FolderId,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let keystroke = &event.keystroke;
        if let Some(step) = reorder_step(keystroke) {
            self.move_folder(folder, step < 0, cx);
        } else if plain(keystroke, "f2") {
            self.start_folder_rename(folder, window, cx);
        } else if plain(keystroke, "enter") || plain(keystroke, "space") {
            self.toggle(scene, folder, cx);
        } else {
            return;
        }
        cx.stop_propagation();
    }

    fn toggle(&mut self, scene: SceneId, folder: FolderId, cx: &mut Context<Self>) {
        self.ui.update(cx, |ui, cx| {
            if !ui.collapsed.remove(&(scene, folder)) {
                ui.collapsed.insert((scene, folder));
            }
            cx.notify();
        });
    }

    fn hover(&mut self, target: Target, event: &DragMoveEvent<Dragged>, cx: &mut Context<Self>) {
        let position = event.event.position;
        if !event.bounds.contains(&position) {
            return;
        }
        let upper = position.y < event.bounds.center().y;
        if self.hint != Some((target, upper)) {
            self.hint = Some((target, upper));
            cx.notify();
        }
    }

    fn dropped(&mut self, dragged: Dragged, cx: &mut Context<Self>) {
        let count = Self::scene(cx).map_or(0, |scene| scene.items.len());
        if let Some((target, upper)) = self.hint.take() {
            self.commit(dragged, target.drop(upper, count), cx);
        }
        cx.notify();
    }

    /// Drag and drop for one row: `what` is dragged from it (with the name that follows the
    /// pointer), `target` says where a drop lands.
    fn dnd(
        &self,
        row: gpui::Stateful<gpui::Div>,
        what: Option<(Dragged, SharedString)>,
        target: Target,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let p = *Palette::global(cx);
        let marker = self
            .hint
            .filter(|(hinted, _)| *hinted == target)
            .map(|(_, upper)| {
                let line = div().absolute().left_0().right_0().h(px(1.)).bg(p.accent);
                // A drop into a folder outlines the folder; otherwise the insertion line.
                let into = matches!(target, Target::Folder { first: None, .. })
                    || (matches!(target, Target::Folder { .. }) && !upper);
                if into {
                    div().absolute().inset_0().border_1().border_color(p.accent)
                } else if upper {
                    line.top_0()
                } else {
                    line.bottom_0()
                }
            });
        let row = row
            .on_drag_move(cx.listener(move |dock, event, _, cx| dock.hover(target, event, cx)))
            .on_drop(cx.listener(|dock, dragged: &Dragged, _, cx| dock.dropped(*dragged, cx)))
            .children(marker);
        match what {
            Some((what, name)) => {
                row.on_drag(what, move |_, _, _, cx| cx.new(|_| DragLabel(name.clone())))
            }
            None => row,
        }
    }

    fn folder_row(
        &mut self,
        scene: &Scene,
        folder: &Folder,
        canvas: CanvasKind,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let p = *Palette::global(cx);
        let collapsed = self.ui.read(cx).collapsed.contains(&(scene.id, folder.id));
        let members: Vec<_> = scene
            .items
            .iter()
            .filter(|item| item.folder == Some(folder.id))
            .collect();
        let first = scene
            .items
            .iter()
            .position(|item| item.folder == Some(folder.id));
        let placed: Vec<_> = members
            .iter()
            .filter(|item| canvas == CanvasKind::Horizontal || item.vertical.is_some())
            .collect();
        let any_visible = placed.iter().any(|item| shown_on(item, canvas));
        let all_locked = !members.is_empty() && members.iter().all(|item| item.locked);
        let (scene_id, folder_id, name) = (scene.id, folder.id, folder.name.clone());
        let focus = self
            .folders
            .entry(folder_id)
            .or_insert_with(|| cx.focus_handle().tab_stop(true))
            .clone();
        let count = members.len();
        let label = match self
            .rename_folder
            .as_ref()
            .filter(|field| field.target == folder_id)
        {
            Some(field) => field
                .render(
                    t_args(cx, "studio.sources.folderRenameLabel", &[("name", &name)]),
                    cx,
                    Self::cancel_folder_rename,
                )
                .into_any_element(),
            None => h_flex()
                .flex_1()
                .min_w_0()
                .gap(px(8.))
                .pl(px(12.))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child(
                    icon(if collapsed { "chevron" } else { "chevron-down" }, 14.)
                        .text_color(p.text_2),
                )
                .child(icon("folder", 16.).text_color(p.text_2))
                .child(div().flex_1().min_w_0().truncate().child(name.clone()))
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(p.text_2)
                        .child(if count == 0 {
                            t(cx, "studio.sources.folderEmpty")
                        } else {
                            count.to_string().into()
                        }),
                )
                .into_any_element(),
        };
        let visible_label = if any_visible {
            "studio.sources.hideFolder"
        } else {
            "studio.sources.showFolder"
        };
        let lock_label = if all_locked {
            "studio.sources.unlockFolder"
        } else {
            "studio.sources.lockFolder"
        };
        let placed_ids: Vec<ItemId> = placed.iter().map(|item| item.id).collect();
        let member_ids: Vec<ItemId> = members.iter().map(|item| item.id).collect();
        let this = cx.entity();
        let row = row(
            gpui::ElementId::Name(format!("folder-{}", folder_id.0).into()),
            false,
            cx,
        )
        .debug_selector(move || format!("folder-{}", folder_id.0))
        .border_b_1()
        .border_color(p.border)
        .track_focus(&focus)
        .cursor_pointer()
        .on_click(cx.listener(move |dock, _, _, cx| dock.toggle(scene_id, folder_id, cx)))
        .on_key_down(cx.listener(move |dock, event, window, cx| {
            dock.folder_key(scene_id, folder_id, event, window, cx)
        }))
        .child(label)
        .child(
            icon_button(
                gpui::ElementId::Name(format!("folder-eye-{}", folder_id.0).into()),
                if any_visible { "eye" } else { "eye-off" },
                t_args(cx, visible_label, &[("name", &name)]),
            )
            .debug_selector(move || format!("folder-eye-{}", folder_id.0))
            .disabled(placed_ids.is_empty())
            .on_click(cx.listener(move |dock, _, _, cx| {
                // The row around it selects or toggles on a click; this button does not.
                cx.stop_propagation();
                for item in &placed_ids {
                    let item = *item;
                    if dock
                        .run(cx, |engine| {
                            engine.set_item_visible(scene_id, item, canvas, !any_visible)
                        })
                        .is_none()
                    {
                        break;
                    }
                }
            })),
        )
        .child(
            icon_button(
                gpui::ElementId::Name(format!("folder-lock-{}", folder_id.0).into()),
                if all_locked { "lock" } else { "lock-open" },
                t_args(cx, lock_label, &[("name", &name)]),
            )
            .disabled(member_ids.is_empty())
            .on_click(cx.listener(move |dock, _, _, cx| {
                // The row around it selects or toggles on a click; this button does not.
                cx.stop_propagation();
                for item in &member_ids {
                    let item = *item;
                    if dock
                        .run(cx, |engine| {
                            engine.set_item_locked(scene_id, item, !all_locked)
                        })
                        .is_none()
                    {
                        break;
                    }
                }
            })),
        );
        let what = (count > 0).then(|| (Dragged::Folder(folder_id), name.clone().into()));
        self.dnd(
            row,
            what,
            Target::Folder {
                folder: folder_id,
                first,
            },
            cx,
        )
        .context_menu(move |menu, _, cx| {
            let (rename, remove) = (this.clone(), this.clone());
            menu.label(name.to_uppercase())
                .item(
                    PopupMenuItem::new(t(cx, "studio.sources.renameFolder")).on_click(
                        move |_, window, cx| {
                            rename.update(cx, |dock, cx| {
                                dock.start_folder_rename(folder_id, window, cx)
                            });
                        },
                    ),
                )
                .separator()
                .item(
                    PopupMenuItem::new(t(cx, "studio.sources.removeFolder"))
                        .danger()
                        .on_click(move |_, _, cx| {
                            remove.update(cx, |dock, cx| {
                                dock.run(cx, |engine| engine.remove_folder(scene_id, folder_id));
                            });
                        }),
                )
        })
        .into_any_element()
    }

    fn item_row(
        &mut self,
        scene: &Scene,
        index: usize,
        canvas: CanvasKind,
        page: Page,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let p = *Palette::global(cx);
        let item = &scene.items[index];
        let mirror = EngineState::global(cx).scenes.read(cx);
        let source = mirror
            .sources
            .iter()
            .find(|source| source.id == item.source)?
            .clone();
        let cannot_run = mirror.unavailable_sources.contains(&source.id);
        let ui = self.ui.read(cx);
        let selected = ui.selection == Some((scene.id, item.id));
        let visible = shown_on(item, canvas);
        let (scene_id, item_id, locked, in_folder) =
            (scene.id, item.id, item.locked, item.folder.is_some());
        let focus = self
            .items
            .entry(item_id)
            .or_insert_with(|| cx.focus_handle().tab_stop(true))
            .clone();
        let renaming = ui.renaming == Some(item_id);
        let name = match self
            .rename
            .as_ref()
            .filter(|field| field.target == item_id && renaming)
        {
            Some(field) => field
                .render(
                    t_args(cx, "studio.sources.renameLabel", &[("name", &source.name)]),
                    cx,
                    Self::cancel_rename,
                )
                .into_any_element(),
            None => h_flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .gap(px(8.))
                .pl(px(if in_folder { 40. } else { 16. }))
                .pr(px(4.))
                .text_color(if visible { p.text } else { p.text_3 })
                .when(selected, |this| {
                    this.font_weight(gpui::FontWeight::SEMIBOLD)
                })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(source.name.clone()),
                )
                .when(source.tipgg_widget.is_some(), |this| {
                    this.child(MonoTag::new(t(cx, "studio.sources.tipgg"), Some(p.accent)))
                })
                .when(cannot_run, |this| {
                    this.child(MonoTag::new(
                        t(cx, "common.sourceUnavailable.tag"),
                        Some(p.pending),
                    ))
                })
                .into_any_element(),
        };
        let visible_label = if visible {
            "studio.sources.hide"
        } else {
            "studio.sources.show"
        };
        let lock_label = if locked {
            "studio.sources.unlock"
        } else {
            "studio.sources.lock"
        };
        let ui_entity = self.ui.clone();
        let row =
            row(
                gpui::ElementId::Name(format!("source-{}", item_id.0).into()),
                selected,
                cx,
            )
            .debug_selector(move || format!("source-{}", item_id.0))
            .when(selected, |this| this.border_1().border_color(p.accent))
            .track_focus(&focus)
            .cursor_pointer()
            .on_click(cx.listener(move |dock, event: &gpui::ClickEvent, _, cx| {
                dock.ui.update(cx, |ui, cx| {
                    ui.select(Some((scene_id, item_id)));
                    cx.notify();
                });
                if event.click_count() == 2 {
                    open_properties(&dock.ui, scene_id, item_id, false, cx);
                }
            }))
            .on_key_down(cx.listener(move |dock, event, _, cx| {
                dock.item_key(scene_id, item_id, index, event, cx)
            }))
            .child(name)
            .child(
                icon_button(
                    gpui::ElementId::Name(format!("eye-{}", item_id.0).into()),
                    if visible { "eye" } else { "eye-off" },
                    t_args(cx, visible_label, &[("name", &source.name)]),
                )
                .debug_selector(move || format!("eye-{}", item_id.0))
                .disabled(canvas == CanvasKind::Vertical && item.vertical.is_none())
                .on_click(cx.listener(move |dock, _, _, cx| {
                    // The row around it selects or toggles on a click; this button does not.
                    cx.stop_propagation();
                    dock.run(cx, |engine| {
                        engine.set_item_visible(scene_id, item_id, canvas, !visible)
                    });
                })),
            )
            .child(
                icon_button(
                    gpui::ElementId::Name(format!("lock-{}", item_id.0).into()),
                    if locked { "lock" } else { "lock-open" },
                    t_args(cx, lock_label, &[("name", &source.name)]),
                )
                .debug_selector(move || format!("lock-{}", item_id.0))
                .text_color(if locked { p.accent } else { p.text_3 })
                .on_click(cx.listener(move |dock, _, _, cx| {
                    // The row around it selects or toggles on a click; this button does not.
                    cx.stop_propagation();
                    dock.run(cx, |engine| {
                        engine.set_item_locked(scene_id, item_id, !locked)
                    });
                })),
            );
        let target = Target::Item {
            index,
            folder: item.folder,
        };
        Some(
            self.dnd(
                row,
                Some((Dragged::Item(item_id), source.name.clone().into())),
                target,
                cx,
            )
            .context_menu(move |menu, window, cx| {
                ui_entity.update(cx, |ui, cx| {
                    ui.select(Some((scene_id, item_id)));
                    cx.notify();
                });
                source_menu(menu, &ui_entity, page, scene_id, item_id, window, cx)
            })
            .into_any_element(),
        )
    }
}

impl Render for SourcesDock {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = Self::page(window, cx);
        let canvas = self.ui.read(cx).edited_canvas(page);
        let scene = Self::scene(cx);
        let ui = self.ui.clone();
        if let Some(scene) = &scene {
            self.items
                .retain(|id, _| scene.items.iter().any(|item| item.id == *id));
            self.folders
                .retain(|id, _| scene.folders.iter().any(|folder| folder.id == *id));
        }
        // Renaming started from the menu or F2: the row's name becomes a field.
        let renaming = self.ui.read(cx).renaming;
        if let Some(item) = renaming.filter(|item| {
            self.rename
                .as_ref()
                .is_none_or(|field| field.target != *item)
        }) {
            let mirror = EngineState::global(cx).scenes.read(cx);
            let name = scene
                .as_ref()
                .and_then(|scene| scene.items.iter().find(|each| each.id == item))
                .and_then(|each| {
                    mirror
                        .sources
                        .iter()
                        .find(|source| source.id == each.source)
                })
                .map(|source| source.name.clone());
            if let Some(name) = name {
                self.rename = Some(RenameField::new(item, &name, window, cx, Self::renamed));
            }
        }
        // A drag that ended outside the list leaves no hint behind.
        if !cx.has_active_drag() {
            self.hint = None;
        }

        let body = match &scene {
            None => div().into_any_element(),
            Some(scene) if scene.items.is_empty() && scene.folders.is_empty() => {
                let ui = ui.clone();
                EmptyState::new(
                    t_args(
                        cx,
                        "studio.sources.emptySceneTitle",
                        &[("scene", &scene.name)],
                    ),
                    t(cx, "studio.sources.emptySceneBody"),
                )
                .action(
                    Button::new("add-first-source")
                        .primary()
                        .label(t(cx, "studio.sources.addAction"))
                        .h(px(CONTROL_HEIGHT))
                        .debug_selector(|| "add-first-source".into())
                        .on_click(move |_, _, cx| {
                            ui.update(cx, |ui, cx| {
                                ui.adding = true;
                                cx.notify();
                            })
                        }),
                )
                .into_any_element()
            }
            Some(scene) => {
                let mut rows = Vec::new();
                // Empty folders first: they have no item to stand at.
                for folder in scene
                    .folders
                    .iter()
                    .filter(|f| !scene.items.iter().any(|item| item.folder == Some(f.id)))
                {
                    rows.push(self.folder_row(scene, folder, canvas, cx));
                }
                for (index, item) in scene.items.iter().enumerate() {
                    let folder = item
                        .folder
                        .and_then(|id| scene.folders.iter().find(|f| f.id == id));
                    if let Some(folder) = folder {
                        if scene
                            .items
                            .iter()
                            .position(|each| each.folder == Some(folder.id))
                            == Some(index)
                        {
                            rows.push(self.folder_row(scene, folder, canvas, cx));
                        }
                        if self.ui.read(cx).collapsed.contains(&(scene.id, folder.id)) {
                            continue;
                        }
                    }
                    rows.extend(self.item_row(scene, index, canvas, page, cx));
                }
                if cx.has_active_drag() {
                    // While dragging, the end of the list takes a drop at the back, out of any folder.
                    let end = div().id("drop-end").relative().h(px(24.));
                    rows.push(self.dnd(end, None, Target::End, cx).into_any_element());
                }
                v_flex().children(rows).into_any_element()
            }
        };
        let title = match &scene {
            Some(scene) => t_args(cx, "studio.sources.titleIn", &[("scene", &scene.name)]),
            None => t(cx, "studio.sources.title"),
        };
        let this = cx.entity();
        let scene_name = scene.as_ref().map(|scene| scene.name.clone());
        let add = icon_button("add-source", "plus", t(cx, "studio.sources.add"))
            .debug_selector(|| "add-source".into())
            .disabled(scene.is_none())
            .dropdown_menu(move |menu, _, cx| {
                let (source, folder) = (this.clone(), this.clone());
                let name = scene_name.clone().unwrap_or_default();
                // A title row like the other menus, and a width that fits it.
                menu.min_w(px(200.))
                    .label(t_args(cx, "studio.sources.addMenu", &[("scene", &name)]).to_uppercase())
                    .item(
                        PopupMenuItem::new(t(cx, "studio.sources.addSource"))
                            .icon(Icon::empty().path("icons/plus.svg"))
                            .on_click(move |_, _, cx| {
                                source.update(cx, |dock, cx| {
                                    dock.ui.update(cx, |ui, cx| {
                                        ui.adding = true;
                                        cx.notify();
                                    })
                                });
                            }),
                    )
                    .item(
                        PopupMenuItem::new(t(cx, "studio.sources.addFolder"))
                            .icon(Icon::empty().path("icons/folder.svg"))
                            .on_click(move |_, window, cx| {
                                folder.update(cx, |dock, cx| dock.add_folder(window, cx));
                            }),
                    )
            });
        let errors = self
            .error
            .clone()
            .or_else(|| self.ui.read(cx).error.clone());
        div().h_full().flex_1().min_w_0().child(dock(
            "sources-dock",
            title,
            Some(add.into_any_element()),
            errors,
            body,
            cx,
        ))
    }
}
