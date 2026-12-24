//! Settings › General.

use gpui::{
    App, AppContext, Context, Entity, IntoElement, ParentElement, Render, Subscription, Window,
};
use serde_json::{Value, json};
use streamgg_engine::Error as EngineError;

use super::form::Form;
use super::logs::Logs;
use super::page::Page;
use super::rows::{engine_toggle_row, help, plain, select_row, toggle_row};
use super::ui::{Row, button, column, columns, group};
use super::updates::UpdatesRows;
use crate::app::{Route, navigate};
use crate::i18n::{t, t_args};
use crate::platform::login_item;
use crate::screens::{first_run, scenes};
use crate::services::engine::EngineService;
use crate::services::error::ServiceError;
use crate::services::settings::SettingsSection;
use crate::state::EngineState;

pub struct General {
    form: Entity<Form>,
    /// Whether the OS starts StreamGG at login, read as the page opens: the OS entry is the truth,
    /// not a saved copy (`platform::login_item`).
    launch_at_login: bool,
    updates: Entity<UpdatesRows>,
    logs: Entity<Logs>,
    _subscriptions: Vec<Subscription>,
}

impl General {
    pub fn new(form: Entity<Form>, cx: &mut Context<Self>) -> Self {
        debug_assert_eq!(form.read(cx).section, SettingsSection::General);
        let updates = cx.new(|cx| UpdatesRows::new(&form, cx));
        let logs = cx.new(|_| Logs::new());
        let scenes = EngineState::global(cx).scenes.clone();
        let outputs = EngineState::global(cx).outputs.clone();
        Self {
            _subscriptions: vec![
                cx.observe(&form, |_, _, cx| cx.notify()),
                cx.observe(&updates, |_, _, cx| cx.notify()),
                cx.observe(&logs, |_, _, cx| cx.notify()),
                cx.observe(&scenes, |_, _, cx| cx.notify()),
                cx.observe(&outputs, |_, _, cx| cx.notify()),
            ],
            form,
            launch_at_login: login_item::is_enabled(),
            updates,
            logs,
        }
    }
}

/// Runs one engine operation for a switch.
pub fn engine(
    operation: impl FnOnce(&mut streamgg_engine::Engine) -> Result<(), EngineError>,
    cx: &App,
) -> Result<(), ServiceError> {
    EngineService::global(cx)
        .with(operation)
        .map_err(ServiceError::from)
}

