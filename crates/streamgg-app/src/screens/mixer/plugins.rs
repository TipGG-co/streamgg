//! VST3 plugins in the Audio filters page: the list in the side panel that adds one, and what a
//! plugin's row in the chain says about it. The engine runs each plugin in a process of its own
//! and its window belongs to that process, so nothing of a plugin is drawn here.
//!
//! File, plugin and vendor names come from the plugins: text only.

use std::path::PathBuf;

use gpui::{
    AnyElement, AppContext as _, Context, Entity, EventEmitter, InteractiveElement as _,
    IntoElement, ParentElement, Render, SharedString, StatefulInteractiveElement as _, Styled,
    Subscription, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{InputEvent, InputState};
use gpui_component::{Disableable as _, h_flex, v_flex};
use serde_json::Value;
use streamgg_engine::{
    Filter, FilterKind, PluginClass, PluginFailure, PluginFile, PluginStatus, Settings, SourceId,
};

use super::filter_chain::{FilterAdded, FilterChain, add_filter};
use super::ui::{attempt, heading};
use crate::app::{Route, navigate};
use crate::components::{ErrorLine, icon, is_press, keyboard_stop, plugin_problem};
use crate::i18n::{t, t_args};
use crate::screens::settings;
use crate::services::AppHandle;
use crate::services::settings::plugin_folders;
use crate::theme::{CONTROL_HEIGHT, Palette};

/// The most rows shown at once; the search finds the rest.
const SHOWN: usize = 40;

/// The file picked last.
enum Picked {
    /// The engine loads it to see what is in it.
    Reading,
    /// It has more than one plugin: the user picks again.
    Several(Vec<PluginClass>),
    Failed(SharedString),
}

/// The plugins in the user's folders (Settings › Audio). Picking one adds it at the end of the
/// chain and reports it as a [`FilterAdded`] event.
pub struct PluginList {
    source: SourceId,
    query: Entity<InputState>,
    /// `None` while they are looked for.
    found: Option<Vec<PluginFile>>,
    picked: Option<(PathBuf, Picked)>,
    _query: Subscription,
}

impl EventEmitter<FilterAdded> for PluginList {}

impl PluginList {
    pub fn new(source: SourceId, query: Entity<InputState>, cx: &mut Context<Self>) -> Self {
        let mut list = Self {
            source,
            _query: cx.subscribe(&query, |_, _, _: &InputEvent, cx| cx.notify()),
            query,
            found: None,
            picked: None,
        };
        list.look(cx);
        list
    }

    fn look(&mut self, cx: &mut Context<Self>) {
        self.found = None;
        self.picked = None;
        cx.notify();
        let folders = plugin_folders(AppHandle::try_global(cx));
        let looking = cx.background_spawn(async move { streamgg_engine::find_plugins(&folders) });
        cx.spawn(async move |list, cx| {
            let found = looking.await;
            let _ = list.update(cx, |list, cx| {
                list.found = Some(found);
                cx.notify();
            });
        })
        .detach();
    }

    /// The files whose name has the search's words in it.
    pub fn matching(&self, cx: &gpui::App) -> Vec<PluginFile> {
        let needle = self.query.read(cx).value().trim().to_lowercase();
        let found = self.found.iter().flatten();
        let matching = found.filter(|file| file.name.to_lowercase().contains(&needle));
        matching.cloned().collect()
    }

    fn pick(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if matches!(self.picked, Some((_, Picked::Reading))) {
            return;
        }
        self.picked = Some((path.clone(), Picked::Reading));
        cx.notify();
        let folders = plugin_folders(AppHandle::try_global(cx));
        let file = path.clone();
        let reading =
            cx.background_spawn(async move { streamgg_engine::inspect_plugin(&file, &folders) });
        cx.spawn(async move |list, cx| {
            let read = reading.await;
            let _ = list.update(cx, |list, cx| list.read(path, read, cx));
        })
        .detach();
    }

    pub(super) fn read(
        &mut self,
        path: PathBuf,
        read: Result<Vec<PluginClass>, PluginFailure>,
        cx: &mut Context<Self>,
    ) {
        match read {
            Ok(classes) => match &classes[..] {
                [only] => self.add(path, only, cx),
                _ => self.picked = Some((path, Picked::Several(classes))),
            },
            Err(failure) => {
                let problem = plugin_problem(cx, &failure);
                self.picked = Some((path, Picked::Failed(problem)));
            }
        }
        cx.notify();
    }

    fn add(&mut self, path: PathBuf, class: &PluginClass, cx: &mut Context<Self>) {
        let mut settings = Settings::new();
        let file = path.to_string_lossy().into_owned();
        settings.insert("plugin_path".into(), file.into());
        settings.insert("class_id".into(), class.id.clone().into());
        match add_filter(self.source, FilterKind::Vst3, &class.name, settings, cx) {
            Ok(id) => {
                self.picked = None;
                cx.emit(FilterAdded(id));
            }
            Err(error) => self.picked = Some((path, Picked::Failed(error))),
        }
        cx.notify();
    }

    /// A row that is pressed with a click, Enter or Space.
    fn row(
        &self,
        id: String,
        name: String,
        about: SharedString,
        press: impl Fn(&mut Self, &mut Context<Self>) + Clone + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let p = *Palette::global(cx);
        let selector = id.clone();
        let on_key = press.clone();
        let focus = SharedString::from(format!("focus-{id}"));
        let row = h_flex().id(gpui::ElementId::Name(id.into()));
        keyboard_stop(row, focus, p.accent, window, cx)
            .on_key_down(cx.listener(move |list, event, _, cx| {
                if is_press(event) {
                    on_key(list, cx);
                }
            }))
            .debug_selector(move || selector.clone())
            .min_h(px(56.))
            .gap(px(12.))
            .px(px(16.))
            .py(px(12.))
            .items_center()
            .cursor_pointer()
            .border_b_1()
            .border_color(p.border)
            .hover(|this| this.bg(p.surface_raised))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .truncate()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(name),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(px(12.))
                            .text_color(p.text_2)
                            .child(about),
                    ),
            )
            .child(icon("plus", 16.).text_color(p.text_2))
            .on_click(cx.listener(move |list, _, _, cx| press(list, cx)))
    }

    fn rows(
        &self,
        file: PluginFile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let picked = self.picked.as_ref();
        let picked = picked.and_then(|(path, picked)| (*path == file.path).then_some(picked));
        let about = match picked {
            Some(Picked::Reading) => t(cx, "scenes.filters.panel.plugins.reading"),
            _ => file.path.display().to_string().into(),
        };
        let path = file.path.clone();
        let press = move |list: &mut Self, cx: &mut Context<Self>| list.pick(path.clone(), cx);
        let id = format!("add-plugin-{}", file.path.display());
        let mut rows = vec![
            self.row(id, file.name, about, press, window, cx)
                .into_any_element(),
        ];
        match picked {
            Some(Picked::Several(classes)) => rows.extend(classes.iter().map(|class| {
                let (path, picked) = (file.path.clone(), class.clone());
                let press = move |list: &mut Self, cx: &mut Context<Self>| {
                    list.add(path.clone(), &picked, cx)
                };
                let id = format!("add-class-{}", class.id);
                let vendor = class.vendor.clone().into();
                self.row(id, class.name.clone(), vendor, press, window, cx)
                    .pl(px(32.))
                    .into_any_element()
            })),
            Some(Picked::Failed(problem)) => rows.push(
                div()
                    .debug_selector(|| "plugin-refused".into())
                    .px(px(16.))
                    .py(px(12.))
                    .child(ErrorLine(problem.clone()))
                    .into_any_element(),
            ),
            _ => {}
        }
        rows
    }
}

