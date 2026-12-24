//! The controls and frames the sections share: a titled group of rows, a row with
//! its label, help and message, dropdowns, switches, sliders, text fields, states and the
//! confirmation. They sit on gpui-component's controls (focusable, keyboard operable) and are
//! private to Settings; a component the other screens need moves to `components/`.

use std::rc::Rc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext, Context, ElementId, Entity, Focusable, InteractiveElement,
    IntoElement, ParentElement, RenderOnce, SharedString, StatefulInteractiveElement, Styled,
    Subscription, Window, deferred, div, px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_component::slider::{Slider, SliderEvent, SliderState, SliderValue};
use gpui_component::switch::Switch;
use gpui_component::{Disableable, Selectable, Sizable, h_flex, v_flex};

use super::store::is_live;
use crate::i18n::{t, t_args};
use crate::services::error::{EngineErrorCode, MediaUnavailable, ServiceError};
use crate::services::hotkeys::HotkeyProblem;
use crate::services::settings::SettingEffect;
use crate::theme::{CONTROL_HEIGHT, Palette};

type Handler = Rc<dyn Fn(&mut Window, &mut App)>;
type PickHandler = Rc<dyn Fn(&SharedString, &mut Window, &mut App)>;

// ---------------------------------------------------------------------------------------------
// Words for failures.

/// Words for a failure, in the user's language (`useErrorText`). Validation (`Invalid`) keeps the
/// service's message because it names the field and the values it takes; everything else is
/// worded from its kind, never from the English detail.
pub fn error_text(cx: &App, error: &ServiceError) -> SharedString {
    match error {
        ServiceError::Engine { code, message } => {
            let key = format!("common.errors.engine.{}", engine_code(*code));
            if has(cx, &key) {
                t(cx, &key)
            } else if message.is_empty() {
                t(cx, "common.errors.generic")
            } else {
                message.clone().into()
            }
        }
        ServiceError::Invalid { message } if !message.is_empty() => message.clone().into(),
        ServiceError::Hotkeys { problem, shortcuts } => {
            let shortcut = shortcuts.first().cloned().unwrap_or_default();
            let other = shortcuts.get(1).cloned().unwrap_or_default();
            t_args(
                cx,
                &format!("common.errors.hotkeys.{}", hotkey_problem(*problem)),
                &[("shortcut", &shortcut), ("other", &other)],
            )
        }
        ServiceError::MediaBackendUnavailable { reason } => {
            let cause = match reason {
                MediaUnavailable::NotInBuild => "notInBuild",
                MediaUnavailable::StartFailed => "startFailed",
            };
            format!(
                "{} {}",
                t(cx, "common.errors.mediaUnavailable"),
                t(cx, &format!("common.mediaEngine.{cause}"))
            )
            .into()
        }
        ServiceError::Keychain { .. } => t(cx, "common.errors.keychain"),
        ServiceError::TipggSignedOut => t(cx, "common.errors.tipggSignedOut"),
        ServiceError::Tipgg { .. } => t(cx, "common.errors.tipgg"),
        ServiceError::TipggFeatureUnavailable => t(cx, "common.errors.tipggFeatureUnavailable"),
        ServiceError::UpdateBlockedWhileLive => t(cx, "common.errors.updateBlockedWhileLive"),
        ServiceError::Invalid { .. } | ServiceError::Internal { .. } => {
            t(cx, "common.errors.generic")
        }
    }
}

/// Whether the catalogue has `key` (a missing key reads as the key itself).
fn has(cx: &App, key: &str) -> bool {
    t(cx, key).as_ref() != key
}

fn engine_code(code: EngineErrorCode) -> &'static str {
    match code {
        EngineErrorCode::NotFound => "notFound",
        EngineErrorCode::NameTaken => "nameTaken",
        EngineErrorCode::InvalidRequest => "invalidRequest",
        EngineErrorCode::LastScene => "lastScene",
        EngineErrorCode::NotInStudioMode => "notInStudioMode",
        EngineErrorCode::VerticalCanvasDisabled => "verticalCanvasDisabled",
        EngineErrorCode::NoAudio => "noAudio",
        EngineErrorCode::OutputBusy => "outputBusy",
        EngineErrorCode::OutputNotRunning => "outputNotRunning",
        EngineErrorCode::OutputActive => "outputActive",
        EngineErrorCode::CollectionInUse => "collectionInUse",
        EngineErrorCode::NotACollection => "notACollection",
        EngineErrorCode::Io => "io",
        EngineErrorCode::MediaFailed => "mediaFailed",
    }
}

