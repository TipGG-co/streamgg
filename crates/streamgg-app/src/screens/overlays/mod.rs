//! Overlays: the TipGG Overlays library (needs a signed-in TipGG account).

mod library;

use gpui::{
    AnyView, App, AppContext, Context, Entity, InteractiveElement, IntoElement, ParentElement,
    Render, Styled, Subscription, Window, div, px,
};

use crate::app::{Action, Chrome, HeaderSlots, Readouts, Route, Router, TipGGChip, navigate};
use crate::components::states::loading;
use crate::components::tipgg::{SessionState, SignInPrompt, TipggSession};
use crate::i18n::t;
use crate::theme::Palette;

/// The screen's pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Library,
    SignIn,
}

impl Page {
    pub const ALL: [Self; 2] = [Self::Library, Self::SignIn];

    /// The route's path, for deep links and the app menu.
    pub fn path(self) -> &'static str {
        match self {
            Self::Library => "/overlays",
            Self::SignIn => "/overlays/sign-in",
        }
    }

    /// The app frame around the page.
    pub fn chrome(self) -> Chrome {
        match self {
            Self::Library | Self::SignIn => Chrome::Plain { back: false },
        }
    }
}

/// "TipGG not connected", in the header while the sign-in prompt stands in for the library.
struct NotConnected;

impl Render for NotConnected {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("tipgg-not-connected")
            .debug_selector(|| "tipgg-not-connected".into())
            .px(px(12.))
            .text_color(Palette::global(cx).text_soft)
            .child(t(cx, "common.header.tipggNotConnected"))
    }
}

/// The Overlays library exists only for a signed-in account; otherwise the sign-in prompt stands in
/// for it. Signing in from there opens the library.
pub struct OverlaysScreen {
    session: Entity<TipggSession>,
    library: Entity<library::OverlaysLibrary>,
    prompt: Entity<SignInPrompt>,
    chip: AnyView,
    not_connected: AnyView,
    header: Entity<HeaderSlots>,
    _subscription: Subscription,
}

impl OverlaysScreen {
    fn sync(&mut self, cx: &mut Context<Self>) {
        let signed_in = self.session.read(cx).state() == SessionState::SignedIn;
        let after = if signed_in {
            self.chip.clone()
        } else {
            self.not_connected.clone()
        };
        self.header.update(cx, |slots, cx| {
            *slots = HeaderSlots {
                after: Some(after),
                readouts: Readouts::Never,
                action: Action::Route,
                ..HeaderSlots::default()
            };
            cx.notify();
        });
        // Signing in from the prompt opens the library.
        if signed_in && Router::global(cx).read(cx).main_route() == Route::Overlays(Page::SignIn) {
            navigate(Route::Overlays(Page::Library), cx);
        }
        cx.notify();
    }
}

/// The screen's view. It reads its page from the router on every render.
pub fn view(header: &Entity<HeaderSlots>, window: &mut Window, cx: &mut App) -> AnyView {
    let header = header.clone();
    cx.new(|cx| {
        let session = TipggSession::global(cx);
        let mut screen = OverlaysScreen {
            library: cx.new(|cx| library::OverlaysLibrary::new(window, cx)),
            prompt: cx.new(|cx| {
                SignInPrompt::new(
                    t(cx, "overlays.signIn.heading"),
                    t(cx, "overlays.signIn.body"),
                    cx,
                )
            }),
            chip: cx.new(TipGGChip::new).into(),
            not_connected: cx.new(|_| NotConnected).into(),
            header,
            _subscription: cx.observe(&session, |this: &mut OverlaysScreen, _, cx| this.sync(cx)),
            session,
        };
        screen.sync(cx);
        screen
    })
    .into()
}

impl Render for OverlaysScreen {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.session.read(cx).state();
        div()
            .id("screen-overlays")
            .debug_selector(|| "screen-overlays".into())
            .size_full()
            .child(match state {
                SessionState::Loading => loading(cx, t(cx, "common.loading")).into_any_element(),
                SessionState::SignedIn => self.library.clone().into_any_element(),
                _ => self.prompt.clone().into_any_element(),
            })
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;

    use super::Page;
    use crate::app::Route;
    use crate::components::testing::{start, window};
    use crate::components::tipgg::TipggSession;
    use crate::services::tipgg_auth::{AccountStatus, TipggAccount};

    fn account(status: AccountStatus) -> TipggAccount {
        TipggAccount {
            status,
            handle: Some("raka".into()),
            display_name: None,
            page_url: None,
            page_published: false,
            pairing: None,
            sign_in_failure: None,
            offline: false,
        }
    }

    #[gpui::test]
    fn shows_the_sign_in_prompt_until_an_account_is_signed_in(cx: &mut TestAppContext) {
        let dir = start(cx, "overlays-screen");
        let (_shell, cx) = window(cx, Route::Overlays(Page::Library));
        assert!(cx.debug_bounds("signin-prompt").is_some());
        assert!(
            cx.debug_bounds("tipgg-not-connected").is_some(),
            "the header says so"
        );
        assert!(cx.debug_bounds("overlays-library").is_none());
        assert!(
            cx.debug_bounds("clock").is_none(),
            "no readouts on this screen"
        );

        let session = cx.update(|_, cx| TipggSession::global(cx));
        session.update(cx, |session, cx| {
            session.account = Some(account(AccountStatus::SignedIn));
            cx.notify();
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("overlays-library").is_some(),
            "signing in opens the library"
        );
        assert!(
            cx.debug_bounds("tipgg-chip").is_some(),
            "with the TipGG chip in the header"
        );
        assert!(cx.debug_bounds("signin-prompt").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }
}
