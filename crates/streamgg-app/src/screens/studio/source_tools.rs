//! What the Studio opens from a source: its menu (right-click or Shift+F10 on a Sources row or on
//! the canvas box) and the confirmation before removing it.

use gpui::{App, Context, Entity, Window};
use gpui_component::menu::{PopupMenu, PopupMenuItem};
use streamgg_engine::{Engine, Error, ItemId, SceneId, SourceKind, Transform};

use super::history::Entry;
use super::source_file::draws_nothing;
use super::ui::{StudioUi, placement, shown_on};
use super::{Page, engine};
use crate::components::confirm::{self, Confirm};
use crate::components::error_text;
use crate::i18n::{t, t_args};
use crate::screens::scenes::transform::{center_on_canvas, fit_to_canvas};
use crate::state::{EngineState, SceneMirror};

/// Runs one engine operation for the Studio's source tools; a failure is shown in the Sources
/// dock (`StudioUi::error`), success clears it. The change itself comes back through the mirror.
pub fn act<T>(
    ui: &Entity<StudioUi>,
    cx: &mut App,
    op: impl FnOnce(&mut Engine) -> Result<T, Error>,
) -> Option<T> {
    let result = engine(cx, op);
    let error = result.as_ref().err().map(|error| error_text(cx, error));
    ui.update(cx, |ui, cx| {
        ui.error = error;
        cx.notify();
    });
    result.ok()
}

/// Sets an item's transform on `canvas` and records it for undo once the engine took it.
pub fn place(ui: &Entity<StudioUi>, entry: Entry, cx: &mut App) {
    let Entry {
        scene,
        item,
        canvas,
        after,
        ..
    } = entry;
    if act(ui, cx, |engine| {
        engine.set_item_transform(scene, item, canvas, after)
    })
    .is_some()
    {
        ui.update(cx, |ui, _| ui.history.push(entry));
    }
}

/// Duplicates the item's source in its scene and selects the copy.
pub fn duplicate(ui: &Entity<StudioUi>, scene: SceneId, item: ItemId, cx: &mut App) {
    if let Some(copy) = act(ui, cx, |engine| engine.duplicate_source(scene, item)) {
        ui.update(cx, |ui, cx| {
            ui.select(Some((scene, copy)));
            cx.notify();
        });
    }
}

/// Asks before removing the item (`removal_dialog`).
pub fn ask_remove(ui: &Entity<StudioUi>, scene: SceneId, item: ItemId, cx: &mut App) {
    ui.update(cx, |ui, cx| {
        ui.select(Some((scene, item)));
        ui.removing = Some((scene, item));
        cx.notify();
    });
}

/// Starts renaming the item in its Sources row.
pub fn start_rename(ui: &Entity<StudioUi>, scene: SceneId, item: ItemId, cx: &mut App) {
    ui.update(cx, |ui, cx| {
        ui.select(Some((scene, item)));
        ui.renaming = Some(item);
        cx.notify();
    });
}

/// Opens the properties popup of the item.
pub fn open_properties(
    ui: &Entity<StudioUi>,
    scene: SceneId,
    item: ItemId,
    filters: bool,
    cx: &mut App,
) {
    ui.update(cx, |ui, cx| {
        ui.select(Some((scene, item)));
        ui.properties = Some(filters);
        cx.notify();
    });
}

/// A menu item's action, given the Studio's view state.
type Action = Box<dyn Fn(&Entity<StudioUi>, &mut App)>;

