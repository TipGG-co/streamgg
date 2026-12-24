//! The router: the route the main window shows, and the child windows with theirs (ADR 0012,
//! 0013: Settings, the full Mixer, detached Chat and Tips). One owner of navigation:
//! [`navigate`] picks the window for a route.

use gpui::{
    AnyWindowHandle, App, AppContext, Bounds, Entity, Global, TitlebarOptions, Window,
    WindowBounds, WindowOptions, px, size,
};
use gpui_component::Root;

use super::{ChildWindow, Chrome, Route, Shell};
use crate::components::confirm::{self, Confirm};
use crate::i18n::t;
use crate::screens::go_live::is_running;
use crate::state::EngineState;

pub struct Router {
    main: Route,
    main_window: Option<AnyWindowHandle>,
    /// The main window is being opened: one at a time.
    opening_main: bool,
    /// Quit was asked for while live with the main window in the tray: it asks once it is open.
    quit_when_open: bool,
    children: Vec<Child>,
}

/// A child window: open, or being opened while `handle` is `None`.
struct Child {
    kind: ChildWindow,
    route: Route,
    handle: Option<AnyWindowHandle>,
}

struct AppRouter(Entity<Router>);

impl Global for AppRouter {}

impl Router {
    pub fn global(cx: &App) -> Entity<Self> {
        cx.global::<AppRouter>().0.clone()
    }

    /// The route the main window shows.
    pub fn main_route(&self) -> Route {
        self.main
    }

    /// The route `window` shows: a child window's own, otherwise the main window's.
    pub fn route_in(window: &Window, cx: &App) -> Route {
        let handle = window.window_handle();
        let router = Self::global(cx);
        let router = router.read(cx);
        router
            .children
            .iter()
            .find(|child| child.handle == Some(handle))
            .map_or(router.main, |child| child.route)
    }

    /// Whether the child window `kind` is open. The Studio leaves a detached panel's tab out while
    /// its window is open (ADR 0013).
    #[allow(dead_code)] // Read by the Studio's side panel once it is ported.
    pub fn is_open(&self, kind: ChildWindow) -> bool {
        self.children.iter().any(|child| child.kind == kind)
    }

    /// The child window `kind`, once it is open.
    pub fn child_window(&self, kind: ChildWindow) -> Option<AnyWindowHandle> {
        self.children
            .iter()
            .find(|child| child.kind == kind)
            .and_then(|child| child.handle)
    }
}

/// Installs the router at [`Route::HOME`]. Closing the main window quits the app (and so closes
/// the child windows) unless the tray keeps it running; closing a child window forgets it.
pub fn init(cx: &mut App) {
    let router = cx.new(|_| Router {
        main: Route::HOME,
        main_window: None,
        opening_main: false,
        quit_when_open: false,
        children: Vec::new(),
    });
    cx.set_global(AppRouter(router.clone()));
    cx.on_window_closed(move |cx, id| {
        let main = router.update(cx, |router, cx| {
            router
                .children
                .retain(|child| child.handle.is_none_or(|handle| handle.window_id() != id));
            cx.notify();
            let main = router
                .main_window
                .is_some_and(|main| main.window_id() == id);
            if main {
                router.main_window = None;
            }
            main
        });
        if main && !crate::platform::tray::is_shown(cx) {
            cx.quit();
        }
    })
    .detach();
}

/// Whether the app may quit now. While a stream or recording runs it asks first, naming what
/// stops, and returns `false`; confirming quits. Every user-driven way out goes through here (the
/// window's close button, Close Window, Quit).
pub fn request_quit(window: &mut Window, cx: &mut App) -> bool {
    let Some(body) = quit_body(cx) else {
        return true;
    };
    let spec = Confirm {
        title: t(cx, "common.header.quitTitle"),
        body: t(cx, &format!("common.header.{body}")),
        confirm: t(cx, "common.header.quitConfirm"),
        cancel: t(cx, "common.header.quitCancel"),
        destructive: true,
    };
    confirm::open(window, cx, spec, |_, cx| cx.quit());
    false
}

/// What the quit dialog says stops, `None` while nothing runs.
fn quit_body(cx: &App) -> Option<&'static str> {
    let outputs = EngineState::global(cx).outputs.read(cx).outputs;
    match (is_running(outputs.stream), is_running(outputs.recording)) {
        (false, false) => None,
        (true, false) => Some("quitBodyStream"),
        (false, true) => Some("quitBodyRecording"),
        (true, true) => Some("quitBodyBoth"),
    }
}

/// Quits through [`request_quit`] where no window asked: the tray's Quit, and the app menu's
/// while no window has the focus. It asks in the focused window, else the main one; with the main
/// window in the tray and something running, the main window opens first to ask.
pub fn quit(cx: &mut App) {
    let router = Router::global(cx);
    let window = cx.active_window().or(router.read(cx).main_window);
    let asked = window.is_some_and(|window| {
        window
            .update(cx, |_, window, cx| {
                if request_quit(window, cx) {
                    cx.quit();
                }
            })
            .is_ok()
    });
    if asked {
        return;
    }
    if quit_body(cx).is_none() {
        cx.quit();
        return;
    }
    router.update(cx, |router, _| router.quit_when_open = true);
    show_main_window(cx);
}

