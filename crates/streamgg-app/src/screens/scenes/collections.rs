//! Scene collections: create, switch, rename and delete them, and bring in OBS Studio and
//! Streamlabs Desktop collections.
//!
//! Collection names and everything in an import report come from files on disk: they are shown as
//! plain text, never parsed.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AppContext as _, Context, ElementId, Entity, InteractiveElement as _, IntoElement,
    KeyDownEvent, ParentElement, Render, SharedString, StatefulInteractiveElement as _, Styled,
    Subscription, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::{Disableable as _, h_flex, v_flex};
#[cfg(target_os = "macos")]
use streamgg_engine::SourceKind;
use streamgg_engine::{
    CollectionInfo, ImportCandidate, ImportFormat, ImportNoteKind, ImportReport,
};

use super::Page;
use crate::app::{Route, navigate};
use crate::components::confirm::{self, Confirm};
use crate::components::error_text::error_text;
use crate::components::{EmptyState, ErrorLine};
use crate::i18n::{t, t_args};
use crate::screens::go_live::is_running;
use crate::screens::mixer::ui::{attempt, panel, segmented};
use crate::services::settings;
use crate::state::EngineState;
use crate::theme::{CONTROL_HEIGHT, Palette};

const FORMATS: [(ImportFormat, &str); 2] = [
    (ImportFormat::ObsStudio, "obsStudio"),
    (ImportFormat::StreamlabsDesktop, "streamlabsDesktop"),
];

fn note_key(kind: ImportNoteKind) -> &'static str {
    match kind {
        ImportNoteKind::UnknownSourceKept => "unknownSourceKept",
        ImportNoteKind::UnknownFilterKept => "unknownFilterKept",
        ImportNoteKind::GroupFlattened => "groupFlattened",
        ImportNoteKind::NestedSceneSkipped => "nestedSceneSkipped",
        ImportNoteKind::MissingSourceSkipped => "missingSourceSkipped",
        ImportNoteKind::TransitionReplaced => "transitionReplaced",
        ImportNoteKind::StreamlabsWidget => "streamlabsWidget",
        ImportNoteKind::WidgetStyleRemoved => "widgetStyleRemoved",
        ImportNoteKind::NetworkPathRemoved => "networkPathRemoved",
    }
}

/// What looking for other apps' collections came to.
enum Found {
    Searching,
    Failed,
    List(Vec<ImportCandidate>),
}

/// The collection whose name is being edited.
struct Renaming {
    id: String,
    original: String,
    input: Entity<InputState>,
    _enter: Subscription,
}

pub struct Collections {
    name: Entity<InputState>,
    renaming: Option<Renaming>,
    found: Found,
    search: u32,
    path: Entity<InputState>,
    format: ImportFormat,
    report: Option<ImportReport>,
    /// Why the last import failed, shown by the import panel it belongs to.
    import_error: Option<SharedString>,
    error: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

impl Collections {
    #[cfg(test)]
    pub fn name_input(&self) -> &Entity<InputState> {
        &self.name
    }

    #[cfg(test)]
    pub fn path_input(&self) -> &Entity<InputState> {
        &self.path
    }

    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name = cx.new(|cx| InputState::new(window, cx));
        let path = cx.new(|cx| InputState::new(window, cx));
        let scenes = EngineState::global(cx).scenes.clone();
        let subscriptions = vec![
            cx.observe(&scenes, |_, _, cx| cx.notify()),
            cx.subscribe_in(
                &name,
                window,
                |collections, _, event: &InputEvent, window, cx| match event {
                    InputEvent::PressEnter { .. } => collections.create(window, cx),
                    _ => cx.notify(),
                },
            ),
            cx.subscribe_in(
                &path,
                window,
                |collections, _, event: &InputEvent, _, cx| match event {
                    InputEvent::PressEnter { .. } => collections.import_typed(cx),
                    _ => cx.notify(),
                },
            ),
        ];
        let mut collections = Self {
            name,
            renaming: None,
            found: Found::Searching,
            search: 0,
            path,
            format: ImportFormat::ObsStudio,
            report: None,
            import_error: None,
            error: None,
            _subscriptions: subscriptions,
        };
        collections.look(window, cx);
        collections
    }

