//! Scenes: managing scenes and scene collections; adding a source and its properties (popups over
//! the Studio).
//!
//! - [`Manager`] is the Scenes screen (`/scenes`): the scenes, their sources, the transition.
//! - [`Collections`] is the scene collections screen (`/scenes/collections`).
//! - The add-source and source properties popups belong to the Studio; their old page paths, and
//!   this screen's "Add source" and "Edit" buttons, ask the Studio for them with [`StudioRequest`].
//! - [`CaptureDevicePicker`] chooses the device or window of a capture source; the Studio's popups
//!   mount it.

mod capture_device;
mod collections;
mod manager;
pub mod transform;

use gpui::{
    AnyView, App, AppContext, Context, Entity, Global, InteractiveElement as _, IntoElement,
    ParentElement, Render, Styled, Window, div,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{Icon, h_flex};
use streamgg_engine::{ItemId, SceneId, SourceKind};

#[allow(unused_imports)] // The Studio's popups mount these.
pub use capture_device::{CAPTURE, CaptureDevicePicker, DeviceChosen, NO_DEFAULT};
pub use collections::{Collections, ask_for_loaded_sources};
pub use manager::Manager;

#[cfg(test)]
mod tests;

use crate::app::{Chrome, HeaderSlots, Route, Router, navigate};
use crate::i18n::t;
use crate::state::EngineState;
use crate::theme::{CONTROL_HEIGHT, Palette};
use gpui::px;

/// The i18n key of the screen's title.
#[allow(dead_code)] // The header and the window title read it once the shell asks screens.
pub const TITLE: &str = "scenes.scenes.title";

/// The screen's pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Scenes,
    Collections,
    AddSource,
    SourceProperties,
}

impl Page {
    pub const ALL: [Self; 4] = [
        Self::Scenes,
        Self::Collections,
        Self::AddSource,
        Self::SourceProperties,
    ];

    /// The route's path, for deep links and the app menu.
    pub fn path(self) -> &'static str {
        match self {
            Self::Scenes => "/scenes",
            Self::Collections => "/scenes/collections",
            Self::AddSource => "/scenes/add-source",
            Self::SourceProperties => "/scenes/source-properties",
        }
    }

    /// The app frame around the page.
    pub fn chrome(self) -> Chrome {
        match self {
            Self::Scenes | Self::Collections => Chrome::Focus { back: false },
            Self::AddSource | Self::SourceProperties => Chrome::None,
        }
    }
}

/// A popup of the Studio that another screen asks for.
/// The Studio takes the request with [`take_studio_request`] when it is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StudioRequest {
    /// The add-source popup.
    AddSource,
    /// The add-source popup with this kind selected.
    AddKind(SourceKind),
    /// The properties popup of one item of a scene (the item is selected first), or, with `None`,
    /// of the item the Studio has selected.
    Properties(Option<(SceneId, ItemId)>),
}

#[derive(Default)]
struct Requested(Option<StudioRequest>);

impl Global for Requested {}

/// Shows the Studio with `request` up.
pub fn open_in_studio(request: StudioRequest, cx: &mut App) {
    cx.set_global(Requested(Some(request)));
    navigate(Route::HOME, cx);
}

/// Shows the Studio with the add-source popup up.
pub fn open_add_source(cx: &mut App) {
    open_in_studio(StudioRequest::AddSource, cx);
}

/// The popup another screen asked the Studio for, once. The Studio calls it when it is shown.
pub fn take_studio_request(cx: &mut App) -> Option<StudioRequest> {
    cx.try_global::<Requested>()?;
    cx.global_mut::<Requested>().0.take()
}

/// "Done": the plain header's action that leaves a full-page scene screen for the Studio.
struct HeaderAfter {
    note: bool,
}

impl Render for HeaderAfter {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        h_flex()
            .gap(px(16.))
            .items_center()
            .children(self.note.then(|| {
                div()
                    .text_size(px(12.))
                    .text_color(p.text_2)
                    .child(t(cx, "scenes.scenes.autosave"))
            }))
            .child(
                Button::new("scenes-done")
                    .primary()
                    .label(t(cx, "scenes.scenes.done"))
                    .h(px(CONTROL_HEIGHT))
                    .debug_selector(|| "scenes-done".into())
                    .on_click(|_, _, cx| navigate(Route::HOME, cx)),
            )
    }
}

/// The active collection's name with a chevron: opens the collections screen.
struct CollectionLink;

impl Render for CollectionLink {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mirror = EngineState::global(cx).scenes.read(cx);
        let active = mirror
            .collections
            .list
            .iter()
            .find(|collection| collection.id == mirror.collections.active)
            .map(|collection| collection.name.clone());
        let label = active.map_or_else(|| t(cx, "common.header.sceneCollections"), Into::into);
        Button::new("collection-link")
            .label(label)
            .icon(Icon::empty().path("icons/chevron-down.svg"))
            .h(px(CONTROL_HEIGHT))
            .debug_selector(|| "collection-link".into())
            .on_click(|_, _, cx| navigate(Route::Scenes(Page::Collections), cx))
    }
}

/// The screen's view: the manager, the collections or a redirect to the Studio, by the page the
/// router is on. It fills the header's slots as the old screens did with `HeaderControls`.
pub struct ScenesScreen {
    header: Entity<HeaderSlots>,
    manager: Entity<Manager>,
    collections: Entity<Collections>,
    /// The page the header slots were last filled for.
    header_for: Option<Page>,
}

pub fn view(header: &Entity<HeaderSlots>, window: &mut Window, cx: &mut App) -> AnyView {
    let header = header.clone();
    cx.new(|cx| ScenesScreen {
        header,
        manager: cx.new(|cx| Manager::new(window, cx)),
        collections: cx.new(|cx| Collections::new(window, cx)),
        header_for: None,
    })
    .into()
}

impl ScenesScreen {
    fn page(window: &Window, cx: &App) -> Option<Page> {
        match Router::route_in(window, cx) {
            Route::Scenes(page) => Some(page),
            _ => None,
        }
    }

    fn fill_header(&mut self, page: Page, window: &mut Window, cx: &mut Context<Self>) {
        if self.header_for == Some(page) {
            return;
        }
        self.header_for = Some(page);
        let header = self.header.clone();
        let (before, after, label) = match page {
            Page::Scenes => (
                Some(cx.new(|_| CollectionLink).into()),
                Some(cx.new(|_| HeaderAfter { note: true }).into()),
                t(cx, "scenes.scenes.title"),
            ),
            _ => (
                None,
                Some(cx.new(|_| HeaderAfter { note: false }).into()),
                t(cx, "scenes.collections.title"),
            ),
        };
        // Not while this view renders: the header is another view.
        window.defer(cx, move |_, cx| {
            header.update(cx, |slots, cx| {
                slots.before = before;
                slots.after = after;
                slots.label = Some(label);
                cx.notify();
            });
        });
    }
}

impl Render for ScenesScreen {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = Self::page(window, cx).unwrap_or(Page::Scenes);
        match page {
            Page::Scenes | Page::Collections => {
                self.fill_header(page, window, cx);
                let view: AnyView = if page == Page::Scenes {
                    self.manager.clone().into()
                } else {
                    self.collections.clone().into()
                };
                div().size_full().child(view).into_any_element()
            }
            // The popups are the Studio's now; these paths show it with the popup up.
            Page::AddSource | Page::SourceProperties => {
                let request = if page == Page::AddSource {
                    StudioRequest::AddSource
                } else {
                    StudioRequest::Properties(None)
                };
                window.defer(cx, move |_, cx| open_in_studio(request, cx));
                div().into_any_element()
            }
        }
    }
}