fn hotkey_problem(problem: HotkeyProblem) -> &'static str {
    match problem {
        HotkeyProblem::InvalidShortcut => "invalidShortcut",
        HotkeyProblem::SameShortcut => "sameShortcut",
        HotkeyProblem::ActionBoundTwice => "actionBoundTwice",
        HotkeyProblem::OutOfRange => "outOfRange",
    }
}

// ---------------------------------------------------------------------------------------------
// Text.

/// A line of text that failed: red, bold, small (`role="alert"`).
pub fn alert(text: impl Into<SharedString>, cx: &App) -> impl IntoElement {
    div()
        .text_size(px(12.))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(Palette::global(cx).danger)
        .child(text.into())
}

pub fn note(text: impl Into<SharedString>, cx: &App) -> impl IntoElement {
    div()
        .text_size(px(12.))
        .text_color(Palette::global(cx).text_2)
        .child(text.into())
}

pub fn bold_note(text: impl Into<SharedString>, cx: &App) -> impl IntoElement {
    div()
        .text_size(px(12.))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(Palette::global(cx).text_2)
        .child(text.into())
}

pub fn heading(text: impl Into<SharedString>) -> impl IntoElement {
    div()
        .text_size(px(26.))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .child(text.into())
}

// ---------------------------------------------------------------------------------------------
// States.

/// Skeleton rows until the data is there (`LoadingState`).
pub fn loading(label: impl Into<SharedString>, rows: usize, cx: &App) -> impl IntoElement {
    let p = Palette::global(cx);
    v_flex()
        .gap(px(8.))
        .child(note(label, cx))
        .children((0..rows).map(|_| div().h(px(44.)).bg(p.surface)))
}

pub fn error_state(
    title: impl Into<SharedString>,
    body: impl Into<SharedString>,
    cx: &App,
) -> impl IntoElement {
    let p = Palette::global(cx);
    v_flex()
        .gap(px(4.))
        .p(px(16.))
        .border_1()
        .border_color(p.danger_border)
        .bg(p.danger_tint)
        .child(
            div()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child(title.into()),
        )
        .child(note(body, cx))
}

pub fn empty_state(
    title: impl Into<SharedString>,
    body: impl Into<SharedString>,
    cx: &App,
) -> impl IntoElement {
    let p = Palette::global(cx);
    v_flex()
        .gap(px(4.))
        .p(px(16.))
        .border_1()
        .border_color(p.border)
        .child(
            div()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child(title.into()),
        )
        .child(note(body, cx))
}

// ---------------------------------------------------------------------------------------------
// Frames.

/// Wrapping columns of groups.
pub fn columns() -> gpui::Div {
    div().flex().flex_wrap().items_start().gap(px(20.))
}

pub fn column() -> gpui::Div {
    v_flex()
        .min_w(px(0.))
        .flex_basis(px(420.))
        .flex_grow_1()
        .flex_shrink_1()
        .gap(px(20.))
}

/// A titled panel of rows.
pub fn group(title: impl Into<SharedString>, accent: bool, cx: &App) -> gpui::Div {
    let p = Palette::global(cx);
    v_flex()
        .border_1()
        .border_color(if accent { p.accent_border } else { p.border })
        .bg(p.surface)
        .child(
            div()
                .px(px(16.))
                .py(px(12.))
                .text_size(px(12.))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .when(accent, |this| this.bg(p.accent_tint).text_color(p.accent))
                .child(title.into().to_uppercase()),
        )
}

/// A band inside a group, above a row's border.
pub fn band(cx: &App) -> gpui::Div {
    let p = Palette::global(cx);
    div()
        .px(px(16.))
        .py(px(12.))
        .border_t_1()
        .border_color(p.border)
}

/// One setting: label, one line of help and the restart or live note on the left, the control on
/// the right, and the backend's message under it. `stack` puts the control under the label.
#[derive(IntoElement)]
pub struct Row {
    id: SharedString,
    label: SharedString,
    help: Option<AnyElement>,
    effect: Option<SettingEffect>,
    error: Option<SharedString>,
    unavailable: bool,
    stack: bool,
    fit: bool,
    control: Option<AnyElement>,
}

