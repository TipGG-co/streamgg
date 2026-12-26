//! "Get ready" in the Studio's side panel: one card for each thing a stream needs, with whether
//! it is there and the button that adds or fixes it. Every card reads real state. While the panel
//! is folded and something is missing, a "Setup 2/6" tab at the canvas' edge opens it again.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, Entity, Global, InteractiveElement, IntoElement, ParentElement, SharedString,
    Styled, Window, div, px,
};
use gpui_component::button::Button;
use gpui_component::{Disableable as _, Icon, h_flex, v_flex};
use streamgg_engine::{OutputState, Source, SourceKind, TipggWidget};

use super::aside::Aside;
use super::dock::icon_button;
use super::layout;
use crate::app::{Route, navigate};
use crate::components::icon;
use crate::components::platform_rows::PlatformsMirror;
use crate::components::settings_mirror::SettingsMirror;
use crate::components::tipgg::{SessionState, TipggSession, run_async};
use crate::i18n::{t, t_args};
use crate::screens::go_live::{Problem, problem};
use crate::screens::scenes::{self, StudioRequest};
use crate::screens::settings;
use crate::services::platforms::{Platform, PlatformStatus, StreamSetup};
use crate::services::tipgg_realtime::ConnectionState;
use crate::services::upload_test;
use crate::state::EngineState;
use crate::theme::{CONTROL_HEIGHT, Palette};

/// The upload speed, measured only when the user asks: the test sends megabytes to Cloudflare.
/// Kept until the app closes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Upload {
    #[default]
    Untested,
    Testing,
    /// In kbit/s; `None` when the test could not be reached.
    Tested(Option<u32>),
}

impl Global for Upload {}

fn test_upload(cx: &mut App) {
    cx.set_global(Upload::Testing);
    cx.refresh_windows();
    if cfg!(test) {
        return;
    }
    let answer = run_async(upload_test::measure());
    cx.spawn(async move |cx| {
        let kbps = answer.await.ok().flatten();
        cx.update(|cx| {
            cx.set_global(Upload::Tested(kbps));
            cx.refresh_windows();
        });
    })
    .detach();
}

/// What a card's button does.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Action {
    TestUpload,
    /// The Add source dialog, with this kind selected.
    Add(SourceKind),
    Open(Route),
}

struct Card {
    key: &'static str,
    icon: &'static str,
    title: SharedString,
    text: SharedString,
    /// `None`: nothing is wrong, but it is not done either (not tested, an optional account).
    ok: Option<bool>,
    action: Option<(SharedString, Action)>,
}

fn platform_name(platform: Platform, cx: &App) -> SharedString {
    let key = match platform {
        Platform::Youtube => "youtube",
        Platform::Twitch => "twitch",
        Platform::Tiktok => "tiktok",
    };
    t(cx, &format!("common.platforms.names.{key}"))
}

fn upload(outputs: usize, cx: &mut App) -> Card {
    let sh = |cx: &App, key: &str| t(cx, &format!("studio.aside.setup.{key}"));
    let measured = cx.try_global::<Upload>().copied().unwrap_or_default();
    let settings = SettingsMirror::global(cx).read(cx).settings.clone();
    // As auto-setup does it: the streams together stay under 70% of the upload.
    let bitrate = settings.unwrap_or_default().output.video_bitrate_kbps;
    let needed = f64::from(bitrate) * outputs.max(1) as f64 / 0.7;
    let (ok, text) = match measured {
        Upload::Untested => (None, sh(cx, "untested")),
        Upload::Testing => (None, sh(cx, "testing")),
        Upload::Tested(None) => (None, sh(cx, "unreachable")),
        Upload::Tested(Some(kbps)) => {
            let good = f64::from(kbps) >= needed;
            let mbps = f64::from(kbps / 100) / 10.;
            let key = if good { "good" } else { "slow" };
            let key = format!("studio.aside.setup.{key}");
            (Some(good), t_args(cx, &key, &[("mbps", &mbps)]))
        }
    };
    let label = match measured {
        Upload::Tested(_) => t(cx, "firstRun.autoSetup.again"),
        _ => sh(cx, "test"),
    };
    Card {
        key: "upload",
        icon: "network",
        title: t(cx, "firstRun.autoSetup.checks.upload"),
        text,
        ok,
        action: Some((label, Action::TestUpload)),
    }
}

