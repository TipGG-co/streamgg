//! What the Studio opens from a source: its menu (right-click or Shift+F10 on a Sources row or on
//! the canvas box) and the confirmation before removing it.

use gpui::{App, Context, Entity, ParentElement, SharedString, Styled, Window, div, px};
use gpui_component::menu::{PopupMenu, PopupMenuItem};
use gpui_component::{Icon, h_flex};
use streamgg_engine::{
    CanvasKind, Crop, Engine, Error, Fit, ItemId, Scene, SceneId, SourceKind, Transform,
};

use super::crop;
use super::history::{Edit, Look};
use super::properties::Form;
use super::source_file::draws_nothing;
use super::ui::{StudioUi, placement, shown_on};
use super::{Page, engine};
use crate::app::{Route, Router};
use crate::components::confirm::{self, Confirm};
use crate::components::error_text;
use crate::i18n::{t, t_args};
use crate::screens::scenes::transform::{center, flip, flips, full_screen, item_size, turn};
use crate::state::{EngineState, SceneMirror};
use crate::theme::Palette;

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

/// Changes the item with `op` as one undo step, once the engine took it.
pub fn edit(
    ui: &Entity<StudioUi>,
    scene: SceneId,
    item: ItemId,
    cx: &mut App,
    op: impl FnOnce(&mut Engine) -> Result<(), Error>,
) {
    let looks = act(ui, cx, |engine| {
        let before = Look::of(engine, scene, item)?;
        op(engine)?;
        Ok((before, Look::of(engine, scene, item)?))
    });
    if let Some(edit) = looks.and_then(|(before, after)| Edit::between(scene, item, before, after))
    {
        ui.update(cx, |ui, _| ui.history.push(edit));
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

/// Opens the properties of the item, or its video filters. Its place is changed on `canvas`, or on
/// the edited canvas without one.
pub fn open_properties(
    ui: &Entity<StudioUi>,
    scene: SceneId,
    item: ItemId,
    filters: bool,
    canvas: Option<CanvasKind>,
    cx: &mut App,
) {
    ui.update(cx, |ui, cx| {
        ui.select(Some((scene, item)));
        ui.properties = Some(filters);
        ui.properties_canvas = canvas;
        cx.notify();
    });
}

/// A menu item's action, given the Studio's view state.
type Action = Box<dyn Fn(&Entity<StudioUi>, &mut App)>;

/// The source menu of `item` in `scene`, as the engine has it when the menu opens. What moves the
/// item acts on `canvas`.
pub fn source_menu(
    menu: PopupMenu,
    ui: &Entity<StudioUi>,
    canvas: CanvasKind,
    scene_id: SceneId,
    item_id: ItemId,
    window: &mut Window,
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
    let visible = shown_on(item, canvas);
    let (source_id, locked) = (source.id, item.locked);

    let on = |f: Action| {
        let ui = ui.clone();
        move |_: &gpui::ClickEvent, _: &mut Window, cx: &mut App| f(&ui, cx)
    };
    // All of it shows in a window tall enough; only a longer one scrolls.
    let mut menu = menu
        .max_h(window.viewport_size().height - px(16.))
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
                move |ui, cx| open_properties(ui, scene_id, item_id, false, Some(canvas), cx),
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
    if !draws_nothing(source.kind, &source.settings) {
        menu = menu.separator();
        for entry in picture_items(ui, canvas, &mirror, scene, index, window, cx) {
            menu = menu.item(entry);
        }
        menu = menu.item(
            PopupMenuItem::new(t(cx, "studio.menu.filters")).on_click(on(Box::new(
                move |ui, cx| open_properties(ui, scene_id, item_id, true, Some(canvas), cx),
            ))),
        );
    }
    menu = menu
        .separator()
        .item(
            PopupMenuItem::new(t(cx, "studio.menu.rename")).on_click(on(Box::new(
                move |ui, cx| start_rename(ui, scene_id, item_id, cx),
            ))),
        )
        .item(
            PopupMenuItem::new(t(cx, "studio.menu.duplicate")).on_click(on(Box::new(
                move |ui, cx| duplicate(ui, scene_id, item_id, cx),
            ))),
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

/// The entries of the source menu that place, cut and frame a picture, each one undo step. A
/// locked item has them disabled.
fn picture_items(
    ui: &Entity<StudioUi>,
    canvas: CanvasKind,
    mirror: &SceneMirror,
    scene: &Scene,
    index: usize,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> Vec<PopupMenuItem> {
    let item = &scene.items[index];
    let (scene_id, item_id, locked) = (scene.id, item.id, item.locked);
    let last = scene.items.len() - 1;
    let source_id = item.source;
    let source_size = engine(cx, |engine| Ok(engine.source_size(source_id)));
    let source_size = source_size.ok().flatten();
    let canvas_size = match canvas {
        CanvasKind::Horizontal => Some(mirror.canvases.horizontal),
        CanvasKind::Vertical => mirror.canvases.vertical,
    };
    let placed = placement(item, canvas).filter(|_| !locked);
    let now = placed.map(|placement| placement.transform).zip(canvas_size);
    let sized = now.and_then(|(transform, canvas)| {
        Some((
            transform,
            canvas,
            item_size(&transform, item.crop, source_size)?,
        ))
    });

    let entry = |label: SharedString, op: Option<Change>| {
        let ui = ui.clone();
        PopupMenuItem::new(label)
            .disabled(op.is_none())
            .on_click(move |_, _, cx| {
                if let Some(op) = &op {
                    edit(&ui, scene_id, item_id, cx, |engine| op(engine));
                }
            })
    };
    let place = |key: &str, after: Option<Transform>, cx: &App| {
        let op = after.map(|after| -> Change {
            Box::new(move |engine| engine.set_item_transform(scene_id, item_id, canvas, after))
        });
        entry(t(cx, key), op)
    };
    let full = |fit| now.map(|(transform, canvas)| full_screen(transform, canvas, fit));
    let middle = |across, down| {
        sized.map(|(transform, canvas, size)| center(transform, size, canvas, across, down))
    };
    let turned = |degrees| sized.map(|(transform, _, size)| turn(transform, size, degrees));
    let tilt = now.map_or(0., |(transform, _)| transform.rotation);
    let mirrored = now.map_or((false, false), |(transform, _)| flips(&transform));
    let flipped = |vertical| now.map(|(transform, _)| flip(transform, vertical));
    let layer = |key: &str, to: usize, cx: &App| {
        let op = (!locked && to != index).then(|| -> Change {
            Box::new(move |engine| engine.move_item(scene_id, item_id, to as u32))
        });
        entry(t(cx, key), op)
    };
    let shape = item.shape;
    let shaped = |form: Form, cx: &App| {
        let to = form.applied_to(shape);
        let op = (!locked).then(|| -> Change {
            Box::new(move |engine| engine.set_item_shape(scene_id, item_id, to))
        });
        entry(form.label(cx), op)
            .icon(Icon::empty().path(format!("icons/{}.svg", form.icon())))
            .checked(Form::of(&shape) == form)
    };
    let submenu = |key: &str,
                   entries: Vec<PopupMenuItem>,
                   window: &mut Window,
                   cx: &mut Context<PopupMenu>| {
        let menu = PopupMenu::build(window, cx, |menu, _, _| {
            entries
                .into_iter()
                .fold(menu, |menu, entry| menu.item(entry))
        });
        PopupMenuItem::submenu(t(cx, key), menu).disabled(locked)
    };

    let full = vec![
        place("studio.menu.fit", full(Fit::Contain), cx),
        place("studio.menu.fill", full(Fit::Cover), cx),
        place("studio.menu.stretch", full(Fit::Stretch), cx),
    ];
    let middle = vec![
        place("studio.menu.both", middle(true, true), cx),
        place("studio.menu.horizontally", middle(true, false), cx),
        place("studio.menu.vertically", middle(false, true), cx),
    ];
    let turned = vec![
        place("studio.menu.right90", turned(90.), cx),
        place("studio.menu.left90", turned(-90.), cx),
        place("studio.menu.turn180", turned(180.), cx),
        place(
            "studio.menu.resetRotation",
            turned(-tilt).filter(|_| tilt != 0.),
            cx,
        ),
    ];
    let flipped = vec![
        place("studio.menu.horizontal", flipped(false), cx).checked(mirrored.0),
        place("studio.menu.vertical", flipped(true), cx).checked(mirrored.1),
    ];
    let layers = vec![
        layer("studio.menu.toFront", 0, cx),
        layer("studio.menu.forward", index.saturating_sub(1), cx),
        layer("studio.menu.backward", (index + 1).min(last), cx),
        layer("studio.menu.toBack", last, cx),
    ];
    let shapes = Form::ALL.map(|form| shaped(form, cx)).into();

    let mut items = vec![
        submenu("studio.menu.fullScreen", full, window, cx),
        submenu("studio.menu.center", middle, window, cx),
    ];
    // The Live page has no canvas to crop on.
    if Router::route_in(window, cx) != Route::Studio(Page::Live) {
        items.push(crop_item(
            ui,
            canvas,
            scene_id,
            item_id,
            locked,
            source_size.is_some(),
            cx,
        ));
    }
    if item.crop != Crop::default() {
        let op = (!locked).then(|| -> Change {
            Box::new(move |engine| engine.set_item_crop(scene_id, item_id, Crop::default()))
        });
        items.push(entry(t(cx, "studio.menu.resetCrop"), op));
    }
    items.extend([
        submenu("studio.menu.rotate", turned, window, cx),
        submenu("studio.menu.flip", flipped, window, cx),
        submenu("studio.menu.layer", layers, window, cx),
        submenu("studio.menu.shape", shapes, window, cx),
    ]);
    items
}

/// What a menu entry changes of its item.
type Change = Box<dyn Fn(&mut Engine) -> Result<(), Error>>;

/// Crop, with the keys that do it without the menu. While the size of the source's picture is
/// not known it is disabled and says so.
fn crop_item(
    ui: &Entity<StudioUi>,
    canvas: CanvasKind,
    scene: SceneId,
    item: ItemId,
    locked: bool,
    known: bool,
    cx: &App,
) -> PopupMenuItem {
    if !known {
        return PopupMenuItem::new(t(cx, "studio.crop.unknown")).disabled(true);
    }
    let (label, keys) = (t(cx, "studio.menu.crop"), crop_keys(cx));
    let ui = ui.clone();
    PopupMenuItem::element({
        let label = label.clone();
        move |_, cx| {
            let soft = Palette::global(cx).text_2;
            h_flex()
                .flex_1()
                .justify_between()
                .gap(px(16.))
                .child(label.clone())
                .child(div().text_color(soft).child(keys.clone()))
        }
    })
    .accessibility_label(label)
    .disabled(locked)
    .on_click(move |_, _, cx| crop::start(&ui, scene, item, canvas, cx))
}

/// The keys that crop from a selection handle: "Option + drag".
pub fn crop_keys(cx: &App) -> SharedString {
    let key = if cfg!(target_os = "macos") {
        "Option"
    } else {
        "Alt"
    };
    t_args(cx, "studio.menu.cropKeys", &[("key", &key)])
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