impl Row {
    pub fn new(id: impl Into<SharedString>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            help: None,
            effect: None,
            error: None,
            unavailable: false,
            stack: false,
            fit: false,
            control: None,
        }
    }

    pub fn help(mut self, help: Option<impl IntoElement>) -> Self {
        self.help = help.map(IntoElement::into_any_element);
        self
    }

    pub fn effect(mut self, effect: Option<SettingEffect>) -> Self {
        self.effect = effect;
        self
    }

    pub fn error(mut self, error: Option<SharedString>) -> Self {
        self.error = error;
        self
    }

    /// Nothing in this build implements the setting: the caller disables the control.
    pub fn unavailable(mut self, unavailable: bool) -> Self {
        self.unavailable = unavailable;
        self
    }

    pub fn stack(mut self) -> Self {
        self.stack = true;
        self
    }

    /// The control takes only its own width (a switch, a button) and the label keeps the room.
    pub fn fit(mut self) -> Self {
        self.fit = true;
        self
    }

    pub fn control(mut self, control: impl IntoElement) -> Self {
        self.control = Some(control.into_any_element());
        self
    }
}

impl RenderOnce for Row {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        let p = *Palette::global(cx);
        // "Interrupts a live stream" only matters while something is on air.
        let effect = match self.effect {
            Some(SettingEffect::InterruptsLive) if !is_live(cx) => None,
            effect => effect,
        };
        let id = self.id.clone();
        let label = div()
            .min_w(px(0.))
            .when(!self.stack, |this| {
                this.flex_basis(px(200.)).flex_grow_1().flex_shrink_1()
            })
            .child(
                div()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(self.label),
            )
            .children(self.help.map(|help| {
                div()
                    .text_size(px(12.))
                    .text_color(p.text_2)
                    .child(help)
                    .into_any_element()
            }))
            .when(self.unavailable, |this| {
                this.child(bold_note(t(cx, "settings.unavailable"), cx))
            })
            .children(effect.map(|effect| {
                let key = match effect {
                    SettingEffect::RestartRequired => "settings.effect.restartRequired",
                    SettingEffect::InterruptsLive => "settings.effect.interruptsLive",
                };
                h_flex()
                    .mt(px(4.))
                    .gap(px(4.))
                    .text_size(px(12.))
                    .text_color(p.pending)
                    .child(crate::components::icon("warning", 14.).text_color(p.pending))
                    .child(t(cx, key))
            }));
        let control = v_flex()
            .gap(px(4.))
            .when(self.stack, |this| this.w_full())
            .when(!self.stack && !self.fit, |this| {
                this.w(px(220.)).flex_shrink_1().items_end()
            })
            .when(!self.stack && self.fit, |this| this.flex_none().items_end())
            .children(self.control)
            .children(self.error.map(|error| alert(error, cx)));
        div()
            .id(SharedString::from(format!("row-{id}")))
            .debug_selector({
                let id = id.clone();
                move || format!("row-{id}")
            })
            .flex()
            .flex_wrap()
            .gap_x(px(20.))
            .gap_y(px(8.))
            .min_h(px(60.))
            .px(px(16.))
            .py(px(12.))
            .border_t_1()
            .border_color(p.border)
            .when(self.stack, |this| this.flex_col())
            .when(!self.stack, |this| this.items_center())
            .child(label)
            .child(control)
    }
}

// ---------------------------------------------------------------------------------------------
// Controls.

/// One entry of a dropdown.
#[derive(Clone)]
pub struct Choice {
    pub id: SharedString,
    pub label: SharedString,
    pub disabled: bool,
    /// A heading shown above the first choice of a group.
    pub group: Option<SharedString>,
}

impl Choice {
    pub fn new(id: impl Into<SharedString>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            disabled: false,
            group: None,
        }
    }
}

/// A dropdown over a closed list: the current choice on a button, the list under it while open.
#[derive(IntoElement)]
pub struct Dropdown {
    id: SharedString,
    choices: Vec<Choice>,
    selected: Option<SharedString>,
    open: bool,
    disabled: bool,
    on_toggle: Handler,
    on_pick: PickHandler,
}

