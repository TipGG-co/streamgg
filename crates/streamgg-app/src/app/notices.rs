//! The strips under the header of the main window: that the session before ended unexpectedly,
//! that signing in to TipGG put the tip alert in the scene, where a screenshot was saved, and that
//! a plugin does not run, so its channel is heard without it.
//! None blocks anything and each can be dismissed. File and scene names are the user's own text:
//! plain strings only.
//!
//! The recording a session that ended unexpectedly left was cut short: it lacks its index (a
//! Matroska file's cues and duration, a fragmented MP4's end). It is repaired in the background
//! at the start, and the strip says how that went. The file is never at risk: see
//! `streamgg_engine::recording`.

use std::path::PathBuf;

use gpui::{
    App, AppContext, Context, Entity, Global, InteractiveElement, IntoElement, ParentElement,
    Render, Styled, Subscription, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::h_flex;
use streamgg_engine::{
    CanvasKind, FilterId, NewSource, PluginFailure, PluginStatus, SourceId, SourceKind, TipggWidget,
};

use crate::components::icon;
use crate::components::tipgg::{SessionState, TipggSession, run_async};
use crate::components::{plugin_problem, unique_name};
use crate::i18n::{t, t_args};
use crate::services::ServiceEvents;
use crate::services::db::Store;
use crate::services::engine::EngineService;
use crate::services::handle::AppHandle;
use crate::services::library::VIDEO_EXTENSIONS;
use crate::services::screenshot::ScreenshotSaved;
use crate::services::session::{UncleanExit, take_unclean_exit};
use crate::state::EngineState;
use crate::theme::{CONTROL_HEIGHT, Palette};

/// What the strips say, until dismissed. Kept in a global so a frame that is built again (the
/// main window after first run) shows what the start-up found.
/// How the repair of the recording from the session before goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Repair {
    Running,
    Done,
    Failed,
}

pub struct Notices {
    unclean_exit: Option<UncleanExit>,
    repair: Option<Repair>,
    tip_alert: Option<(SourceId, String)>,
    /// The last screenshot: its files, or why there are none.
    screenshot: Option<Result<Vec<PathBuf>, String>>,
    /// The failed plugins whose strip was dismissed, until they run again.
    plugins_dismissed: Vec<FilterId>,
    /// The account status last seen: only a sign-in from pairing adds the tip alert.
    tipgg: SessionState,
    _subscriptions: Vec<Subscription>,
}

struct Shared(Entity<Notices>);
impl Global for Shared {}

impl Notices {
    /// The one set of notices. The first call asks the session once whether the one before
    /// ended unexpectedly.
    pub fn global(cx: &mut App) -> Entity<Self> {
        if let Some(shared) = cx.try_global::<Shared>() {
            return shared.0.clone();
        }
        let recordings = AppHandle::try_global(cx)
            .and_then(|app| app.try_state::<Store>())
            .and_then(|store| store.output_settings().ok())
            .map(|output| PathBuf::from(output.recording_folder));
        let unclean_exit = take_unclean_exit(recordings.as_deref(), &VIDEO_EXTENSIONS, cx);
        let tipgg = TipggSession::global(cx);
        let scenes = EngineState::global(cx).scenes.clone();
        let recording = unclean_exit
            .as_ref()
            .and_then(|exit| Some(recordings.as_ref()?.join(exit.recording.as_ref()?)));
        let events = AppHandle::try_global(cx).map(|app| app.events().clone());
        let notices = cx.new(|cx| {
            let mut subscriptions = vec![
                cx.observe(&tipgg, Self::tipgg_changed),
                cx.observe(&scenes, |this: &mut Self, _, cx| this.plugins_changed(cx)),
            ];
            subscriptions.extend(events.map(|events| {
                cx.subscribe(
                    &events,
                    |this, _: Entity<ServiceEvents>, ScreenshotSaved(saved), cx| {
                        this.screenshot = Some(saved.clone());
                        cx.notify();
                    },
                )
            }));
            Self {
                unclean_exit,
                repair: None,
                tip_alert: None,
                screenshot: None,
                plugins_dismissed: Vec::new(),
                tipgg: tipgg.read(cx).state(),
                _subscriptions: subscriptions,
            }
        });
        cx.set_global(Shared(notices.clone()));
        if let Some(recording) = recording {
            notices.update(cx, |notices, cx| notices.repair(recording, cx));
        }
        notices
    }

