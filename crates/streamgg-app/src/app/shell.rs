//! The root view of every window: the app frame of the route it shows (header, nav rail) around
//! the screen's view.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyView, AppContext, Context, Entity, InteractiveElement as _, IntoElement, ParentElement,
    Render, Styled, Subscription, Window, div, px,
};
use gpui_component::{h_flex, v_flex};

use super::{Header, HeaderSlots, NavRail, Notices, Router, Screen, StatusBar};
use crate::screens;
use crate::state::EngineState;
use crate::theme::{Palette, TEXT_SIZE};

pub struct Shell {
    /// Held while nothing inside has the keyboard, so the window's keys reach the frame.
    focus: gpui::FocusHandle,
    header: Entity<HeaderSlots>,
    screen: Option<(Screen, AnyView)>,
    _subscriptions: Vec<Subscription>,
}

impl Shell {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let router = Router::global(cx);
        let state = EngineState::global(cx);
        let (scenes, outputs) = (state.scenes.clone(), state.outputs.clone());
        let header = cx.new(|_| HeaderSlots::default());
        let subscriptions = vec![
            cx.observe_in(&router, window, |shell, _, window, cx| {
                shell.mount(window, cx)
            }),
            // The header shows the collection's name, the output status and the screen's slots.
            cx.observe(&scenes, |_, _, cx| cx.notify()),
            cx.observe(&outputs, |_, _, cx| cx.notify()),
            cx.observe(&header, |_, _, cx| cx.notify()),
        ];
        let focus = cx.focus_handle();
        let handle = focus.clone();
        window.defer(cx, move |window, cx| {
            if window.focused(cx).is_none() {
                window.focus(&handle, cx);
            }
        });
        let mut shell = Self {
            focus,
            header,
            screen: None,
            _subscriptions: subscriptions,
        };
        shell.mount(window, cx);
        shell
    }

    /// Builds the view of the route's screen when the screen changed. Another page of the same
    /// screen keeps its view, which reads the page from the router.
    fn mount(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let screen = Router::route_in(window, cx).screen();
        if self
            .screen
            .as_ref()
            .is_none_or(|(shown, _)| *shown != screen)
        {
            self.header
                .update(cx, |slots, _| *slots = HeaderSlots::default());
            let view = screens::view(screen, &self.header, window, cx);
            self.screen = Some((screen, view));
        }
        cx.notify();
    }

    #[cfg(test)]
    pub fn screen(&self) -> Option<Screen> {
        self.screen.as_ref().map(|(screen, _)| *screen)
    }
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let route = Router::route_in(window, cx);
        let chrome = route.chrome();
        let p = *Palette::global(cx);
        let slots = self.header.read(cx).clone();
        let view = self.screen.as_ref().map(|(_, view)| view.clone());
        v_flex()
            .size_full()
            .track_focus(&self.focus)
            .when(matches!(chrome, super::Chrome::Window(_)), |this| {
                // Escape inside a child window (Settings, Mixer, Chat, Tips) closes it, unless a
                // field, popup or dialog in it handled Escape first (ADR 0012, 0013).
                this.on_key_down(|event: &gpui::KeyDownEvent, window, _| {
                    if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() {
                        window.remove_window();
                    }
                })
            })
            .bg(p.ground)
            .text_color(p.text)
            .text_size(px(TEXT_SIZE))
            .map(|this| crate::i18n::script_fonts(this, cx))
            .when(chrome.header(), |this| {
                this.child(Header::new(route, slots))
                    .child(Notices::global(cx))
            })
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .when(chrome.nav_rail(), |this| this.child(NavRail::new(route)))
                    .child(div().flex_1().min_w_0().h_full().children(view)),
            )
            // The app frame's footer: built the first time a framed screen shows.
            .when(chrome.header(), |this| {
                this.child(window.use_keyed_state("status-bar", cx, |_, cx| StatusBar::new(cx)))
            })
    }
}