impl Dropdown {
    pub fn new(
        id: impl Into<SharedString>,
        choices: Vec<Choice>,
        selected: Option<SharedString>,
        on_toggle: impl Fn(&mut Window, &mut App) + 'static,
        on_pick: impl Fn(&SharedString, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            choices,
            selected,
            open: false,
            disabled: false,
            on_toggle: Rc::new(on_toggle),
            on_pick: Rc::new(on_pick),
        }
    }

    pub fn open(mut self, open: bool) -> Self {
        self.open = open;
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }
}

impl RenderOnce for Dropdown {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let p = *Palette::global(cx);
        let current = self
            .choices
            .iter()
            .find(|choice| Some(&choice.id) == self.selected.as_ref())
            .map(|choice| choice.label.clone())
            .unwrap_or_default();
        let id = self.id;
        let on_toggle = self.on_toggle;
        let on_escape = on_toggle.clone();
        let on_outside = on_toggle.clone();
        // Set when the press was on the trigger: its own toggle closes the list, so the
        // outside handler must not close it first (the click would then reopen it).
        let on_trigger = std::rc::Rc::new(std::cell::Cell::new(false));
        let pressed_trigger = on_trigger.clone();
        let is_open = self.open;
        // The open list takes the keyboard so Escape closes it, from wherever the focus was.
        let list_focus = self.open.then(|| {
            let focus = window
                .use_keyed_state(
                    SharedString::from(format!("options-{id}-focus")),
                    cx,
                    |_, cx| cx.focus_handle(),
                )
                .read(cx)
                .clone();
            if !focus.contains_focused(window, cx) {
                window.focus(&focus, cx);
            }
            focus
        });
        // The option the arrow keys are on (`usize::MAX`: none yet, so the picked one), and the
        // list's scroll, so the option stays in view.
        let active = window.use_keyed_state(
            SharedString::from(format!("options-{id}-active")),
            cx,
            |_, _| usize::MAX,
        );
        let scroll = window
            .use_keyed_state(
                SharedString::from(format!("options-{id}-scroll")),
                cx,
                |_, _| gpui::ScrollHandle::new(),
            )
            .read(cx)
            .clone();
        if !self.open && *active.read(cx) != usize::MAX {
            active.update(cx, |active, _| *active = usize::MAX);
        }
        let picked_index = self
            .choices
            .iter()
            .position(|choice| Some(&choice.id) == self.selected.as_ref());
        let on_row = *active.read(cx);
        let on_row = if on_row == usize::MAX {
            picked_index.unwrap_or(usize::MAX)
        } else {
            on_row
        };
        let keys: Vec<(SharedString, bool)> = self
            .choices
            .iter()
            .map(|choice| (choice.id.clone(), choice.disabled))
            .collect();
        let on_enter = self.on_pick.clone();
        let (key_active, key_scroll) = (active.clone(), scroll.clone());
        let trigger = Button::new(SharedString::from(format!("dropdown-{id}")))
            .outline()
            .label(current)
            .dropdown_caret(true)
            .w_full()
            .h(px(CONTROL_HEIGHT))
            .disabled(self.disabled)
            .aria_expanded(self.open)
            .debug_selector({
                let id = id.clone();
                move || format!("dropdown-{id}")
            })
            .on_click(move |_, window, cx| on_toggle(window, cx));
        let mut group = None;
        // The list overlaps what is under the trigger (deferred: painted above the rows after
        // it), at the trigger's width and flush against it, like a native select.
        let options = self.open.then(|| {
            deferred(
                v_flex()
                    .id(SharedString::from(format!("options-{id}")))
                    .debug_selector({
                        let id = id.clone();
                        move || format!("options-{id}")
                    })
                    .absolute()
                    .top_full()
                    .left_0()
                    .w_full()
                    // A long device list scrolls inside the window instead of running past it.
                    .max_h(px(264.))
                    .overflow_y_scroll()
                    .when_some(list_focus.as_ref(), |list, focus| list.track_focus(focus))
                    .track_scroll(&scroll)
                    .on_key_down(move |event: &gpui::KeyDownEvent, window, cx| {
                        let key = event.keystroke.key.as_str();
                        if key == "escape" {
                            cx.stop_propagation();
                            on_escape(window, cx);
                            return;
                        }
                        let enabled = |at: &usize| !keys[*at].1;
                        let next = match key {
                            "down" => (on_row.wrapping_add(1)..keys.len()).find(enabled),
                            "up" => (0..on_row.min(keys.len())).rev().find(enabled),
                            "home" => (0..keys.len()).find(enabled),
                            "end" => (0..keys.len()).rev().find(enabled),
                            "enter" | "space" => {
                                cx.stop_propagation();
                                if let Some((id, false)) = keys.get(on_row) {
                                    on_enter(id, window, cx);
                                }
                                return;
                            }
                            _ => return,
                        };
                        cx.stop_propagation();
                        if let Some(next) = next {
                            key_active.update(cx, |active, _| *active = next);
                            key_scroll.scroll_to_item(next);
                            window.refresh();
                        }
                    })
                    .on_mouse_down_out(move |_, window, cx| {
                        // Decided after every mouse-down handler has run, so the order of the
                        // trigger's and the list's handlers does not matter.
                        let (on_trigger, on_outside) = (on_trigger.clone(), on_outside.clone());
                        window.defer(cx, move |window, cx| {
                            if !on_trigger.replace(false) {
                                on_outside(window, cx);
                            }
                        });
                    })
                    .border_1()
                    .border_color(p.border_strong)
                    .bg(p.surface_raised)
                    .occlude()
                    .children(self.choices.iter().enumerate().map(|(index, choice)| {
                        let heading = (choice.group != group).then(|| {
                            group = choice.group.clone();
                            choice.group.clone()
                        });
                        let picked = Some(&choice.id) == self.selected.as_ref();
                        let (option_id, on_pick) = (choice.id.clone(), self.on_pick.clone());
                        // The label sits in a full-width row: a Button centres its content.
                        let row = h_flex()
                            .w_full()
                            .justify_between()
                            .gap(px(8.))
                            .child(
                                div()
                                    .min_w(px(0.))
                                    .truncate()
                                    .text_left()
                                    .child(choice.label.clone()),
                            )
                            .children(picked.then(|| {
                                crate::components::icon("check", 16.).text_color(p.accent)
                            }));
                        v_flex()
                            .children(heading.flatten().map(|heading| bold_note(heading, cx)))
                            .child(
                                Button::new(SharedString::from(format!(
                                    "option-{id}-{}",
                                    choice.id
                                )))
                                .ghost()
                                .w_full()
                                .h(px(CONTROL_HEIGHT))
                                .selected(picked || index == on_row)
                                .disabled(choice.disabled)
                                .child(row)
                                .debug_selector({
                                    let (id, choice) = (id.clone(), choice.id.clone());
                                    move || format!("option-{id}-{choice}")
                                })
                                .on_click(move |_, window, cx| on_pick(&option_id, window, cx)),
                            )
                    })),
            )
            .with_priority(1)
        });
        v_flex()
            .relative()
            .w_full()
            .child(div().relative().w_full().child(trigger).on_mouse_down(
                gpui::MouseButton::Left,
                move |_, _, _| {
                    if is_open {
                        pressed_trigger.set(true)
                    }
                },
            ))
            .children(options)
    }
}

