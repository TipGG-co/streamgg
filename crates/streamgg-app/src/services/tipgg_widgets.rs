//! Points TipGG widget sources at their overlay pages.
//!
//! While signed in, the profile's widgets come from `GET /api/streamgg/widgets` (on start, sign-in, a realtime
//! `widget.config_published` or `token.revoked`, and when a widget source has no page yet). Each widget's overlay
//! page carries its overlay token, the page's only credential, so the address stays in memory: here and in the
//! engine as a run-time URL that is never saved ([`Engine::set_browser_url`]). Nothing here logs it. Signing out
//! clears every address.
//!
//! A widget source names its TipGG widget in the `tipgg_widget_id` setting; a source without one (an imported
//! collection) matches the profile's widget of the same kind, since a profile has at most one per kind.

use std::sync::{Arc, Mutex};

use crate::services::AppHandle;
use serde_json::json;
use streamgg_engine::{
    CanvasSize, Change, ChangeSet, Engine, Fit, Sizing, Source, SourceId, TipggWidget, Transform,
};
use tokio::sync::Notify;

use crate::services::engine::EngineService;
use crate::services::tipgg_auth::{AccountStatus, TipggAuth};
use crate::services::tipgg_config;

/// The source setting that names the TipGG widget (`wgt_...`) a widget source shows.
pub const WIDGET_ID_SETTING: &str = "tipgg_widget_id";
/// The source setting that marks a widget source made at its widget's own frame (`"widget"`): it shows the page in
/// TipGG's widget frame mode. Sources without it (older ones, imported ones) keep the whole-canvas page.
pub const FRAME_SETTING: &str = "tipgg_frame";

/// One widget of the signed-in profile.
#[derive(Clone)]
struct Page {
    id: String,
    widget: Option<TipggWidget>,
    /// The overlay page, token included. `None` until the owner makes the widget's overlay link on TipGG.
    url: Option<String>,
}

#[derive(Default)]
pub struct TipggWidgets {
    pages: Mutex<Vec<Page>>,
    refetch: Arc<Notify>,
}

/// Registers the state and starts the loop that follows the account.
pub fn start(app: &AppHandle) {
    let state = TipggWidgets::default();
    let refetch = Arc::clone(&state.refetch);
    app.manage(state);
    let app = app.clone();
    crate::services::handle::spawn(async move { run(app, refetch).await });
}

/// Asks for the widget list again, for a realtime event that says widgets or their tokens changed.
pub fn refresh(app: &AppHandle) {
    if let Some(state) = app.try_state::<TipggWidgets>() {
        state.refetch.notify_one();
    }
}

/// Called on the UI thread after each engine change set (`services::engine_changed`): a new or
/// switched-in widget source gets its page.
pub fn engine_changed(set: &ChangeSet, cx: &mut gpui::App) {
    let Some(app) = AppHandle::try_global(cx) else {
        return;
    };
    let relevant = set.changes.iter().any(|change| match change {
        Change::Source(source) => source.tipgg_widget.is_some(),
        Change::Snapshot(_) => true,
        _ => false,
    });
    if relevant && app.try_state::<TipggWidgets>().is_some() {
        // Off the UI thread: applying locks the engine and may wait for the network's results.
        let app = app.clone();
        crate::services::handle::spawn_blocking(move || apply(&app, true));
    }
}

async fn run(app: AppHandle, refetch: Arc<Notify>) {
    let mut account = app.state::<TipggAuth>().subscribe();
    let mut signed_in = None;
    loop {
        let now = account.borrow_and_update().status == AccountStatus::SignedIn;
        // Other account changes (offline, handle) say nothing about widgets.
        if signed_in != Some(now) {
            signed_in = Some(now);
            if now {
                fetch(&app).await;
            } else {
                set_pages(&app, Vec::new());
            }
        }
        tokio::select! {
            changed = account.changed() => if changed.is_err() { return },
            () = refetch.notified() => if now { fetch(&app).await },
        }
    }
}

/// Reads the profile's widgets. On any failure the pages stay as they were: overlay pages work without the API.
async fn fetch(app: &AppHandle) {
    let Ok(widgets) = crate::services::tipgg_api::list_widgets(app).await else {
        return;
    };
    let Some(overlay) = tipgg_config::overlay_url() else {
        return;
    };
    let pages = widgets
        .into_iter()
        .map(|widget| Page {
            url: widget
                .overlay_token
                .and_then(|token| tipgg_config::overlay_page(&overlay, &widget.kind, &token))
                .map(String::from),
            widget: TipggWidget::from_tipgg_kind(&widget.kind),
            id: widget.id,
        })
        .collect();
    set_pages(app, pages);
}

fn set_pages(app: &AppHandle, pages: Vec<Page>) {
    let state = app.state::<TipggWidgets>();
    *state.pages.lock().unwrap_or_else(|e| e.into_inner()) = pages;
    apply(app, false);
}

