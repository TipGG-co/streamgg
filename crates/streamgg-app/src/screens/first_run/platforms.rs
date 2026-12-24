//! First run, step 2 "Where you stream": the platforms to go live on, as TipGG
//! has them, or a custom server to add later.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AppContext, Context, Entity, InteractiveElement, IntoElement, ParentElement, Render, Styled,
    Subscription, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::{h_flex, v_flex};

use super::frame::frame;
use super::{Page, Route};
use crate::app::navigate;
use crate::components::platform_rows::{PlatformRows, PlatformsMirror};
use crate::components::states::{error_state, loading};
use crate::components::tipgg::{SessionState, SignIn, TipggSession};
use crate::i18n::{t, t_args};
use crate::theme::{CONTROL_HEIGHT, Palette};

pub struct Platforms {
    session: Entity<TipggSession>,
    mirror: Entity<PlatformsMirror>,
    rows: Entity<PlatformRows>,
    sign_in: Entity<SignIn>,
    _subscriptions: Vec<Subscription>,
}

impl Platforms {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let session = TipggSession::global(cx);
        let mirror = PlatformsMirror::global(cx);
        Self {
            _subscriptions: vec![
                cx.observe(&session, |_, _, cx| cx.notify()),
                cx.observe(&mirror, |_, _, cx| cx.notify()),
            ],
            rows: cx.new(PlatformRows::new),
            sign_in: cx.new(|cx| SignIn::new(false, cx)),
            session,
            mirror,
        }
    }
}

impl Render for Platforms {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let state = self.session.read(cx).state();
        let accounts = self.mirror.read(cx).accounts.is_some();
        let connected = self.mirror.read(cx).connected();
        let list = if accounts {
            self.rows.clone().into_any_element()
        } else if crate::services::handle::AppHandle::try_global(cx).is_none() {
            error_state(
                cx,
                t(cx, "firstRun.platforms.loadError"),
                t(cx, "firstRun.platforms.loadErrorBody"),
                None,
            )
            .into_any_element()
        } else {
            loading(cx, t(cx, "firstRun.platforms.loading")).into_any_element()
        };
        let content = [
            v_flex()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(30.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(t(cx, "firstRun.platforms.heading")),
                )
                .child(
                    div()
                        .text_color(p.text_2)
                        .child(t(cx, "firstRun.platforms.body")),
                )
                .into_any_element(),
            div()
                .when(
                    matches!(state, SessionState::SignedOut | SessionState::Pairing),
                    |this| this.child(self.sign_in.clone()),
                )
                .into_any_element(),
            list,
            h_flex()
                .gap(px(16.))
                .flex_wrap()
                .items_center()
                .child(
                    Button::new("platforms-back")
                        .label(t(cx, "firstRun.platforms.back"))
                        .h(px(CONTROL_HEIGHT))
                        .debug_selector(|| "platforms-back".into())
                        .on_click(|_, _, cx| navigate(Route::FirstRun(Page::Welcome), cx)),
                )
                .child(
                    Button::new("platforms-manual")
                        .ghost()
                        .label(t(cx, "firstRun.platforms.manual"))
                        .h(px(CONTROL_HEIGHT))
                        .debug_selector(|| "platforms-manual".into())
                        .on_click(|_, _, cx| {
                            navigate(Route::Settings(crate::screens::settings::Page::Stream), cx)
                        }),
                )
                .child(
                    div()
                        .id("platforms-summary")
                        .debug_selector(|| "platforms-summary".into())
                        .flex_1()
                        .min_w(px(160.))
                        .text_color(p.text_2)
                        .child(if connected == 0 {
                            t(cx, "firstRun.platforms.summary.none")
                        } else {
                            t_args(
                                cx,
                                "firstRun.platforms.summary.some",
                                &[("count", &connected)],
                            )
                        }),
                )
                .child({
                    let button = Button::new("platforms-next")
                        .label(t(
                            cx,
                            if connected == 0 {
                                "firstRun.platforms.skip"
                            } else {
                                "firstRun.platforms.continue"
                            },
                        ))
                        .h(px(CONTROL_HEIGHT))
                        .debug_selector(|| "platforms-next".into())
                        .on_click(|_, _, cx| navigate(Route::FirstRun(Page::AutoSetup), cx));
                    if connected == 0 {
                        button
                    } else {
                        button.primary()
                    }
                })
                .into_any_element(),
        ];
        frame(1, t(cx, "firstRun.platforms.skipHeader"), content, cx)
    }
}