/// A switch over a saved or engine value.
pub fn switch(
    id: impl Into<SharedString>,
    checked: bool,
    disabled: bool,
    label: impl Into<SharedString>,
    on_change: impl Fn(bool, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    let id = id.into();
    let selector = id.clone();
    div()
        .debug_selector(move || format!("switch-{selector}"))
        .child(
            Switch::new(SharedString::from(format!("switch-{id}")))
                .checked(checked)
                .accessibility_label(label.into())
                .disabled(disabled)
                .on_click(move |checked: &bool, window, cx| on_change(*checked, window, cx)),
        )
}

/// A text field that keeps what the user typed: it commits on blur and on Enter, and the text
/// stays when the commit is refused. `value` is what is saved; a change of it from outside (a
/// reset) replaces the text unless the user is in the field.
pub struct Field {
    pub input: Entity<InputState>,
    seen: SharedString,
    masked: bool,
    _subscription: Subscription,
}

impl Field {
    /// The text in the field.
    pub fn text(&self, cx: &App) -> SharedString {
        self.input.read(cx).value()
    }

    pub fn clear(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.input
            .update(cx, |input, cx| input.set_value("", window, cx));
    }
}

/// When a [`field`] hands its text over.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Commit {
    /// On Enter, and when the user leaves the field.
    EnterOrBlur,
    OnEnter,
    /// On every edit, as a search field filters.
    OnChange,
}