    /// Repairs the recording at `path` off the UI thread.
    pub fn repair(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.repair = Some(Repair::Running);
        cx.notify();
        let repairing = cx
            .background_executor()
            .spawn(async move { streamgg_engine::recording::repair(&path).map_err(|e| (path, e)) });
        cx.spawn(async move |this, cx| {
            let repaired = repairing.await;
            if let Err((path, error)) = &repaired {
                log::warn!("{} was not repaired: {error}", path.display());
            }
            let _ = this.update(cx, |this, cx| {
                this.repair = Some(match repaired {
                    Ok(()) => Repair::Done,
                    Err(_) => Repair::Failed,
                });
                cx.notify();
            });
        })
        .detach();
    }

    #[cfg(test)]
    pub fn repair_state(&self) -> Option<Repair> {
        self.repair
    }

    #[cfg(test)]
    pub fn set_unclean_exit(&mut self, exit: Option<UncleanExit>, cx: &mut Context<Self>) {
        self.unclean_exit = exit;
        cx.notify();
    }

    fn tipgg_changed(&mut self, tipgg: Entity<TipggSession>, cx: &mut Context<Self>) {
        let now = tipgg.read(cx).state();
        let was = std::mem::replace(&mut self.tipgg, now);
        if was == SessionState::Pairing && now == SessionState::SignedIn {
            self.add_tip_alert(cx);
        }
    }

