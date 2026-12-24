//! The newest items of one kind, a page at a time. It reconciles the index with the
//! disk once when opened, then lists, and reads again what is shown whenever the index changes
//! (`MediaLibraryChanged`). There is no store: the screen owns the list.

use gpui::{Context, Entity, Subscription};

use crate::services::db::Store;
use crate::services::error::ServiceError;
use crate::services::handle::{AppHandle, ServiceEvents};
use crate::services::library::{MAX_PAGE, MediaItem, MediaKind, MediaLibraryChanged, reconcile};

pub const PAGE_SIZE: u32 = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Loading,
    Ready,
    Error,
}

pub struct MediaLibrary {
    kind: MediaKind,
    pub items: Vec<MediaItem>,
    pub total: u32,
    pub status: Status,
    pub error: Option<ServiceError>,
    pub loading_more: bool,
    /// Why the last "show more" failed; the items already shown stay.
    pub more_error: Option<ServiceError>,
    shown: u32,
    _subscriptions: Vec<Subscription>,
}

impl MediaLibrary {
    pub fn new(kind: MediaKind, cx: &mut Context<Self>) -> Self {
        let mut subscriptions = Vec::new();
        if let Some(app) = AppHandle::try_global(cx).cloned() {
            // Subscribe before the first read, so a change in between is not missed.
            let events = app.events().clone();
            subscriptions.push(cx.subscribe(
                &events,
                |this, _: Entity<ServiceEvents>, _: &MediaLibraryChanged, cx| this.refetch(cx),
            ));
            // Index files that appeared on disk since the last visit, then list. A failed
            // reconcile still lists the index.
            let reconciled = cx
                .background_executor()
                .spawn(async move { reconcile(&app) });
            cx.spawn(async move |this, cx| {
                let _ = reconciled.await;
                this.update(cx, |this, cx| this.refetch(cx)).ok();
            })
            .detach();
        }
        let mut library = Self {
            kind,
            items: Vec::new(),
            total: 0,
            status: Status::Loading,
            error: None,
            loading_more: false,
            more_error: None,
            shown: PAGE_SIZE,
            _subscriptions: subscriptions,
        };
        library.refetch(cx);
        library
    }

    fn page(
        &self,
        cx: &Context<Self>,
        offset: u32,
        limit: u32,
    ) -> Result<(Vec<MediaItem>, u32), ServiceError> {
        let app = AppHandle::try_global(cx)
            .ok_or_else(|| ServiceError::internal("no services".into()))?;
        let store = app
            .try_state::<Store>()
            .ok_or_else(|| ServiceError::internal("no store".into()))?;
        let page = store.list_media(self.kind, offset, limit)?;
        Ok((page.items, page.total))
    }

    /// Reloads the first `shown` items, in pages the service accepts.
    pub fn refetch(&mut self, cx: &mut Context<Self>) {
        let want = self.shown.max(PAGE_SIZE);
        let mut items = Vec::new();
        let mut total = 0;
        let result = loop {
            let have = items.len() as u32;
            if have >= want {
                break Ok(());
            }
            match self.page(cx, have, MAX_PAGE.min(want - have)) {
                Ok((page, all)) => {
                    total = all;
                    let empty = page.is_empty();
                    items.extend(page);
                    if empty || items.len() as u32 >= total {
                        break Ok(());
                    }
                }
                Err(error) => break Err(error),
            }
        };
        match result {
            Ok(()) => {
                self.shown = items.len() as u32;
                self.items = items;
                self.total = total;
                self.status = Status::Ready;
                self.error = None;
                self.loading_more = false;
                self.more_error = None;
            }
            Err(error) => {
                self.status = Status::Error;
                self.error = Some(error);
                self.loading_more = false;
            }
        }
        cx.notify();
    }

    pub fn load_more(&mut self, cx: &mut Context<Self>) {
        self.more_error = None;
        match self.page(cx, self.shown, PAGE_SIZE) {
            Ok((page, total)) => {
                self.shown += page.len() as u32;
                self.items.extend(page);
                self.total = total;
            }
            // The list on screen is still good: say why more did not load and let the user retry.
            Err(error) => self.more_error = Some(error),
        }
        self.loading_more = false;
        cx.notify();
    }
}