/// The text field `key` of the view being drawn. `commit` gets the text and says whether the
/// field should be emptied (the text was taken and is not kept on screen, as a stream key).
#[allow(clippy::too_many_arguments)]
pub fn field(
    window: &mut Window,
    cx: &mut App,
    key: impl Into<ElementId>,
    value: &str,
    placeholder: Option<SharedString>,
    masked: bool,
    when: Commit,
    commit: impl Fn(&str, &mut Window, &mut Context<Field>) -> bool + 'static,
) -> Entity<Field> {
    let key = key.into();
    let seed = value.to_owned();
    let field = window.use_keyed_state(key, cx, move |window, cx| {
        let input = cx.new(|cx| {
            let state = InputState::new(window, cx)
                .masked(masked)
                .default_value(seed.clone());
            match placeholder {
                Some(placeholder) => state.placeholder(placeholder),
                None => state,
            }
        });
        let subscription = cx.subscribe_in(
            &input,
            window,
            move |this: &mut Field, _, event: &InputEvent, window, cx| {
                let hand_over = match event {
                    InputEvent::PressEnter { .. } => true,
                    InputEvent::Blur => when == Commit::EnterOrBlur,
                    InputEvent::Change => when == Commit::OnChange,
                    _ => false,
                };
                if hand_over {
                    let text = this.input.read(cx).value();
                    if commit(&text, window, cx) {
                        this.clear(window, cx);
                    }
                }
            },
        );
        Field {
            input,
            seen: seed.into(),
            masked,
            _subscription: subscription,
        }
    });
    field.update(cx, |field, cx| {
        let focused = field.input.focus_handle(cx).is_focused(window);
        if field.seen.as_ref() != value {
            field.seen = value.to_owned().into();
            if !focused && field.input.read(cx).value().as_ref() != value {
                let value = value.to_owned();
                field
                    .input
                    .update(cx, |input, cx| input.set_value(value, window, cx));
            }
        }
        if field.masked != masked {
            field.masked = masked;
            field
                .input
                .update(cx, |input, cx| input.set_masked(masked, window, cx));
        }
    });
    field
}

/// The element of a [`field`].
pub fn input(field: &Entity<Field>, id: impl Into<SharedString>, cx: &App) -> impl IntoElement {
    let id = id.into();
    div()
        .w_full()
        .debug_selector(move || format!("input-{id}"))
        .child(Input::new(&field.read(cx).input).min_h(px(CONTROL_HEIGHT)))
}

/// A text area: a [`field`] of several lines, where Enter starts a new line, so it commits only
/// when the user leaves it. A change of `value` from outside replaces the text unless the user
/// is in the area.
pub struct Area {
    pub input: Entity<TextareaState>,
    seen: SharedString,
    _subscription: Subscription,
}

/// The text area `key` of the view being drawn, `rows` lines high and growing to twice that.
pub fn area(
    window: &mut Window,
    cx: &mut App,
    key: impl Into<ElementId>,
    value: &str,
    rows: usize,
    commit: impl Fn(&str, &mut Window, &mut Context<Area>) + 'static,
) -> Entity<Area> {
    let seed = value.to_owned();
    let area = window.use_keyed_state(key.into(), cx, move |window, cx| {
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(rows, rows * 2)
                .default_value(seed.clone())
        });
        let subscription = cx.subscribe_in(
            &input,
            window,
            move |this: &mut Area, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Blur) {
                    let text = this.input.read(cx).value();
                    commit(&text, window, cx);
                }
            },
        );
        Area {
            input,
            seen: seed.into(),
            _subscription: subscription,
        }
    });
    area.update(cx, |area, cx| {
        if area.seen.as_ref() != value {
            area.seen = value.to_owned().into();
            let focused = area.input.focus_handle(cx).is_focused(window);
            if !focused && area.input.read(cx).value().as_ref() != value {
                let value = value.to_owned();
                area.input
                    .update(cx, |input, cx| input.set_value(value, window, cx));
            }
        }
    });
    area
}

/// The element of an [`area`].
pub fn area_input(area: &Entity<Area>, id: impl Into<SharedString>, cx: &App) -> impl IntoElement {
    let id = id.into();
    div()
        .w_full()
        .debug_selector(move || format!("input-{id}"))
        .child(Textarea::new(&area.read(cx).input))
}

