//! Mixer: the full mixer and audio filters, in a window of their own (ADR 0012).
//!
//! - [`Expanded`] is the full mixer (`/mixer`): strips with meters, faders, mute and monitoring, the
//!   stream mix and the selected channel's settings.
//! - [`Filters`] is the Audio filters page (`/mixer/filters`) of the channel picked with
//!   [`open_filters`].
//! - [`view`] is the root view of the Mixer window; the router opens that window (`Chrome::Window`).
//!
//! Reusable views for other screens: [`Meters`] (the batched meter canvas), [`FilterChain`] and
//! [`AddFilterPanel`] (the filters of a source, audio or video), [`HiddenChannels`] and the gain
//! helpers in [`gain`].

mod detail;
mod expanded;
mod filter_chain;
mod filters;
pub mod gain;
mod hidden;
pub mod meters;
mod plugins;
#[cfg(test)]
pub(crate) mod testing;
#[cfg(test)]
mod tests;
pub(crate) mod ui;

use gpui::{
    AnyView, App, AppContext as _, Context, Entity, Global, InteractiveElement as _, IntoElement,
    ParentElement, Render, Styled, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use streamgg_engine::SourceId;

pub use expanded::Expanded;
pub use filter_chain::{FilterChain, VIDEO_DELAY_SOURCES};
pub use filters::Filters;
pub use hidden::HiddenChannels;
pub use meters::{Meters, ReadoutsChanged, Shape};

use crate::app::{ChildWindow, Chrome, HeaderSlots, Route, Router, navigate};
use crate::components::EmptyState;
use crate::i18n::t;
use crate::screens::scenes;
use crate::state::EngineState;
use crate::theme::CONTROL_HEIGHT;

/// The i18n key of the screen's title.
pub const TITLE: &str = "mixer.expanded.title";

/// The screen's pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Expanded,
    Filters,
}

impl Page {
    pub const ALL: [Self; 2] = [Self::Expanded, Self::Filters];

    /// The route's path, for deep links and the app menu.
    pub fn path(self) -> &'static str {
        match self {
            Self::Expanded => "/mixer",
            Self::Filters => "/mixer/filters",
        }
    }

    /// The app frame around the page.
    pub fn chrome(self) -> Chrome {
        match self {
            Self::Expanded | Self::Filters => Chrome::Window(ChildWindow::Mixer),
        }
    }
}

/// Which channel the Audio filters page shows. Routes carry no parameters, so whoever opens the
/// page says (view state only: the engine owns the channels).
#[derive(Default)]
struct FilterTarget(Option<SourceId>);

impl Global for FilterTarget {}

/// Opens the Audio filters of `source` in the Mixer window.
pub fn open_filters(source: SourceId, cx: &mut App) {
    cx.set_global(FilterTarget(Some(source)));
    navigate(Route::Mixer(Page::Filters), cx);
}

/// The Mixer window's root view: the full mixer or the Audio filters page, by the window's route.
pub struct MixerScreen {
    expanded: Entity<Expanded>,
    filters: Option<Entity<Filters>>,
}

/// The screen's view, the root view of the Mixer window. It reads its page from the router on
/// every render, and does not use the header (the window has none).
pub fn view(_header: &Entity<HeaderSlots>, _window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| MixerScreen {
        expanded: cx.new(Expanded::new),
        filters: None,
    })
    .into()
}

impl Render for MixerScreen {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let on_filters = Router::route_in(window, cx) == Route::Mixer(Page::Filters);
        if !on_filters {
            // Leaving the page drops its meters: nothing is metered for a page nobody sees.
            self.filters = None;
            return div()
                .size_full()
                .child(self.expanded.clone())
                .into_any_element();
        }

        let wanted = cx.try_global::<FilterTarget>().and_then(|target| target.0);
        let channels: Vec<_> = EngineState::global(cx)
            .scenes
            .read(cx)
            .sources
            .iter()
            .filter(|source| source.audio.is_some())
            .map(|source| source.id)
            .collect();
        // The picked channel, or the first one when it is gone or none was picked.
        let current = wanted
            .filter(|id| channels.contains(id))
            .or_else(|| channels.first().copied());
        let Some(current) = current else {
            self.filters = None;
            return div()
                .size_full()
                .p(px(32.))
                .child(
                    EmptyState::new(
                        t(cx, "mixer.filters.emptyTitle"),
                        t(cx, "mixer.filters.emptyBody"),
                    )
                    .action(
                        Button::new("filters-add-source")
                            .primary()
                            .label(t(cx, "mixer.filters.add"))
                            .h(px(CONTROL_HEIGHT))
                            .debug_selector(|| "filters-add-source".into())
                            .on_click(|_, _, cx| scenes::open_add_source(cx)),
                    ),
                )
                .into_any_element();
        };
        if self
            .filters
            .as_ref()
            .map(|filters| filters.read(cx).source())
            != Some(current)
        {
            self.filters = Some(cx.new(|cx| Filters::new(current, window, cx)));
        }
        div()
            .size_full()
            .children(self.filters.clone())
            .into_any_element()
    }
}
