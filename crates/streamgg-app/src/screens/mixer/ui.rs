//! What the Mixer and Scenes screens share: the engine call that turns a failure into words, the
//! 44 px icon button, the small heading of a panel and a choice list for `gpui-component`'s Select.

use gpui::Subscription;
use gpui::{
    App, AppContext as _, Context, ElementId, Entity, InteractiveElement as _, IntoElement,
    ParentElement, SharedString, Styled, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{InputEvent, InputState};
use gpui_component::searchable_list::SearchableListItem;
use gpui_component::select::SelectState;
use gpui_component::{Icon, IndexPath, h_flex, v_flex};
use streamgg_engine::{Engine, Error, SourceId};

use super::gain::{MIN_DB, gain_to_db, parse_volume};
use crate::components::error_text;
use crate::services::engine::EngineService;
use crate::state::EngineState;
use crate::theme::{CONTROL_HEIGHT, Palette};

/// Runs one engine operation. A failure comes back worded for the user; the view
/// shows it next to the control and changes nothing itself, because the engine stays the truth.
pub fn attempt<T>(
    cx: &App,
    operation: impl FnOnce(&mut Engine) -> Result<T, Error>,
) -> Result<T, SharedString> {
    EngineService::global(cx)
        .with(operation)
        .map_err(|error| error_text(cx, &error))
}

/// The engine's volume of `source` on the fader's scale: 0 dB when it has no channel.
pub fn volume_db(source: SourceId, cx: &App) -> f32 {
    EngineState::global(cx)
        .scenes
        .read(cx)
        .sources
        .iter()
        .find(|each| each.id == source)
        .and_then(|each| each.audio)
        .map_or(0., |audio| gain_to_db(audio.volume))
}

/// What typing a volume reports to the view that owns the field.
pub enum VolumeTyped {
    /// Enter with a value the fader can take, in dB.
    Set(f32),
    /// Enter with a value it cannot: keep the field open and say why.
    Invalid,
    /// The field lost focus: forget it.
    Cancelled,
    /// Any other edit: a shown "invalid" can go.
    Edited,
}

/// The typed volume of a channel (the full Mixer's strip and the Studio's dock share it): a field
/// filled with `db`, focused with its text selected, and a subscription that reports what happens
/// to it. The caller keeps both for as long as the field is shown.
pub fn volume_field<V: 'static>(
    db: f32,
    window: &mut Window,
    cx: &mut Context<V>,
    on: impl Fn(&mut V, VolumeTyped, &mut Context<V>) + 'static,
) -> (Entity<InputState>, Subscription) {
    let text = if db <= MIN_DB {
        "-inf".to_string()
    } else {
        db.to_string()
    };
    let input = cx.new(|cx| InputState::new(window, cx).default_value(text));
    let field = input.clone();
    window.defer(cx, move |window, cx| {
        field.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
    });
    let subscription = cx.subscribe(&input, move |view, input, event: &InputEvent, cx| {
        let typed = match event {
            InputEvent::PressEnter { .. } => match parse_volume(&input.read(cx).value()) {
                Some(db) => VolumeTyped::Set(db),
                None => VolumeTyped::Invalid,
            },
            InputEvent::Blur => VolumeTyped::Cancelled,
            _ => VolumeTyped::Edited,
        };
        on(view, typed, cx);
    });
    (input, subscription)
}

/// A square icon-only button with its name as tooltip and accessible label.
pub fn icon_button(id: impl Into<ElementId>, icon: &'static str, label: SharedString) -> Button {
    Button::new(id)
        .ghost()
        .icon(Icon::empty().path(format!("icons/{icon}.svg")))
        .tooltip(label.clone())
        .accessibility_label(label)
        .w(px(CONTROL_HEIGHT))
        .h(px(CONTROL_HEIGHT))
}

#[allow(dead_code)] // For the screens that follow.
/// The small upper-case heading of a panel or a field.
pub fn heading(text: impl Into<SharedString>, cx: &App) -> gpui::Div {
    let text: SharedString = text.into();
    div()
        .text_size(px(12.))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(Palette::global(cx).text_2)
        .child(text.to_uppercase())
}

/// A bordered panel on `surface`; put its rows in as children.
pub fn panel(cx: &App) -> gpui::Div {
    let p = Palette::global(cx);
    v_flex().border_1().border_color(p.border).bg(p.surface)
}

/// A row of toggle buttons where one is on: a group of mutually exclusive choices that fits in a
/// line (monitoring, a transition, a format). `on` is the pressed one.
pub fn segmented(
    id: &'static str,
    choices: &[(&'static str, SharedString)],
    on: &str,
    pick: impl Fn(&'static str, &mut Window, &mut App) + Clone + 'static,
) -> impl IntoElement {
    h_flex()
        .gap(px(8.))
        .flex_wrap()
        .children(choices.iter().map(|(choice, label)| {
            let (choice, pressed) = (*choice, *choice == on);
            let pick = pick.clone();
            let button = Button::new(ElementId::Name(format!("{id}-{choice}").into()))
                .label(label.clone())
                .h(px(CONTROL_HEIGHT))
                .debug_selector(move || format!("{id}-{choice}"))
                .on_click(move |_, window, cx| pick(choice, window, cx));
            if pressed {
                button.primary()
            } else {
                button.outline()
            }
        }))
}

/// One choice of a select: an id the code reads and the words the user sees.
#[derive(Clone)]
pub struct Choice {
    pub id: String,
    pub label: SharedString,
}

impl SearchableListItem for Choice {
    type Value = String;

    fn title(&self) -> SharedString {
        self.label.clone()
    }

    fn value(&self) -> &Self::Value {
        &self.id
    }
}

/// The state of a select over `choices`, with the choice `selected` shown.
pub fn choice_state<V: 'static>(
    choices: Vec<Choice>,
    selected: Option<&str>,
    window: &mut Window,
    cx: &mut Context<V>,
) -> Entity<SelectState<Vec<Choice>>> {
    let index = selected
        .and_then(|id| choices.iter().position(|choice| choice.id == id))
        .map(|row| IndexPath::default().row(row));
    cx.new(|cx| SelectState::new(choices, index, window, cx))
}

/// The name of a source kind in the catalogues and in settings keys (`display`, `captureCard`…);
/// `None` for a kind StreamGG has no name for (an imported source of another type).
pub fn source_kind_key(kind: streamgg_engine::SourceKind) -> Option<&'static str> {
    use streamgg_engine::SourceKind::*;
    Some(match kind {
        Display => "display",
        Window => "window",
        Game => "game",
        Camera => "camera",
        CaptureCard => "captureCard",
        Image => "image",
        Media => "media",
        Text => "text",
        AudioInput => "audioInput",
        AudioOutput => "audioOutput",
        AppAudio => "appAudio",
        Browser => "browser",
        Color => "color",
        Unknown => return None,
    })
}

/// The kind's name in the user's language (`scenes.addSource.kinds.<name>`).
pub fn source_kind_label(cx: &App, kind: streamgg_engine::SourceKind) -> Option<SharedString> {
    let key = source_kind_key(kind)?;
    Some(crate::i18n::t(cx, &format!("scenes.addSource.kinds.{key}")))
}
