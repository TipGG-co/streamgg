//! The rows of a section, each bound to a field of its [`Form`]: a switch, a dropdown over a
//! closed list, a number, a slider, a path, and switches over engine state.

use gpui::{AnyElement, App, Entity, IntoElement, ParentElement, SharedString, Styled, Window};
use serde_json::{Value, json};

use super::form::Form;
use super::ui::{self, Choice, Commit, Dropdown, Row, error_text, input, slider, switch};
use crate::services::error::ServiceError;

/// The help line of a row: text from the catalogue.
pub fn help(text: impl Into<SharedString>) -> Option<AnyElement> {
    Some(text.into().into_any_element())
}

fn row(form: &Entity<Form>, field: &'static str, label: SharedString, cx: &App) -> Row {
    let form = form.read(cx);
    Row::new(field, label)
        .effect(form.effect_of(field))
        .error(form.errors.get(field).cloned())
}

/// A switch over a boolean field.
pub fn toggle_row(
    form: &Entity<Form>,
    field: &'static str,
    label: impl Into<SharedString>,
    help: Option<AnyElement>,
    unavailable: bool,
    cx: &App,
) -> Row {
    let label = label.into();
    let checked = form
        .read(cx)
        .get(field, cx)
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let target = form.clone();
    row(form, field, label.clone(), cx)
        .help(help)
        .unavailable(unavailable)
        .fit()
        .control(switch(
            field,
            checked,
            unavailable,
            label,
            move |next, _, cx| {
                target.update(cx, |form, cx| {
                    form.save(vec![(field, json!(next))], cx);
                });
            },
        ))
}

/// A dropdown over a closed list; a choice's id is its place in the list. A saved value outside
/// the list (a custom resolution) stays selectable as itself, worded by `format`.
#[allow(clippy::too_many_arguments)]
pub fn select_row(
    form: &Entity<Form>,
    field: &'static str,
    label: impl Into<SharedString>,
    help: Option<AnyElement>,
    choices: Vec<(Value, SharedString)>,
    format: &dyn Fn(&Value) -> SharedString,
    disabled: bool,
    unavailable: bool,
    cx: &App,
) -> Row {
    select_row_without(
        form,
        field,
        label,
        help,
        choices,
        format,
        disabled,
        unavailable,
        &|_| false,
        cx,
    )
}

/// [`select_row`] where `off` names the choices that cannot be picked (they stay listed).
#[allow(clippy::too_many_arguments)]
pub fn select_row_without(
    form: &Entity<Form>,
    field: &'static str,
    label: impl Into<SharedString>,
    help: Option<AnyElement>,
    choices: Vec<(Value, SharedString)>,
    format: &dyn Fn(&Value) -> SharedString,
    disabled: bool,
    unavailable: bool,
    off: &dyn Fn(&Value) -> bool,
    cx: &App,
) -> Row {
    let current = form.read(cx).get(field, cx);
    let mut all = choices;
    if let Some(current) = &current
        && !all.iter().any(|(value, _)| value == current)
    {
        all.push((current.clone(), format(current)));
    }
    let open = form.read(cx).open.as_deref() == Some(field);
    let selected = current
        .as_ref()
        .and_then(|current| all.iter().position(|(value, _)| value == current))
        .map(|index| SharedString::from(index.to_string()));
    let (toggle, pick) = (form.clone(), form.clone());
    let values: Vec<Value> = all.iter().map(|(value, _)| value.clone()).collect();
    let dropdown = Dropdown::new(
        field,
        all.iter()
            .enumerate()
            .map(|(index, (value, label))| {
                let mut choice = Choice::new(index.to_string(), label.clone());
                choice.disabled = off(value);
                choice
            })
            .collect(),
        selected,
        move |_, cx| {
            toggle.update(cx, |form, cx| form.toggle_open(field.into(), cx));
        },
        move |id, _, cx| {
            if let Some(value) = id.parse::<usize>().ok().and_then(|index| values.get(index)) {
                pick.update(cx, |form, cx| {
                    form.save(vec![(field, value.clone())], cx);
                });
            }
        },
    )
    .open(open)
    .disabled(disabled || unavailable);
    row(form, field, label.into(), cx)
        .help(help)
        .unavailable(unavailable)
        .control(dropdown)
}

/// The text of a saved value that is not among the choices.
pub fn plain(value: &Value) -> SharedString {
    match value {
        Value::String(text) => text.clone().into(),
        other => other.to_string().into(),
    }
}

/// A number field with its unit. It saves a changed, valid number when the user leaves it or
/// presses Enter; the backend's range message shows next to it.
#[allow(clippy::too_many_arguments)]
pub fn number_row(
    form: &Entity<Form>,
    field: &'static str,
    label: impl Into<SharedString>,
    help: Option<AnyElement>,
    unit: Option<&'static str>,
    window: &mut Window,
    cx: &mut App,
) -> Row {
    let label = label.into();
    let current = form.read(cx).get(field, cx).and_then(|v| v.as_u64());
    let text = current.map(|n| n.to_string()).unwrap_or_default();
    let target = form.clone();
    let key = SharedString::from(format!("field-{field}"));
    let entry = ui::field(
        window,
        cx,
        key,
        &text,
        None,
        false,
        Commit::EnterOrBlur,
        move |typed, _, cx| {
            let Ok(number) = typed.trim().parse::<u64>() else {
                // Say why nothing was saved; the typed text stays to be corrected.
                let message = crate::i18n::t(cx, "settings.invalidNumber");
                target.update(cx, |form, cx| {
                    form.errors.insert(field.to_owned(), message);
                    cx.notify();
                });
                return false;
            };
            target.update(cx, |form, cx| {
                form.errors.remove(field);
                if form.get(field, cx).and_then(|v| v.as_u64()) != Some(number) {
                    form.save(vec![(field, json!(number))], cx);
                }
            });
            false
        },
    );
    let control = gpui_component::h_flex()
        .w_full()
        .gap(gpui::px(8.))
        .items_center()
        .child(gpui::div().flex_1().child(input(&entry, field, cx)))
        .children(unit.map(|unit| ui::note(unit, cx)));
    row(form, field, label, cx).help(help).control(control)
}