/// A card for a kind of source: done with the first of `found` that works here.
fn source_card(
    (key, icon, title): (&'static str, &'static str, SharedString),
    found: &[Source],
    missing: &str,
    add: SourceKind,
    cx: &App,
) -> Card {
    let broken = &EngineState::global(cx).scenes.read(cx).unavailable_sources;
    let muted = |source: &Source| source.audio.is_some_and(|audio| audio.muted);
    let works = |source: &&Source| !broken.contains(&source.id);
    let heard = |source: &&Source| add != SourceKind::AudioInput || !muted(source);
    let say = |key: &str, name: &str| {
        t_args(
            cx,
            &format!("studio.aside.setup.{key}"),
            &[("name", &name.to_owned())],
        )
    };
    let working: Vec<&Source> = found.iter().filter(works).collect();
    let (ok, text) = match (working.iter().copied().find(|each| heard(each)), found) {
        (Some(source), _) => (true, source.name.clone().into()),
        (None, []) => (false, t(cx, &format!("studio.aside.setup.{missing}"))),
        (None, [first, ..]) => match working.first() {
            Some(quiet) => (false, say("muted", &quiet.name)),
            None => (false, say("notRunning", &first.name)),
        },
    };
    let action = found
        .is_empty()
        .then(|| (t(cx, "scenes.addSource.title"), Action::Add(add)));
    Card {
        key,
        icon,
        title,
        text,
        ok: Some(ok),
        action,
    }
}

/// Where the stream goes, with what is wrong with a linked platform. `None` while unknown.
fn destination(cx: &mut App) -> Option<(Card, Option<Problem>)> {
    let destinations = SettingsMirror::global(cx).read(cx).destinations.clone()?;
    let accounts = PlatformsMirror::global(cx).read(cx).accounts.clone();
    let failure = problem(&destinations);
    let all_off = !destinations.is_empty() && destinations.iter().all(|each| !each.enabled);
    let accounts = accounts.unwrap_or_default();
    let linked = accounts.iter().filter_map(|account| match &account.status {
        PlatformStatus::Linked { stream, .. } => Some((account.platform, stream)),
        _ => None,
    });
    let refused = linked
        .clone()
        .find(|(_, stream)| matches!(stream, StreamSetup::Failed { .. }));
    let names: Vec<_> = linked
        .map(|(platform, _)| platform_name(platform, cx))
        .collect();
    let text = match (failure, refused) {
        (Some(Problem::NoDestination), _) if all_off => t(cx, "goLive.setup.failure.allOffTitle"),
        (Some(Problem::NoDestination), _) => t(cx, "studio.aside.noDestination"),
        (Some(Problem::NoKey), _) => t(cx, "studio.aside.noKey"),
        (None, Some((platform, _))) => t_args(
            cx,
            "studio.aside.platformSignInFailed",
            &[("name", &platform_name(platform, cx))],
        ),
        (None, None) if names.is_empty() => t(cx, "studio.aside.destinationsReady"),
        (None, None) => t_args(
            cx,
            "studio.aside.platformsSignedIn",
            &[("names", &names.join(", ")), ("count", &names.len())],
        ),
    };
    let ok = failure.is_none() && refused.is_none();
    let card = Card {
        key: "destination",
        icon: "broadcast",
        title: t(cx, "studio.aside.setup.destination"),
        text,
        ok: Some(ok),
        action: Some((
            t(cx, "studio.aside.fix"),
            Action::Open(Route::Settings(settings::Page::Stream)),
        )),
    };
    Some((card, failure))
}