impl Render for PluginList {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let mut matching = self.matching(cx);
        let hidden = matching.len().saturating_sub(SHOWN);
        matching.truncate(SHOWN);
        let line = |text: SharedString| {
            div()
                .p(px(16.))
                .text_size(px(12.))
                .text_color(p.text_2)
                .child(text)
        };
        let list = match &self.found {
            None => line(t(cx, "scenes.filters.panel.plugins.looking")),
            Some(found) if found.is_empty() => line(t(cx, "scenes.filters.panel.plugins.none"))
                .debug_selector(|| "no-plugins".into())
                .child(
                    Button::new("plugin-settings")
                        .label(t(cx, "scenes.filters.panel.plugins.settings"))
                        .mt(px(12.))
                        .h(px(CONTROL_HEIGHT))
                        .on_click(|_, _, cx| {
                            navigate(Route::Settings(settings::Page::Audio), cx);
                        }),
                ),
            Some(_) => {
                let rows: Vec<_> = matching
                    .into_iter()
                    .flat_map(|file| self.rows(file, window, cx))
                    .collect();
                let more = (hidden > 0).then(|| {
                    let count = [("count", &hidden as &dyn std::fmt::Display)];
                    line(t_args(cx, "scenes.filters.panel.plugins.more", &count))
                });
                v_flex().children(rows).children(more)
            }
        };
        v_flex()
            .child(
                h_flex()
                    .pl(px(16.))
                    .min_h(px(CONTROL_HEIGHT))
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(p.border)
                    .child(heading(t(cx, "scenes.filters.panel.plugins.title"), cx))
                    .child(
                        Button::new("look-for-plugins")
                            .ghost()
                            .label(t(cx, "scenes.filters.panel.plugins.again"))
                            .h(px(CONTROL_HEIGHT))
                            .disabled(self.found.is_none())
                            .debug_selector(|| "look-for-plugins".into())
                            .on_click(cx.listener(|list, _, _, cx| list.look(cx))),
                    ),
            )
            .child(list)
    }
}

