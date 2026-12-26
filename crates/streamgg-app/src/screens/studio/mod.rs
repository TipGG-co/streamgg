//! Studio: the preview, the Scenes / Sources / Mixer docks and the side panel (Get ready, Tips,
//! Chat).
//!
//! One view for every page, so switching between the Studio, studio mode and the vertical layout
//! keeps the docks and the side panel mounted; only the canvas area changes.
//! The engine is the source of truth: every view here reads the mirrors and calls the engine.

mod add_source;
mod aside;
mod canvas;
mod chat;
mod crop;
mod dock;
mod folder_drag;
mod history;
mod layout;
mod mixer_dock;
mod properties;
mod resize;
mod scenes_dock;
mod setup;
mod shortcuts;
mod snap;
mod source_dialog;
pub(crate) mod source_file;
mod source_tools;
mod sources_dock;
#[cfg(test)]
mod tests;
mod ui;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, AnyView, App, AppContext, Context, CursorStyle, DispatchPhase, Entity, FocusHandle,
    Global, InteractiveElement, IntoElement, KeyBinding, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, Render, Role, SharedString,
    StatefulInteractiveElement as _, Styled, Window, actions, div, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_component::switch::Switch;
use gpui_component::tooltip::Tooltip;
use gpui_component::{Disableable as _, Icon, Selectable as _, h_flex, v_flex};
use streamgg_engine::{
    CanvasKind, Engine, Error, OutputState, PreviewKind, QuickTransition, Transition,
    TransitionKind,
};

use self::add_source::AddSource;

use self::aside::Aside;
use self::canvas::{EditableCanvas, Emphasis, PreviewSurface, canvas_listener, fit, sized};
use self::dock::icon_button;
use self::history::Direction;
use self::mixer_dock::MixerDock;
use self::scenes_dock::ScenesDock;
use self::source_dialog::SourceDialog;
use self::source_file::FileKind;
use self::source_tools::open_removal;
use self::sources_dock::SourcesDock;
use self::ui::{StudioUi, VerticalView, selected};
use crate::app::{ChildWindow, Chrome, HeaderSlots, Route, Router, navigate};
use crate::components::{EmptyState, ErrorLine, error_text, icon};
use crate::i18n::{t, t_args};
use crate::screens::{clips, go_live, settings};
use crate::services::engine::EngineService;
use crate::state::EngineState;
use crate::theme::{CONTROL_HEIGHT, Palette};

/// A change to studio mode's list of quick transitions.
type QuickEdit = Box<dyn Fn(&mut Vec<QuickTransition>)>;

/// The screen's pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Main,
    Live,
    Mode,
    Vertical,
    Chat,
    Tips,
}

impl Page {
    pub const ALL: [Self; 6] = [
        Self::Main,
        Self::Live,
        Self::Mode,
        Self::Vertical,
        Self::Chat,
        Self::Tips,
    ];

    /// The route's path, for deep links and the app menu.
    pub fn path(self) -> &'static str {
        match self {
            Self::Main => "/",
            Self::Live => "/studio/live",
            Self::Mode => "/studio/mode",
            Self::Vertical => "/studio/vertical",
            Self::Chat => "/studio/chat",
            Self::Tips => "/studio/tips",
        }
    }

    /// The app frame around the page.
    pub fn chrome(self) -> Chrome {
        match self {
            Self::Main | Self::Live | Self::Mode | Self::Vertical => Chrome::Studio,
            Self::Chat => Chrome::Window(ChildWindow::Chat),
            Self::Tips => Chrome::Window(ChildWindow::Tips),
        }
    }
}

actions!(
    studio,
    [
        /// Undoes the last canvas edit.
        Undo,
        /// Redoes the last undone canvas edit.
        Redo
    ]
);

/// The key context of the Studio, where Undo and Redo are bound.
const CONTEXT: &str = "Studio";

struct KeysBound;
impl Global for KeysBound {}

/// Ctrl+Z / Cmd+Z undoes the last canvas edit, Ctrl+Shift+Z, Cmd+Shift+Z and Ctrl+Y redo it. A
/// text field keeps its own undo (its binding is deeper), and nothing happens while a dialog has
/// the focus, which sits outside the Studio's context.
fn bind_keys(cx: &mut App) {
    if cx.has_global::<KeysBound>() {
        return;
    }
    cx.set_global(KeysBound);
    cx.bind_keys([
        KeyBinding::new("ctrl-z", Undo, Some(CONTEXT)),
        KeyBinding::new("cmd-z", Undo, Some(CONTEXT)),
        KeyBinding::new("ctrl-shift-z", Redo, Some(CONTEXT)),
        KeyBinding::new("cmd-shift-z", Redo, Some(CONTEXT)),
        KeyBinding::new("ctrl-y", Redo, Some(CONTEXT)),
    ]);
}

/// Runs one engine operation; what it changed comes back through the mirrors.
pub(crate) fn engine<T>(
    cx: &App,
    op: impl FnOnce(&mut Engine) -> Result<T, Error>,
) -> Result<T, Error> {
    EngineService::global(cx).with(op)
}

pub struct StudioScreen {
    ui: Entity<StudioUi>,
    scenes: Entity<ScenesDock>,
    sources: Entity<SourcesDock>,
    mixer: Entity<MixerDock>,
    aside: Entity<Aside>,
    horizontal: Entity<EditableCanvas>,
    vertical: Entity<EditableCanvas>,
    properties: Option<Entity<SourceDialog>>,
    adding: Option<Entity<AddSource>>,
    focus: FocusHandle,
    error: Option<SharedString>,
    /// While "Clip saved" shows: the timer that takes it away, so a second clip shows it anew.
    clip_saved: Option<gpui::Task<()>>,
    /// The page the last route check saw, so the check acts on arriving and not on every notify.
    page: Option<Page>,
    /// Studio mode's stinger transition point, in ms; it goes to the engine on Enter or blur.
    stinger_point: Entity<InputState>,
    /// The open panel failed, or the file picked is not a video the engine plays.
    stinger_failed: bool,
    /// The bar over the canvas: the dual output and studio mode switches, screenshot, shortcuts.
    view_bar: Entity<ViewBar>,
    /// The docks' top edge, which changes their height from the keyboard.
    dock_edge: FocusHandle,
    /// While the docks' edge is dragged: where the pointer went down and the height then.
    resizing_docks: Option<(Point<Pixels>, Pixels)>,
}

/// The screen's view. It reads its page from the router on every render; the header keeps only
/// its own parts (the Studio's view switches sit over the canvas).
pub fn view(_header: &Entity<HeaderSlots>, window: &mut Window, cx: &mut App) -> AnyView {
    bind_keys(cx);
    cx.new(|cx| StudioScreen::new(window, cx)).into()
}