/// The account is optional, so signed out is not a fault. Signed in, the Tip Alert should be in a
/// scene and TipGG within reach.
fn tipgg(alert_in_scenes: bool, cx: &mut App) -> Card {
    let session = TipggSession::global(cx).read(cx);
    let signed_in = session.state() == SessionState::SignedIn;
    let offline = session.connection == ConnectionState::Offline || session.offline();
    let account = Action::Open(Route::Settings(settings::Page::Tipgg));
    let (ok, text, label, action) = if !signed_in {
        (None, "tipggSignedOut", "studio.aside.signIn", account)
    } else if offline {
        (Some(false), "tipggOffline", "studio.aside.fix", account)
    } else if !alert_in_scenes {
        let add = Action::Open(Route::Scenes(scenes::Page::AddSource));
        (Some(false), "alertMissing", "scenes.addSource.title", add)
    } else {
        (Some(true), "alertInScenes", "studio.aside.fix", account)
    };
    Card {
        key: "tipgg",
        icon: "tip",
        // The brand's name, not UI copy.
        title: "TipGG".into(),
        text: t(cx, &format!("studio.aside.{text}")),
        ok,
        action: Some((t(cx, label), action)),
    }
}

/// The cards, and what stops a stream from starting (`None` while the destinations are unknown).
fn cards(cx: &mut App) -> (Vec<Card>, Option<Option<Problem>>) {
    let mirror = EngineState::global(cx).scenes.read(cx);
    let in_a_scene = |source: &&Source| {
        let mut items = mirror.scenes.iter().flat_map(|scene| &scene.items);
        items.any(|item| item.source == source.id)
    };
    let of = |kinds: &[SourceKind]| -> Vec<Source> {
        let sources = mirror.sources.iter().filter(|s| kinds.contains(&s.kind));
        sources.filter(in_a_scene).cloned().collect()
    };
    let cameras = of(&[SourceKind::Camera]);
    let screens = of(&[
        SourceKind::Display,
        SourceKind::Game,
        SourceKind::Window,
        SourceKind::CaptureCard,
    ]);
    // A microphone in no scene is heard in all of them.
    let microphones: Vec<Source> = mirror
        .sources
        .iter()
        .filter(|source| source.kind == SourceKind::AudioInput)
        .cloned()
        .collect();
    let alert = mirror
        .sources
        .iter()
        .filter(|source| source.tipgg_widget == Some(TipggWidget::TipAlert))
        .any(|source| in_a_scene(&source));

    let destination = destination(cx);
    let outputs = SettingsMirror::global(cx)
        .read(cx)
        .destinations
        .iter()
        .flatten()
        .flat_map(|each| each.outputs())
        .filter(|(_, key)| key.is_some())
        .count();
    let failure = destination.as_ref().map(|(_, failure)| *failure);
    let sh = |key: &str| t(cx, &format!("studio.aside.setup.{key}"));
    let microphone = ("microphone", "mic", sh("microphone"));
    let camera = ("camera", "camera", t(cx, "scenes.addSource.kinds.camera"));
    let screen = ("screen", "monitor", sh("screen"));
    let sources = [
        source_card(
            microphone,
            &microphones,
            "noMicrophone",
            SourceKind::AudioInput,
            cx,
        ),
        source_card(camera, &cameras, "noCamera", SourceKind::Camera, cx),
        source_card(screen, &screens, "noScreen", SourceKind::Display, cx),
    ];
    let mut cards = vec![upload(outputs, cx)];
    cards.extend(sources);
    cards.extend(destination.map(|(card, _)| card));
    cards.push(tipgg(alert, cx));
    (cards, failure)
}

/// Nothing is missing and the destinations are known: "Get ready" is then left out.
pub fn ready(cx: &mut App) -> bool {
    let (cards, failure) = cards(cx);
    failure.is_some() && cards.iter().all(|card| card.ok != Some(false))
}

fn progress(cards: &[Card], cx: &App) -> SharedString {
    let done = cards.iter().filter(|card| card.ok == Some(true)).count();
    t_args(
        cx,
        "studio.aside.setup.progress",
        &[("done", &done), ("total", &cards.len())],
    )
}

fn run(action: Action, cx: &mut App) {
    match action {
        Action::TestUpload => test_upload(cx),
        Action::Add(kind) => scenes::open_in_studio(StudioRequest::AddKind(kind), cx),
        Action::Open(route) => navigate(route, cx),
    }
}