    /// Looks for OBS Studio and Streamlabs Desktop collections, off the UI thread.
    fn look(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.found = Found::Searching;
        self.search += 1;
        let search = self.search;
        cx.spawn_in(window, async move |collections, cx| {
            let found =
                cx.background_executor()
                    .spawn(async move {
                        dirs::data_dir().map(|dir| streamgg_engine::find_importable(&dir))
                    })
                    .await;
            collections
                .update(cx, |collections, cx| {
                    if collections.search == search {
                        collections.found = found.map_or(Found::Failed, Found::List);
                        cx.notify();
                    }
                })
                .ok();
        })
        .detach();
        cx.notify();
    }

    /// The first scene of a new collection is named in the UI's language, not by the engine.
    fn create(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.name.read(cx).value().trim().to_string();
        if name.is_empty() {
            return;
        }
        let first_scene = t(cx, "scenes.collections.firstScene").to_string();
        match attempt(cx, |engine| engine.create_collection(&name, &first_scene)) {
            Ok(_) => {
                self.error = settings::add_desktop_audio(cx)
                    .err()
                    .map(|error| error_text(cx, &error).into());
                self.name
                    .update(cx, |input, cx| input.set_value("", window, cx));
            }
            Err(error) => self.error = Some(error),
        }
        cx.notify();
    }

    /// A switch replaces every scene and source, so while on air it asks first (the header's
    /// collection menu does the same).
    fn choose(&mut self, id: &str, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let outputs = EngineState::global(cx).outputs.read(cx).outputs;
        if !(is_running(outputs.stream) || is_running(outputs.recording)) {
            return self.switch(id, cx);
        }
        let (this, id) = (cx.entity(), id.to_string());
        let spec = Confirm {
            title: t_args(cx, "common.header.switchTitle", &[("name", &name)]),
            body: t(cx, "common.header.switchBody"),
            confirm: t(cx, "common.header.switchConfirm"),
            cancel: t(cx, "common.header.switchCancel"),
            destructive: false,
        };
        confirm::open(window, cx, spec, move |_, cx| {
            this.update(cx, |this, cx| this.switch(&id, cx))
        });
    }

    fn ask_delete(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let collections = EngineState::global(cx).scenes.read(cx).collections.clone();
        let Some(collection) = collections.list.iter().find(|each| each.id == id) else {
            return;
        };
        let spec = Confirm {
            title: t_args(
                cx,
                "scenes.collections.confirmDelete.title",
                &[("name", &collection.name)],
            ),
            body: t(cx, "scenes.collections.confirmDelete.body"),
            confirm: t(cx, "scenes.collections.confirmDelete.confirm"),
            cancel: t(cx, "scenes.collections.confirmDelete.cancel"),
            destructive: true,
        };
        let (this, id) = (cx.entity(), id.to_string());
        confirm::open(window, cx, spec, move |_, cx| {
            this.update(cx, |this, cx| {
                this.error = attempt(cx, |engine| engine.delete_collection(&id)).err();
                cx.notify();
            })
        });
    }

    fn switch(&mut self, id: &str, cx: &mut Context<Self>) {
        match attempt(cx, |engine| engine.switch_collection(id)) {
            Ok(()) => {
                self.error = None;
                ask_for_loaded_sources(cx);
            }
            Err(error) => self.error = Some(error),
        }
        cx.notify();
    }

    fn start_rename(
        &mut self,
        collection: &CollectionInfo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = cx.new(|cx| InputState::new(window, cx).default_value(collection.name.clone()));
        let field = input.clone();
        window.defer(cx, move |window, cx| {
            field.update(cx, |input, cx| {
                input.focus(window, cx);
                input.select_all(window, cx);
            });
        });
        let enter = cx.subscribe(&input, |collections, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                collections.save_rename(cx);
            }
        });
        self.renaming = Some(Renaming {
            id: collection.id.clone(),
            original: collection.name.clone(),
            input,
            _enter: enter,
        });
        cx.notify();
    }

    fn save_rename(&mut self, cx: &mut Context<Self>) {
        let Some(renaming) = &self.renaming else {
            return;
        };
        let next = renaming.input.read(cx).value().trim().to_string();
        if next.is_empty() || next == renaming.original {
            return;
        }
        let id = renaming.id.clone();
        match attempt(cx, |engine| engine.rename_collection(&id, &next)) {
            Ok(()) => {
                self.renaming = None;
                self.error = None;
            }
            Err(error) => self.error = Some(error),
        }
        cx.notify();
    }

    fn import(&mut self, path: &str, format: ImportFormat, cx: &mut Context<Self>) {
        let fallback = t(cx, "scenes.collections.import.fallbackName").to_string();
        let path = std::path::PathBuf::from(path);
        match attempt(cx, |engine| {
            engine.import_collection(&path, format, &fallback)
        }) {
            Ok(report) => {
                self.report = Some(report);
                self.import_error = None;
                ask_for_loaded_sources(cx);
            }
            Err(error) => self.import_error = Some(error),
        }
        cx.notify();
    }

    fn import_typed(&mut self, cx: &mut Context<Self>) {
        let path = self.path.read(cx).value().trim().to_string();
        if !path.is_empty() {
            self.import(&path, self.format, cx);
        }
    }
}

