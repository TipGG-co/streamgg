//! Engine failures in the user's words and the helpers the screens share around engine calls.

use gpui::{App, IntoElement, ParentElement, RenderOnce, SharedString, Styled, Window, div, px};
use streamgg_engine::{Error, PluginFailure};

use crate::i18n::{t, t_args};
use crate::theme::Palette;

/// Words for an engine failure, in the user's language. A refused request (`Invalid`) keeps the
/// engine's message, because it names the field and the values it takes; every other failure is
/// worded from its kind. The English detail (`Display`) is for logs and support.
pub fn error_text(cx: &App, error: &Error) -> SharedString {
    let code = match error {
        Error::Invalid(message) if !message.is_empty() => return message.clone().into(),
        Error::MediaBackendUnavailable => {
            return format!(
                "{} {}",
                t(cx, "common.errors.mediaUnavailable"),
                t(cx, "common.mediaEngine.cause")
            )
            .into();
        }
        Error::NotFound(_) => "notFound",
        Error::NameTaken(_) => "nameTaken",
        Error::Invalid(_) => "invalidRequest",
        Error::LastScene => "lastScene",
        Error::NotInStudioMode => "notInStudioMode",
        Error::VerticalCanvasDisabled => "verticalCanvasDisabled",
        Error::NoAudio(_) => "noAudio",
        Error::OutputBusy => "outputBusy",
        Error::OutputNotRunning => "outputNotRunning",
        Error::OutputActive => "outputActive",
        Error::CollectionInUse => "collectionInUse",
        Error::Collection(_) => "notACollection",
        Error::Io { .. } => "io",
        Error::Media(_) => "mediaFailed",
    };
    t(cx, &format!("common.errors.engine.{code}"))
}

/// Why a plugin does not run and what to do about it.
pub fn plugin_problem(cx: &App, failure: &PluginFailure) -> SharedString {
    let key = match failure {
        PluginFailure::Unusable(reason) => {
            let key = "scenes.filters.plugin.failed.unusable";
            return t_args(cx, key, &[("reason", reason)]);
        }
        PluginFailure::NotFound => "notFound",
        PluginFailure::OutsideFolders => "outsideFolders",
        PluginFailure::Crashed => "crashed",
        PluginFailure::NotResponding => "notResponding",
    };
    t(cx, &format!("scenes.filters.plugin.failed.{key}"))
}

/// `base`, or `base 2`, `base 3`, … when the engine would refuse it because it is taken (names
/// are unique among scenes and sources).
pub fn unique_name<'a>(base: &str, taken: impl IntoIterator<Item = &'a str> + Clone) -> String {
    let mut name = base.to_string();
    let mut n = 2;
    while taken.clone().into_iter().any(|each| each == name) {
        name = format!("{base} {n}");
        n += 1;
    }
    name
}

/// What failed, in words, as an alert line next to the control (`EngineError`).
#[derive(IntoElement)]
pub struct ErrorLine(pub SharedString);

impl RenderOnce for ErrorLine {
    fn render(self, _window: &mut Window, cx: &mut App) -> impl IntoElement {
        div()
            .text_size(px(12.))
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .text_color(Palette::global(cx).danger)
            .child(self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::unique_name;

    #[test]
    fn numbers_a_name_that_is_taken() {
        assert_eq!(unique_name("Scene", ["Other"]), "Scene");
        assert_eq!(unique_name("Scene", ["Scene", "Scene 2"]), "Scene 3");
    }
}
