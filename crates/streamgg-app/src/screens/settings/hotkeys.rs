//! Settings › Hotkeys.

use std::collections::HashSet;

use gpui::{
    AnyElement, App, Context, Entity, InteractiveElement, IntoElement, ParentElement, Render,
    SharedString, Styled, Subscription, Window, div, px,
};
use gpui_component::{h_flex, v_flex};
use serde_json::json;

use super::form::Form;
use super::hotkey_actions::{Names, Offered, target_of, tipgg_actions};
use super::key_capture::key_capture;
use super::page::Page;
use super::rows::{help, toggle_row};
use super::ui::{Commit, alert, bold_note, column, columns, field, group, input, note};
use crate::i18n::{t, t_args};
use crate::services::hotkeys::{HotkeyAction, HotkeyBinding, alerts_ready};
use crate::state::EngineState;
use crate::theme::Palette;

pub struct Hotkeys {
    form: Entity<Form>,
    query: SharedString,
    /// The action whose key was edited last, to show the backend's refusal next to its row.
    edited: Option<HotkeyAction>,
    _subscriptions: Vec<Subscription>,
}

impl Hotkeys {
    pub fn new(form: Entity<Form>, cx: &mut Context<Self>) -> Self {
        let scenes = EngineState::global(cx).scenes.clone();
        let outputs = EngineState::global(cx).outputs.clone();
        Self {
            _subscriptions: vec![
                cx.observe(&form, |_, _, cx| cx.notify()),
                cx.observe(&scenes, |_, _, cx| cx.notify()),
                cx.observe(&outputs, |_, _, cx| cx.notify()),
            ],
            form,
            query: SharedString::default(),
            edited: None,
        }
    }

    fn bindings(&self, cx: &App) -> Vec<HotkeyBinding> {
        self.form
            .read(cx)
            .get("bindings", cx)
            .and_then(|value| serde_json::from_value(value).ok())
            .unwrap_or_default()
    }

    /// Binds `action` to `shortcut`, or clears its binding.
    fn assign(&mut self, action: HotkeyAction, shortcut: Option<String>, cx: &mut Context<Self>) {
        let mut next = self.bindings(cx);
        next.retain(|binding| binding.action != action);
        let existing = self
            .bindings(cx)
            .iter()
            .position(|binding| binding.action == action);
        if let Some(shortcut) = shortcut {
            let binding = HotkeyBinding {
                action: action.clone(),
                shortcut,
            };
            // An edited binding keeps its place in the list.
            match existing {
                Some(index) => next.insert(index.min(next.len()), binding),
                None => next.push(binding),
            }
        }
        self.edited = Some(action);
        self.form.update(cx, |form, cx| {
            form.save(vec![("bindings", json!(next))], cx);
        });
    }
}

/// Why a press of this hotkey does nothing right now; the shell registers no key for such a
/// binding.
fn note_of(
    action: &HotkeyAction,
    names: &Names,
    off_air: &HashSet<String>,
    media_backend: bool,
    cx: &App,
) -> Option<SharedString> {
    match action {
        HotkeyAction::ToggleStream
        | HotkeyAction::ToggleRecording
        | HotkeyAction::TogglePauseRecording
        | HotkeyAction::SaveClip
        | HotkeyAction::TakeScreenshot
        | HotkeyAction::PushToTalk => (!media_backend).then(|| t(cx, "settings.hotkeys.noEngine")),
        HotkeyAction::ToggleMute { .. }
        | HotkeyAction::SwitchScene { .. }
        | HotkeyAction::ToggleSource { .. } => {
            if !names.has(target_of(action).unwrap_or_default()) {
                return Some(t(cx, "settings.hotkeys.elsewhere"));
            }
            match action {
                HotkeyAction::ToggleSource { source } if off_air.contains(source) => {
                    Some(t(cx, "settings.hotkeys.offAir"))
                }
                _ => None,
            }
        }
        HotkeyAction::SkipAlert
        | HotkeyAction::ReplayLastAlert
        | HotkeyAction::ToggleAlertsPaused
        | HotkeyAction::SkipMediashare => {
            (!alerts_ready(cx)).then(|| t(cx, "settings.hotkeys.alertsLive"))
        }
        // TipGG plays the next video by itself, and there is no soundboard.
        _ => Some(t(cx, "settings.unavailable")),
    }
}

