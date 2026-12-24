//! What the services share: their state, their runtime and the way to the UI thread.
//!
//! The services run on the tokio runtime and on threads of their own, not
//! on the UI thread, so they keep a plain, cloneable handle: [`AppHandle::manage`] and
//! [`AppHandle::state`] hold each service's state, and
//! [`AppHandle::emit`] hands an event to the UI thread, where [`ServiceEvents`] emits it to the
//! views that subscribe. A view reads the current value from the service (`app.state::<T>()`)
//! once, then follows its event.

use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, LazyLock, PoisonError, RwLock};

use futures::StreamExt;
use futures::channel::mpsc::{UnboundedSender, unbounded};
use gpui::{App, AppContext, Entity, EventEmitter, Global};

type UiTask = Box<dyn FnOnce(&mut App) + Send>;
type States = HashMap<TypeId, Arc<dyn Any + Send + Sync>>;

/// The runtime the services' network and timer tasks run on. Two
/// workers: the services wait on the network almost all the time.
static RUNTIME: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("services")
        .enable_all()
        .build()
        .expect("failed to start the services' runtime")
});

/// Runs `future` on the services' runtime.
pub fn spawn<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    RUNTIME.spawn(future)
}

/// Runs `work` on the runtime's blocking threads: SQLite, the keychain, engine operations.
pub fn spawn_blocking<R: Send + 'static>(
    work: impl FnOnce() -> R + Send + 'static,
) -> tokio::task::JoinHandle<R> {
    RUNTIME.spawn_blocking(work)
}

/// Waits until work handed to the runtime has let go of its copies of `app`, down to `baseline`,
/// so a gpui test does not end while such work still holds the app; gives up after 5 s.
#[cfg(test)]
pub fn settle(app: &AppHandle, baseline: usize) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while Arc::strong_count(&app.0) > baseline && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// How many copies of `app` exist, for [`settle`].
#[cfg(test)]
pub fn copies(app: &AppHandle) -> usize {
    Arc::strong_count(&app.0)
}

/// Waits for `future` on the calling thread, which must not be one of the runtime's.
#[cfg(test)]
pub fn block_on<F: Future>(future: F) -> F::Output {
    RUNTIME.block_on(future)
}

/// The services' handle: their state and the way to the UI thread. Cheap to clone.
#[derive(Clone)]
pub struct AppHandle(Arc<Inner>);

struct Inner {
    states: RwLock<States>,
    ui: UnboundedSender<UiTask>,
    events: Entity<ServiceEvents>,
}

impl Global for AppHandle {}

/// The entity the services' events are emitted from, on the UI thread. Each service declares
/// `impl EventEmitter<ItsEvent> for ServiceEvents {}` next to its event.
pub struct ServiceEvents;

impl AppHandle {
    /// Makes the handle and sets it as a global; tasks it sends run on the UI thread in order.
    pub fn init(cx: &mut App) -> Self {
        let (ui, mut tasks) = unbounded::<UiTask>();
        let events = cx.new(|_| ServiceEvents);
        let handle = Self(Arc::new(Inner {
            states: RwLock::default(),
            ui,
            events,
        }));
        cx.set_global(handle.clone());
        cx.spawn(async move |cx| {
            while let Some(task) = tasks.next().await {
                cx.update(task);
            }
        })
        .detach();
        handle
    }

    pub fn global(cx: &App) -> &Self {
        cx.global::<Self>()
    }

    pub fn try_global(cx: &App) -> Option<&Self> {
        cx.try_global::<Self>()
    }

    /// The entity to subscribe to for the services' events.
    pub fn events(&self) -> &Entity<ServiceEvents> {
        &self.0.events
    }

    /// Holds `state` for [`Self::state`]; a second value of the same type replaces the first.
    pub fn manage<T: Send + Sync + 'static>(&self, state: T) {
        let mut states = self
            .0
            .states
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        states.insert(TypeId::of::<T>(), Arc::new(state));
    }

    /// The state of type `T`, if it is managed yet.
    pub fn try_state<T: Send + Sync + 'static>(&self) -> Option<Arc<T>> {
        let states = self.0.states.read().unwrap_or_else(PoisonError::into_inner);
        let state = Arc::clone(states.get(&TypeId::of::<T>())?);
        state.downcast().ok()
    }

    /// The state of type `T`. Panics when it is not managed: a service
    /// asked for before it started is a bug in the start-up order (`services::start`).
    pub fn state<T: Send + Sync + 'static>(&self) -> Arc<T> {
        self.try_state()
            .unwrap_or_else(|| panic!("{} is not managed yet", std::any::type_name::<T>()))
    }

    /// Runs `task` on the UI thread. Nothing runs once the app is gone.
    pub fn run_on_ui(&self, task: impl FnOnce(&mut App) + Send + 'static) {
        let _ = self.0.ui.unbounded_send(Box::new(task));
    }

    /// Emits `event` from [`ServiceEvents`] on the UI thread. A lost event only delays an update:
    /// views read the current state when they open.
    pub fn emit<E: Send + 'static>(&self, event: E)
    where
        ServiceEvents: EventEmitter<E>,
    {
        let events = self.0.events.clone();
        self.run_on_ui(move |cx| events.update(cx, |_, cx| cx.emit(event)));
    }

    /// Opens `url` in the system browser.
    pub fn open_url(&self, url: &str) {
        let url = url.to_owned();
        self.run_on_ui(move |cx| crate::platform::browser::open(&url, cx));
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;

    use super::{AppHandle, ServiceEvents};

    #[derive(Debug, PartialEq)]
    struct Pinged(u32);
    impl gpui::EventEmitter<Pinged> for ServiceEvents {}

    #[gpui::test]
    fn state_is_shared_and_events_reach_the_ui_thread(cx: &mut TestAppContext) {
        let app = cx.update(AppHandle::init);
        assert!(app.try_state::<u32>().is_none());
        app.manage(7_u32);
        assert_eq!(*app.clone().state::<u32>(), 7);

        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let events = app.events().clone();
        let _subscription = cx.update(|cx| {
            let seen = seen.clone();
            cx.subscribe(&events, move |_, event: &Pinged, _| {
                seen.borrow_mut().push(event.0)
            })
        });
        // From another thread, as the services emit.
        let sender = app.clone();
        std::thread::spawn(move || sender.emit(Pinged(1)))
            .join()
            .unwrap();
        cx.run_until_parked();
        assert_eq!(*seen.borrow(), [1]);
    }
}
