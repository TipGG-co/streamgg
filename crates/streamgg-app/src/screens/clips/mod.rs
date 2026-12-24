//! Clips: the clip library, the clip editor and the recordings.

mod editor;
mod editor_item;
mod library;
mod still;
#[cfg(test)]
mod test_support;
mod view;

use gpui::{
    AnyView, App, AppContext, Context, Entity, InteractiveElement, IntoElement, ParentElement,
    Render, Styled, Subscription, Window, px,
};
use gpui_component::button::Button;

use crate::app::{Action, Chrome, HeaderSlots, Readouts, Route, Router, navigate};
use crate::i18n::t;
use crate::services::library::MediaKind;
use crate::theme::CONTROL_HEIGHT;

/// The screen's pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Library,
    Editor,
    Recordings,
}

impl Page {
    pub const ALL: [Self; 3] = [Self::Library, Self::Editor, Self::Recordings];

    /// The route's path, for deep links and the app menu.
    pub fn path(self) -> &'static str {
        match self {
            Self::Library => "/clips",
            Self::Editor => "/clips/editor",
            Self::Recordings => "/clips/recordings",
        }
    }

    /// The app frame around the page.
    pub fn chrome(self) -> Chrome {
        match self {
            Self::Library | Self::Recordings => Chrome::Plain { back: false },
            Self::Editor => Chrome::Focus { back: false },
        }
    }
}

pub struct ClipsScreen {
    clips: Entity<view::LibraryView>,
    recordings: Entity<view::LibraryView>,
    editor: Entity<editor::EditorView>,
    header: Entity<HeaderSlots>,
    back: AnyView,
    _subscriptions: Vec<Subscription>,
}

/// "Show all clips", in the editor's header.
struct BackButton;

impl Render for BackButton {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        Button::new("editor-back")
            .label(t(cx, "clips.editor.back"))
            .h(px(CONTROL_HEIGHT))
            .debug_selector(|| "editor-back".into())
            .on_click(|_, _, cx| navigate(Route::Clips(Page::Library), cx))
    }
}

impl ClipsScreen {
    /// The editor fills the header (no readouts, no Go Live, its own way back); the library
    /// pages leave it as it is.
    fn sync_header(&mut self, cx: &mut Context<Self>) {
        let editing = Router::global(cx).read(cx).main_route() == Route::Clips(Page::Editor);
        let label = editing.then(|| {
            let name = editor_item::current(cx)
                .read(cx)
                .as_ref()
                .map(|item| item.name.clone());
            // The clip's name is the user's own text: plain.
            format!(
                "{} · {}",
                t(cx, "common.nav.clips"),
                name.unwrap_or_default()
            )
            .into()
        });
        let back = self.back.clone();
        self.header.update(cx, |slots, cx| {
            *slots = if editing {
                HeaderSlots {
                    label,
                    after: Some(back),
                    readouts: Readouts::Never,
                    action: Action::None,
                    ..HeaderSlots::default()
                }
            } else {
                HeaderSlots::default()
            };
            cx.notify();
        });
    }
}

/// The screen's view. It reads its page from the router on every render.
pub fn view(header: &Entity<HeaderSlots>, window: &mut Window, cx: &mut App) -> AnyView {
    let header = header.clone();
    cx.new(|cx| {
        let router = Router::global(cx);
        let item = editor_item::current(cx);
        let mut screen = ClipsScreen {
            clips: cx.new(|cx| view::LibraryView::new(MediaKind::Clip, window, cx)),
            recordings: cx.new(|cx| view::LibraryView::new(MediaKind::Recording, window, cx)),
            editor: cx.new(|cx| editor::EditorView::new(window, cx)),
            header,
            back: cx.new(|_| BackButton).into(),
            _subscriptions: Vec::new(),
        };
        screen._subscriptions = vec![
            cx.observe(&router, |this: &mut ClipsScreen, _, cx| {
                this.sync_header(cx)
            }),
            cx.observe(&item, |this: &mut ClipsScreen, _, cx| this.sync_header(cx)),
        ];
        screen.sync_header(cx);
        screen
    })
    .into()
}

impl Render for ClipsScreen {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page = match Router::route_in(window, cx) {
            Route::Clips(page) => page,
            _ => Page::Library,
        };
        gpui::div()
            .id("screen-clips")
            .debug_selector(|| "screen-clips".into())
            .size_full()
            .child(match page {
                Page::Library => self.clips.clone().into_any_element(),
                Page::Recordings => self.recordings.clone().into_any_element(),
                Page::Editor => self.editor.clone().into_any_element(),
            })
    }
}
