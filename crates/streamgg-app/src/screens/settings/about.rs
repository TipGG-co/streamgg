//! Settings › About: the version this build runs, where StreamGG lives on the web, and its licence.
//! The licence asks an app with a window to show its copyright, that it has no warranty, and where
//! to read the terms.

use gpui::{
    App, Context, InteractiveElement, IntoElement, ParentElement, Render, Styled, Window, div, px,
};
use gpui_component::{h_flex, v_flex};

use super::page_frame::Frame;
use super::ui::{band, button, group};
use crate::components::Wordmark;
use crate::i18n::{t, t_args};
use crate::platform::browser;
use crate::services::updater;
use crate::theme::Palette;

const LINKS: [(&str, &str); 4] = [
    ("website", "https://streamgg.co"),
    ("releases", "https://github.com/TipGG-co/streamgg/releases"),
    ("source", "https://github.com/TipGG-co/streamgg"),
    (
        "report",
        "https://github.com/TipGG-co/streamgg/issues/new/choose",
    ),
];

const LEGAL: [(&str, &str); 2] = [
    (
        "licence",
        "https://github.com/TipGG-co/streamgg/blob/main/LICENSE.md",
    ),
    (
        "terms",
        "https://github.com/TipGG-co/streamgg/blob/main/BASEAGREEMENT.md",
    ),
];

pub struct About;

fn links(links: &'static [(&str, &str)], cx: &App) -> gpui::Div {
    h_flex()
        .flex_wrap()
        .gap(px(8.))
        .children(links.iter().map(|&(key, url)| {
            button(
                format!("about-{key}"),
                t(cx, &format!("settings.about.{key}")),
                move |_, cx| browser::open(url, cx),
            )
        }))
}

impl Render for About {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let version = t_args(
            cx,
            "settings.general.updates.version",
            &[("version", &updater::VERSION)],
        );
        let app = group(t(cx, "settings.general.app.title"), false, cx).child(
            band(cx).child(
                v_flex()
                    .gap(px(12.))
                    .child(Wordmark)
                    .child(
                        div()
                            .debug_selector(|| "about-version".into())
                            .text_color(p.text_2)
                            .child(version),
                    )
                    .child(t(cx, "settings.about.what"))
                    .child(links(&LINKS, cx)),
            ),
        );
        let legal = group(t(cx, "settings.about.licence"), false, cx).child(
            band(cx).child(
                v_flex()
                    .gap(px(12.))
                    // The notice itself, the same in every language.
                    .child("Copyright (C) 2026 TipGG")
                    .child(t(cx, "settings.about.freeSoftware"))
                    .child(links(&LEGAL, cx)),
            ),
        );
        let body = v_flex().gap(px(20.)).child(app).child(legal);
        Frame::new(t(cx, super::Page::About.title_key())).render(
            body.into_any_element(),
            vec![],
            cx,
        )
    }
}