/// Collections loaded from disk may hold a camera or a microphone the user was never asked for
/// (macOS asks; Windows has nothing to ask). Called at start-up and when collections change.
pub fn ask_for_loaded_sources(cx: &mut gpui::App) {
    #[cfg(target_os = "macos")]
    {
        let kinds: Vec<SourceKind> = EngineState::global(cx)
            .scenes
            .read(cx)
            .sources
            .iter()
            .map(|source| source.kind)
            .collect();
        crate::platform::media_access::request_for_all(cx, kinds);
    }
    #[cfg(not(target_os = "macos"))]
    let _ = cx;
}

impl Render for Collections {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let mirror = EngineState::global(cx).scenes.read(cx).clone();
        let collections = mirror.collections.clone();
        let named = !self.name.read(cx).value().trim().is_empty();

        let cards: Vec<_> = collections
            .list
            .iter()
            .map(|collection| {
                let active = collection.id == collections.active;
                let meta = active.then(|| {
                    t_args(
                        cx,
                        "scenes.collections.meta",
                        &[
                            ("scenes", &mirror.scenes.len()),
                            ("sources", &mirror.sources.len()),
                        ],
                    )
                });
                self.card(collection, active, meta, collections.list.len() > 1, cx)
            })
            .collect();

        let form = h_flex()
            .gap(px(8.))
            .items_end()
            .justify_end()
            .child(
                v_flex()
                    .w(px(224.))
                    .gap(px(4.))
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(t(cx, "scenes.collections.newName")),
                    )
                    .child(
                        Input::new(&self.name)
                            .aria_label(t(cx, "scenes.collections.newName"))
                            .min_h(px(CONTROL_HEIGHT)),
                    ),
            )
            .child(
                Button::new("collection-create")
                    .primary()
                    .label(t(cx, "scenes.collections.create"))
                    .h(px(CONTROL_HEIGHT))
                    .disabled(!named)
                    .debug_selector(|| "collection-create".into())
                    .on_click(
                        cx.listener(|collections, _, window, cx| collections.create(window, cx)),
                    ),
            );

        let unreadable = (!collections.unreadable.is_empty()).then(|| {
            EmptyState::new(
                t_args(
                    cx,
                    "scenes.collections.unreadableTitle",
                    &[("count", &collections.unreadable.len())],
                ),
                t_args(
                    cx,
                    "scenes.collections.unreadableBody",
                    &[("files", &collections.unreadable.join(", "))],
                ),
            )
        });

        div()
            .id("scenes-collections")
            .debug_selector(|| "screen-collections".into())
            .size_full()
            .overflow_y_scroll()
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(1180.))
                    .mx_auto()
                    .px(px(32.))
                    .pt(px(32.))
                    .pb(px(48.))
                    .child(
                        div()
                            .text_size(px(26.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(t(cx, "scenes.collections.title")),
                    )
                    .child(
                        div()
                            .mt(px(8.))
                            .max_w(px(620.))
                            .text_color(p.text_soft)
                            .child(t(cx, "scenes.collections.subtitle")),
                    )
                    .child(
                        v_flex()
                            .mt(px(28.))
                            .gap(px(16.))
                            .child(form)
                            .children(self.error.clone().map(ErrorLine))
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .items_start()
                                    .gap(px(16.))
                                    .children(cards),
                            )
                            .children(unreadable)
                            // The report goes above the panel, where the click that made it is.
                            .children(
                                self.report
                                    .as_ref()
                                    .map(|report| self.report_panel(report, cx)),
                            )
                            .child(self.import_panel(cx))
                            .children(self.import_error.clone().map(|error| {
                                div()
                                    .debug_selector(|| "import-error".into())
                                    .child(ErrorLine(error))
                            })),
                    ),
            )
    }
}