fn kind_of(action: &HotkeyAction) -> &'static str {
    match action {
        HotkeyAction::ToggleMute { .. } => "toggleMute",
        HotkeyAction::SwitchScene { .. } => "switchScene",
        HotkeyAction::ToggleSource { .. } => "toggleSource",
        _ => "",
    }
}

impl Render for Hotkeys {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let form = self.form.clone();
        let placeholder = t(cx, "settings.hotkeys.search.placeholder");
        let search = {
            let this = this.clone();
            field(
                window,
                cx,
                "field-hotkeys-search",
                "",
                Some(placeholder),
                false,
                Commit::OnChange,
                move |typed, _, cx| {
                    let typed = SharedString::from(typed.to_owned());
                    this.update(cx, |hotkeys, cx| {
                        if hotkeys.query != typed {
                            hotkeys.query = typed;
                            cx.notify();
                        }
                    });
                    false
                },
            )
        };
        let toolbar = v_flex()
            .w(px(224.))
            .gap(px(4.))
            .child(note(t(cx, "settings.hotkeys.search.label"), cx))
            .child(input(&search, "hotkeys-search", cx));
        let bindings = self.bindings(cx);
        let names = Names::of(cx);
        let offered = Offered::of(cx);
        let (media_backend, program) = {
            let state = EngineState::global(cx);
            (
                state.outputs.read(cx).media_backend,
                state.scenes.read(cx).studio.program_scene,
            )
        };
        // The shell registers a source key only while the scene on air shows the source.
        let off_air: HashSet<String> = {
            let scenes = EngineState::global(cx).scenes.read(cx);
            let on_air: HashSet<_> = scenes
                .scenes
                .iter()
                .find(|scene| scene.id == program)
                .map(|scene| scene.items.iter().map(|item| item.source).collect())
                .unwrap_or_default();
            scenes
                .sources
                .iter()
                .filter(|source| !on_air.contains(&source.id))
                .map(|source| source.uuid.clone())
                .collect()
        };
        // Bindings whose target is not listed (it belongs to another collection) stay, so they can
        // be seen and cleared.
        let listed: HashSet<&HotkeyAction> =
            offered.mutes.iter().chain(&offered.in_scenes).collect();
        let elsewhere = |kinds: &[&str]| -> Vec<HotkeyAction> {
            bindings
                .iter()
                .map(|binding| binding.action.clone())
                .filter(|action| kinds.contains(&kind_of(action)) && !listed.contains(action))
                .collect()
        };
        let mut stream = vec![
            HotkeyAction::ToggleStream,
            HotkeyAction::ToggleRecording,
            HotkeyAction::TogglePauseRecording,
            HotkeyAction::SaveClip,
            HotkeyAction::TakeScreenshot,
        ];
        stream.extend(offered.mutes.clone());
        stream.extend(elsewhere(&["toggleMute"]));
        stream.push(HotkeyAction::PushToTalk);
        let mut scenes = offered.in_scenes.clone();
        scenes.extend(elsewhere(&["switchScene", "toggleSource"]));

        let needle = self.query.trim().to_lowercase();
        let refused = form.read(cx).store().read(cx).refused_hotkeys.clone();
        let refused_text = (!refused.is_empty()).then(|| {
            let actions = refused
                .iter()
                .map(|action| names.label(action, cx).to_string())
                .collect::<Vec<_>>()
                .join(", ");
            t_args(cx, "settings.hotkeys.refused", &[("actions", &actions)])
        });
        let error = form.read(cx).errors.get("bindings").cloned();
        let edited = self.edited.clone();