/// A slider over a 0–100 field; saves when released.
pub fn slider_row(
    form: &Entity<Form>,
    field: &'static str,
    label: impl Into<SharedString>,
    window: &mut Window,
    cx: &mut App,
) -> Row {
    let label = label.into();
    let current = form
        .read(cx)
        .get(field, cx)
        .and_then(|v| v.as_u64())
        .map_or(0, |n| n.min(100) as u8);
    let target = form.clone();
    let control = slider(
        window,
        cx,
        SharedString::from(format!("slider-{field}")),
        current,
        label.clone(),
        move |value, _, cx| {
            target.update(cx, |form, cx| {
                if form.get(field, cx).and_then(|v| v.as_u64()) != Some(u64::from(value)) {
                    form.save(vec![(field, json!(value))], cx);
                }
            });
        },
    );
    row(form, field, label, cx).control(control)
}

/// A text path field. Saves when the user leaves it or presses Enter, and keeps what they typed
/// if it is rejected.
pub fn path_row(
    form: &Entity<Form>,
    field: &'static str,
    label: impl Into<SharedString>,
    window: &mut Window,
    cx: &mut App,
) -> Row {
    let current = form
        .read(cx)
        .get(field, cx)
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();
    let target = form.clone();
    let key = SharedString::from(format!("field-{field}"));
    let entry = ui::field(
        window,
        cx,
        key,
        &current,
        None,
        false,
        Commit::EnterOrBlur,
        move |typed, _, cx| {
            target.update(cx, |form, cx| {
                if form
                    .get(field, cx)
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .as_deref()
                    != Some(typed)
                {
                    form.save(vec![(field, json!(typed))], cx);
                }
            });
            false
        },
    );
    row(form, field, label.into(), cx)
        .stack()
        .control(input(&entry, field, cx))
}

/// A switch over engine state (studio mode, the vertical canvas). It shows what the engine
/// reports, not a saved copy, and changes it through the engine; disabled until the engine
/// state is known.
pub fn engine_toggle_row(
    form: &Entity<Form>,
    id: &'static str,
    label: impl Into<SharedString>,
    help: Option<AnyElement>,
    checked: Option<bool>,
    change: impl Fn(bool, &mut App) -> Result<(), ServiceError> + 'static,
    cx: &App,
) -> Row {
    let label = label.into();
    let target = form.clone();
    Row::new(id, label.clone())
        .help(help)
        .error(form.read(cx).errors.get(id).cloned())
        .fit()
        .control(switch(
            id,
            checked.unwrap_or(false),
            checked.is_none(),
            label,
            move |next, _, cx| {
                let result = change(next, cx);
                target.update(cx, |form, cx| form.engine_result(id, result, cx));
            },
        ))
}

impl Form {
    /// Records how an engine change ended: a refusal shows next to the row, success clears it.
    pub fn engine_result(
        &mut self,
        id: &'static str,
        result: Result<(), ServiceError>,
        cx: &mut gpui::Context<Self>,
    ) {
        match result {
            Ok(()) => {
                self.errors.remove(id);
            }
            Err(error) => {
                let message = error_text(cx, &error);
                self.errors.insert(id.to_owned(), message);
            }
        }
        cx.notify();
    }
}

/// A dropdown over engine state (the canvas size): `selected` is what the engine reports and a
/// pick goes to the engine through `change`; disabled until the engine state is known.
#[allow(clippy::too_many_arguments)]
pub fn engine_select_row(
    form: &Entity<Form>,
    id: &'static str,
    label: impl Into<SharedString>,
    help: Option<AnyElement>,
    choices: Vec<(SharedString, SharedString)>,
    selected: Option<SharedString>,
    change: impl Fn(&str, &mut App) -> Result<(), ServiceError> + 'static,
    cx: &App,
) -> Row {
    let open = form.read(cx).open.as_deref() == Some(id);
    let (toggle, pick) = (form.clone(), form.clone());
    let disabled = selected.is_none();
    let dropdown = Dropdown::new(
        id,
        choices
            .into_iter()
            .map(|(value, label)| Choice::new(value, label))
            .collect(),
        selected,
        move |_, cx| {
            toggle.update(cx, |form, cx| form.toggle_open(id.into(), cx));
        },
        move |value, _, cx| {
            let result = change(value, cx);
            pick.update(cx, |form, cx| {
                form.open = None;
                form.engine_result(id, result, cx);
            });
        },
    )
    .open(open)
    .disabled(disabled);
    row_of(form, id, label.into(), cx)
        .help(help)
        .control(dropdown)
}

fn row_of(form: &Entity<Form>, id: &'static str, label: SharedString, cx: &App) -> Row {
    Row::new(id, label).error(form.read(cx).errors.get(id).cloned())
}
