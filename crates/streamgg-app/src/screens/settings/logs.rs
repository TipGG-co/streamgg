//! "Logs" in Settings › General: saves the log files and recent crash reports as one zip file.
//! The export itself is `services::logging::export`.

use std::path::PathBuf;

use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, Render, SharedString, Window, div,
};
use gpui_component::Disableable;

use super::ui::{Row, button};
use crate::i18n::t;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Idle,
    Exporting,
    Saved,
    Failed,
}

pub struct Logs {
    pub state: State,
}

impl Logs {
    pub fn new() -> Self {
        Self { state: State::Idle }
    }

    /// Asks where to save, then writes the zip off the UI thread.
    fn run(&mut self, cx: &mut Context<Self>) {
        self.state = State::Exporting;
        cx.notify();
        let directory = dirs::download_dir()
            .or_else(dirs::home_dir)
            .unwrap_or_else(std::env::temp_dir);
        let chosen = cx.prompt_for_new_path(&directory, Some("streamgg-logs.zip"));
        cx.spawn(async move |this, cx| {
            let path = chosen.await.ok().and_then(Result::ok).flatten();
            this.update(cx, |logs, cx| logs.save(path, cx)).ok();
        })
        .detach();
    }

    /// Writes the zip to `path`; `None` is a cancelled save dialog, which leaves nothing to say.
    pub fn save(&mut self, path: Option<PathBuf>, cx: &mut Context<Self>) {
        let Some(path) = path else {
            self.state = State::Idle;
            cx.notify();
            return;
        };
        let export = crate::services::handle::spawn_blocking(move || {
            crate::services::logging::export(&path)
        });
        cx.spawn(async move |this, cx| {
            let result = export.await;
            this.update(cx, |logs, cx| {
                logs.finish(matches!(result, Ok(Ok(()))), cx);
            })
            .ok();
        })
        .detach();
    }

    pub fn finish(&mut self, saved: bool, cx: &mut Context<Self>) {
        if !saved {
            log::warn!("the logs were not exported");
        }
        self.state = if saved { State::Saved } else { State::Failed };
        cx.notify();
    }
}

impl Render for Logs {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let progress: Option<SharedString> = match self.state {
            State::Exporting => Some(t(cx, "settings.general.logs.exporting")),
            State::Saved => Some(t(cx, "settings.general.logs.saved")),
            _ => None,
        };
        let help = div().child(t(cx, "settings.general.logs.help")).children(
            progress.map(|text| div().debug_selector(|| "logs-status".into()).child(text)),
        );
        Row::new("logs", t(cx, "settings.general.logs.label"))
            .help(Some(help))
            .error((self.state == State::Failed).then(|| {
                format!("{} ", t(cx, "settings.general.logs.failed"))
                    .trim_end()
                    .to_owned()
                    .into()
            }))
            .fit()
            .control(
                button(
                    "logs-export",
                    t(cx, "settings.general.logs.export"),
                    move |_, cx| this.update(cx, |logs, cx| logs.run(cx)),
                )
                .disabled(self.state == State::Exporting),
            )
    }
}