fn card(card: Card, busy: bool, cx: &App) -> impl IntoElement + use<> {
    let p = *Palette::global(cx);
    let key = card.key;
    let done = card.ok == Some(true);
    h_flex()
        .debug_selector(move || format!("setup-{key}"))
        .items_start()
        .gap(px(12.))
        .p(px(16.))
        .bg(p.surface_raised)
        .child(icon(card.icon, 20.).text_color(p.text_2))
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(card.title),
                )
                // A source's name is untrusted text: a plain string.
                .child(
                    div()
                        .text_size(px(13.))
                        .text_color(p.text_2)
                        .child(card.text),
                )
                .children(card.action.filter(|_| !done).map(|(label, action)| {
                    h_flex().mt(px(12.)).child(
                        Button::new(SharedString::from(format!("setup-do-{key}")))
                            .label(label)
                            .h(px(CONTROL_HEIGHT))
                            .disabled(busy && action == Action::TestUpload)
                            .debug_selector(move || format!("setup-do-{key}"))
                            .on_click(move |_, _, cx| run(action, cx)),
                    )
                })),
        )
        .child(
            div()
                .flex()
                .flex_none()
                .size(px(24.))
                .items_center()
                .justify_center()
                .when(done, |this| {
                    this.bg(p.accent_tint)
                        .debug_selector(move || format!("setup-done-{key}"))
                })
                .child(if done {
                    icon("check", 16.).text_color(p.accent)
                } else {
                    icon("pending", 20.).text_color(p.text_2)
                }),
        )
}

/// The panel: how far the setup is, the button that folds it away, and the cards.
pub fn panel(cx: &mut App) -> impl IntoElement + use<> {
    let p = *Palette::global(cx);
    let (cards, failure) = cards(cx);
    // A test beside a running stream would take the upload it needs.
    let streaming = EngineState::global(cx).outputs.read(cx).outputs.stream != OutputState::Idle;
    let busy = streaming || cx.try_global::<Upload>() == Some(&Upload::Testing);
    let progress = progress(&cards, cx);
    v_flex()
        .p(px(16.))
        .gap(px(12.))
        .child(
            h_flex()
                .justify_between()
                .child(
                    div()
                        .debug_selector(|| "setup-progress".into())
                        .px(px(8.))
                        .py(px(4.))
                        .bg(p.surface_raised)
                        .text_size(px(12.))
                        .child(progress),
                )
                .child(
                    icon_button("setup-close", "close", t(cx, "studio.aside.fold"))
                        .debug_selector(|| "setup-close".into())
                        .on_click(|_, _, cx| {
                            layout::set_aside_folded(true, cx);
                            cx.refresh_windows();
                        }),
                ),
        )
        .child(
            div()
                .text_size(px(20.))
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child(t(cx, "studio.aside.setup.title")),
        )
        .children(failure.map(|failure| {
            div().text_color(p.text_soft).child(t(
                cx,
                match failure {
                    None => "studio.aside.canGoLive",
                    Some(_) => "studio.aside.cannotGoLive",
                },
            ))
        }))
        .child(
            v_flex()
                .mt(px(4.))
                .gap(px(8.))
                .children(cards.into_iter().map(|each| card(each, busy, cx))),
        )
}

/// "Setup 2/6 ›" for the canvas' right edge: only while the side panel is folded with something
/// still missing.
pub fn tab(aside: &Entity<Aside>, window: &Window, cx: &mut App) -> Option<AnyElement> {
    if !layout::aside_folded(window, cx) || ready(cx) {
        return None;
    }
    let (cards, _) = cards(cx);
    let aside = aside.clone();
    Some(
        Button::new("setup-tab")
            .label(progress(&cards, cx))
            .child(Icon::empty().path("icons/chevron-right.svg"))
            .h(px(CONTROL_HEIGHT))
            .flex_none()
            .debug_selector(|| "setup-tab".into())
            .on_click(move |_, _, cx| {
                aside.update(cx, |aside, _| aside.show_setup());
                layout::set_aside_folded(false, cx);
                cx.refresh_windows();
            })
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;

    use crate::components::testing::start;

    #[gpui::test]
    fn a_missing_tip_alert_is_no_failure_while_signed_out_of_tipgg(cx: &mut TestAppContext) {
        let dir = start(cx, "setup-alert-signed-out");
        let ok = cx.update(|cx| super::tipgg(false, cx).ok);
        assert_eq!(ok, None, "information, not a failing check");
        let _ = std::fs::remove_dir_all(dir);
    }
}
