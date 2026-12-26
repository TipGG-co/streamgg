//! The first-run canvas: the four step markers, and around steps 2 to 4 a header with
//! Skip and the content at 1080 px at most. First run draws everything itself (`Chrome::None`).

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::{h_flex, v_flex};

use crate::app::{Route, navigate};
use crate::components::Wordmark;
use crate::components::error_text::error_text;
use crate::components::settings_mirror::SettingsMirror;
use crate::i18n::t;
use crate::services::handle::AppHandle;
use crate::services::settings::{self, SectionSettings};
use crate::theme::{CONTROL_HEIGHT, Palette};

const STEPS: [&str; 4] = ["account", "destination", "autoSetup", "layout"];

/// The four step markers, `current` counted from 0.
pub fn steps(current: usize, cx: &App) -> AnyElement {
    let p = *Palette::global(cx);
    h_flex()
        .id("first-run-steps")
        .debug_selector(|| "first-run-steps".into())
        .gap(px(16.))
        .items_start()
        .children(STEPS.iter().enumerate().map(|(index, step)| {
            let line = if index == current {
                p.text
            } else if index < current {
                p.accent
            } else {
                p.border
            };
            v_flex()
                .flex_1()
                .pt(px(12.))
                .border_t_3()
                .border_color(line)
                .text_color(if index == current {
                    p.text
                } else if index < current {
                    p.text_soft
                } else {
                    p.text_2
                })
                .when(index == current, |this| {
                    this.font_weight(gpui::FontWeight::SEMIBOLD)
                })
                .child(format!(
                    "{} · {}",
                    index + 1,
                    t(cx, &format!("firstRun.welcome.steps.{step}"))
                ))
                // Every step keeps this line's height, so bars and labels never shift.
                .child(
                    div()
                        .h(px(16.))
                        .text_size(px(12.))
                        .when(index < current, |this| {
                            this.child(t(cx, "firstRun.welcome.steps.done"))
                        }),
                )
        }))
        .into_any_element()
}

/// Steps 2 to 4: header with Skip, the step markers and the content.
pub fn frame(
    current: usize,
    skip_label: SharedString,
    content: impl IntoIterator<Item = AnyElement>,
    cx: &App,
) -> AnyElement {
    let p = *Palette::global(cx);
    v_flex()
        .id("first-run-frame")
        .debug_selector(|| "first-run-frame".into())
        .size_full()
        .overflow_y_scroll()
        .child(
            h_flex()
                .h(px(64.))
                .flex_none()
                .px(px(24.))
                .items_center()
                .border_b_1()
                .border_color(p.border)
                .child(Wordmark)
                .child(div().flex_1())
                .child(
                    Button::new("skip-setup")
                        .ghost()
                        .label(skip_label)
                        .h(px(CONTROL_HEIGHT))
                        .debug_selector(|| "skip-setup".into())
                        .on_click(|_, _, cx| {
                            // Skipping setup is a decision: do not offer it again at launch.
                            finish(cx);
                            navigate(Route::HOME, cx)
                        }),
                ),
        )
        .child(
            v_flex()
                .mx_auto()
                .w_full()
                .max_w(px(1080.))
                .px(px(24.))
                .py(px(32.))
                .gap(px(24.))
                .child(steps(current, cx))
                .children(content),
        )
        .into_any_element()
}

/// Marks first run done so the shell stops opening it on launch. `None` when it is saved (or was
/// already), otherwise the words for why not. Skipping setup does this, and so does the starting layout
/// once the layout is built. The first time, the collection gets its desktop audio.
pub fn finish(cx: &mut App) -> Option<String> {
    let mirror = SettingsMirror::global(cx);
    let general = mirror
        .read(cx)
        .settings
        .as_ref()
        .map(|settings| settings.general.clone())?;
    if general.first_run_completed {
        return None;
    }
    let app = AppHandle::try_global(cx)?.clone();
    let value = SectionSettings::General(settings::GeneralSettings {
        first_run_completed: true,
        ..general
    });
    if let Err(error) = settings::update(&app, value) {
        return Some(error_text(cx, &error));
    }
    // Not worth keeping the user in first run: Settings › Audio can add it as well.
    if let Err(error) = settings::add_desktop_audio(cx) {
        log::warn!("first run did not add the desktop audio: {error}");
    }
    None
}