/// The source menu of `item` in `scene`, as the engine has it when the menu opens.
pub fn source_menu(
    menu: PopupMenu,
    ui: &Entity<StudioUi>,
    page: Page,
    scene_id: SceneId,
    item_id: ItemId,
    _window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let mirror = EngineState::global(cx).scenes.read(cx).clone();
    let Some(scene) = mirror.scenes.iter().find(|scene| scene.id == scene_id) else {
        return menu;
    };
    let Some(index) = scene.items.iter().position(|item| item.id == item_id) else {
        return menu;
    };
    let item = &scene.items[index];
    let Some(source) = mirror
        .sources
        .iter()
        .find(|source| source.id == item.source)
    else {
        return menu;
    };
    let canvas = ui.read(cx).edited_canvas(page);
    let visible = shown_on(item, canvas);
    // Center and Fit act on the edited canvas, as the properties popup does, and are undoable.
    let size = match canvas {
        streamgg_engine::CanvasKind::Horizontal => Some(mirror.canvases.horizontal),
        streamgg_engine::CanvasKind::Vertical => mirror.canvases.vertical,
    };
    let current = placement(item, canvas).map(|placement| placement.transform);
    let movable = !item.locked && !draws_nothing(source.kind, &source.settings);
    let moved = |to: fn(Transform, streamgg_engine::CanvasSize) -> Option<Transform>| {
        current
            .zip(size)
            .filter(|_| movable)
            .and_then(|(transform, size)| to(transform, size))
    };
    let (centered, fitted) = (moved(center_on_canvas), moved(fit_to_canvas));
    let (scene_id, item_id, source_id, locked, last) = (
        scene.id,
        item.id,
        source.id,
        item.locked,
        scene.items.len() - 1,
    );
    let entry = move |after: Transform| Entry {
        scene: scene_id,
        item: item_id,
        canvas,
        before: current.unwrap_or(after),
        after,
    };

    let on = |f: Action| {
        let ui = ui.clone();
        move |_: &gpui::ClickEvent, _: &mut Window, cx: &mut App| f(&ui, cx)
    };
    let mut menu = menu
        .label(source.name.to_uppercase())
        .item(
            PopupMenuItem::new(t(
                cx,
                if visible {
                    "studio.menu.hide"
                } else {
                    "studio.menu.show"
                },
            ))
            .disabled(placement(item, canvas).is_none())
            .on_click(on(Box::new(move |ui, cx| {
                act(ui, cx, |engine| {
                    engine.set_item_visible(scene_id, item_id, canvas, !visible)
                });
            }))),
        )
        .item(
            PopupMenuItem::new(t(
                cx,
                if locked {
                    "studio.menu.unlock"
                } else {
                    "studio.menu.lock"
                },
            ))
            .on_click(on(Box::new(move |ui, cx| {
                act(ui, cx, |engine| {
                    engine.set_item_locked(scene_id, item_id, !locked)
                });
            }))),
        )
        .separator()
        .item(
            PopupMenuItem::new(t(cx, "studio.menu.editProperties")).on_click(on(Box::new(
                move |ui, cx| open_properties(ui, scene_id, item_id, false, cx),
            ))),
        );
    if source.kind == SourceKind::Browser {
        menu = menu.item(
            PopupMenuItem::new(t(cx, "studio.menu.refreshPage")).on_click(on(Box::new(
                move |ui, cx| {
                    act(ui, cx, |engine| engine.reload_browser(source_id));
                },
            ))),
        );
    }
    menu = menu
        .item(
            PopupMenuItem::new(t(cx, "studio.menu.centerOnCanvas"))
                .disabled(centered.is_none())
                .on_click(on(Box::new(move |ui, cx| {
                    if let Some(after) = centered {
                        place(ui, entry(after), cx);
                    }
                }))),
        )
        .item(
            PopupMenuItem::new(t(cx, "studio.menu.fitToCanvas"))
                .disabled(fitted.is_none())
                .on_click(on(Box::new(move |ui, cx| {
                    if let Some(after) = fitted {
                        place(ui, entry(after), cx);
                    }
                }))),
        )
        .item(
            PopupMenuItem::new(t(cx, "studio.menu.rename")).on_click(on(Box::new(
                move |ui, cx| start_rename(ui, scene_id, item_id, cx),
            ))),
        )
        .item(
            PopupMenuItem::new(t(cx, "studio.menu.duplicate")).on_click(on(Box::new(
                move |ui, cx| duplicate(ui, scene_id, item_id, cx),
            ))),
        )
        .separator()
        .item(
            PopupMenuItem::new(t(cx, "studio.menu.moveUp"))
                .disabled(index == 0)
                .on_click(on(Box::new(move |ui, cx| {
                    act(ui, cx, |engine| {
                        engine.move_item(scene_id, item_id, index.saturating_sub(1) as u32)
                    });
                }))),
        )
        .item(
            PopupMenuItem::new(t(cx, "studio.menu.moveDown"))
                .disabled(index == last)
                .on_click(on(Box::new(move |ui, cx| {
                    act(ui, cx, |engine| {
                        engine.move_item(scene_id, item_id, (index + 1) as u32)
                    });
                }))),
        );
    // Folders only organise the list: one row per folder the item is not in, then the way out.
    let others: Vec<_> = scene
        .folders
        .iter()
        .filter(|folder| Some(folder.id) != item.folder)
        .collect();
    if !others.is_empty() || item.folder.is_some() {
        menu = menu.separator();
    }
    for folder in others {
        let id = folder.id;
        menu = menu.item(
            PopupMenuItem::new(t_args(
                cx,
                "studio.menu.moveToFolder",
                &[("name", &folder.name)],
            ))
            .on_click(on(Box::new(move |ui, cx| {
                act(ui, cx, |engine| {
                    engine.set_item_folder(scene_id, item_id, Some(id))
                });
            }))),
        );
    }
    if item.folder.is_some() {
        menu = menu.item(
            PopupMenuItem::new(t(cx, "studio.menu.removeFromFolder")).on_click(on(Box::new(
                move |ui, cx| {
                    act(ui, cx, |engine| {
                        engine.set_item_folder(scene_id, item_id, None)
                    });
                },
            ))),
        );
    }
    if let Some(audio) = source.audio {
        let hidden = audio.hidden_in_mixer;
        let key = if hidden {
            "studio.menu.showInMixer"
        } else {
            "studio.menu.hideFromMixer"
        };
        menu = menu.item(
            PopupMenuItem::new(t(cx, key)).on_click(on(Box::new(move |ui, cx| {
                act(ui, cx, |engine| {
                    engine.set_channel_hidden(source_id, !hidden)
                });
            }))),
        );
    }
    menu.separator().item(
        PopupMenuItem::new(t_args(cx, "studio.menu.remove", &[("name", &source.name)]))
            .danger()
            .on_click(on(Box::new(move |ui, cx| {
                ask_remove(ui, scene_id, item_id, cx)
            }))),
    )
}