    /// Puts the account's tip alert in the working scene, sized and centred as Add source places
    /// it, unless the collection already has one or the account has none with an overlay link.
    fn add_tip_alert(&mut self, cx: &mut Context<Self>) {
        let has_alert = EngineState::global(cx)
            .scenes
            .read(cx)
            .sources
            .iter()
            .any(|source| source.tipgg_widget == Some(TipggWidget::TipAlert));
        let Some(app) = AppHandle::try_global(cx).cloned() else {
            return;
        };
        if has_alert {
            return;
        }
        let answer = run_async(async move { crate::services::tipgg_api::list_widgets(&app).await });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(widgets)) = answer.await else {
                return;
            };
            let Some(alert) = widgets
                .into_iter()
                .find(|widget| widget.kind == "tip_alert" && widget.overlay_token.is_some())
            else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                this.tip_alert = place_tip_alert(&alert, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn plugins_changed(&mut self, cx: &mut Context<Self>) {
        let failed = failed_plugins(cx);
        self.plugins_dismissed
            .retain(|id| failed.iter().any(|plugin| plugin.filter == *id));
        cx.notify();
    }

    fn undo_tip_alert(&mut self, cx: &mut Context<Self>) {
        if let Some((source, _)) = self.tip_alert.take() {
            let _ = EngineService::global(cx).with(|engine| engine.remove_source(source));
        }
        cx.notify();
    }
}

/// A plugin that does not run, for its strip.
struct FailedPlugin {
    source: SourceId,
    filter: FilterId,
    source_name: String,
    filter_name: String,
    failure: PluginFailure,
}

fn failed_plugins(cx: &App) -> Vec<FailedPlugin> {
    let sources = &EngineState::global(cx).scenes.read(cx).sources;
    let filters = sources
        .iter()
        .flat_map(|source| source.filters.iter().map(move |filter| (source, filter)));
    filters
        .filter_map(|(source, filter)| match &filter.plugin {
            Some(PluginStatus::Failed(failure)) => Some(FailedPlugin {
                source: source.id,
                filter: filter.id,
                source_name: source.name.clone(),
                filter_name: filter.name.clone(),
                failure: failure.clone(),
            }),
            _ => None,
        })
        .collect()
}

/// Creates the tip alert in the working scene; returns the source and the scene's name.
fn place_tip_alert(
    alert: &crate::services::tipgg_api::StreamggWidget,
    cx: &mut App,
) -> Option<(SourceId, String)> {
    let name = t(cx, "tipgg.connect.widgets.kinds.tipAlert").to_string();
    let engine = EngineService::global(cx).clone();
    engine
        .with(|engine| {
            let snapshot = engine.snapshot();
            let scene = snapshot
                .studio
                .preview_scene
                .unwrap_or(snapshot.studio.program_scene);
            let taken: Vec<String> = snapshot
                .scenes
                .iter()
                .map(|scene| scene.name.clone())
                .chain(snapshot.sources.iter().map(|source| source.name.clone()))
                .collect();
            let canvas = snapshot.canvases.horizontal;
            let frame = Some((alert.frame.width, alert.frame.height));
            let (settings, at) =
                crate::services::tipgg_widgets::placement(&alert.id, frame, canvas);
            let source = engine.create_source(
                Some(scene),
                NewSource {
                    kind: SourceKind::Browser,
                    name: unique_name(&name, taken.iter().map(String::as_str)),
                    settings,
                    tipgg_widget: Some(TipggWidget::TipAlert),
                },
            )?;
            if let Some(at) = at {
                let snapshot = engine.snapshot();
                let item = snapshot
                    .scenes
                    .iter()
                    .find(|each| each.id == scene)
                    .and_then(|scene| scene.items.iter().find(|item| item.source == source));
                if let Some(item) = item.map(|item| item.id) {
                    engine.set_item_transform(scene, item, CanvasKind::Horizontal, at)?;
                }
            }
            let scene_name = snapshot
                .scenes
                .iter()
                .find(|each| each.id == scene)
                .map(|scene| scene.name.clone())
                .unwrap_or_default();
            Ok((source, scene_name))
        })
        .ok()
}

impl Render for Notices {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let strip = |border| {
            h_flex()
                .items_center()
                .gap(px(12.))
                .pl(px(16.))
                .border_b_1()
                .border_color(border)
                .text_size(px(13.))
        };
        let unclean = self.unclean_exit.clone().map(|exit| {
            let mut text = t(cx, "common.uncleanExit.message").to_string();
            if let Some(name) = &exit.recording {
                text += " ";
                text += &t_args(cx, "common.uncleanExit.recording", &[("name", name)]);
                let repair = self.repair.map(|repair| match repair {
                    Repair::Running => "common.uncleanExit.repairing",
                    Repair::Done => "common.uncleanExit.repaired",
                    Repair::Failed => "common.uncleanExit.repairFailed",
                });
                if let Some(key) = repair {
                    text += " ";
                    text += &t(cx, key);
                }
            }
            let folder = exit.log_dir.display().to_string();
            text += " ";
            text += &t_args(cx, "common.uncleanExit.logs", &[("folder", &folder)]);
            strip(p.pending)
                .debug_selector(|| "unclean-exit".into())
                .bg(p.surface)
                .child(div().flex_1().min_w_0().py(px(4.)).child(text))
                .child(
                    Button::new("unclean-exit-dismiss")
                        .ghost()
                        .child(icon("close", 16.))
                        .tooltip(t(cx, "common.uncleanExit.dismiss"))
                        .size(px(CONTROL_HEIGHT))
                        .debug_selector(|| "unclean-exit-dismiss".into())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.unclean_exit = None;
                            cx.notify();
                        })),
                )
        });
        let tip_alert = self.tip_alert.clone().map(|(_, scene)| {
            strip(p.accent_border)
                .debug_selector(|| "tip-alert-added".into())
                .bg(p.accent_tint)
                .child(div().flex_1().min_w_0().child(t_args(
                    cx,
                    "tipgg.autoAdd.added",
                    &[("scene", &scene)],
                )))
                .child(
                    Button::new("tip-alert-undo")
                        .label(t(cx, "tipgg.autoAdd.undo"))
                        .h(px(CONTROL_HEIGHT))
                        .debug_selector(|| "tip-alert-undo".into())
                        .on_click(cx.listener(|this, _, _, cx| this.undo_tip_alert(cx))),
                )
                .child(
                    Button::new("tip-alert-dismiss")
                        .ghost()
                        .child(icon("close", 16.))
                        .tooltip(t(cx, "tipgg.autoAdd.dismiss"))
                        .size(px(CONTROL_HEIGHT))
                        .debug_selector(|| "tip-alert-dismiss".into())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.tip_alert = None;
                            cx.notify();
                        })),
                )
        });
        let screenshot = self.screenshot.clone().map(|saved| {
            let text = match &saved {
                Ok(files) => {
                    let folder = files.first().and_then(|file| file.parent());
                    let folder = folder.map(|folder| folder.display().to_string());
                    let names: Vec<String> = files
                        .iter()
                        .filter_map(|file| Some(file.file_name()?.to_string_lossy().into_owned()))
                        .collect();
                    t_args(
                        cx,
                        "studio.screenshot.saved",
                        &[
                            ("files", &names.join(", ")),
                            ("folder", &folder.unwrap_or_default()),
                        ],
                    )
                }
                Err(reason) => t_args(cx, "studio.screenshot.failed", &[("reason", reason)]),
            };
            strip(if saved.is_ok() { p.border } else { p.pending })
                .debug_selector(|| "screenshot-saved".into())
                .bg(p.surface)
                .child(div().flex_1().min_w_0().py(px(4.)).child(text))
                .child(
                    Button::new("screenshot-dismiss")
                        .ghost()
                        .child(icon("close", 16.))
                        .tooltip(t(cx, "studio.screenshot.dismiss"))
                        .size(px(CONTROL_HEIGHT))
                        .debug_selector(|| "screenshot-dismiss".into())
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.screenshot = None;
                            cx.notify();
                        })),
                )
        });
        // One at a time: the next one follows when this one is dismissed or runs.
        let failed = failed_plugins(cx)
            .into_iter()
            .find(|plugin| !self.plugins_dismissed.contains(&plugin.filter));
        let plugin = failed.map(|plugin| {
            let (source, filter) = (plugin.source, plugin.filter);
            let problem = plugin_problem(cx, &plugin.failure);
            let text = t_args(
                cx,
                "scenes.filters.plugin.bypassed",
                &[
                    ("filter", &plugin.filter_name),
                    ("source", &plugin.source_name),
                    ("problem", &problem),
                ],
            );
            strip(p.pending)
                .debug_selector(|| "plugin-failed".into())
                .bg(p.surface)
                .child(icon("warning", 16.).text_color(p.pending))
                .child(div().flex_1().min_w_0().py(px(4.)).child(text))
                .child(
                    Button::new("plugin-failed-restart")
                        .label(t(cx, "scenes.filters.plugin.restart"))
                        .h(px(CONTROL_HEIGHT))
                        .debug_selector(|| "plugin-failed-restart".into())
                        .on_click(move |_, _, cx| {
                            let engine = EngineService::global(cx).clone();
                            let restarted =
                                engine.with(|engine| engine.restart_plugin(source, filter));
                            if let Err(error) = restarted {
                                log::warn!("the plugin was not started again: {error}");
                            }
                        }),
                )
                .child(
                    Button::new("plugin-failed-dismiss")
                        .ghost()
                        .child(icon("close", 16.))
                        .tooltip(t(cx, "scenes.filters.plugin.dismiss"))
                        .size(px(CONTROL_HEIGHT))
                        .debug_selector(|| "plugin-failed-dismiss".into())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.plugins_dismissed.push(filter);
                            cx.notify();
                        })),
                )
        });
        div()
            .flex_none()
            .children(unclean)
            .children(tip_alert)
            .children(screenshot)
            .children(plugin)
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use streamgg_engine::{Sizing, TipggWidget};

    use super::*;
    use crate::app::Route;
    use crate::components::testing::{start, window};
    use crate::services::tipgg_api::{StreamggWidget, WidgetFrame};

    fn click(cx: &mut VisualTestContext, selector: &'static str) {
        let bounds = cx.debug_bounds(selector).expect(selector);
        cx.simulate_click(bounds.center(), Modifiers::none());
        cx.run_until_parked();
    }

    #[gpui::test]
    fn says_the_session_before_ended_unexpectedly_until_dismissed(cx: &mut TestAppContext) {
        let dir = start(cx, "notices-unclean");
        let (_shell, cx) = window(cx, Route::HOME);
        assert!(
            cx.debug_bounds("unclean-exit").is_none(),
            "nothing after a clean exit"
        );
        cx.update(|_, cx| {
            Notices::global(cx).update(cx, |notices, cx| {
                notices.set_unclean_exit(
                    Some(UncleanExit {
                        log_dir: "/logs".into(),
                        recording: Some("2026-12-11 10-00-00.mkv".into()),
                    }),
                    cx,
                )
            })
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("unclean-exit").is_some());
        let size = cx
            .debug_bounds("unclean-exit-dismiss")
            .expect("dismiss")
            .size;
        assert_eq!(f32::from(size.width), crate::theme::CONTROL_HEIGHT);
        assert_eq!(f32::from(size.height), crate::theme::CONTROL_HEIGHT);
        click(cx, "unclean-exit-dismiss");
        assert!(cx.debug_bounds("unclean-exit").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn the_screenshot_button_waits_for_the_engine_and_the_notice_says_where_it_went(
        cx: &mut TestAppContext,
    ) {
        let dir = start(cx, "notices-screenshot");
        cx.update(|cx| {
            let engine = crate::services::engine::EngineService::global(cx).clone();
            crate::services::AppHandle::global(cx).manage(engine);
        });
        let (_shell, cx) = window(cx, Route::HOME);
        cx.run_until_parked();
        // Without the media backend the button is there but off.
        click(cx, "studio-screenshot");
        assert!(cx.debug_bounds("view-bar-error").is_none());

        // With the backend reported but nothing drawing, the engine's refusal shows in the bar.
        cx.update(|_, cx| {
            let outputs = crate::state::EngineState::global(cx).outputs.clone();
            outputs.update(cx, |mirror, cx| {
                mirror.media_backend = true;
                cx.notify();
            });
        });
        cx.run_until_parked();
        click(cx, "studio-screenshot");
        assert!(cx.debug_bounds("view-bar-error").is_some());

        // A written screenshot is announced until dismissed.
        cx.update(|_, cx| {
            crate::services::AppHandle::global(cx).emit(ScreenshotSaved(Ok(vec![
                "/videos/Screenshot 2026-12-20 09-05-07.png".into(),
            ])))
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("screenshot-saved").is_some());
        click(cx, "screenshot-dismiss");
        assert!(cx.debug_bounds("screenshot-saved").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn repairs_the_recording_of_the_session_before_and_keeps_it_when_it_cannot(
        cx: &mut TestAppContext,
    ) {
        let dir = start(cx, "notices-repair");
        let (_shell, cx) = window(cx, Route::HOME);
        let recording = dir.join("Recording 1.mkv");
        std::fs::write(&recording, b"cut short").unwrap();
        let notices = cx.update(|_, cx| Notices::global(cx));
        notices.update(cx, |notices, cx| {
            notices.set_unclean_exit(
                Some(UncleanExit {
                    log_dir: "/logs".into(),
                    recording: Some("Recording 1.mkv".into()),
                }),
                cx,
            );
            notices.repair(recording.clone(), cx);
            assert_eq!(notices.repair_state(), Some(Repair::Running));
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("unclean-exit").is_some());
        let state = notices.read_with(cx, |notices, _| notices.repair_state());
        assert_eq!(state, Some(Repair::Failed), "not a video");
        assert_eq!(std::fs::read(&recording).unwrap(), b"cut short");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn signing_in_puts_the_tip_alert_in_the_scene_at_its_own_size_and_undo_removes_it(
        cx: &mut TestAppContext,
    ) {
        let dir = start(cx, "notices-tip-alert");
        let (_shell, cx) = window(cx, Route::HOME);
        let alert = StreamggWidget {
            id: "wgt_alert".into(),
            kind: "tip_alert".into(),
            frame: WidgetFrame {
                width: 640,
                height: 360,
            },
            overlay_token: Some("token".into()),
        };
        cx.update(|_, cx| {
            let added = place_tip_alert(&alert, cx).expect("the alert is added");
            Notices::global(cx).update(cx, |notices, cx| {
                notices.tip_alert = Some(added);
                cx.notify();
            });
        });
        cx.run_until_parked();
        let (source, item) = cx.update(|_, cx| {
            let scenes = EngineState::global(cx).scenes.read(cx);
            let source = scenes
                .sources
                .iter()
                .find(|source| source.tipgg_widget == Some(TipggWidget::TipAlert))
                .expect("a tip alert source")
                .id;
            let item = scenes
                .scenes
                .iter()
                .flat_map(|scene| &scene.items)
                .find(|item| item.source == source)
                .expect("in the working scene")
                .horizontal
                .transform;
            (source, item)
        });
        // TipGG's 1280 px stage at the canvas's scale, centred.
        let Sizing::Box { width, height, .. } = item.sizing else {
            panic!("a sized box");
        };
        assert_eq!((width, height), (960., 540.));
        assert_eq!((item.x, item.y), (480., 270.));
        assert!(cx.debug_bounds("tip-alert-added").is_some());

        click(cx, "tip-alert-undo");
        assert!(cx.debug_bounds("tip-alert-added").is_none());
        let gone = cx.update(|_, cx| {
            !EngineState::global(cx)
                .scenes
                .read(cx)
                .sources
                .iter()
                .any(|each| each.id == source)
        });
        assert!(gone, "undo removes the source");
        let _ = std::fs::remove_dir_all(dir);
    }
    #[gpui::test]
    fn a_muted_mic_that_hears_a_voice_is_said_by_the_header_and_the_mixer_until_unmuted(
        cx: &mut TestAppContext,
    ) {
        use crate::services::stats::StudioStats;
        use streamgg_engine::{OutputState, Settings};

        let dir = start(cx, "notices-muted-mic");
        let (_shell, cx) = window(cx, Route::HOME);
        cx.run_until_parked();
        // A media source without a file has a mixer channel and opens no device.
        let source = cx.update(|_, cx| {
            let engine = EngineService::global(cx).clone();
            let scene = EngineState::global(cx).scenes.read(cx).studio.program_scene;
            engine
                .with(|engine| {
                    let source = engine.create_source(
                        Some(scene),
                        NewSource {
                            kind: SourceKind::Media,
                            name: "Mic".into(),
                            settings: Settings::new(),
                            tipgg_widget: None,
                        },
                    )?;
                    engine.set_muted(source, true)?;
                    Ok(source)
                })
                .expect("the source is made and muted")
        });
        let heard = move |cx: &mut VisualTestContext, sources: Vec<SourceId>| {
            cx.update(|_, cx| {
                AppHandle::global(cx).emit(StudioStats {
                    muted_mics: sources,
                    ..StudioStats::default()
                })
            });
            cx.run_until_parked();
        };
        let mark: &'static str = Box::leak(format!("heard-{}", source.0).into_boxed_str());

        // Heard off air: nobody listens yet, so nothing is said.
        heard(cx, vec![source]);
        assert!(cx.debug_bounds("muted-mic-notice").is_none());

        cx.update(|_, cx| {
            EngineState::global(cx)
                .outputs
                .clone()
                .update(cx, |mirror, cx| {
                    mirror.outputs.recording = OutputState::Active;
                    cx.notify();
                })
        });
        heard(cx, vec![source]);
        assert!(
            cx.debug_bounds("muted-mic-notice").is_some(),
            "under the header"
        );
        assert!(cx.debug_bounds(mark).is_some(), "on the mixer channel");

        click(cx, "unmute-mics");
        let muted = cx.update(|_, cx| {
            EngineState::global(cx)
                .scenes
                .read(cx)
                .sources
                .iter()
                .find(|s| s.id == source)
                .and_then(|s| s.audio)
                .map(|audio| audio.muted)
        });
        assert_eq!(muted, Some(false), "unmuted through the engine");
        heard(cx, Vec::new());
        assert!(cx.debug_bounds("muted-mic-notice").is_none());
        assert!(cx.debug_bounds(mark).is_none());
        let _ = std::fs::remove_dir_all(dir);
    }
}