impl Render for General {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let form = self.form.clone();
        let target = self.form.clone();
        // Studio mode is engine state: on while the engine has a preview scene.
        let studio_mode = EngineState::global(cx)
            .scenes
            .read(cx)
            .studio
            .preview_scene
            .is_some();
        let overlay = UpdatesRows::overlay(&self.updates, cx);
        let (updates, logs) = (self.updates.clone(), self.logs.clone());
        let launch_at_login = self.launch_at_login;
        let this = cx.entity().downgrade();
        Page::new(t(cx, "settings.general.title")).render(
            &target,
            window,
            cx,
            overlay.into_iter().collect(),
            move |_, cx| {
                let g = |key: &str| t(cx, &format!("settings.general.{key}"));
                let languages = vec![
                    (json!("en"), g("languages.en")),
                    (json!("id"), g("languages.id")),
                    (json!("ms"), g("languages.ms")),
                    (json!("fil"), g("languages.fil")),
                    (json!("vi"), g("languages.vi")),
                    (json!("th"), g("languages.th")),
                    (json!("pt-BR"), g("languages.pt-BR")),
                    (json!("es"), g("languages.es")),
                    (json!("ja"), g("languages.ja")),
                    (json!("ko"), g("languages.ko")),
                    (json!("zh-Hans"), g("languages.zh-Hans")),
                    (json!("zh-Hant"), g("languages.zh-Hant")),
                    (Value::Null, g("languages.system")),
                ];
                let system = g("languages.system");
                let language_label = move |value: &Value| {
                    if value.is_null() {
                        system.clone()
                    } else {
                        plain(value)
                    }
                };
                let themes = vec![
                    (json!("dark"), g("themes.dark")),
                    (json!("light"), g("themes.light")),
                    (json!("system"), g("themes.system")),
                ];
                let countdown = vec![
                    (json!(0), g("countdown.off")),
                    (
                        json!(3),
                        t_args(cx, "settings.general.countdown.seconds", &[("count", &3)]),
                    ),
                    (
                        json!(5),
                        t_args(cx, "settings.general.countdown.seconds", &[("count", &5)]),
                    ),
                ];
                let to_first_run = |_: &mut gpui::Window, cx: &mut App| {
                    navigate(Route::FirstRun(first_run::Page::AutoSetup), cx)
                };
                let to_collections = |_: &mut gpui::Window, cx: &mut App| {
                    navigate(Route::Scenes(scenes::Page::Collections), cx)
                };
                columns()
                    .child(
                        column()
                            .child(
                                group(g("app.title"), false, cx)
                                    .child(select_row(
                                        &form,
                                        "language",
                                        g("language"),
                                        None,
                                        languages,
                                        &language_label,
                                        false,
                                        false,
                                        cx,
                                    ))
                                    .child(select_row(
                                        &form,
                                        "theme",
                                        g("theme"),
                                        None,
                                        themes,
                                        &plain,
                                        false,
                                        true,
                                        cx,
                                    ))
                                    .child(engine_toggle_row(
                                        &form,
                                        "launchAtLogin",
                                        g("launchAtLogin.label"),
                                        help(g("launchAtLogin.help")),
                                        Some(launch_at_login),
                                        move |enabled, cx| {
                                            let result = login_item::set(enabled);
                                            if let Err(error) = &result {
                                                log::warn!(
                                                    "could not change launch at login: {error}"
                                                );
                                            }
                                            this.update(cx, |general, cx| {
                                                general.launch_at_login = login_item::is_enabled();
                                                cx.notify();
                                            })
                                            .ok();
                                            result.map_err(|error| {
                                                ServiceError::internal(error.to_string())
                                            })
                                        },
                                        cx,
                                    ))
                                    .child(toggle_row(
                                        &form,
                                        "keepRunningInTray",
                                        g("tray.label"),
                                        help(g("tray.help")),
                                        false,
                                        cx,
                                    ))
                                    .child(toggle_row(
                                        &form,
                                        "hideFromCapture",
                                        g("hideFromCapture.label"),
                                        help(g("hideFromCapture.help")),
                                        false,
                                        cx,
                                    )),
                            )
                            .child(
                                group(g("editor.title"), false, cx)
                                    .child(toggle_row(
                                        &form,
                                        "snapSources",
                                        g("snap"),
                                        None,
                                        false,
                                        cx,
                                    ))
                                    .child(toggle_row(
                                        &form,
                                        "showSafeAreaGuides",
                                        g("safeArea.label"),
                                        help(g("safeArea.help")),
                                        false,
                                        cx,
                                    ))
                                    .child(engine_toggle_row(
                                        &form,
                                        "studio-mode",
                                        g("studioMode.label"),
                                        help(g("studioMode.help")),
                                        Some(studio_mode),
                                        |enabled, cx| {
                                            engine(
                                                |engine| {
                                                    engine.set_studio_mode(enabled);
                                                    Ok(())
                                                },
                                                cx,
                                            )
                                        },
                                        cx,
                                    )),
                            ),
                    )
                    .child(
                        column()
                            .child(
                                group(g("goingLive.title"), false, cx)
                                    .child(toggle_row(
                                        &form,
                                        "confirmGoLive",
                                        g("confirmGoLive"),
                                        None,
                                        false,
                                        cx,
                                    ))
                                    .child(toggle_row(
                                        &form,
                                        "confirmEndStream",
                                        g("confirmEndStream"),
                                        None,
                                        false,
                                        cx,
                                    ))
                                    .child(toggle_row(
                                        &form,
                                        "recordEveryStream",
                                        g("record.label"),
                                        help(g("record.help")),
                                        false,
                                        cx,
                                    ))
                                    .child(select_row(
                                        &form,
                                        "goLiveCountdownSeconds",
                                        g("countdown.label"),
                                        None,
                                        countdown,
                                        &plain,
                                        false,
                                        false,
                                        cx,
                                    )),
                            )
                            .child(
                                group(g("setup.title"), false, cx)
                                    .child(
                                        Row::new("auto-setup", g("setup.autoSetup.label"))
                                            .help(help(g("setup.autoSetup.help")))
                                            .fit()
                                            .control(button(
                                                "auto-setup-action",
                                                g("setup.autoSetup.action"),
                                                to_first_run,
                                            )),
                                    )
                                    .child(
                                        Row::new("collections", g("setup.collections.label"))
                                            .help(help(g("setup.collections.help")))
                                            .fit()
                                            .control(button(
                                                "collections-action",
                                                g("setup.collections.action"),
                                                to_collections,
                                            )),
                                    )
                                    .child(updates)
                                    .child(logs),
                            ),
                    )
                    .into_any_element()
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;
    use serde_json::json;

    use super::*;
    use crate::screens::settings::testing::{click, drawn, show, start};
    use crate::services::settings::SettingsSection;

    fn general(db: &crate::services::db::Store) -> serde_json::Value {
        serde_json::to_value(db.settings().unwrap().general).unwrap()
    }

    #[gpui::test]
    fn saves_the_whole_section_when_a_switch_changes(cx: &mut TestAppContext) {
        let app = start(cx, "general-switch");
        let (h, cx) = show(cx, &app, SettingsSection::General, General::new);
        assert_eq!(general(&h.db)["snapSources"], json!(true));

        click(cx, "switch-snapSources");

        let saved = general(&h.db);
        assert_eq!(saved["snapSources"], json!(false));
        // Nothing else moved: the change carries the full section.
        assert_eq!(saved["confirmGoLive"], json!(true));
        assert!(drawn(cx, "row-snapSources"));
    }

    #[gpui::test]
    fn keeping_running_in_the_tray_is_a_switch_that_shows_the_tray(cx: &mut TestAppContext) {
        let app = start(cx, "general-tray");
        let (h, cx) = show(cx, &app, SettingsSection::General, General::new);
        cx.update(|_, cx| crate::platform::tray::init(cx));
        assert_eq!(general(&h.db)["keepRunningInTray"], json!(false));
        assert!(!cx.update(|_, cx| crate::platform::tray::is_shown(cx)));

        click(cx, "switch-keepRunningInTray");
        assert_eq!(general(&h.db)["keepRunningInTray"], json!(true));
        assert!(cx.update(|_, cx| crate::platform::tray::is_shown(cx)));

        click(cx, "switch-keepRunningInTray");
        assert!(!cx.update(|_, cx| crate::platform::tray::is_shown(cx)));
    }

    #[gpui::test]
    fn launch_at_login_shows_the_os_entry_and_changes_it(cx: &mut TestAppContext) {
        use crate::platform::login_item;

        // The entry was made outside StreamGG (or by an earlier session): the switch reads it.
        login_item::set(true).unwrap();
        let app = start(cx, "general-login");
        let (h, cx) = show(cx, &app, SettingsSection::General, General::new);

        // A switch asks for the opposite of what it shows: the first click turns it off.
        click(cx, "switch-launchAtLogin");
        assert!(!login_item::is_enabled(), "the entry is gone");
        click(cx, "switch-launchAtLogin");
        assert!(login_item::is_enabled(), "the entry is back");
        // Not a setting: nothing of it is saved.
        assert!(general(&h.db).get("launchAtLogin").is_none());
        login_item::set(false).unwrap();
    }
}
