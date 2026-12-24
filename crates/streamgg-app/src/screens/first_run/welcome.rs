//! First run, step 1: sign in with TipGG (primary), or carry on without it
//! (secondary). The studio never needs a TipGG account. Importing from OBS or Streamlabs is a choice
//! on the layout step.

use gpui::{
    AppContext, Context, Entity, InteractiveElement, IntoElement, ParentElement, Render,
    SharedString, Styled, Subscription, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::{h_flex, v_flex};

use super::frame::{finish, steps};
use super::{Page, Route};
use crate::app::navigate;
use crate::components::Wordmark;
use crate::components::tipgg::{SessionState, SignIn, TipggSession};
use crate::i18n::{t, t_args};
use crate::theme::{CONTROL_HEIGHT, Palette};

pub struct Welcome {
    session: Entity<TipggSession>,
    sign_in: Entity<SignIn>,
    error: Option<SharedString>,
    _subscription: Subscription,
}

impl Welcome {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let session = TipggSession::global(cx);
        Self {
            _subscription: cx.observe(&session, |_, _, cx| cx.notify()),
            sign_in: cx.new(|cx| SignIn::new(true, cx)),
            session,
            error: None,
        }
    }

    /// Going on to the next step leaves first run open (quitting at step 3 shows it again at the
    /// next launch); skipping to the Studio counts as done.
    pub fn leave(&mut self, to: Route, cx: &mut Context<Self>) {
        let done = if to == Route::HOME { finish(cx) } else { None };
        match done {
            Some(message) => {
                self.error = Some(t_args(
                    cx,
                    "firstRun.welcome.saveFailed",
                    &[("message", &message)],
                ));
                cx.notify();
            }
            None => navigate(to, cx),
        }
    }
}

impl Render for Welcome {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let session = self.session.read(cx);
        let signed_in = session.state() == SessionState::SignedIn;
        let handle = session.handle().map(str::to_owned);
        let next = Route::FirstRun(Page::Platforms);
        h_flex()
            .id("first-run-welcome")
            .debug_selector(|| "first-run-welcome".into())
            .size_full()
            .child(
                v_flex()
                    .flex_1()
                    .min_w(px(0.))
                    .p(px(48.))
                    .gap(px(24.))
                    .child(Wordmark)
                    .child(div().text_color(p.text_2).child(t_args(
                        cx,
                        "firstRun.welcome.step",
                        &[("current", &1), ("total", &4)],
                    )))
                    .child(
                        div()
                            .text_size(px(36.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(t(cx, "firstRun.welcome.heading")),
                    )
                    .child(
                        div()
                            .text_color(p.text_soft)
                            .child(t(cx, "firstRun.welcome.body")),
                    )
                    .child(if signed_in {
                        // The handle is untrusted text from TipGG.
                        v_flex()
                            .gap(px(12.))
                            .child(
                                div()
                                    .id("welcome-signed-in")
                                    .debug_selector(|| "welcome-signed-in".into())
                                    .child(match &handle {
                                        Some(handle) => t_args(
                                            cx,
                                            "firstRun.welcome.signedInAs",
                                            &[("handle", handle)],
                                        ),
                                        None => t(cx, "firstRun.welcome.signedIn"),
                                    }),
                            )
                            .child(
                                Button::new("welcome-continue")
                                    .primary()
                                    .label(t(cx, "firstRun.welcome.continue"))
                                    .h(px(CONTROL_HEIGHT))
                                    .debug_selector(|| "welcome-continue".into())
                                    .on_click(
                                        cx.listener(move |this, _, _, cx| this.leave(next, cx)),
                                    ),
                            )
                            .into_any_element()
                    } else {
                        v_flex()
                            .gap(px(12.))
                            .child(self.sign_in.clone())
                            .child(
                                Button::new("continue-without")
                                    .label(t(cx, "firstRun.welcome.continueWithout"))
                                    .h(px(CONTROL_HEIGHT))
                                    .debug_selector(|| "continue-without".into())
                                    .on_click(
                                        cx.listener(move |this, _, _, cx| this.leave(next, cx)),
                                    ),
                            )
                            .into_any_element()
                    })
                    .children(self.error.clone().map(|message| {
                        div()
                            .id("welcome-error")
                            .debug_selector(|| "welcome-error".into())
                            .text_color(p.danger)
                            .child(message)
                    }))
                    .child(
                        Button::new("welcome-skip")
                            .ghost()
                            .label(t(cx, "firstRun.welcome.skip"))
                            .h(px(CONTROL_HEIGHT))
                            .debug_selector(|| "welcome-skip".into())
                            .on_click(cx.listener(|this, _, _, cx| this.leave(Route::HOME, cx))),
                    )
                    .child(steps(0, cx)),
            )
            .child(preview(p, cx))
    }
}

/// A decorative sample of what TipGG puts on stream; not data.
fn preview(p: Palette, cx: &mut Context<Welcome>) -> impl IntoElement {
    v_flex()
        .w(px(480.))
        .flex_shrink(1.)
        .min_w(px(0.))
        .p(px(32.))
        .gap(px(16.))
        .bg(p.surface)
        .border_l_1()
        .border_color(p.border)
        // The sample is not the user's data.
        .child(
            div()
                .id("welcome-preview-example")
                .debug_selector(|| "welcome-preview-example".into())
                .text_size(px(12.))
                .text_color(p.text_2)
                .child(t(cx, "firstRun.welcome.preview.example")),
        )
        .child(
            v_flex()
                .gap(px(4.))
                .child(
                    h_flex()
                        .justify_between()
                        .child(t(cx, "firstRun.welcome.preview.goal"))
                        .child("72%"),
                )
                .child(
                    div()
                        .h(px(8.))
                        .bg(p.surface_raised)
                        .child(div().h_full().w(gpui::relative(0.72)).bg(p.accent)),
                ),
        )
        .child(
            v_flex()
                .gap(px(4.))
                .p(px(16.))
                .border_1()
                .border_color(p.accent_border)
                .bg(p.accent_tint)
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(p.accent)
                        .child(t(cx, "firstRun.welcome.preview.tip")),
                )
                .child(
                    div()
                        .text_size(px(24.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child("Rp50.000"),
                )
                .child(div().child("Raka_ID"))
                .child(
                    div()
                        .text_color(p.text_2)
                        .child(t(cx, "firstRun.welcome.preview.message")),
                ),
        )
        .child(
            v_flex()
                .gap(px(4.))
                .child(div().child(format!(
                    "nadiaaa  {}",
                    t(cx, "firstRun.welcome.preview.chat1")
                )))
                .child(div().child(format!(
                    "jhaycee  {}",
                    t(cx, "firstRun.welcome.preview.chat2")
                ))),
        )
        .child(
            div()
                .text_size(px(12.))
                .text_color(p.live)
                .child(t(cx, "firstRun.welcome.preview.onAir")),
        )
}