/// A slider over 0 to 100 that saves when it is released.
pub struct Volume {
    state: Entity<SliderState>,
    seen: u8,
    _subscription: Subscription,
}

pub fn slider(
    window: &mut Window,
    cx: &mut App,
    key: impl Into<ElementId>,
    value: u8,
    label: SharedString,
    on_release: impl Fn(u8, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let volume = window.use_keyed_state(key, cx, move |window, cx| {
        let state = cx.new(|_| {
            SliderState::new()
                .min(0.)
                .max(100.)
                .step(1.)
                .default_value(f32::from(value))
        });
        let subscription = cx.subscribe_in(
            &state,
            window,
            move |_: &mut Volume, _, event: &SliderEvent, window, cx| {
                if let SliderEvent::Release(SliderValue::Single(value)) = event {
                    on_release(value.round().clamp(0., 100.) as u8, window, cx);
                }
            },
        );
        Volume {
            state,
            seen: value,
            _subscription: subscription,
        }
    });
    volume.update(cx, |volume, cx| {
        if volume.seen != value {
            volume.seen = value;
            volume.state.update(cx, |state, cx| {
                state.set_value(SliderValue::Single(f32::from(value)), window, cx)
            });
        }
    });
    let shown = volume.read(cx).state.clone();
    h_flex()
        .w_full()
        .gap(px(12.))
        .items_center()
        .child(
            div()
                .flex_1()
                .child(Slider::new(&shown).accessibility_label(label)),
        )
        .child(
            div()
                .w(px(44.))
                .text_size(px(12.))
                .text_color(Palette::global(cx).text_2)
                .child(format!("{value}%")),
        )
        .into_any_element()
}

pub fn button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> Button {
    let id = id.into();
    let selector = id.clone();
    Button::new(id)
        .label(label.into())
        .h(px(CONTROL_HEIGHT))
        .debug_selector(move || selector.to_string())
        .on_click(move |_, window, cx| on_click(window, cx))
}

pub fn small_button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> Button {
    button(id, label, on_click).small().h(px(CONTROL_HEIGHT))
}

/// A small square button with one of the app's stroke icons (`assets/icons/<icon>.svg`), its
/// `label` as tooltip and accessible name.
pub fn icon_small_button(
    id: impl Into<SharedString>,
    icon: &'static str,
    label: SharedString,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> Button {
    let id = id.into();
    let selector = id.clone();
    Button::new(id)
        .ghost()
        .small()
        .icon(gpui_component::Icon::empty().path(format!("icons/{icon}.svg")))
        .tooltip(label.clone())
        .accessibility_label(label)
        .w(px(CONTROL_HEIGHT))
        .h(px(CONTROL_HEIGHT))
        .debug_selector(move || selector.to_string())
        .on_click(move |_, window, cx| on_click(window, cx))
}

// ---------------------------------------------------------------------------------------------
// Confirmation.

/// A confirmation over the section: title, one sentence, Cancel and the confirm button. Draw it
/// last inside a `relative` container.
#[derive(IntoElement)]
pub struct Confirm {
    id: &'static str,
    title: SharedString,
    body: SharedString,
    confirm: SharedString,
    cancel: SharedString,
    destructive: bool,
    on_confirm: Handler,
    on_cancel: Handler,
}

impl Confirm {
    pub fn new(
        id: &'static str,
        title: impl Into<SharedString>,
        body: impl Into<SharedString>,
        confirm: impl Into<SharedString>,
        cancel: impl Into<SharedString>,
        on_confirm: impl Fn(&mut Window, &mut App) + 'static,
        on_cancel: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            id,
            title: title.into(),
            body: body.into(),
            confirm: confirm.into(),
            cancel: cancel.into(),
            destructive: false,
            on_confirm: Rc::new(on_confirm),
            on_cancel: Rc::new(on_cancel),
        }
    }

    pub fn destructive(mut self) -> Self {
        self.destructive = true;
        self
    }
}

impl RenderOnce for Confirm {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let p = *Palette::global(cx);
        let id = self.id;
        let (on_confirm, on_cancel) = (self.on_confirm, self.on_cancel);
        // The dialog takes the keyboard while it asks, so Escape cancels it (and does not close
        // the Settings window behind it).
        let focus = window
            .use_keyed_state(
                SharedString::from(format!("{id}-focus")),
                cx,
                |window, cx| {
                    let focus = cx.focus_handle();
                    window.focus(&focus, cx);
                    focus
                },
            )
            .read(cx)
            .clone();
        let escape = on_cancel.clone();
        let confirm = Button::new(SharedString::from(format!("{id}-confirm")))
            .label(self.confirm)
            .h(px(CONTROL_HEIGHT))
            .debug_selector(move || format!("{id}-confirm"))
            .on_click(move |_, window, cx| on_confirm(window, cx));
        let confirm = if self.destructive {
            confirm.danger()
        } else {
            confirm.primary()
        };
        div()
            .id(SharedString::from(format!("{id}-overlay")))
            .debug_selector(move || format!("{id}-overlay"))
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .occlude()
            .track_focus(&focus)
            .on_key_down(move |event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    escape(window, cx);
                }
            })
            .flex()
            .items_center()
            .justify_center()
            .bg(gpui::black().opacity(0.6))
            .child(
                v_flex()
                    .w(px(480.))
                    .max_w_full()
                    .gap(px(12.))
                    .p(px(24.))
                    .border_1()
                    .border_color(p.border_strong)
                    .bg(p.surface)
                    .child(
                        div()
                            .text_size(px(20.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(self.title),
                    )
                    .child(div().text_color(p.text_soft).child(self.body))
                    .child(
                        h_flex()
                            .justify_end()
                            .gap(px(8.))
                            .child(
                                Button::new(SharedString::from(format!("{id}-cancel")))
                                    .label(self.cancel)
                                    .h(px(CONTROL_HEIGHT))
                                    .debug_selector(move || format!("{id}-cancel"))
                                    .on_click(move |_, window, cx| on_cancel(window, cx)),
                            )
                            .child(confirm),
                    ),
            )
    }
}

