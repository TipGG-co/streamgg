//! Which library item the editor shows. Routes carry no parameters, so the screen
//! that opens the editor sets it here.

use gpui::{App, AppContext, Entity, Global};

use crate::app::{Route, navigate};
use crate::screens::clips::Page;
use crate::services::library::MediaItem;

struct Shared(Entity<Option<MediaItem>>);
impl Global for Shared {}

/// The item the editor shows; `None` while nothing is open.
pub fn current(cx: &mut App) -> Entity<Option<MediaItem>> {
    if let Some(shared) = cx.try_global::<Shared>() {
        return shared.0.clone();
    }
    let item = cx.new(|_| None);
    cx.set_global(Shared(item.clone()));
    item
}

pub fn open_in_editor(item: MediaItem, cx: &mut App) {
    current(cx).update(cx, |current, cx| {
        *current = Some(item);
        cx.notify();
    });
    navigate(Route::Clips(Page::Editor), cx);
}
