//! Test support for the sections: the services a section reads (an in-memory settings database
//! and the engine), a section's view in a window, and clicks by `debug_selector`.

use std::sync::Arc;

use gpui::{AppContext, Context, Entity, Modifiers, Render, TestAppContext, VisualTestContext};

use super::form::Form;
use super::store::SettingsStore;
use crate::i18n::{self, Locale};
use crate::services::AppHandle;
use crate::services::db::Store;
use crate::services::settings::SettingsSection;

pub struct Harness {
    pub db: Arc<Store>,
    pub form: Entity<Form>,
    pub store: Entity<SettingsStore>,
}

/// Starts the app's services for one test: the engine (its mirrors say what is live), the event
/// bridge and an in-memory settings database. `name` keeps parallel tests' folders apart.
pub fn start(cx: &mut TestAppContext, name: &str) -> AppHandle {
    let dir = std::env::temp_dir().join(format!("streamgg-settings-{name}-{}", std::process::id()));
    cx.update(|cx| {
        crate::app::init(cx);
        i18n::init(Locale::En, cx);
        crate::services::updater::init(cx);
        crate::services::engine::start(dir.clone(), cx).expect("the engine opens");
        let app = AppHandle::init(cx);
        app.manage(Store::open_in_memory(dir));
        app
    })
}

/// Shows the view `make` builds for `section`'s form in a window.
pub fn show<'a, V: Render + 'static>(
    cx: &'a mut TestAppContext,
    app: &AppHandle,
    section: SettingsSection,
    make: impl FnOnce(Entity<Form>, &mut Context<V>) -> V + 'static,
) -> (Harness, &'a mut VisualTestContext) {
    let db = app.state::<Store>();
    let mut harness = None;
    let (_, window) = cx.add_window_view(|_, cx| {
        let store = cx.new(SettingsStore::new);
        let form = cx.new(|cx| Form::new(section, &store, cx));
        harness = Some(Harness {
            db,
            form: form.clone(),
            store,
        });
        make(form, cx)
    });
    (harness.expect("the view was built"), window)
}

/// Clicks the element drawn with `debug_selector` `name`.
pub fn click(cx: &mut VisualTestContext, name: &'static str) {
    let bounds = cx
        .debug_bounds(name)
        .unwrap_or_else(|| panic!("nothing is drawn as {name}"));
    cx.simulate_click(bounds.center(), Modifiers::none());
    cx.run_until_parked();
}

pub fn drawn(cx: &mut VisualTestContext, name: &'static str) -> bool {
    cx.debug_bounds(name).is_some()
}

/// The fixed `debug_selector` names written in the `.rs` files of `dir` (under this crate's
/// `src/screens`): `debug_selector(|| "name"`, `Button::new("name"` and `button("name"`.
pub fn selectors_in(dir: &str) -> Vec<&'static str> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src/screens")
        .join(dir);
    let mut names = Vec::new();
    for entry in std::fs::read_dir(root).expect("the screen's folder") {
        let path = entry.expect("an entry").path();
        if path.extension().is_none_or(|ext| ext != "rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("a source file");
        // Tests only name what they draw; skip the test modules' own selectors.
        let text = text.split("#[cfg(test)]").next().unwrap_or_default();
        for marker in [
            "debug_selector(|| \"",
            "Button::new(\"",
            "button(\"",
            "button(\n",
        ] {
            for part in text.split(marker).skip(1) {
                let part = part.trim_start();
                let part = part.strip_prefix('"').unwrap_or(part);
                if let Some(name) = part.split('"').next()
                    && !name.is_empty()
                    && name.len() < 40
                    && name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                {
                    names.push(&*Box::leak(name.to_owned().into_boxed_str()));
                }
            }
        }
    }
    names.sort_unstable();
    names.dedup();
    names
}

/// The names among `names` that are drawn but run past the right edge of a window `width` wide,
/// or are drawn with no width.
pub fn past_the_edge(
    cx: &mut VisualTestContext,
    names: &[&'static str],
    width: f32,
) -> Vec<String> {
    names
        .iter()
        .filter_map(|name| {
            let bounds = cx.debug_bounds(name)?;
            let out = bounds.right() > gpui::px(width + 1.) || bounds.size.width <= gpui::px(0.);
            out.then(|| format!("{name} {:?}", bounds))
        })
        .collect()
}