/// Gives every widget source the page it should show now. With `refetch_missing`, a source left without a page
/// asks TipGG again, since its link may have been made since the last read; never after a read, which would loop.
fn apply(app: &AppHandle, refetch_missing: bool) {
    let state = app.state::<TipggWidgets>();
    let pages = state
        .pages
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let mut missing = false;
    let _ = app.state::<EngineService>().with(|engine| {
        for (id, url) in wanted(engine, &pages) {
            missing |= url.is_none();
            engine.set_browser_url(id, url)?;
        }
        Ok(())
    });
    let signed_in = app.state::<TipggAuth>().account().status == AccountStatus::SignedIn;
    if refetch_missing && missing && signed_in {
        state.refetch.notify_one();
    }
}

fn wanted(engine: &Engine, pages: &[Page]) -> Vec<(SourceId, Option<String>)> {
    engine
        .sources()
        .iter()
        .filter(|source| source.tipgg_widget.is_some())
        .map(|source| (source.id, page_for(source, pages)))
        .collect()
}

/// The page for a widget source: by its widget id, else by kind for a source that has none.
fn page_for(source: &Source, pages: &[Page]) -> Option<String> {
    let page = match source
        .settings
        .get(WIDGET_ID_SETTING)
        .and_then(|id| id.as_str())
    {
        Some(id) => pages.iter().find(|page| page.id == id),
        None => pages.iter().find(|page| page.widget == source.tipgg_widget),
    };
    let url = page?.url.as_deref()?;
    match source
        .settings
        .get(FRAME_SETTING)
        .and_then(|frame| frame.as_str())
    {
        Some("widget") => tipgg_config::framed_page(url),
        _ => Some(url.to_owned()),
    }
}

/// A new widget source's settings and where its item goes: the widget's own frame on TipGG's 1280 px
/// stage, at the canvas's scale, centred. The page lays the widget out in that frame (frame mode),
/// so the source hugs the widget. A TipGG that sends no frame gets the whole canvas, which is where
/// the engine puts a new item already (`None`).
pub fn placement(
    id: &str,
    frame: Option<(u32, u32)>,
    canvas: CanvasSize,
) -> (
    serde_json::Map<String, serde_json::Value>,
    Option<Transform>,
) {
    let scale = f64::from(canvas.width) / 1280.;
    let (width, height) = match frame {
        Some((w, h)) => (
            (f64::from(w) * scale).round(),
            (f64::from(h) * scale).round(),
        ),
        None => (f64::from(canvas.width), f64::from(canvas.height)),
    };
    let mut settings = json!({ WIDGET_ID_SETTING: id, "width": width, "height": height });
    if frame.is_some() {
        settings[FRAME_SETTING] = json!("widget");
    }
    let at = frame.map(|_| Transform {
        x: ((f64::from(canvas.width) - width) / 2.).round(),
        y: ((f64::from(canvas.height) - height) / 2.).round(),
        rotation: 0.,
        sizing: Sizing::Box {
            width,
            height,
            fit: Fit::Contain,
        },
        flip_horizontal: false,
        flip_vertical: false,
    });
    (settings.as_object().cloned().unwrap_or_default(), at)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use streamgg_engine::{NewSource, SourceKind};

    use super::*;

    #[test]
    fn widget_sources_match_by_id_then_by_kind() {
        let dir = std::env::temp_dir().join(format!("streamgg-widgets-{}", std::process::id()));
        let mut engine = Engine::open(&dir, |_| {}).unwrap();
        let scene = engine.scenes()[0].id;
        let mut add = |name: &str, widget, settings: serde_json::Value| {
            engine
                .create_source(
                    Some(scene),
                    NewSource {
                        kind: SourceKind::Browser,
                        name: name.into(),
                        settings: settings.as_object().cloned().unwrap(),
                        tipgg_widget: widget,
                    },
                )
                .unwrap()
        };
        let by_id = add(
            "Alert",
            Some(TipggWidget::TipAlert),
            json!({ WIDGET_ID_SETTING: "wgt_b" }),
        );
        let by_kind = add("Goal", Some(TipggWidget::Goal), json!({}));
        let framed = add(
            "Framed alert",
            Some(TipggWidget::TipAlert),
            json!({ WIDGET_ID_SETTING: "wgt_c", FRAME_SETTING: "widget" }),
        );
        let gone = add(
            "Old",
            Some(TipggWidget::TipAlert),
            json!({ WIDGET_ID_SETTING: "wgt_gone" }),
        );
        let plain = add("Page", None, json!({ "url": "https://example.com" }));

        let pages = [
            Page {
                id: "wgt_a".into(),
                widget: Some(TipggWidget::Goal),
                url: Some("goal-page".into()),
            },
            Page {
                id: "wgt_b".into(),
                widget: Some(TipggWidget::TipAlert),
                url: Some("alert-page".into()),
            },
            Page {
                id: "wgt_c".into(),
                widget: Some(TipggWidget::TipAlert),
                url: Some("https://overlay.tipgg.co/alert?token=t".into()),
            },
        ];
        let wanted = wanted(&engine, &pages);
        assert!(wanted.contains(&(
            framed,
            Some("https://overlay.tipgg.co/alert?token=t&frame=widget".into())
        )));
        assert!(wanted.contains(&(by_id, Some("alert-page".into()))));
        assert!(wanted.contains(&(by_kind, Some("goal-page".into()))));
        assert!(wanted.contains(&(gone, None)));
        assert!(!wanted.iter().any(|(id, _)| *id == plain));
        let _ = std::fs::remove_dir_all(dir);
    }
}