/// How many other scenes show the item's source.
pub fn shared_with(
    mirror: &SceneMirror,
    scene: SceneId,
    source: streamgg_engine::SourceId,
) -> usize {
    mirror
        .scenes
        .iter()
        .filter(|each| each.id != scene && each.items.iter().any(|item| item.source == source))
        .count()
}

/// Opens the confirmation for the removal `StudioUi::removing` asked for, while the item still
/// exists. The request is taken, so one ask opens one dialog.
pub fn open_removal(ui: &Entity<StudioUi>, window: &mut Window, cx: &mut App) {
    let Some((scene_id, item_id)) = ui.update(cx, |ui, _| ui.removing.take()) else {
        return;
    };
    let mirror = EngineState::global(cx).scenes.read(cx);
    let Some(scene) = mirror.scenes.iter().find(|scene| scene.id == scene_id) else {
        return;
    };
    let Some(item) = scene.items.iter().find(|item| item.id == item_id) else {
        return;
    };
    let Some(source) = mirror
        .sources
        .iter()
        .find(|source| source.id == item.source)
    else {
        return;
    };
    let others = shared_with(mirror, scene_id, source.id);
    let body = if others > 0 {
        t_args(
            cx,
            "scenes.sourceProperties.confirmRemoveItem.shared",
            &[("count", &others)],
        )
    } else {
        t(cx, "scenes.sourceProperties.confirmRemoveItem.last")
    };
    let spec = Confirm {
        title: t_args(
            cx,
            "scenes.sourceProperties.confirmRemoveItem.title",
            &[("name", &source.name)],
        ),
        body,
        confirm: t(cx, "scenes.sourceProperties.confirmRemoveItem.confirm"),
        cancel: t(cx, "scenes.sourceProperties.cancel"),
        destructive: true,
    };
    let ui = ui.clone();
    confirm::open(window, cx, spec, move |_, cx| {
        if act(&ui, cx, |engine| engine.remove_item(scene_id, item_id)).is_some() {
            ui.update(cx, |ui, cx| {
                if ui.selection == Some((scene_id, item_id)) {
                    ui.select(None);
                    ui.properties = None;
                }
                cx.notify();
            });
        }
    });
}