        let mut lists: Vec<Vec<AnyElement>> = Vec::new();
        for actions in [&stream, &scenes, &tipgg_actions()] {
            let rows: Vec<AnyElement> = actions
                .iter()
                .filter_map(|action| {
                    let label = names.label(action, cx);
                    let shortcut = bindings
                        .iter()
                        .find(|binding| binding.action == *action)
                        .map(|binding| binding.shortcut.clone());
                    let haystack =
                        format!("{label} {}", shortcut.clone().unwrap_or_default()).to_lowercase();
                    if !needle.is_empty() && !haystack.contains(&needle) {
                        return None;
                    }
                    let note = note_of(action, &names, &off_air, media_backend, cx);
                    let failure = (edited.as_ref() == Some(action))
                        .then(|| error.clone())
                        .flatten();
                    let target = this.clone();
                    let key = SharedString::from(serde_json::to_string(action).unwrap_or_default());
                    let action = action.clone();
                    Some(hotkey_row(
                        window,
                        cx,
                        key,
                        label,
                        note,
                        shortcut,
                        failure,
                        move |shortcut, _, cx| {
                            target.update(cx, |hotkeys, cx| {
                                hotkeys.assign(action.clone(), shortcut, cx)
                            })
                        },
                    ))
                })
                .collect();
            lists.push(rows);
        }
        let empty = |rows: &Vec<AnyElement>, text: SharedString, cx: &App| {
            rows.is_empty().then(|| {
                div()
                    .px(px(16.))
                    .py(px(12.))
                    .border_t_1()
                    .border_color(Palette::global(cx).border)
                    .child(note(text, cx))
            })
        };
        let no_match = t(cx, "settings.hotkeys.noMatch");
        let scenes_empty = if needle.is_empty() {
            t(cx, "settings.hotkeys.scenesEmpty")
        } else {
            no_match.clone()
        };
        let (stream_empty, scenes_note, tipgg_empty) = (
            empty(&lists[0], no_match.clone(), cx),
            empty(&lists[1], scenes_empty, cx),
            empty(&lists[2], no_match, cx),
        );
        let mut lists = lists.into_iter();
        let (stream_rows, scene_rows, tipgg_rows) = (
            lists.next().unwrap_or_default(),
            lists.next().unwrap_or_default(),
            lists.next().unwrap_or_default(),
        );

        Page::new(t(cx, "settings.hotkeys.title"))
            .can_reset()
            .toolbar(toolbar)
            .render(&self.form, window, cx, Vec::new(), move |_, cx| {
                let h = |cx: &App, key: &str| t(cx, &format!("settings.hotkeys.{key}"));
                v_flex()
                    .children(
                        refused_text
                            .map(|text| div().mb(px(20.)).max_w(px(560.)).child(alert(text, cx))),
                    )
                    .child(
                        columns()
                            .child(
                                column()
                                    .child(
                                        group(h(cx, "groups.stream"), false, cx)
                                            .children(stream_rows)
                                            .children(stream_empty),
                                    )
                                    .child(
                                        group(h(cx, "groups.scenes"), false, cx)
                                            .children(scene_rows)
                                            .children(scenes_note),
                                    ),
                            )
                            .child(
                                column()
                                    .child(
                                        group(h(cx, "groups.tipgg"), true, cx)
                                            .children(tipgg_rows)
                                            .children(tipgg_empty),
                                    )
                                    .child(
                                        group(h(cx, "groups.when"), false, cx)
                                            .child(toggle_row(
                                                &form,
                                                "whileGameFocused",
                                                h(cx, "whileGameFocused.label"),
                                                help(h(cx, "whileGameFocused.help")),
                                                false,
                                                cx,
                                            ))
                                            .child(toggle_row(
                                                &form,
                                                "ignoreWhileTyping",
                                                h(cx, "ignoreWhileTyping"),
                                                None,
                                                false,
                                                cx,
                                            )),
                                    ),
                            ),
                    )
                    .into_any_element()
            })
    }
}

/// One action with its key. The binding stays editable when the action cannot run; the note says
/// why it cannot.
#[allow(clippy::too_many_arguments)]
fn hotkey_row(
    window: &mut Window,
    cx: &mut App,
    key: SharedString,
    label: SharedString,
    note_text: Option<SharedString>,
    shortcut: Option<String>,
    failure: Option<SharedString>,
    on_change: impl Fn(Option<String>, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let p = *Palette::global(cx);
    let capture = key_capture(window, cx, key.clone(), label.clone(), shortcut, on_change);
    h_flex()
        .id(SharedString::from(format!("hotkey-{key}")))
        .debug_selector(move || format!("hotkey-{key}"))
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap_x(px(16.))
        .gap_y(px(4.))
        .min_h(px(60.))
        .px(px(16.))
        .py(px(12.))
        .border_t_1()
        .border_color(p.border)
        .child(
            v_flex()
                .min_w(px(0.))
                .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(label))
                .children(note_text.map(|text| bold_note(text, cx))),
        )
        .child(capture)
        // A full line under the row, so a long message never pushes the key out of its column.
        .children(failure.map(|message| div().w_full().child(alert(message, cx))))
        .into_any_element()
}