impl StudioScreen {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let ui = cx.new(|_| StudioUi::default());
        #[cfg(test)]
        cx.set_global(tests::Ui(ui.clone()));
        let state = EngineState::global(cx);
        let (scenes, outputs) = (state.scenes.clone(), state.outputs.clone());
        cx.observe(&scenes, |_, _, cx| cx.notify()).detach();
        cx.observe(&outputs, |_, _, cx| cx.notify()).detach();
        cx.observe(&ui, |_, _, cx| cx.notify()).detach();
        cx.observe_in(&Router::global(cx), window, |screen, _, window, cx| {
            screen.match_studio_mode(window, cx)
        })
        .detach();
        let scenes = EngineState::global(cx).scenes.clone();
        cx.observe_in(&scenes, window, |screen, _, window, cx| {
            screen.match_studio_mode(window, cx)
        })
        .detach();
        cx.defer_in(window, |screen, window, cx| {
            screen.match_studio_mode(window, cx)
        });
        // The detached Tips window draws from the TipGG session; the safe-area guide, the clip
        // length and the destinations come from the settings.
        let tipgg = crate::components::tipgg::TipggSession::global(cx);
        cx.observe(&tipgg, |_, _, cx| cx.notify()).detach();
        let settings = crate::components::settings_mirror::SettingsMirror::global(cx);
        cx.observe(&settings, |_, _, cx| cx.notify()).detach();
        let point = stinger_point(cx);
        let point_field = cx.new(|cx| InputState::new(window, cx).default_value(point.to_string()));
        cx.subscribe(&point_field, |screen, input, event: &InputEvent, cx| {
            if !matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                return;
            }
            let typed = input.read(cx).value().trim().parse::<u32>();
            let path = stinger_path(cx);
            if let Ok(point) = typed
                && point != stinger_point(cx)
            {
                screen.run(cx, |engine| {
                    engine.set_stinger(path.as_deref(), point);
                    Ok(())
                });
            }
        })
        .detach();
        // The field follows the engine (a collection switch, undo elsewhere) unless being typed in.
        let field = point_field.clone();
        cx.observe_in(&scenes, window, move |_, _, window, cx| {
            let point = stinger_point(cx).to_string();
            let typing = gpui::Focusable::focus_handle(field.read(cx), cx).is_focused(window);
            if !typing && field.read(cx).value() != point.as_str() {
                field.update(cx, |field, cx| field.set_value(point, window, cx));
            }
        })
        .detach();
        // Another screen came up (the nav rail and the header stay usable), and that one does not
        // hear the router any more: a dialog left open is a cancelled one, and a crop is kept as
        // when anything else ends it.
        cx.on_release(|screen, cx| {
            if let Some(dialog) = screen.properties.take() {
                dialog.update(cx, |dialog, cx| dialog.put_back(cx));
            }
            crop::finish(&screen.ui, true, cx);
        })
        .detach();
        let focus = cx.focus_handle();
        // The Studio's keys work before anything in it was clicked.
        let handle = focus.clone();
        window.defer(cx, move |window, cx| {
            if window.focused(cx).is_none() {
                window.focus(&handle, cx);
            }
        });
        Self {
            scenes: cx.new(ScenesDock::new),
            sources: cx.new(|cx| SourcesDock::new(ui.clone(), cx)),
            mixer: cx.new(|cx| MixerDock::new(ui.clone(), cx)),
            aside: cx.new(Aside::new),
            horizontal: cx.new(|cx| {
                EditableCanvas::new(CanvasKind::Horizontal, ui.clone(), focus.clone(), cx)
            }),
            vertical: cx
                .new(|cx| EditableCanvas::new(CanvasKind::Vertical, ui.clone(), focus.clone(), cx)),
            properties: None,
            adding: None,
            ui,
            focus,
            error: None,
            clip_saved: None,
            page: None,
            stinger_point: point_field,
            stinger_failed: false,
            view_bar: cx.new(ViewBar::new),
            dock_edge: cx.focus_handle().tab_stop(true),
            resizing_docks: None,
        }
    }

    /// Asks for the stinger's video in the system's open panel; a cancelled panel changes nothing.
    fn choose_stinger(&mut self, cx: &mut Context<Self>) {
        self.stinger_failed = false;
        let paths = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |screen, cx| {
            let picked = paths.await;
            screen
                .update(cx, |screen, cx| {
                    match picked {
                        Ok(Ok(Some(paths))) => {
                            let path = paths.first().and_then(|path| path.to_str());
                            // gpui's open panel takes no file-type filter: refuse here what the
                            // engine cannot play.
                            match path.filter(|path| FileKind::Media.accepts(path)) {
                                Some(path) => {
                                    let (path, point) = (path.to_string(), stinger_point(cx));
                                    screen.run(cx, |engine| {
                                        engine.set_stinger(Some(&path), point);
                                        Ok(())
                                    });
                                }
                                None => screen.stinger_failed = true,
                            }
                        }
                        Ok(Ok(None)) => {}
                        _ => screen.stinger_failed = true,
                    }
                    cx.notify();
                })
                .ok();
        })
        .detach();
    }

    /// The stinger's video and transition point, under the transition kinds while Stinger is
    /// picked. Without a video a stinger fades, and the column says so.
    fn stinger(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let p = *Palette::global(cx);
        let path = stinger_path(cx);
        let note = |text: SharedString| div().text_size(px(12.)).text_color(p.text_2).child(text);
        let file_name: Option<SharedString> = path.as_ref().map(|path| {
            std::path::Path::new(path)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(path)
                .to_string()
                .into()
        });
        let full: Option<SharedString> = path.clone().map(Into::into);
        v_flex()
            .gap(px(8.))
            .debug_selector(|| "stinger".into())
            .map(|this| match (file_name, full) {
                (Some(name), Some(full)) => this.child(
                    div()
                        .id("stinger-file")
                        .debug_selector(|| "stinger-file".into())
                        .truncate()
                        .tooltip(move |window, cx| Tooltip::new(full.clone()).build(window, cx))
                        .child(name),
                ),
                _ => this.child(
                    div()
                        .debug_selector(|| "stinger-fades".into())
                        .text_size(px(12.))
                        .text_color(p.pending)
                        .child(t(cx, "studio.mode.stingerFades")),
                ),
            })
            .child(
                Button::new("stinger-choose")
                    .label(t(
                        cx,
                        if path.is_some() {
                            "studio.mode.stingerChange"
                        } else {
                            "studio.mode.stingerChoose"
                        },
                    ))
                    .debug_selector(|| "stinger-choose".into())
                    .h(px(CONTROL_HEIGHT))
                    .on_click(cx.listener(|screen, _, _, cx| screen.choose_stinger(cx))),
            )
            .when(self.stinger_failed, |this| {
                this.child(ErrorLine(t(cx, "studio.mode.stingerFailed")))
            })
            .child(note(t(cx, "studio.mode.stingerPoint")))
            .child(
                div().debug_selector(|| "stinger-point".into()).child(
                    Input::new(&self.stinger_point)
                        .aria_label(t(cx, "studio.mode.stingerPoint"))
                        .min_h(px(CONTROL_HEIGHT))
                        .suffix(div().text_color(p.text_2).child("ms")),
                ),
            )
    }

    /// Keeps the page and the engine's studio mode together: outside studio mode there is one
    /// scene, current and on air, and no separate preview. Going from the
    /// studio mode page to the main Studio leaves studio mode; studio mode on while the main
    /// Studio shows (a collection saved in it, the Settings toggle, the Scenes menu) opens its page.
    fn match_studio_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let page = match Router::route_in(window, cx) {
            Route::Studio(page) => Some(page),
            _ => None,
        };
        let left_mode = self.page == Some(Page::Mode) && page == Some(Page::Main);
        if self.page != page {
            crop::finish(&self.ui, true, cx);
        }
        self.page = page;
        let on = EngineState::global(cx)
            .scenes
            .read(cx)
            .studio
            .preview_scene
            .is_some();
        if left_mode {
            self.run(cx, |engine| {
                engine.set_studio_mode(false);
                Ok(())
            });
        } else if on && page == Some(Page::Main) {
            navigate(Route::Studio(Page::Mode), cx);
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

    fn step(&mut self, direction: Direction, cx: &mut Context<Self>) {
        // Nothing happens behind a dialog: the canvas is not what the user is looking at.
        let ui = self.ui.read(cx);
        if ui.adding || ui.cropping.is_some() || self.properties.is_some() {
            return;
        }
        let mirror = EngineState::global(cx).scenes.read(cx).clone();
        let result = self.ui.update(cx, |ui, cx| {
            ui.history.step(direction, &mirror, |edit, look| {
                engine(cx, |engine| look.apply(engine, edit.scene, edit.item))
            })
        });
        let error = result.err().map(|error| error_text(cx, &error));
        self.ui.update(cx, |ui, cx| {
            ui.error = error;
            cx.notify();
        });
    }

    /// Keeps the popups' views in step with `StudioUi`: built when asked for, dropped when closed
    /// or when the item they are about is gone.
    fn sync_popups(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        // Another screen (Scenes, the Mixer) asked for a popup and brought the Studio up.
        if let Some(request) = crate::screens::scenes::take_studio_request(cx) {
            self.ui.update(cx, |ui, cx| {
                match request {
                    crate::screens::scenes::StudioRequest::AddSource => ui.adding = true,
                    crate::screens::scenes::StudioRequest::AddKind(kind) => {
                        ui.adding = true;
                        ui.adding_kind = Some(kind);
                    }
                    crate::screens::scenes::StudioRequest::Properties(item) => {
                        if item.is_some() {
                            ui.select(item);
                        }
                        ui.properties = Some(false);
                    }
                }
                cx.notify();
            });
        }
        crop::check(&self.ui, page, cx);
        // An open dialog stays with its item, whatever is selected or on air meanwhile.
        let open = self
            .properties
            .as_ref()
            .map(|dialog| dialog.read(cx).target());
        let ui = self.ui.read(cx);
        let adding = ui.adding;
        // The item was removed while the dialog was open. Asked of the engine: a source added a
        // moment ago is there before its change set reaches the mirror.
        if ui.properties.is_some()
            && !open.or(ui.selection).is_some_and(|(scene, item)| {
                EngineService::global(cx)
                    .with(|engine| {
                        let scenes = engine.scenes();
                        let scene = scenes.iter().find(|each| each.id == scene);
                        Ok(scene.is_some_and(|scene| scene.items.iter().any(|i| i.id == item)))
                    })
                    .unwrap_or(false)
            })
        {
            self.ui.update(cx, |ui, _| ui.properties = None);
        }
        let ui = self.ui.read(cx);
        match ui.properties {
            None => self.properties = None,
            Some(filters) if open.is_none() => {
                let mirror = EngineState::global(cx).scenes.read(cx);
                if let Some((scene, item, source)) = selected(mirror, ui) {
                    let (target, source) = ((scene.id, item.id), source.clone());
                    let edited = ui.edited_canvas(page, dual_output(cx));
                    let ui = self.ui.clone();
                    let asked = ui.update(cx, |ui, _| ui.properties_canvas.take());
                    let canvas = asked.unwrap_or(edited);
                    self.properties = Some(cx.new(|cx| {
                        SourceDialog::new(ui, target, canvas, source, filters, window, cx)
                    }));
                }
            }
            Some(_) => {}
        }
        if adding && self.adding.is_none() {
            let ui = self.ui.clone();
            self.adding = Some(cx.new(|cx| AddSource::new(ui, window, cx)));
        } else if !adding {
            self.adding = None;
        }
    }

    /// The Studio layout: the canvas area on top, the docks under it, the side
    /// panel beside. A press in the canvas area off the canvas and its controls deselects.
    fn frame(
        &self,
        area: AnyElement,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        h_flex()
            .size_full()
            .items_stretch()
            .child(
                v_flex()
                    .id("studio-main")
                    .debug_selector(|| "studio-main".into())
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .when(narrow(window), |this| {
                        this.overflow_y_scroll()
                            .track_scroll(&self.ui.read(cx).column)
                    })
                    .child(
                        div()
                            .id("canvas-area")
                            .debug_selector(|| "canvas-area".into())
                            .flex()
                            .flex_col()
                            .flex_1()
                            // A narrow window's column scrolls: room for a canvas to work on.
                            .min_h(px(if narrow(window) { 400. } else { 240. }))
                            .p(px(16.))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|screen, _, _, cx| {
                                    screen.ui.update(cx, |ui, cx| {
                                        ui.select(None);
                                        cx.notify();
                                    })
                                }),
                            )
                            .child(
                                h_flex()
                                    .flex_none()
                                    .items_start()
                                    .child(div().flex_1().min_w_0().child(self.view_bar.clone()))
                                    // Up to the area's edge, past its padding.
                                    .children(
                                        setup::tab(&self.aside, window, cx)
                                            .map(|tab| div().ml(px(8.)).mr(px(-16.)).child(tab)),
                                    ),
                            )
                            .child(area),
                    )
                    .child(self.docks(window, cx)),
            )
            .child(self.aside.clone())
    }

    /// The three docks: side by side under an edge that changes their height (drag it, or focus
    /// it and use the up and down arrows), or, in a narrow window, one under another at their
    /// usual height in the scrolling column.
    fn docks(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let p = *Palette::global(cx);
        let docks = [
            self.scenes.clone().into_any_element(),
            self.sources.clone().into_any_element(),
            self.mixer.clone().into_any_element(),
        ];
        if narrow(window) {
            return v_flex()
                .flex_none()
                .border_t_1()
                .border_color(p.border)
                .children(docks.map(|dock| div().w_full().h(layout::DOCK_HEIGHT).child(dock)))
                .into_any_element();
        }
        let height = layout::dock_height(window, cx);
        let label = t(cx, "studio.docks.resize");
        // While the edge is dragged, every move and the release count, wherever the pointer is.
        let dragging = self.resizing_docks.is_some().then(|| {
            let this = cx.entity().downgrade();
            canvas_listener(move |window| {
                let moved = this.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                    if phase != DispatchPhase::Bubble {
                        return;
                    }
                    moved
                        .update(cx, |screen, cx| {
                            let Some((pointer, from)) = screen.resizing_docks else {
                                return;
                            };
                            if event.pressed_button == Some(MouseButton::Left) {
                                // Up makes the docks taller.
                                let height = from - (event.position.y - pointer.y);
                                layout::set_dock_height(height, window, cx);
                            } else {
                                screen.resizing_docks = None;
                            }
                            cx.notify();
                        })
                        .ok();
                });
                let released = this.clone();
                window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
                    if phase == DispatchPhase::Bubble {
                        released
                            .update(cx, |screen, cx| {
                                screen.resizing_docks = None;
                                cx.notify();
                            })
                            .ok();
                    }
                });
            })
        });
        v_flex()
            .flex_none()
            .child(
                div()
                    .id("dock-edge")
                    .debug_selector(|| "dock-edge".into())
                    .role(Role::Splitter)
                    .aria_label(label.clone())
                    .w_full()
                    .h(px(6.))
                    .flex_none()
                    .border_t_1()
                    .border_color(p.border)
                    .cursor(CursorStyle::ResizeUpDown)
                    .hover(move |style| style.bg(p.border_strong))
                    .track_focus(&self.dock_edge)
                    .focus_visible(move |style| style.bg(p.accent))
                    .tooltip(move |window, cx| Tooltip::new(label.clone()).build(window, cx))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |screen, event: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            window.focus(&screen.dock_edge, cx);
                            screen.resizing_docks = Some((event.position, height));
                            cx.notify();
                        }),
                    )
                    .on_key_down(cx.listener(move |_, event: &KeyDownEvent, window, cx| {
                        let height = match event.keystroke.key.as_str() {
                            "up" => height + layout::DOCK_STEP,
                            "down" => height - layout::DOCK_STEP,
                            _ => return,
                        };
                        cx.stop_propagation();
                        layout::set_dock_height(height, window, cx);
                        cx.notify();
                    })),
            )
            .child(h_flex().h(height).children(docks))
            .children(dragging)
            .into_any_element()
    }

    /// Studio mode (SGG-SCENE-003): the preview scene (editable), the transition and the program.
    fn mode(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = *Palette::global(cx);
        let mirror = EngineState::global(cx).scenes.read(cx).clone();
        let Some(preview) = mirror
            .studio
            .preview_scene
            .and_then(|id| mirror.scenes.iter().find(|s| s.id == id))
        else {
            return v_flex()
                .child(
                    EmptyState::new(t(cx, "studio.mode.offTitle"), t(cx, "studio.mode.offBody"))
                        .action(
                            Button::new("studio-mode-on")
                                .primary()
                                .label(t(cx, "studio.mode.turnOn"))
                                .debug_selector(|| "studio-mode-on".into())
                                .h(px(CONTROL_HEIGHT))
                                .on_click(cx.listener(|screen, _, _, cx| {
                                    screen.run(cx, |engine| {
                                        engine.set_studio_mode(true);
                                        Ok(())
                                    });
                                })),
                        ),
                )
                .children(self.error.clone().map(ErrorLine))
                .into_any_element();
        };
        let program = mirror
            .scenes
            .iter()
            .find(|s| s.id == mirror.studio.program_scene)
            .map_or("—".into(), |s| s.name.clone());
        let live = EngineState::global(cx).outputs.read(cx).outputs.stream != OutputState::Idle;
        let transition = mirror.studio.transition.clone();
        let kind_name = |kind: TransitionKind, cx: &App| {
            let key = match kind {
                TransitionKind::Cut => "cut",
                TransitionKind::Fade => "fade",
                TransitionKind::Stinger => "stinger",
                TransitionKind::Move => "move",
            };
            t(cx, &format!("studio.mode.kinds.{key}"))
        };
        // A cut has no duration to show.
        let transition_label = |kind: TransitionKind, ms: u32, cx: &App| {
            if kind == TransitionKind::Cut {
                kind_name(kind, cx)
            } else {
                t_args(
                    cx,
                    "studio.mode.transitionLabel",
                    &[("kind", &kind_name(kind, cx)), ("ms", &ms)],
                )
            }
        };
        let label = transition_label(transition.kind, transition.duration_ms, cx);
        self.horizontal.update(cx, |canvas, _| {
            canvas.configure("studio.mode.previewLabel", Some(Emphasis::Preview))
        });

        // The engine may hold a transition or duration this screen has no preset for; keep it.
        let mut kinds = vec![
            TransitionKind::Cut,
            TransitionKind::Fade,
            TransitionKind::Stinger,
        ];
        if !kinds.contains(&transition.kind) {
            kinds.push(transition.kind);
        }
        let mut durations = vec![300, 500, 1000];
        if !durations.contains(&transition.duration_ms) {
            durations.push(transition.duration_ms);
            durations.sort_unstable();
        }
        let set = |change: Transition| {
            move |screen: &mut Self,
                  _: &gpui::ClickEvent,
                  _: &mut Window,
                  cx: &mut Context<Self>| {
                let change = change.clone();
                screen.run(cx, |engine| {
                    engine.set_transition(change);
                    Ok(())
                });
            }
        };
        let stinger = (transition.kind == TransitionKind::Stinger).then(|| self.stinger(cx));
        let kind_buttons = kinds.iter().map(|kind| {
            let change = Transition {
                kind: *kind,
                ..transition.clone()
            };
            let kind_id = *kind;
            Button::new(("kind", *kind as usize))
                .label(kind_name(*kind, cx))
                .debug_selector(move || format!("transition-kind-{kind_id:?}"))
                .selected(*kind == transition.kind)
                .h(px(CONTROL_HEIGHT))
                .on_click(cx.listener(set(change)))
        });
        let duration_buttons = durations.iter().map(|ms| {
            let change = Transition {
                duration_ms: *ms,
                ..transition.clone()
            };
            Button::new(("duration", *ms as usize))
                .label(t_args(cx, "studio.mode.ms", &[("ms", ms)]))
                .selected(*ms == transition.duration_ms)
                .h(px(CONTROL_HEIGHT))
                .on_click(cx.listener(set(change)))
        });
        // Each quick transition runs on a click; its menu removes it or changes its kind and
        // duration.
        let list = mirror.studio.quick_transitions.clone();
        let screen = cx.entity().downgrade();
        let edit = move |change: QuickEdit| {
            let (screen, list) = (screen.clone(), list.clone());
            move |_: &gpui::ClickEvent, _: &mut Window, cx: &mut App| {
                let mut list = list.clone();
                change(&mut list);
                screen
                    .update(cx, |screen, cx| {
                        screen.run(cx, |engine| {
                            engine.set_quick_transitions(list);
                            Ok(())
                        });
                    })
                    .ok();
            }
        };
        let quick = mirror
            .studio
            .quick_transitions
            .iter()
            .enumerate()
            .map(|(index, quick)| {
                let QuickTransition { kind, duration_ms } = *quick;
                let saved = transition.clone();
                let name = transition_label(kind, duration_ms, cx);
                let menu_label = t_args(cx, "studio.mode.quickMenu", &[("name", &name)]);
                let (kinds, edit) = (kinds.clone(), edit.clone());
                let mut durations = vec![300, 500, 1000];
                if !durations.contains(&duration_ms) {
                    durations.push(duration_ms);
                    durations.sort_unstable();
                }
                h_flex()
                    .w_full()
                    .gap(px(4.))
                    .child(
                        Button::new(("quick", index))
                            .label(name)
                            .debug_selector(move || format!("quick-{index}"))
                            .h(px(CONTROL_HEIGHT))
                            .flex_1()
                            .min_w_0()
                            .on_click(cx.listener(move |screen, _, _, cx| {
                                // A quick transition is a one-off: the saved transition comes back
                                // afterwards.
                                let quick = Transition {
                                    kind,
                                    duration_ms,
                                    ..saved.clone()
                                };
                                let saved = saved.clone();
                                screen.run(cx, |engine| {
                                    engine.set_transition(quick);
                                    let shown = engine.transition();
                                    engine.set_transition(saved);
                                    shown
                                });
                            })),
                    )
                    .child(
                        Button::new(("quick-menu", index))
                            .icon(Icon::empty().path("icons/chevron-down.svg"))
                            .tooltip(menu_label.clone())
                            .accessibility_label(menu_label)
                            .debug_selector(move || format!("quick-menu-{index}"))
                            .w(px(CONTROL_HEIGHT))
                            .h(px(CONTROL_HEIGHT))
                            .dropdown_menu(move |menu, _, cx| {
                                let mut menu = menu
                                    .item(
                                        PopupMenuItem::new(t(cx, "studio.mode.quickRemove"))
                                            .danger()
                                            .on_click(edit(Box::new(move |list| {
                                                list.remove(index);
                                            }))),
                                    )
                                    .separator();
                                for other in &kinds {
                                    let other = *other;
                                    menu = menu.item(
                                        PopupMenuItem::new(kind_name(other, cx))
                                            .checked(other == kind)
                                            .on_click(edit(Box::new(move |list| {
                                                list[index].kind = other;
                                            }))),
                                    );
                                }
                                if kind == TransitionKind::Cut {
                                    return menu;
                                }
                                menu = menu.separator();
                                for ms in &durations {
                                    let ms = *ms;
                                    menu =
                                        menu.item(
                                            PopupMenuItem::new(t_args(
                                                cx,
                                                "studio.mode.ms",
                                                &[("ms", &ms)],
                                            ))
                                            .checked(ms == duration_ms)
                                            .on_click(edit(Box::new(move |list| {
                                                list[index].duration_ms = ms;
                                            }))),
                                        );
                                }
                                menu
                            }),
                    )
            });
        let add_quick = {
            // A new one starts as the current transition.
            let new = QuickTransition {
                kind: transition.kind,
                duration_ms: transition.duration_ms,
            };
            let label = t(cx, "studio.mode.quickAdd");
            Button::new("quick-add")
                .ghost()
                .icon(Icon::empty().path("icons/plus.svg"))
                .tooltip(label.clone())
                .accessibility_label(label)
                .debug_selector(|| "quick-add".into())
                .w(px(CONTROL_HEIGHT))
                .h(px(CONTROL_HEIGHT))
                .on_click(edit(Box::new(move |list| {
                    list.push(new);
                })))
        };
        let heading = |title: SharedString, color, note: Option<SharedString>| {
            h_flex()
                .min_h(px(CONTROL_HEIGHT))
                .justify_between()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(12.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(color)
                        .child(title.to_uppercase()),
                )
                .children(
                    note.map(|note| div().text_size(px(12.)).text_color(p.text_2).child(note)),
                )
        };
        let canvas = mirror.canvases.horizontal;
        let program_label = t(cx, "studio.mode.programLabel");
        let on_air = t(cx, "studio.mode.onAir");
        h_flex()
            .w_full()
            .flex_1()
            .min_h_0()
            .items_stretch()
            .gap(px(16.))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(heading(
                        t_args(cx, "studio.mode.preview", &[("scene", &preview.name)]),
                        p.text,
                        Some(t(cx, "studio.mode.onlyYou")),
                    ))
                    .child(div().flex_1().min_h_0().child(self.horizontal.clone())),
            )
            .child(
                // Its controls can be taller than the canvases: they scroll, in the middle while
                // there is room.
                div()
                    .id("transition")
                    .debug_selector(|| "transition-panel".into())
                    .w(px(200.))
                    .flex_none()
                    .flex()
                    .flex_col()
                    .min_h_0()
                    .overflow_y_scroll()
                    // A press here is on its controls, not on the canvas area.
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        v_flex()
                            .flex_none()
                            .my_auto()
                            .w_full()
                            .gap(px(12.))
                            .child(
                                Button::new("transition-to-program")
                                    .primary()
                                    .label(t(cx, "studio.mode.toProgram"))
                                    .debug_selector(|| "transition-to-program".into())
                                    .w_full()
                                    .h(px(56.))
                                    .on_click(cx.listener(|screen, _, _, cx| {
                                        screen.run(cx, |engine| engine.transition());
                                    })),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.text_2)
                                    .debug_selector(|| "transition-current".into())
                                    .child(label),
                            )
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.text_2)
                                    .child(t(cx, "studio.mode.kind")),
                            )
                            .child(h_flex().flex_wrap().gap(px(4.)).children(kind_buttons))
                            .children(stinger)
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.text_2)
                                    .child(t(cx, "studio.mode.duration")),
                            )
                            .child(h_flex().flex_wrap().gap(px(4.)).children(duration_buttons))
                            .child(
                                h_flex()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(px(12.))
                                            .text_color(p.text_2)
                                            .child(t(cx, "studio.mode.quick").to_uppercase()),
                                    )
                                    .child(add_quick),
                            )
                            .children(quick)
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.text_3)
                                    .child(t(cx, "studio.mode.noManual")),
                            )
                            .children(self.error.clone().map(ErrorLine)),
                    ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .debug_selector(|| "program-pane".into())
                    // `live` red only on air.
                    .child(heading(
                        t_args(cx, "studio.mode.program", &[("scene", &program)]),
                        if live { p.live } else { p.text },
                        None,
                    ))
                    .child(div().flex_1().min_h_0().child(sized(move |area, _, _| {
                        PreviewSurface::new(
                            "program-preview",
                            canvas,
                            PreviewKind::Program,
                            fit(area, canvas),
                            program_label,
                        )
                        .emphasis(live.then_some(Emphasis::Live))
                        .when(live, |this| this.child(on_air_badge(on_air, p)))
                    }))),
            )
            .into_any_element()
    }

    /// The vertical layout (SGG-CANVAS-001): the 16:9 and the 9:16 canvas side by side at the same
    /// height, or one of them alone, each edited like the main preview.
    fn vertical(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let p = *Palette::global(cx);
        let canvases = EngineState::global(cx).scenes.read(cx).canvases;
        // Drawn only while dual output is on; the default is never reached.
        let vertical = canvases.vertical.unwrap_or(canvases.horizontal);
        let view = self.ui.read(cx).vertical_view;
        let horizontal = canvases.horizontal;
        let shown: Vec<_> = [
            (
                CanvasKind::Horizontal,
                horizontal,
                "studio.vertical.horizontal",
            ),
            (
                CanvasKind::Vertical,
                vertical,
                "studio.vertical.verticalCanvas",
            ),
        ]
        .into_iter()
        .filter(|(kind, _, _)| match view {
            VerticalView::Both => true,
            VerticalView::Horizontal => *kind == CanvasKind::Horizontal,
            VerticalView::Vertical => *kind == CanvasKind::Vertical,
        })
        .collect();
        let ratios: f32 = shown
            .iter()
            .map(|(_, size, _)| size.width as f32 / size.height as f32)
            .sum();
        let views = [
            (VerticalView::Vertical, "vertical", "phone"),
            (VerticalView::Horizontal, "horizontal", "landscape"),
            (VerticalView::Both, "both", "both-canvases"),
        ]
        .map(|(each, key, icon)| {
            let selected = view == each;
            icon_button(
                gpui::ElementId::Name(format!("view-{key}").into()),
                icon,
                t(cx, &format!("studio.vertical.views.{key}")),
            )
            .debug_selector(move || format!("view-{key}"))
            .selected(selected)
            .toggled(selected)
            // A bar under the chosen view, so the choice does not rest on colour.
            .border_b_2()
            .border_color(if selected {
                p.text
            } else {
                gpui::transparent_black()
            })
            .on_click(cx.listener(move |screen, _, _, cx| {
                screen.ui.update(cx, |ui, cx| {
                    ui.vertical_view = each;
                    cx.notify();
                })
            }))
        });
        let canvases = shown
            .iter()
            .map(|(kind, size, label)| {
                let entity = match kind {
                    CanvasKind::Horizontal => self.horizontal.clone(),
                    CanvasKind::Vertical => self.vertical.clone(),
                };
                let emphasis = (*kind == CanvasKind::Vertical).then_some(Emphasis::Vertical);
                entity.update(cx, |canvas, _| canvas.configure(label, emphasis));
                // Widths in proportion to the canvases' ratios give every shown canvas one height.
                let share = size.width as f32 / size.height as f32 / ratios;
                v_flex()
                    .h_full()
                    .min_w_0()
                    .flex_basis(gpui::relative(share))
                    .child(
                        h_flex()
                            .min_h(px(CONTROL_HEIGHT))
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(if emphasis.is_some() { p.accent } else { p.text })
                                    .child(t(cx, label).to_uppercase()),
                            )
                            .child(
                                div()
                                    .font_family(crate::theme::MONO)
                                    .text_size(px(12.))
                                    .text_color(p.text_2)
                                    .child(format!("{}×{}", size.width, size.height)),
                            ),
                    )
                    .child(div().flex_1().min_h_0().child(entity))
            })
            .collect::<Vec<_>>();
        let has_scene =
            ui::working_scene(EngineState::global(cx).scenes.read(cx)).map(|scene| scene.id);
        v_flex()
            .w_full()
            .flex_1()
            .min_h_0()
            .child(
                h_flex()
                    .flex_none()
                    .flex_wrap()
                    .justify_between()
                    .gap(px(16.))
                    .pb(px(12.))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        h_flex()
                            .debug_selector(|| "view-selector".into())
                            .gap(px(2.))
                            .border_1()
                            .border_color(p.border)
                            .children(views),
                    )
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .child(
                                icon_button("reflow", "reflow", t(cx, "studio.vertical.reflow"))
                                    .debug_selector(|| "reflow".into())
                                    .disabled(has_scene.is_none())
                                    .on_click(cx.listener(move |screen, _, _, cx| {
                                        if let Some(scene) = has_scene {
                                            screen.run(cx, |engine| engine.reflow_vertical(scene));
                                        }
                                    })),
                            )
                            .child(
                                icon_button(
                                    "vertical-settings",
                                    "sliders",
                                    t(cx, "studio.vertical.settings"),
                                )
                                .debug_selector(|| "vertical-settings".into())
                                .on_click(|_, _, cx| {
                                    navigate(Route::Settings(settings::Page::Video), cx)
                                }),
                            ),
                    ),
            )
            .children(self.error.clone().map(ErrorLine))
            .child(h_flex().flex_1().min_h_0().gap(px(16.)).children(canvases))
            .into_any_element()
    }

    /// Studio · Live (SGG-STUDIO-004): the studio while on air, from the engine's output state.
    fn live(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let p = *Palette::global(cx);
        let outputs = EngineState::global(cx).outputs.read(cx).outputs;
        if outputs.stream == OutputState::Idle {
            return EmptyState::new(
                t(cx, "studio.live.offAirTitle"),
                t(cx, "studio.live.offAirBody"),
            )
            .action(
                Button::new("live-go-live")
                    .primary()
                    .label(t(cx, "studio.live.goLive"))
                    .debug_selector(|| "live-go-live".into())
                    .h(px(CONTROL_HEIGHT))
                    .on_click(|_, _, cx| navigate(Route::GoLive(go_live::Page::Setup), cx)),
            )
            .into_any_element();
        }
        let mirror = EngineState::global(cx).scenes.read(cx);
        let program = mirror
            .scenes
            .iter()
            .find(|s| s.id == mirror.studio.program_scene)
            .map_or("—".into(), |s| s.name.clone());
        let canvas = mirror.canvases.horizontal;
        let settings = crate::components::settings_mirror::SettingsMirror::global(cx);
        let settings = settings.read(cx);
        let clip_seconds = settings
            .settings
            .as_ref()
            .map(|settings| settings.output.clip_length_seconds);
        let destinations: Vec<SharedString> = settings
            .destinations
            .iter()
            .flatten()
            .flat_map(|destination| {
                // What is sent: one stream per chosen canvas that has a key.
                let sent = destination.outputs().into_iter();
                let sent = sent.filter_map(|(canvas, key)| key.map(|_| canvas));
                sent.map(|canvas| {
                    let key = go_live::service_key(destination.service);
                    let name = t(cx, &format!("settings.stream.destinations.services.{key}"));
                    match canvas {
                        CanvasKind::Horizontal => name,
                        CanvasKind::Vertical => {
                            format!("{name} · {}", t(cx, "goLive.setup.vertical")).into()
                        }
                    }
                })
                .collect::<Vec<_>>()
            })
            .collect();
        let stream_key = match outputs.stream {
            OutputState::Starting => "studio.live.stream.starting",
            OutputState::Reconnecting => "studio.live.stream.reconnecting",
            OutputState::Stopping => "studio.live.stream.stopping",
            OutputState::Active | OutputState::Idle => "studio.live.stream.active",
        };
        let label = t(cx, "studio.live.preview");
        let buffering = outputs.replay_buffer == OutputState::Active;
        let on_air = t(cx, "studio.live.onAir");
        let narrow = narrow(window);
        h_flex()
            .size_full()
            .items_stretch()
            .child(
                v_flex()
                    .id("live-main")
                    .debug_selector(|| "live-main".into())
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    // Stacked docks scroll rather than being cut off.
                    .when(narrow, |this| this.overflow_y_scroll())
                    .child(div().flex_1().min_h(px(240.)).p(px(16.)).child(sized(
                        move |area, _, _| {
                            PreviewSurface::new(
                                "program-preview",
                                canvas,
                                PreviewKind::Program,
                                fit(area, canvas),
                                label,
                            )
                            .emphasis(Some(Emphasis::Live))
                            .child(on_air_badge(on_air, p))
                        },
                    )))
                    .child(
                        h_flex()
                            .min_h(px(56.))
                            .flex_wrap()
                            .gap(px(16.))
                            .px(px(16.))
                            .border_t_1()
                            .border_color(p.border)
                            .text_size(px(12.))
                            .text_color(p.text_2)
                            .child(div().text_color(p.text).child(t_args(
                                cx,
                                "studio.live.program",
                                &[("scene", &program)],
                            )))
                            .child(
                                div()
                                    .when(outputs.stream == OutputState::Reconnecting, |this| {
                                        this.text_color(p.pending)
                                    })
                                    .child(t(cx, stream_key)),
                            )
                            .children(destinations.into_iter().map(|name| {
                                h_flex()
                                    .gap(px(8.))
                                    .child(div().size(px(6.)).rounded_full().bg(p.accent))
                                    .child(name)
                            }))
                            .when(outputs.recording != OutputState::Idle, |this| {
                                this.child(window.use_keyed_state(
                                    "recording-clock",
                                    cx,
                                    |_, cx| RecordingClock::new(cx),
                                ))
                            })
                            .child(div().flex_1())
                            .when(self.clip_saved.is_some(), |this| {
                                this.child(
                                    div()
                                        .debug_selector(|| "clip-saved".into())
                                        .child(t(cx, "studio.clip.saved")),
                                )
                                .child(
                                    Button::new("open-clips")
                                        .ghost()
                                        .h(px(CONTROL_HEIGHT))
                                        .label(t(cx, "studio.clip.open"))
                                        .on_click(|_, _, cx| {
                                            navigate(Route::Clips(clips::Page::Library), cx)
                                        }),
                                )
                            })
                            .children(self.error.clone().map(ErrorLine))
                            // The Clip button is off with its reason and the way to turn it on.
                            .when(!buffering, |this| {
                                this.child(
                                    div()
                                        .text_color(p.text_2)
                                        .child(t(cx, "studio.clip.bufferOff")),
                                )
                                .child(
                                    Button::new("clip-turn-on")
                                        .ghost()
                                        .label(t(cx, "studio.clip.turnOn"))
                                        .debug_selector(|| "clip-turn-on".into())
                                        .h(px(CONTROL_HEIGHT))
                                        .on_click(|_, _, cx| {
                                            navigate(Route::Settings(settings::Page::Output), cx)
                                        }),
                                )
                            })
                            .child(
                                screenshot_button("live-screenshot", cx).on_click(cx.listener(
                                    |screen, _, _, cx| {
                                        screen.error = take_screenshot(cx);
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(
                                Button::new("clip")
                                    .label(match clip_seconds {
                                        Some(seconds) => t_args(
                                            cx,
                                            "studio.clip.label",
                                            &[("seconds", &seconds)],
                                        ),
                                        None => t(cx, "studio.clip.labelPlain"),
                                    })
                                    .debug_selector(|| "clip".into())
                                    .disabled(!buffering)
                                    .h(px(CONTROL_HEIGHT))
                                    .on_click(cx.listener(|screen, _, _, cx| {
                                        let saved = go_live::save_clip(cx);
                                        screen.clip_saved = saved.is_ok().then(|| {
                                            cx.spawn(async |screen, cx| {
                                                cx.background_executor()
                                                    .timer(CLIP_SAVED_FOR)
                                                    .await;
                                                screen
                                                    .update(cx, |screen, cx| {
                                                        screen.clip_saved = None;
                                                        cx.notify();
                                                    })
                                                    .ok();
                                            })
                                        });
                                        screen.error = saved.err().map(|error| {
                                            crate::components::error_text::error_text(cx, &error)
                                                .into()
                                        });
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(self.docks(window, cx)),
            )
            .child(self.aside.clone())
            .into_any_element()
    }
}

/// The stinger's video in the engine's transition, `None` when it has none.
fn stinger_path(cx: &App) -> Option<String> {
    let transition = &EngineState::global(cx).scenes.read(cx).studio.transition;
    let path = transition.settings.get("path")?.as_str()?.trim();
    (!path.is_empty()).then(|| path.to_string())
}

/// The stinger's transition point in ms, 0 when none is set.
fn stinger_point(cx: &App) -> u32 {
    let transition = &EngineState::global(cx).scenes.read(cx).studio.transition;
    let point = transition.settings.get("transition_point");
    point.and_then(serde_json::Value::as_u64).unwrap_or(0) as u32
}

/// How long "Clip saved" shows after a clip.
const CLIP_SAVED_FOR: std::time::Duration = std::time::Duration::from_secs(4);

/// The recording's running time on the Live page, measured by the go-live session. Ticks once a
/// second while it is drawn.
struct RecordingClock {
    session: Entity<go_live::Session>,
    _ticker: gpui::Task<()>,
}

impl RecordingClock {
    fn new(cx: &mut Context<Self>) -> Self {
        let session = go_live::Session::global(cx);
        Self {
            session,
            _ticker: cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(go_live::TICK).await;
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        return;
                    }
                }
            }),
        }
    }
}

impl Render for RecordingClock {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let time = self
            .session
            .read(cx)
            .recording
            .elapsed(true)
            .map_or_else(|| "—".to_string(), crate::components::format::format_clock);
        div()
            .debug_selector(|| "recording-clock".into())
            .child(t_args(cx, "studio.live.recording", &[("time", &time)]))
    }
}

fn on_air_badge(text: SharedString, p: Palette) -> impl IntoElement {
    div()
        .absolute()
        .top_0()
        .right_0()
        .px(px(8.))
        .py(px(3.))
        .bg(p.live)
        .text_color(p.on_accent)
        .text_size(px(12.))
        .child(text)
}

impl Render for StudioScreen {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = match Router::route_in(window, cx) {
            Route::Studio(page) => page,
            _ => Page::Main,
        };
        if matches!(page, Page::Chat | Page::Tips) {
            return Aside::detached(page, window, cx).into_any_element();
        }
        self.sync_popups(page, window, cx);
        // A remove was asked for (menu, Delete key): the dialog opens outside this frame.
        if self.ui.read(cx).removing.is_some() {
            let ui = self.ui.clone();
            window.defer(cx, move |window, cx| open_removal(&ui, window, cx));
        }
        let content = match page {
            Page::Live => self.live(window, cx),
            Page::Mode => {
                let area = self.mode(cx);
                self.frame(area, window, cx).into_any_element()
            }
            Page::Main | Page::Vertical if dual_output(cx) => {
                let area = self.vertical(cx);
                self.frame(area, window, cx).into_any_element()
            }
            Page::Vertical => {
                // Only a deep link or the scene menu gets here with dual output off.
                let area = EmptyState::new(
                    t(cx, "studio.vertical.offTitle"),
                    t(cx, "studio.vertical.offBody"),
                )
                .into_any_element();
                self.frame(area, window, cx).into_any_element()
            }
            _ => {
                self.horizontal.update(cx, |canvas, _| {
                    canvas.configure("studio.main.preview", None)
                });
                let area = div()
                    .flex_1()
                    .min_h_0()
                    .child(self.horizontal.clone())
                    .into_any_element();
                self.frame(area, window, cx).into_any_element()
            }
        };
        div()
            .id("studio")
            .debug_selector(|| "screen-studio".into())
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .relative()
            .size_full()
            .on_action(cx.listener(|screen, _: &Undo, _, cx| screen.step(Direction::Undo, cx)))
            .on_action(cx.listener(|screen, _: &Redo, _, cx| screen.step(Direction::Redo, cx)))
            .child(content)
            .children(self.properties.clone())
            .children(self.adding.clone())
            .into_any_element()
    }
}

/// The docks reflow into one column under about 760px of window width.
fn narrow(window: &Window) -> bool {
    window.viewport_size().width < px(760.)
}

/// The programme as a picture in the recording folder; the notices say where. A failure comes
/// back in words.
fn take_screenshot(cx: &App) -> Option<SharedString> {
    let app = crate::services::AppHandle::try_global(cx).cloned()?;
    crate::services::screenshot::take(&app)
        .err()
        .map(|error| crate::components::error_text::error_text(cx, &error).into())
}

/// The screenshot button, off with its reason while the engine does not run.
fn screenshot_button(id: &'static str, cx: &App) -> Button {
    let runs = EngineState::global(cx).outputs.read(cx).media_backend;
    icon_button(id, "camera", t(cx, "studio.screenshot.take"))
        .debug_selector(move || id.into())
        .tooltip(t(
            cx,
            if runs {
                "studio.screenshot.help"
            } else {
                "studio.screenshot.noEngine"
            },
        ))
        .disabled(!runs)
}

/// Dual output is the engine's vertical canvas.
fn dual_output(cx: &App) -> bool {
    EngineState::global(cx)
        .scenes
        .read(cx)
        .canvases
        .vertical
        .is_some()
}

/// A switch with its icon and name, 44 px tall. `id` names both the icon and the switch.
fn labelled_switch(id: &'static str, label: SharedString, switch: Switch) -> impl IntoElement {
    h_flex()
        .h(px(CONTROL_HEIGHT))
        .gap(px(8.))
        .child(icon(id, 18.))
        .child(
            div()
                .debug_selector(move || format!("{id}-toggle"))
                .child(switch.label(label)),
        )
}

/// The bar over the canvas on the Studio's editing pages: the dual output and studio mode
/// switches, then the screenshot and keyboard shortcut buttons. Turning a switch off leads back to the
/// main Studio, so the way out is where the way in was. Studio mode is engine state; this only
/// asks for it.
struct ViewBar {
    error: Option<SharedString>,
}

impl ViewBar {
    fn new(cx: &mut Context<Self>) -> Self {
        let state = EngineState::global(cx);
        let (scenes, outputs) = (state.scenes.clone(), state.outputs.clone());
        cx.observe(&scenes, |_, _, cx| cx.notify()).detach();
        cx.observe(&outputs, |_, _, cx| cx.notify()).detach();
        cx.observe(&Router::global(cx), |_, _, cx| cx.notify())
            .detach();
        Self { error: None }
    }
}

impl Render for ViewBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let route = Router::route_in(window, cx);
        let on = EngineState::global(cx)
            .scenes
            .read(cx)
            .studio
            .preview_scene
            .is_some();
        let live = EngineState::global(cx).outputs.read(cx).outputs.stream != OutputState::Idle;
        let inside = route == Route::Studio(Page::Mode);
        let dual = dual_output(cx);
        // As the vertical layout always has: not changed on air, where a destination may use it.
        let dual_label = t(
            cx,
            if live {
                "studio.view.dualOutputWhileLive"
            } else {
                "studio.view.dualOutput"
            },
        );
        let dual_switch = labelled_switch(
            "dual-output",
            t(cx, "studio.view.dualOutput"),
            Switch::new("dual-output")
                .checked(dual)
                .disabled(live)
                .tooltip(dual_label.clone())
                .accessibility_label(dual_label)
                .on_click(cx.listener(move |bar, checked: &bool, _, cx| {
                    let checked = *checked;
                    let result = engine(cx, |engine| {
                        engine.set_vertical_canvas(checked);
                        Ok(())
                    });
                    bar.error = result.err().map(|error| error_text(cx, &error));
                    // Studio mode shows one canvas and the vertical page nothing without two.
                    if bar.error.is_none() {
                        crate::state::catch_up(cx);
                        if checked && inside {
                            navigate(Route::Studio(Page::Vertical), cx);
                        } else if !checked && route == Route::Studio(Page::Vertical) {
                            navigate(Route::HOME, cx);
                        }
                    }
                    cx.notify();
                })),
        );
        let mode_label = t(
            cx,
            if inside {
                "studio.mode.exit"
            } else {
                "studio.bar.studioMode"
            },
        );
        let mode_switch = labelled_switch(
            "studio-mode",
            t(cx, "studio.view.studioMode"),
            Switch::new("studio-mode")
                .checked(inside)
                .tooltip(mode_label.clone())
                .accessibility_label(mode_label)
                .on_click(cx.listener(move |bar, _: &bool, _, cx| {
                    if on && !inside {
                        navigate(Route::Studio(Page::Mode), cx);
                        return;
                    }
                    let result = engine(cx, |engine| {
                        engine.set_studio_mode(!inside);
                        Ok(())
                    });
                    bar.error = result.err().map(|error| error_text(cx, &error));
                    if bar.error.is_none() {
                        crate::state::catch_up(cx);
                        navigate(
                            if inside {
                                Route::HOME
                            } else {
                                Route::Studio(Page::Mode)
                            },
                            cx,
                        );
                    }
                    cx.notify();
                })),
        );
        let screenshot =
            screenshot_button("studio-screenshot", cx).on_click(cx.listener(|bar, _, _, cx| {
                bar.error = take_screenshot(cx);
                cx.notify();
            }));
        let shortcuts = icon_button(
            "studio-shortcuts",
            "keyboard",
            t(cx, "studio.shortcuts.open"),
        )
        .debug_selector(|| "studio-shortcuts".into())
        .on_click(|_, window, cx| shortcuts::open(window, cx));
        h_flex()
            .debug_selector(|| "view-bar".into())
            .flex_none()
            .pb(px(12.))
            .items_center()
            .gap(px(16.))
            .child(dual_switch)
            .child(mode_switch)
            .children(self.error.clone().map(|error| {
                div()
                    .min_w_0()
                    .debug_selector(|| "view-bar-error".into())
                    .child(ErrorLine(error))
            }))
            .child(div().flex_1())
            .child(screenshot)
            .child(shortcuts)
    }
}