/// A dialog over the section with a body of its own and its buttons (the add-a-deck steps).
#[derive(IntoElement)]
pub struct Modal {
    id: &'static str,
    eyebrow: SharedString,
    title: SharedString,
    body: Vec<AnyElement>,
    footer: Vec<AnyElement>,
    on_close: Option<Handler>,
}

impl Modal {
    pub fn new(
        id: &'static str,
        eyebrow: impl Into<SharedString>,
        title: impl Into<SharedString>,
    ) -> Self {
        Self {
            id,
            eyebrow: eyebrow.into(),
            title: title.into(),
            body: Vec::new(),
            footer: Vec::new(),
            on_close: None,
        }
    }

    /// What Escape does: the dialog takes the keyboard, so Escape closes it and not the Settings
    /// window behind it.
    pub fn on_close(mut self, on_close: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_close = Some(Rc::new(on_close));
        self
    }

    pub fn body(mut self, element: impl IntoElement) -> Self {
        self.body.push(element.into_any_element());
        self
    }

    pub fn footer(mut self, element: impl IntoElement) -> Self {
        self.footer.push(element.into_any_element());
        self
    }
}

impl RenderOnce for Modal {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let p = *Palette::global(cx);
        let id = self.id;
        let focus = window
            .use_keyed_state(
                SharedString::from(format!("{id}-focus")),
                cx,
                |window, cx| {
                    let focus = cx.focus_handle();
                    window.focus(&focus, cx);
                    focus
                },
            )
            .read(cx)
            .clone();
        let on_close = self.on_close;
        div()
            .id(SharedString::from(format!("{id}-overlay")))
            .debug_selector(move || format!("{id}-overlay"))
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .occlude()
            .track_focus(&focus)
            .on_key_down(move |event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    if let Some(close) = &on_close {
                        close(window, cx);
                    }
                }
            })
            .flex()
            .items_center()
            .justify_center()
            .bg(gpui::black().opacity(0.6))
            .child(
                v_flex()
                    .w(px(520.))
                    .max_w_full()
                    .gap(px(12.))
                    .p(px(24.))
                    .border_1()
                    .border_color(p.border_strong)
                    .bg(p.surface)
                    .child(note(self.eyebrow, cx))
                    .child(
                        div()
                            .text_size(px(20.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(self.title),
                    )
                    .child(
                        v_flex()
                            .gap(px(8.))
                            .text_color(p.text_soft)
                            .children(self.body),
                    )
                    .child(
                        h_flex()
                            .flex_wrap()
                            .justify_end()
                            .gap(px(8.))
                            .children(self.footer),
                    ),
            )
    }
}