/// Whether `window` may close now. A child window (Settings, the Mixer, a detached panel) just
/// closes. The main window hides to the tray while the tray is shown, and otherwise quits the app,
/// so it goes through [`request_quit`]. Both the windows' close button and Close Window use this.
pub fn request_close(window: &mut Window, cx: &mut App) -> bool {
    !is_main_window(window, cx) || crate::platform::tray::is_shown(cx) || request_quit(window, cx)
}

/// Brings the main window forward, opening it again if it was closed to the tray.
pub fn show_main_window(cx: &mut App) {
    cx.activate(true);
    let router = Router::global(cx).read(cx);
    match (router.main_window, router.opening_main) {
        (Some(main), _) => {
            let _ = main.update(cx, |_, window, _| window.activate_window());
        }
        (None, true) => {}
        (None, false) => open_main_window(cx),
    }
}

/// Whether `window` is the main window.
pub fn is_main_window(window: &Window, cx: &App) -> bool {
    Router::global(cx)
        .read(cx)
        .main_window
        .is_some_and(|main| main.window_id() == window.window_handle().window_id())
}

/// Shows `route` in the window that owns it: a child window for Settings, the Mixer and the
/// detached panels (opened when it is not open), the main window for every other route. The
/// window comes forward.
pub fn navigate(route: Route, cx: &mut App) {
    let router = Router::global(cx);
    let Chrome::Window(kind) = route.chrome() else {
        let main = router.update(cx, |router, cx| {
            router.main = route;
            cx.notify();
            router.main_window
        });
        if let Some(main) = main {
            let _ = main.update(cx, |_, window, _| window.activate_window());
        }
        return;
    };
    let open = router.update(cx, |router, cx| {
        cx.notify();
        match router.children.iter_mut().find(|child| child.kind == kind) {
            Some(child) => {
                child.route = route;
                Some(child.handle)
            }
            None => {
                router.children.push(Child {
                    kind,
                    route,
                    handle: None,
                });
                None
            }
        }
    });
    match open {
        Some(Some(handle)) => {
            let _ = handle.update(cx, |_, window, _| window.activate_window());
        }
        // Still opening: it shows the new route when it is there.
        Some(None) => {}
        None => open_child(router, kind, cx),
    }
}

fn options(title_key: &str, first: (f32, f32), min: (f32, f32), cx: &App) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(first.0), px(first.1)),
            cx,
        ))),
        window_min_size: Some(size(px(min.0), px(min.1))),
        titlebar: Some(TitlebarOptions {
            title: Some(t(cx, title_key)),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn open_child(router: Entity<Router>, kind: ChildWindow, cx: &mut App) {
    let (first, min) = kind.sizes();
    let builder = router.clone();
    let opening = cx.open_window(
        options(kind.title_key(), first, min, cx),
        move |window, cx| {
            // Before the views are built, so they find their route.
            builder.update(cx, |router, _| {
                if let Some(child) = router.children.iter_mut().find(|c| c.kind == kind) {
                    child.handle = Some(window.window_handle());
                }
            });
            crate::preview::set_hidden_from_capture(window, crate::preview::hide_from_capture(cx));
            window.on_window_should_close(cx, request_close);
            let shell = cx.new(|cx| Shell::new(window, cx));
            cx.new(|cx| Root::new(shell, window, cx))
        },
    );
    cx.spawn(async move |cx| {
        if let Err(error) = opening.await {
            log::error!("could not open the {kind:?} window: {error}");
            cx.update(|cx| {
                router.update(cx, |router, cx| {
                    router.children.retain(|child| child.kind != kind);
                    cx.notify();
                });
            });
        }
    })
    .detach();
}

/// Opens the main window (1440 × 900 at first, 720 × 480 at least) on the router's route.
pub fn open_main_window(cx: &mut App) {
    let router = Router::global(cx);
    let options = options("common.nav.label", (1440., 900.), (720., 480.), cx);
    router.update(cx, |router, _| router.opening_main = true);
    let builder = router.clone();
    let opening = cx.open_window(options, move |window, cx| {
        let quit = builder.update(cx, |router, _| {
            router.main_window = Some(window.window_handle());
            router.opening_main = false;
            std::mem::take(&mut router.quit_when_open)
        });
        if quit {
            // Once the window holds its views: the question opens in its root.
            let handle = window.window_handle();
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, window, cx| {
                    if request_quit(window, cx) {
                        cx.quit();
                    }
                });
            });
        }
        crate::preview::set_hidden_from_capture(window, crate::preview::hide_from_capture(cx));
        window.on_window_should_close(cx, request_close);
        window.on_next_frame(|_, cx| crate::bench_startup(cx));
        let shell = cx.new(|cx| Shell::new(window, cx));
        cx.new(|cx| Root::new(shell, window, cx))
    });
    cx.spawn(async move |cx| {
        if let Err(error) = opening.await {
            // Nothing can run without the main window.
            log::error!("could not open the main window: {error}");
            cx.update(|cx| {
                router.update(cx, |router, _| router.opening_main = false);
                cx.quit();
            });
        }
    })
    .detach();
}
