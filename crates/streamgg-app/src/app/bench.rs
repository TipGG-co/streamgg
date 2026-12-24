//! `STREAMGG_BENCH_WINDOWS`: window motion for `bench/macos-smooth.sh --windows`, which measures the
//! preview meanwhile with nobody at the pointer. Local only, off by default.

use std::time::{Duration, Instant};

use gpui::{
    App, AppContext as _, PlatformInput, ScrollDelta, ScrollEvent, TouchPhase, Window, point, px,
    size,
};

use super::{ChildWindow, Route, Router, navigate};
use crate::screens::{mixer, studio};

/// Pixels a page scrolls per frame.
const STEP: f32 = 6.;
/// The scroll turns back this often.
const TURN: Duration = Duration::from_secs(3);

/// With `STREAMGG_BENCH_WINDOWS` set, opens the Mixer and Chat windows and keeps them busy until
/// the Mixer closes: the Mixer moves and Chat changes its width about 60 times a second, and each
/// scrolls the page under its centre back and forth.
pub fn bench_motion(cx: &mut App) {
    if std::env::var_os("STREAMGG_BENCH_WINDOWS").is_none() {
        return;
    }
    navigate(Route::Mixer(mixer::Page::Expanded), cx);
    navigate(Route::Studio(studio::Page::Chat), cx);
    cx.spawn(async move |cx| {
        // The windows open and lay out first.
        cx.background_executor().timer(Duration::from_secs(3)).await;
        let open = cx.update(|cx| {
            let router = Router::global(cx);
            let router = router.read(cx);
            (
                router.child_window(ChildWindow::Mixer),
                router.child_window(ChildWindow::Chat),
            )
        });
        let (Some(mixer), Some(chat)) = open else {
            eprintln!("streamgg-bench windows=failed error=the Mixer or Chat window did not open");
            return;
        };
        for window in [mixer, chat] {
            let _ = cx.update_window(window, |_, window, _| {
                window.resize(size(px(640.), px(420.)));
            });
        }
        let Ok(move_mixer) =
            cx.update_window(mixer, |_, window, _| crate::preview::window_mover(window))
        else {
            return;
        };
        eprintln!("streamgg-bench windows=moving");
        let start = Instant::now();
        loop {
            let elapsed = start.elapsed();
            let t = elapsed.as_secs_f32();
            // Down (and right) first: a page opens at its top.
            let step = if (elapsed.as_millis() / TURN.as_millis()).is_multiple_of(2) {
                -STEP
            } else {
                STEP
            };
            if cx
                .update_window(mixer, |_, window, cx| scroll(window, step, cx))
                .is_err()
            {
                break;
            }
            // Outside the update: the OS reports the move to gpui at once.
            move_mixer(point(px(700. + 120. * t.cos()), px(400. + 80. * t.sin())));
            let _ = cx.update_window(chat, |_, window, cx| {
                window.resize(size(px(380. + 100. * (1.3 * t).sin()), px(520.)));
                scroll(window, step, cx);
            });
            cx.background_executor()
                .timer(Duration::from_millis(16))
                .await;
        }
    })
    .detach();
}

/// Scrolls whatever scrolls under the window's centre by `step`, as a mouse wheel does: gpui turns
/// it sideways for a box that scrolls only sideways (the Mixer's strips), and Chat's messages go up
/// and down.
fn scroll(window: &mut Window, step: f32, cx: &mut App) {
    let viewport = window.viewport_size();
    let event = ScrollEvent {
        position: point(viewport.width / 2., viewport.height / 2.),
        delta: ScrollDelta::Pixels(point(px(0.), px(step))),
        touch_phase: TouchPhase::Moved,
        ..Default::default()
    };
    window.dispatch_event(PlatformInput::Scroll(event), cx);
}

#[cfg(test)]
mod tests {
    use gpui::{
        Context, InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Render,
        ScrollHandle, StatefulInteractiveElement as _, Styled as _, TestAppContext, Window, div,
        px,
    };

    /// A page that scrolls on one axis: sideways like the Mixer's strips, or down like Chat.
    struct Page {
        handle: ScrollHandle,
        sideways: bool,
    }

    impl Render for Page {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let page = div().id("page").size_full().track_scroll(&self.handle);
            if self.sideways {
                page.overflow_x_scroll().child(div().w(px(5000.)).h_full())
            } else {
                page.overflow_y_scroll().child(div().h(px(5000.)).w_full())
            }
        }
    }

    /// The page's offset on its axis after three steps forward and one back.
    fn scrolled(sideways: bool, cx: &mut TestAppContext) -> (Pixels, Pixels) {
        let handle = ScrollHandle::new();
        let page = handle.clone();
        let (_, cx) = cx.add_window_view(move |_, _| Page {
            handle: page,
            sideways,
        });
        cx.run_until_parked();
        let offset = |handle: &ScrollHandle| {
            if sideways {
                handle.offset().x
            } else {
                handle.offset().y
            }
        };
        for _ in 0..3 {
            cx.update(|window, cx| super::scroll(window, -super::STEP, cx));
        }
        cx.run_until_parked();
        let forward = offset(&handle);
        cx.update(|window, cx| super::scroll(window, super::STEP, cx));
        cx.run_until_parked();
        (forward, offset(&handle))
    }

    #[gpui::test]
    fn a_step_scrolls_a_page_that_scrolls_down(cx: &mut TestAppContext) {
        assert_eq!(scrolled(false, cx), (px(-18.), px(-12.)));
    }

    #[gpui::test]
    fn a_step_scrolls_a_page_that_scrolls_sideways(cx: &mut TestAppContext) {
        assert_eq!(scrolled(true, cx), (px(-18.), px(-12.)));
    }
}