impl FilterChain {
    fn open_plugin(&mut self, filter: &Filter, cx: &mut Context<Self>) {
        let hidden = crate::preview::hide_from_capture(cx);
        let (source, filter) = (self.source, filter.id);
        let opened = attempt(cx, |engine| {
            engine.open_plugin_editor(source, filter, hidden)
        });
        self.error = opened.err();
        cx.notify();
    }

    fn restart_plugin(&mut self, filter: &Filter, cx: &mut Context<Self>) {
        let (source, filter) = (self.source, filter.id);
        self.error = attempt(cx, |engine| engine.restart_plugin(source, filter)).err();
        cx.notify();
    }

    /// The plugin of a filter: its file, how it does, its window and starting it again.
    pub(super) fn plugin_row(&self, filter: &Filter, cx: &mut Context<Self>) -> AnyElement {
        let p = *Palette::global(cx);
        let id = filter.id.0;
        let path = filter.settings.get("plugin_path").and_then(Value::as_str);
        let vst3 = filter.kind == FilterKind::Vst3;
        let status = match &filter.plugin {
            _ if !vst3 => Some(t(cx, "scenes.filters.plugin.unsupported")),
            None | Some(PluginStatus::Failed(_)) => None,
            Some(PluginStatus::Loading) => Some(t(cx, "scenes.filters.plugin.loading")),
            Some(PluginStatus::Running { editor: true }) => {
                Some(t(cx, "scenes.filters.plugin.running"))
            }
            Some(PluginStatus::Running { editor: false }) => {
                Some(t(cx, "scenes.filters.plugin.noWindow"))
            }
        };
        let problem = match &filter.plugin {
            Some(PluginStatus::Failed(failure)) => Some(plugin_problem(cx, failure)),
            _ => None,
        };
        let no_window = filter.plugin == Some(PluginStatus::Running { editor: false });
        let button = if problem.is_some() {
            let restarted = filter.clone();
            Button::new(gpui::ElementId::Name(format!("plugin-restart-{id}").into()))
                .label(t(cx, "scenes.filters.plugin.restart"))
                .debug_selector(move || format!("plugin-restart-{id}"))
                .on_click(cx.listener(move |chain, _, _, cx| chain.restart_plugin(&restarted, cx)))
        } else {
            let opened = filter.clone();
            Button::new(gpui::ElementId::Name(format!("plugin-open-{id}").into()))
                .label(t(cx, "scenes.filters.plugin.open"))
                .disabled(no_window)
                .debug_selector(move || format!("plugin-open-{id}"))
                .on_click(cx.listener(move |chain, _, _, cx| chain.open_plugin(&opened, cx)))
        };
        h_flex()
            .pl(px(28.))
            .gap(px(16.))
            .items_center()
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(12.))
                    .text_color(p.text_2)
                    .child(div().truncate().child(path.unwrap_or_default().to_owned()))
                    .children(status)
                    .children(problem.map(|problem| {
                        div()
                            .debug_selector(move || format!("plugin-problem-{id}"))
                            .child(ErrorLine(problem))
                    })),
            )
            .children(vst3.then(|| button.h(px(CONTROL_HEIGHT))))
            .into_any_element()
    }
}