impl Collections {
    fn card(
        &mut self,
        collection: &CollectionInfo,
        active: bool,
        meta: Option<SharedString>,
        can_delete: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let p = *Palette::global(cx);
        let id = collection.id.clone();
        let key = id.clone();
        let name: SharedString = collection.name.clone().into();
        let renaming = self.renaming.as_ref().filter(|renaming| renaming.id == id);

        let actions = match renaming {
            Some(renaming) => {
                let unchanged = {
                    let typed = renaming.input.read(cx).value().trim().to_string();
                    typed.is_empty() || typed == renaming.original
                };
                h_flex()
                    .gap(px(8.))
                    .items_end()
                    .capture_key_down(cx.listener(|collections, event: &KeyDownEvent, _, cx| {
                        if event.keystroke.key == "escape" {
                            cx.stop_propagation();
                            collections.renaming = None;
                            cx.notify();
                        }
                    }))
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&renaming.input)
                                .aria_label(t_args(
                                    cx,
                                    "scenes.collections.renameLabel",
                                    &[("name", &name)],
                                ))
                                .min_h(px(CONTROL_HEIGHT)),
                        ),
                    )
                    .child(
                        Button::new("collection-save")
                            .label(t(cx, "scenes.collections.save"))
                            .h(px(CONTROL_HEIGHT))
                            .disabled(unchanged)
                            .debug_selector(|| "collection-save".into())
                            .on_click(
                                cx.listener(|collections, _, _, cx| collections.save_rename(cx)),
                            ),
                    )
                    .child(
                        Button::new("collection-cancel")
                            .label(t(cx, "scenes.collections.cancel"))
                            .h(px(CONTROL_HEIGHT))
                            .on_click(cx.listener(|collections, _, _, cx| {
                                collections.renaming = None;
                                cx.notify();
                            })),
                    )
                    .into_any_element()
            }
            None => {
                let info = collection.clone();
                let for_delete = id.clone();
                let for_switch = id.clone();
                let for_switch_name = collection.name.clone();
                let switch_selector = id.clone();
                h_flex()
                    .flex_wrap()
                    .gap(px(8.))
                    .mt(px(12.))
                    .child(if active {
                        Button::new(ElementId::Name(format!("edit-scenes-{key}").into()))
                            .label(t(cx, "scenes.collections.editScenes"))
                            .h(px(CONTROL_HEIGHT))
                            .debug_selector(|| "edit-scenes".into())
                            .on_click(|_, _, cx| navigate(Route::Scenes(Page::Scenes), cx))
                    } else {
                        Button::new(ElementId::Name(format!("switch-{key}").into()))
                            .primary()
                            .label(t(cx, "scenes.collections.switch"))
                            .accessibility_label(t_args(
                                cx,
                                "scenes.collections.switchTo",
                                &[("name", &name)],
                            ))
                            .h(px(CONTROL_HEIGHT))
                            .debug_selector(move || format!("switch-{switch_selector}"))
                            .on_click(cx.listener(move |collections, _, window, cx| {
                                collections.choose(&for_switch, &for_switch_name, window, cx)
                            }))
                    })
                    .child(
                        Button::new(ElementId::Name(format!("rename-{key}").into()))
                            .label(t(cx, "scenes.collections.renameShort"))
                            .accessibility_label(t_args(
                                cx,
                                "scenes.collections.rename",
                                &[("name", &name)],
                            ))
                            .h(px(CONTROL_HEIGHT))
                            .debug_selector({
                                let key = key.clone();
                                move || format!("rename-{key}")
                            })
                            .on_click(cx.listener(move |collections, _, window, cx| {
                                collections.start_rename(&info, window, cx)
                            })),
                    )
                    .child(
                        Button::new(ElementId::Name(format!("delete-{key}").into()))
                            .danger()
                            .label(t(cx, "scenes.collections.deleteShort"))
                            .accessibility_label(t_args(
                                cx,
                                "scenes.collections.delete",
                                &[("name", &name)],
                            ))
                            .h(px(CONTROL_HEIGHT))
                            .disabled(active || !can_delete)
                            .debug_selector({
                                let key = key.clone();
                                move || format!("delete-{key}")
                            })
                            .on_click(cx.listener(move |collections, _, window, cx| {
                                collections.ask_delete(&for_delete, window, cx)
                            })),
                    )
                    .into_any_element()
            }
        };

        v_flex()
            .id(ElementId::Name(format!("collection-{key}").into()))
            .debug_selector(move || format!("collection-{key}"))
            .w(px(340.))
            .border_1()
            .border_color(if active { p.accent } else { p.border })
            .bg(p.surface)
            // Scene pictures need the media engine: a plain band stands in.
            .child(
                div()
                    .relative()
                    .h(px(150.))
                    .border_b_1()
                    .border_color(p.border)
                    .bg(p.surface_raised)
                    .when(active, |this| {
                        this.child(
                            div()
                                .absolute()
                                .top(px(8.))
                                .left(px(8.))
                                .px(px(8.))
                                .py(px(2.))
                                .bg(p.accent)
                                .text_color(p.on_accent)
                                .text_size(px(12.))
                                .child(t(cx, "scenes.collections.inUse")),
                        )
                    }),
            )
            .child(
                v_flex()
                    .gap(px(4.))
                    .p(px(16.))
                    // Collection names come from files on disk: text only.
                    .child(
                        div()
                            .text_size(px(16.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(name.clone()),
                    )
                    .children(
                        meta.map(|meta| div().text_size(px(12.)).text_color(p.text_2).child(meta)),
                    )
                    .child(actions)
                    .when(active, |this| {
                        this.child(
                            div()
                                .text_size(px(12.))
                                .text_color(p.text_2)
                                .child(t(cx, "scenes.collections.cannotDeleteActive")),
                        )
                    }),
            )
            .into_any_element()
    }

    /// OBS Studio and Streamlabs Desktop collections found on this computer, and a path field for
    /// any other file.
    fn import_panel(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = *Palette::global(cx);
        let typed = !self.path.read(cx).value().trim().is_empty();
        let on = FORMATS
            .iter()
            .find(|(format, _)| *format == self.format)
            .map_or("obsStudio", |(_, key)| *key);
        let choices: Vec<(&'static str, SharedString)> = FORMATS
            .iter()
            .map(|(_, key)| {
                (
                    *key,
                    t(cx, &format!("scenes.collections.import.formats.{key}")),
                )
            })
            .collect();
        let this = cx.entity();

        let found = match &self.found {
            Found::Searching => div()
                .debug_selector(|| "import-searching".into())
                .text_color(p.text_2)
                .child(t(cx, "scenes.collections.import.searching"))
                .into_any_element(),
            Found::Failed => EmptyState::new(
                t(cx, "scenes.collections.import.searchErrorTitle"),
                t(cx, "scenes.collections.import.searchErrorBody"),
            )
            .action(
                Button::new("import-retry")
                    .label(t(cx, "scenes.collections.import.retry"))
                    .h(px(CONTROL_HEIGHT))
                    .on_click(
                        cx.listener(|collections, _, window, cx| collections.look(window, cx)),
                    ),
            )
            .into_any_element(),
            Found::List(list) if list.is_empty() => EmptyState::new(
                t(cx, "scenes.collections.import.noneTitle"),
                t(cx, "scenes.collections.import.noneBody"),
            )
            .into_any_element(),
            Found::List(list) => v_flex()
                .gap(px(4.))
                .children(list.iter().enumerate().map(|(index, candidate)| {
                    let (path, format) = (candidate.path.clone(), candidate.format);
                    let name: SharedString = candidate.name.clone().into();
                    let format_key = FORMATS
                        .iter()
                        .find(|(each, _)| *each == candidate.format)
                        .map_or("obsStudio", |(_, key)| *key);
                    h_flex()
                        .gap(px(8.))
                        .px(px(12.))
                        .py(px(8.))
                        .items_center()
                        .border_1()
                        .border_color(p.border)
                        .bg(p.surface)
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .child(name.clone()),
                                )
                                .child(div().text_size(px(12.)).text_color(p.text_2).child(t(
                                    cx,
                                    &format!("scenes.collections.import.formats.{format_key}"),
                                ))),
                        )
                        .child(
                            Button::new(ElementId::Name(format!("import-found-{index}").into()))
                                .label(t(cx, "scenes.collections.import.importShort"))
                                .accessibility_label(t_args(
                                    cx,
                                    "scenes.collections.import.importNamed",
                                    &[("name", &name)],
                                ))
                                .h(px(CONTROL_HEIGHT))
                                .debug_selector(move || format!("import-found-{index}"))
                                .on_click(cx.listener(move |collections, _, _, cx| {
                                    collections.import(&path, format, cx)
                                })),
                        )
                }))
                .into_any_element(),
        };

        panel(cx)
            .gap(px(16.))
            .px(px(16.))
            .py(px(12.))
            .child(
                div()
                    .text_size(px(12.))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(p.text_2)
                    .child(t(cx, "scenes.collections.import.title").to_uppercase()),
            )
            .child(
                v_flex()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(t(cx, "scenes.collections.import.foundTitle")),
                    )
                    .child(found),
            )
            .child(
                v_flex()
                    .gap(px(12.))
                    .pt(px(16.))
                    .border_t_1()
                    .border_color(p.border)
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap(px(8.))
                            .items_end()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w(px(320.))
                                    .gap(px(4.))
                                    .child(
                                        div()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .child(t(cx, "scenes.collections.import.path")),
                                    )
                                    .child(
                                        Input::new(&self.path)
                                            .aria_label(t(cx, "scenes.collections.import.path"))
                                            .min_h(px(CONTROL_HEIGHT)),
                                    ),
                            )
                            .child(
                                v_flex()
                                    .gap(px(4.))
                                    .child(
                                        div()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .child(t(cx, "scenes.collections.import.format")),
                                    )
                                    .child(segmented(
                                        "import-format",
                                        &choices,
                                        on,
                                        move |key, _, cx| {
                                            let format = FORMATS
                                                .iter()
                                                .find(|(_, each)| *each == key)
                                                .map_or(ImportFormat::ObsStudio, |(format, _)| {
                                                    *format
                                                });
                                            this.update(cx, |collections, cx| {
                                                collections.format = format;
                                                cx.notify();
                                            });
                                        },
                                    )),
                            )
                            .child(
                                Button::new("import-typed")
                                    .label(t(cx, "scenes.collections.import.import"))
                                    .h(px(CONTROL_HEIGHT))
                                    .disabled(!typed)
                                    .debug_selector(|| "import-typed".into())
                                    .on_click(cx.listener(|collections, _, _, cx| {
                                        collections.import_typed(cx)
                                    })),
                            ),
                    )
                    .child(div().text_size(px(12.)).text_color(p.text_2).child(format!(
                        "{} {}",
                        t(cx, "scenes.collections.import.pathHelp"),
                        t(cx, "scenes.collections.import.noFileDialog")
                    )))
                    .when(!typed, |this| {
                        this.child(
                            div()
                                .text_size(px(12.))
                                .text_color(p.text_3)
                                .child(t(cx, "scenes.hints.needsPath")),
                        )
                    }),
            )
            .into_any_element()
    }

    /// What an import did, including everything it could not bring over. Stays until dismissed.
    fn report_panel(&self, report: &ImportReport, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = *Palette::global(cx);
        panel(cx)
            .id("import-report")
            .debug_selector(|| "import-report".into())
            .gap(px(12.))
            .p(px(16.))
            .child(
                h_flex()
                    .gap(px(12.))
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(12.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(p.text_2)
                            .child(
                                t_args(
                                    cx,
                                    "scenes.collections.report.title",
                                    &[("name", &report.collection.name)],
                                )
                                .to_uppercase(),
                            ),
                    )
                    .child(
                        Button::new("report-dismiss")
                            .label(t(cx, "scenes.collections.report.dismiss"))
                            .debug_selector(|| "report-dismiss".into())
                            .on_click(cx.listener(|collections, _, _, cx| {
                                collections.report = None;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .debug_selector(|| "report-summary".into())
                    .text_size(px(12.))
                    .text_color(p.text_2)
                    .child(t_args(
                        cx,
                        "scenes.collections.report.summary",
                        &[("scenes", &report.scenes), ("sources", &report.sources)],
                    )),
            )
            .child(if report.notes.is_empty() {
                div()
                    .child(t(cx, "scenes.collections.report.noNotes"))
                    .into_any_element()
            } else {
                v_flex()
                    .gap(px(8.))
                    .child(t_args(
                        cx,
                        "scenes.collections.report.notesIntro",
                        &[("count", &report.notes.len())],
                    ))
                    .children(report.notes.iter().map(|note| {
                        v_flex()
                            .gap(px(2.))
                            .px(px(12.))
                            .py(px(8.))
                            .border_1()
                            .border_color(p.border)
                            .bg(p.surface)
                            .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(t(
                                cx,
                                &format!("scenes.collections.report.notes.{}", note_key(note.kind)),
                            )))
                            // Subject and detail are names and ids from the imported file: text only.
                            .child(div().text_size(px(12.)).text_color(p.text_2).child(
                                if note.detail.is_empty() {
                                    note.subject.clone()
                                } else {
                                    format!("{} · {}", note.subject, note.detail)
                                },
                            ))
                    }))
                    .into_any_element()
            })
            .into_any_element()
    }
}
