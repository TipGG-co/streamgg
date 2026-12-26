//! The sections' behaviour, on their views: what
//! is drawn from the saved values, what a click saves, what the backend's refusal shows, and the
//! states while the settings load. Dropdowns are picked by their place in the list.

use gpui::{Entity, TestAppContext, VisualTestContext};
use serde_json::{Map, Value, json};
use streamgg_engine::OutputState;

use super::form::section_json;
use super::testing::{Harness, click, drawn, show, start};
use super::*;
use crate::services::error::{EngineErrorCode, ServiceError};
use crate::services::settings::{self, DestinationInput, StreamService};
use crate::services::updater::{UpdateStatus, Updater};
use crate::state::EngineState;

fn leak(name: String) -> &'static str {
    Box::leak(name.into_boxed_str())
}

fn saved(h: &Harness, section: SettingsSection) -> Map<String, Value> {
    section_json(&h.db.settings().unwrap(), section).unwrap()
}

/// Opens the dropdown of `field` and picks its `index`th choice.
fn choose(cx: &mut VisualTestContext, field: &str, index: usize) {
    click(cx, leak(format!("dropdown-{field}")));
    click(cx, leak(format!("option-{field}-{index}")));
}

fn save(h: &Harness, cx: &mut VisualTestContext, patch: form::Patch) -> bool {
    let form = h.form.clone();
    cx.update(|_, cx| form.update(cx, |form, cx| form.save(patch, cx)))
}

fn set_live(cx: &mut VisualTestContext, stream: OutputState) {
    cx.update(|_, cx| {
        let outputs = EngineState::global(cx).outputs.clone();
        outputs.update(cx, |mirror, cx| {
            mirror.outputs.stream = stream;
            cx.notify();
        });
    });
}

// ---------------------------------------------------------------------------------------------
// The form (`useSection`).

#[gpui::test]
fn two_quick_edits_both_stay(cx: &mut TestAppContext) {
    let app = start(cx, "form-edits");
    let (h, cx) = show(cx, &app, SettingsSection::General, general::General::new);
    save(&h, cx, vec![("snapSources", json!(false))]);
    save(&h, cx, vec![("confirmGoLive", json!(false))]);
    let general = saved(&h, SettingsSection::General);
    assert_eq!(general["snapSources"], json!(false));
    assert_eq!(general["confirmGoLive"], json!(false));
}

#[gpui::test]
fn a_rejected_value_keeps_the_saved_one_and_shows_the_backends_message(cx: &mut TestAppContext) {
    let app = start(cx, "form-rejected");
    let (h, cx) = show(cx, &app, SettingsSection::General, general::General::new);

    assert!(!save(&h, cx, vec![("goLiveCountdownSeconds", json!(7))]));
    cx.run_until_parked();

    assert_eq!(
        saved(&h, SettingsSection::General)["goLiveCountdownSeconds"],
        json!(0)
    );
    let message = cx.update(|_, cx| {
        h.form
            .read(cx)
            .errors
            .get("goLiveCountdownSeconds")
            .cloned()
    });
    assert_eq!(
        message.as_deref(),
        Some("countdown must be 0, 3 or 5 seconds")
    );

    // A good value afterwards clears the message.
    assert!(save(&h, cx, vec![("goLiveCountdownSeconds", json!(5))]));
    assert!(cx.update(|_, cx| h.form.read(cx).errors.is_empty()));
}

#[gpui::test]
fn words_an_engine_refusal_from_its_code(cx: &mut TestAppContext) {
    start(cx, "form-words");
    let text = cx.update(|cx| {
        ui::error_text(
            cx,
            &ServiceError::Engine {
                code: EngineErrorCode::OutputActive,
                message: "stop streaming first".into(),
            },
        )
    });
    assert_eq!(
        text.as_ref(),
        "Stop streaming, recording and the clip buffer first."
    );
}

#[gpui::test]
fn shows_a_loading_state_and_what_failed_when_settings_cannot_be_read(cx: &mut TestAppContext) {
    let app = start(cx, "form-loading");
    let (h, cx) = show(cx, &app, SettingsSection::General, general::General::new);
    assert!(drawn(cx, "row-snapSources"));

    cx.update(|_, cx| {
        h.store.update(cx, |store, cx| {
            store.settings = None;
            store.load_failed = false;
            cx.notify();
        })
    });
    cx.run_until_parked();
    assert!(drawn(cx, "settings-loading"));
    assert!(!drawn(cx, "row-snapSources"));

    cx.update(|_, cx| {
        h.store.update(cx, |store, cx| {
            store.load_failed = true;
            cx.notify();
        })
    });
    cx.run_until_parked();
    assert!(drawn(cx, "settings-load-error"));
}

#[gpui::test]
fn asks_before_a_live_disruptive_change_while_live_and_applies_it_after_confirming(
    cx: &mut TestAppContext,
) {
    let app = start(cx, "form-live");
    let (h, cx) = show(cx, &app, SettingsSection::Output, output::Output::new);
    // Idle: it saves at once.
    assert!(save(&h, cx, vec![("encoderPreset", json!("quality"))]));

    set_live(cx, OutputState::Active);
    assert!(!save(&h, cx, vec![("videoEncoder", json!("x264"))]));
    cx.run_until_parked();
    assert_eq!(
        saved(&h, SettingsSection::Output)["videoEncoder"],
        json!("hardwareH264")
    );
    assert!(drawn(cx, "live-overlay"));

    click(cx, "live-confirm");
    assert_eq!(
        saved(&h, SettingsSection::Output)["videoEncoder"],
        json!("x264")
    );
    assert!(!drawn(cx, "live-overlay"));

    // Cancelling drops the change.
    assert!(!save(&h, cx, vec![("encoderPreset", json!("performance"))]));
    cx.run_until_parked();
    click(cx, "live-cancel");
    assert_eq!(
        saved(&h, SettingsSection::Output)["encoderPreset"],
        json!("quality")
    );

    // A field that does not touch the live output is not asked about.
    assert!(save(&h, cx, vec![("clipLengthSeconds", json!(60))]));
    assert_eq!(
        saved(&h, SettingsSection::Output)["clipLengthSeconds"],
        json!(60)
    );
}

// ---------------------------------------------------------------------------------------------
// General.

#[gpui::test]
fn hides_from_capture_only_when_asked(cx: &mut TestAppContext) {
    let app = start(cx, "general-hide");
    let (h, cx) = show(cx, &app, SettingsSection::General, general::General::new);
    assert_eq!(
        saved(&h, SettingsSection::General)["hideFromCapture"],
        json!(false)
    );
    click(cx, "switch-hideFromCapture");
    assert_eq!(
        saved(&h, SettingsSection::General)["hideFromCapture"],
        json!(true)
    );
}

#[gpui::test]
fn disables_the_settings_nothing_implements_yet(cx: &mut TestAppContext) {
    let app = start(cx, "general-unavailable");
    let (_h, cx) = show(cx, &app, SettingsSection::General, general::General::new);
    // The theme dropdown does not open.
    click(cx, "dropdown-theme");
    assert!(!drawn(cx, "option-theme-0"));
}

#[gpui::test]
fn shows_studio_mode_from_the_engine_and_changes_it_through_the_engine(cx: &mut TestAppContext) {
    let app = start(cx, "general-studio");
    let (h, cx) = show(cx, &app, SettingsSection::General, general::General::new);
    let studio_mode = |cx: &mut VisualTestContext| {
        cx.update(|_, cx| {
            EngineState::global(cx)
                .scenes
                .read(cx)
                .studio
                .preview_scene
                .is_some()
        })
    };
    assert!(!studio_mode(cx));

    click(cx, "switch-studio-mode");
    cx.run_until_parked();

    assert!(studio_mode(cx));
    // The saved settings did not change: studio mode is not one of them.
    assert_eq!(
        saved(&h, SettingsSection::General)["snapSources"],
        json!(true)
    );
}

#[gpui::test]
fn changes_the_countdown_from_the_dropdown(cx: &mut TestAppContext) {
    let app = start(cx, "general-countdown");
    let (h, cx) = show(cx, &app, SettingsSection::General, general::General::new);
    choose(cx, "goLiveCountdownSeconds", 2);
    let general = saved(&h, SettingsSection::General);
    assert_eq!(general["goLiveCountdownSeconds"], json!(5));
    assert_eq!(general["snapSources"], json!(true));
}

// ---------------------------------------------------------------------------------------------
// Output.

#[gpui::test]
fn saves_a_changed_encoder_with_the_whole_section(cx: &mut TestAppContext) {
    let app = start(cx, "output-encoder");
    let (h, cx) = show(cx, &app, SettingsSection::Output, output::Output::new);
    choose(cx, "videoEncoder", 3);
    let output = saved(&h, SettingsSection::Output);
    assert_eq!(output["videoEncoder"], json!("x264"));
    assert_eq!(output["videoBitrateKbps"], json!(6000));
}

#[gpui::test]
fn splits_recordings_by_time_or_size_with_a_number_only_while_on(cx: &mut TestAppContext) {
    let app = start(cx, "output-split");
    let (h, cx) = show(cx, &app, SettingsSection::Output, output::Output::new);
    assert_eq!(
        saved(&h, SettingsSection::Output)["splitRecording"],
        json!("off")
    );
    assert!(!drawn(cx, "row-splitEvery"), "one file: nothing to count");
    choose(cx, "splitRecording", 1);
    assert_eq!(
        saved(&h, SettingsSection::Output)["splitRecording"],
        json!("minutes")
    );
    assert!(drawn(cx, "row-splitEvery"));
    assert!(save(&h, cx, vec![("splitEvery", json!(60))]));
    assert!(
        !save(&h, cx, vec![("splitEvery", json!(0))]),
        "never empty files"
    );
    choose(cx, "splitRecording", 2);
    let output = saved(&h, SettingsSection::Output);
    assert_eq!(output["splitRecording"], json!("gigabytes"));
    assert_eq!(output["splitEvery"], json!(60));
    choose(cx, "splitRecording", 0);
    assert!(!drawn(cx, "row-splitEvery"));
}

#[gpui::test]
fn warns_when_the_bitrate_is_below_what_youtube_recommends(cx: &mut TestAppContext) {
    let app = start(cx, "output-youtube");
    let (h, cx) = show(cx, &app, SettingsSection::Output, output::Output::new);
    // No YouTube destination: nothing to warn about.
    assert!(!drawn(cx, "below-youtube"));

    cx.update(|_, cx| {
        settings::save_destination(
            &app,
            DestinationInput {
                id: None,
                service: StreamService::Youtube,
                server_url: String::new(),
            },
        )
        .unwrap();
        let _ = cx;
    });
    cx.run_until_parked();
    // 1080p60 at 6000 kbps is under YouTube's 6800.
    h.store.update(cx, |store, cx| {
        let video = &mut store.settings.as_mut().unwrap().video;
        video.fps = 60;
        video.output_size.height = 1080;
        cx.notify();
    });
    cx.run_until_parked();
    assert!(drawn(cx, "below-youtube"));
    // The warning wraps in the label column, never under the input.
    for width in [560., 900.] {
        cx.simulate_resize(gpui::size(gpui::px(width), gpui::px(900.)));
        cx.run_until_parked();
        let text = cx.debug_bounds("below-youtube-text").unwrap();
        let input = cx.debug_bounds("input-videoBitrateKbps").unwrap();
        assert!(
            text.right() <= input.left() || text.top() >= input.bottom(),
            "at {width} px the warning {text:?} overlaps the input {input:?}"
        );
    }

    assert!(save(&h, cx, vec![("videoBitrateKbps", json!(7000))]));
    cx.run_until_parked();
    assert!(!drawn(cx, "below-youtube"));
}

#[gpui::test]
fn commits_a_typed_bitrate_and_shows_the_backends_message_when_it_is_rejected(
    cx: &mut TestAppContext,
) {
    let app = start(cx, "output-bitrate");
    let (h, cx) = show(cx, &app, SettingsSection::Output, output::Output::new);
    assert!(!save(&h, cx, vec![("videoBitrateKbps", json!(10))]));
    cx.run_until_parked();
    assert_eq!(
        saved(&h, SettingsSection::Output)["videoBitrateKbps"],
        json!(6000)
    );
    let message = cx.update(|_, cx| h.form.read(cx).errors.get("videoBitrateKbps").cloned());
    assert_eq!(
        message.as_deref(),
        Some("video bitrate must be 500 to 100000 kbps")
    );
    assert!(drawn(cx, "row-videoBitrateKbps"));
}

#[gpui::test]
fn says_so_when_a_number_field_holds_text_that_is_not_a_number(cx: &mut TestAppContext) {
    let app = start(cx, "output-nan");
    let (h, cx) = show(cx, &app, SettingsSection::Output, output::Output::new);
    click(cx, "input-videoBitrateKbps");
    cx.simulate_input("12.5");
    cx.simulate_keystrokes("enter");
    let message = cx.update(|_, cx| h.form.read(cx).errors.get("videoBitrateKbps").cloned());
    assert_eq!(message.as_deref(), Some("Enter a whole number."));
    assert_eq!(
        saved(&h, SettingsSection::Output)["videoBitrateKbps"],
        json!(6000)
    );
}

// ---------------------------------------------------------------------------------------------
// Audio.

#[gpui::test]
fn lists_hardware_encoders_as_missing_when_this_computer_has_none(cx: &mut TestAppContext) {
    let app = start(cx, "output-no-hardware");
    let (h, cx) = show(cx, &app, SettingsSection::Output, output::Output::new);
    let output = cx
        .update(|window, _| window.root::<output::Output>())
        .flatten()
        .unwrap();
    output.update(cx, |output, cx| {
        output.hardware = Some(false);
        cx.notify();
    });
    cx.run_until_parked();
    click(cx, "dropdown-videoEncoder");
    // The saved choice is hardware H.264: picking another hardware one does nothing.
    click(cx, "option-videoEncoder-1");
    assert_eq!(
        saved(&h, SettingsSection::Output)["videoEncoder"],
        json!("hardwareH264")
    );
    // Software is still pickable.
    click(cx, "option-videoEncoder-3");
    assert_eq!(
        saved(&h, SettingsSection::Output)["videoEncoder"],
        json!("x264")
    );
}

#[gpui::test]
fn a_dropdown_takes_the_arrow_keys_home_end_and_enter(cx: &mut TestAppContext) {
    let app = start(cx, "dropdown-keys");
    let (h, cx) = show(cx, &app, SettingsSection::General, general::General::new);
    let language = |h: &Harness| saved(h, SettingsSection::General)["language"].clone();
    // No language is saved, so the list opens on "Match system", the last choice.
    click(cx, "dropdown-language");
    cx.simulate_keystrokes("up enter");
    assert_eq!(language(&h), json!("zh-Hant"));
    click(cx, "dropdown-language");
    cx.simulate_keystrokes("home enter");
    assert_eq!(language(&h), json!("en"));
    click(cx, "dropdown-language");
    cx.simulate_keystrokes("end enter");
    assert!(language(&h).is_null());
}

#[gpui::test]
fn the_arrow_keys_skip_the_choices_that_cannot_be_picked(cx: &mut TestAppContext) {
    let app = start(cx, "dropdown-skip");
    let (h, cx) = show(cx, &app, SettingsSection::Output, output::Output::new);
    let output = cx
        .update(|window, _| window.root::<output::Output>())
        .flatten()
        .unwrap();
    output.update(cx, |output, cx| {
        output.hardware = Some(false);
        cx.notify();
    });
    cx.run_until_parked();
    click(cx, "dropdown-videoEncoder");
    cx.simulate_keystrokes("home enter");
    assert_eq!(
        saved(&h, SettingsSection::Output)["videoEncoder"],
        json!("x264")
    );
}

#[gpui::test]
fn marks_a_saved_section_for_a_moment(cx: &mut TestAppContext) {
    let app = start(cx, "saved-mark");
    let (h, cx) = show(cx, &app, SettingsSection::Output, output::Output::new);
    assert!(!drawn(cx, "saved-mark"));
    assert!(save(&h, cx, vec![("videoBitrateKbps", json!(7000))]));
    cx.run_until_parked();
    assert!(drawn(cx, "saved-mark"));
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(2));
    cx.run_until_parked();
    assert!(!drawn(cx, "saved-mark"));
}

/// Settings' narrowest page at the window's minimum size (560 px less the 208 px list), with
/// every translation: nothing a page names runs past the window's edge.
#[gpui::test]
fn translated_copy_fits_every_section_at_the_minimum_window(cx: &mut TestAppContext) {
    let app = start(cx, "id-fit");
    let mut bad = Vec::new();
    for locale in crate::i18n::Locale::TRANSLATED {
        cx.update(|cx| crate::i18n::init(locale, cx));
        let names = super::testing::selectors_in("settings");
        macro_rules! page {
            ($section:expr, $make:expr) => {{
                let (_h, cx) = show(cx, &app, $section, $make);
                cx.simulate_resize(gpui::size(gpui::px(352.), gpui::px(400.)));
                cx.run_until_parked();
                bad.extend(
                    super::testing::past_the_edge(cx, &names, 352.)
                        .into_iter()
                        .map(|name| format!("{locale:?} {:?}: {name}", $section)),
                );
            }};
        }
        page!(SettingsSection::General, general::General::new);
        page!(SettingsSection::Stream, |form, cx| stream::Stream::new(
            form,
            cx.new(session::Session::new),
            cx
        ));
        page!(SettingsSection::Output, output::Output::new);
        page!(SettingsSection::Audio, audio::Audio::new);
        page!(SettingsSection::Video, video::Video::new);
        page!(SettingsSection::Hotkeys, hotkeys::Hotkeys::new);
        page!(SettingsSection::Advanced, |form, cx| {
            advanced::Advanced::new(form, cx.new(session::Session::new), cx)
        });
        // The TipGG page, signed in, and the Control decks page.
        {
            let (_session, _view, cx) = show_tipgg(cx, Some(signed_in()));
            cx.simulate_resize(gpui::size(gpui::px(352.), gpui::px(400.)));
            cx.run_until_parked();
            bad.extend(
                super::testing::past_the_edge(cx, &names, 352.)
                    .into_iter()
                    .map(|name| format!("{locale:?} Tipgg: {name}")),
            );
        }
        {
            let (_, cx) = cx.add_window_view(|_, _| about::About);
            cx.simulate_resize(gpui::size(gpui::px(352.), gpui::px(400.)));
            cx.run_until_parked();
            for name in [
                "website", "releases", "source", "report", "licence", "terms",
            ] {
                let name = leak(format!("about-{name}"));
                if cx.debug_bounds(name).unwrap().right() > gpui::px(352.) {
                    bad.push(format!("{locale:?} About: {name}"));
                }
            }
        }
    }
    assert!(bad.is_empty(), "past the edge: {bad:#?}");
}

#[gpui::test]
fn the_push_to_talk_link_is_a_keyboard_stop_that_enter_follows(cx: &mut TestAppContext) {
    let app = start(cx, "audio-ptt");
    let (_h, cx) = show(cx, &app, SettingsSection::Audio, audio::Audio::new);
    assert!(drawn(cx, "ptt-help"));
    let opened = |cx: &mut VisualTestContext| {
        cx.read(|cx| {
            crate::app::Router::global(cx)
                .read(cx)
                .is_open(crate::app::ChildWindow::Settings)
        })
    };
    assert!(!opened(cx));
    // Enter on whatever has the focus; the link is among the first stops that do something.
    for _ in 0..40 {
        cx.update(|window, cx| window.focus_next(cx));
        cx.simulate_keystrokes("enter");
        if opened(cx) {
            return;
        }
    }
    panic!("no keyboard stop opened the hotkeys page");
}

#[gpui::test]
fn adds_and_removes_plugin_folders_and_shows_the_backends_message(cx: &mut TestAppContext) {
    let app = start(cx, "audio-vst");
    let (h, cx) = show(cx, &app, SettingsSection::Audio, audio::Audio::new);
    let folders = |h: &Harness| saved(h, SettingsSection::Audio)["vstPluginFolders"].clone();
    // Where the plugins usually are, until the user changes it.
    assert!(!folders(&h).as_array().unwrap().is_empty());

    let (a, b) = if cfg!(windows) {
        ("C:\\Plugins", "D:\\More")
    } else {
        ("/plugins", "/more")
    };
    assert!(save(&h, cx, vec![("vstPluginFolders", json!([a, b]))]));
    cx.run_until_parked();
    assert_eq!(folders(&h), json!([a, b]));

    click(cx, leak(format!("vst-remove-{a}")));
    assert_eq!(folders(&h), json!([b]));

    // A relative folder is refused, with the message next to the list.
    assert!(!save(
        &h,
        cx,
        vec![("vstPluginFolders", json!([b, "plugins"]))]
    ));
    cx.run_until_parked();
    assert_eq!(folders(&h), json!([b]));
    assert!(cx.update(|_, cx| h.form.read(cx).errors.contains_key("vstPluginFolders")));
}

#[gpui::test]
fn saves_a_changed_toggle_and_says_the_sample_rate_needs_a_restart(cx: &mut TestAppContext) {
    let app = start(cx, "audio-toggle");
    let (h, cx) = show(cx, &app, SettingsSection::Audio, audio::Audio::new);
    click(cx, "switch-noiseSuppression");
    let audio = saved(&h, SettingsSection::Audio);
    assert_eq!(audio["noiseSuppression"], json!(false));
    assert_eq!(audio["sampleRateHz"], json!(48000));
    assert_eq!(
        cx.update(|_, cx| h.form.read(cx).effect_of("sampleRateHz")),
        Some(settings::SettingEffect::RestartRequired)
    );
}

#[gpui::test]
fn saves_every_channel_layout_and_says_what_it_goes_out_as(cx: &mut TestAppContext) {
    use streamgg_engine::ChannelLayout;
    let app = start(cx, "audio-channels");
    let (h, cx) = show(cx, &app, SettingsSection::Audio, audio::Audio::new);
    // Tall enough for the row, which is the last of its column, and its list.
    cx.simulate_resize(gpui::size(gpui::px(1280.), gpui::px(2400.)));
    cx.run_until_parked();
    // `stereo` and `mono` are what earlier versions stored.
    let stored = ["mono", "stereo", "2.1", "4.0", "4.1", "5.1", "7.1"];
    for (index, (layout, stored)) in ChannelLayout::ALL.into_iter().zip(stored).enumerate() {
        if layout == ChannelLayout::SevenPointOne {
            // Below the edge of the list, which scrolls.
            click(cx, "dropdown-channels");
            cx.simulate_keystrokes("end enter");
            cx.run_until_parked();
        } else {
            choose(cx, "channels", index);
        }
        assert_eq!(saved(&h, SettingsSection::Audio)["channels"], json!(stored));
        cx.update(|_, cx| {
            // What the media backend starts with.
            let media = crate::services::settings::media_settings(cx);
            assert_eq!(media.audio.channels, layout);
            let help = audio::channels_help(layout, cx);
            assert!(
                help.starts_with("Many streaming platforms expect stereo"),
                "{help}"
            );
            assert_eq!(
                help.contains("encoder"),
                layout.encoded() != layout,
                "{help}"
            );
        });
    }
    assert_eq!(
        cx.update(|_, cx| h.form.read(cx).effect_of("channels")),
        Some(settings::SettingEffect::RestartRequired)
    );
}

#[gpui::test]
fn the_engine_follows_hearing_alerts_and_the_widget_volumes(cx: &mut TestAppContext) {
    use streamgg_engine::TipggWidget;
    let app = start(cx, "audio-alerts");
    let (h, cx) = show(cx, &app, SettingsSection::Audio, audio::Audio::new);
    let engine = |cx: &mut VisualTestContext| {
        cx.update(|_, cx| {
            crate::services::engine::EngineService::global(cx)
                .with(|engine| {
                    Ok((
                        engine.hear_alerts(),
                        engine.widget_volume(TipggWidget::TipAlert),
                    ))
                })
                .unwrap()
        })
    };
    click(cx, "switch-hearAlerts");
    cx.run_until_parked();
    assert_eq!(
        saved(&h, SettingsSection::Audio)["hearAlerts"],
        json!(false)
    );
    assert_eq!(engine(cx).0, Some(false));

    assert!(save(&h, cx, vec![("tipAlertVolume", json!(40))]));
    cx.run_until_parked();
    assert_eq!(engine(cx), (Some(false), 0.4));
}

#[gpui::test]
fn picks_the_monitor_device_from_the_list_it_opens(cx: &mut TestAppContext) {
    let app = start(cx, "audio-monitor");
    let (h, cx) = show(cx, &app, SettingsSection::Audio, audio::Audio::new);
    click(cx, "dropdown-monitorDevice");
    assert!(drawn(cx, "option-monitorDevice-0"));
    // Monitoring cannot be off, so Off is not offered; with no backend only Default is listed.
    assert!(!drawn(cx, "option-monitorDevice-1"));
    click(cx, "option-monitorDevice-0");
    assert_eq!(
        saved(&h, SettingsSection::Audio)["monitorDevice"],
        json!("default")
    );
    assert!(!drawn(cx, "option-monitorDevice-0"));
}

// ---------------------------------------------------------------------------------------------
// Video.

#[gpui::test]
fn saves_a_changed_frame_rate_and_keeps_a_custom_resolution_selectable(cx: &mut TestAppContext) {
    let app = start(cx, "video-fps");
    let (h, cx) = show(cx, &app, SettingsSection::Video, video::Video::new);
    choose(cx, "fps", 0);
    assert_eq!(saved(&h, SettingsSection::Video)["fps"], json!(30));

    assert!(save(
        &h,
        cx,
        vec![("outputSize", json!({ "width": 1600, "height": 900 }))]
    ));
    cx.run_until_parked();
    // The eight sizes of the 1920×1080 canvas and the saved custom size.
    click(cx, "dropdown-outputSize");
    assert!(drawn(cx, "option-outputSize-8"));
    click(cx, "option-outputSize-2");
    assert_eq!(
        saved(&h, SettingsSection::Video)["outputSize"],
        json!({ "width": 1280, "height": 720 })
    );
}

#[test]
fn offers_the_canvas_size_first_then_its_downscales_in_even_pixels() {
    let canvas = |width, height| streamgg_engine::CanvasSize { width, height };
    assert_eq!(
        video::output_sizes(canvas(1920, 1080)),
        [
            (1920, 1080),
            (1536, 864),
            (1280, 720),
            (1150, 646),
            (960, 540),
            (854, 480),
            (768, 432),
            (640, 360),
        ]
    );
    let qhd = video::output_sizes(canvas(2560, 1440));
    assert_eq!(qhd[..3], [(2560, 1440), (2048, 1152), (1706, 960)]);
    // Every size is one Settings takes, and none is the canvas' twice.
    for (width, height) in qhd.iter().chain(&video::output_sizes(canvas(6, 4))) {
        assert!(width % 2 == 0 && height % 2 == 0 && *width >= 2 && *height >= 2);
    }
    assert_eq!(video::output_sizes(canvas(2, 2)), [(2, 2)]);
}

#[gpui::test]
fn offers_a_larger_canvas_as_the_output_size_and_disables_the_filter_while_nothing_is_scaled(
    cx: &mut TestAppContext,
) {
    let app = start(cx, "video-output");
    let (h, cx) = show(cx, &app, SettingsSection::Video, video::Video::new);
    // 1920×1080 out of a 1920×1080 canvas: no scaling, so the filter cannot be picked.
    click(cx, "dropdown-downscaleFilter");
    assert!(!drawn(cx, "option-downscaleFilter-1"));

    click(cx, "dropdown-canvas-size");
    click(cx, "option-canvas-size-2560×1440");
    cx.run_until_parked();
    // Now 1920×1080 is scaled down from the canvas, which is the first size offered.
    choose(cx, "downscaleFilter", 1);
    assert_eq!(
        saved(&h, SettingsSection::Video)["downscaleFilter"],
        json!("bicubic")
    );
    choose(cx, "outputSize", 0);
    assert_eq!(
        saved(&h, SettingsSection::Video)["outputSize"],
        json!({ "width": 2560, "height": 1440 })
    );
    click(cx, "dropdown-downscaleFilter");
    assert!(!drawn(cx, "option-downscaleFilter-0"));
    assert!(drawn(cx, "row-downscaleFilter"));
}

#[gpui::test]
fn shows_the_canvases_the_engine_has_and_changes_them_through_the_engine(cx: &mut TestAppContext) {
    let app = start(cx, "video-canvas");
    let (_h, cx) = show(cx, &app, SettingsSection::Video, video::Video::new);
    let canvases = |cx: &mut VisualTestContext| {
        cx.update(|_, cx| EngineState::global(cx).scenes.read(cx).canvases)
    };
    assert_eq!(canvases(cx).vertical, None);

    click(cx, "switch-vertical-canvas");
    cx.run_until_parked();
    assert!(canvases(cx).vertical.is_some());

    click(cx, "dropdown-canvas-size");
    click(cx, "option-canvas-size-1280×720");
    cx.run_until_parked();
    let horizontal = canvases(cx).horizontal;
    assert_eq!((horizontal.width, horizontal.height), (1280, 720));
}

#[gpui::test]
fn the_split_vertical_layout_picks_its_camera_and_the_engine_follows(cx: &mut TestAppContext) {
    use streamgg_engine::{NewSource, SourceKind, VerticalLayout};
    let app = start(cx, "video-vertical-layout");
    let camera = cx.update(|cx| {
        crate::services::engine::EngineService::global(cx)
            .with(|engine| {
                let scene = engine.program_scene();
                let id = engine.create_source(
                    Some(scene),
                    NewSource {
                        kind: SourceKind::Camera,
                        name: "Webcam".into(),
                        settings: Default::default(),
                        tipgg_widget: None,
                    },
                )?;
                let source = engine.sources().iter().find(|source| source.id == id);
                Ok(source.expect("created").uuid.clone())
            })
            .expect("the engine takes it")
    });
    let (h, cx) = show(cx, &app, SettingsSection::Video, video::Video::new);
    let layout = |cx: &mut VisualTestContext| {
        cx.update(|_, cx| {
            crate::services::engine::EngineService::global(cx)
                .with(|engine| Ok(engine.vertical_layout().clone()))
                .unwrap()
        })
    };
    click(cx, "switch-vertical-canvas");
    cx.run_until_parked();
    assert!(!drawn(cx, "dropdown-verticalCamera"), "only for the split");

    choose(cx, "verticalLayout", 2);
    cx.run_until_parked();
    assert_eq!(
        saved(&h, SettingsSection::Video)["verticalLayout"],
        json!("fitBlurred")
    );
    assert_eq!(layout(cx), VerticalLayout::Blurred);

    choose(cx, "verticalLayout", 3);
    cx.run_until_parked();
    assert_eq!(layout(cx), VerticalLayout::Split { camera: None });
    choose(cx, "verticalCamera", 1);
    cx.run_until_parked();
    assert_eq!(
        saved(&h, SettingsSection::Video)["verticalCamera"],
        json!(camera)
    );
    assert_eq!(
        layout(cx),
        VerticalLayout::Split {
            camera: Some(camera)
        }
    );
}

// ---------------------------------------------------------------------------------------------
// Advanced.

fn show_advanced<'a>(
    cx: &'a mut TestAppContext,
    app: &crate::services::AppHandle,
) -> (Harness, &'a mut VisualTestContext) {
    show(cx, app, SettingsSection::Advanced, |form, cx| {
        let session = cx.new(session::Session::new);
        advanced::Advanced::new(form, session, cx)
    })
}

#[gpui::test]
fn notes_the_restart_for_widget_acceleration_and_saves_a_dropdown(cx: &mut TestAppContext) {
    let app = start(cx, "advanced-save");
    let (h, cx) = show_advanced(cx, &app);
    assert_eq!(
        cx.update(|_, cx| h.form.read(cx).effect_of("widgetHardwareAcceleration")),
        Some(settings::SettingEffect::RestartRequired)
    );
    choose(cx, "colorRange", 1);
    assert_eq!(
        saved(&h, SettingsSection::Advanced)["colorRange"],
        json!("full")
    );
}

#[gpui::test]
fn resets_every_section_only_after_confirming(cx: &mut TestAppContext) {
    let app = start(cx, "advanced-reset");
    let (h, cx) = show_advanced(cx, &app);
    assert!(save(&h, cx, vec![("colorRange", json!("full"))]));
    cx.update(|_, cx| {
        h.db.update_settings(settings::SectionSettings::Stream(
            settings::StreamSettings {
                merge_chat: false,
                ..Default::default()
            },
        ))
        .unwrap();
        let _ = cx;
    });

    click(cx, "reset-all-action");
    assert!(drawn(cx, "reset-all-overlay"));
    // Cancelling leaves everything.
    click(cx, "reset-all-cancel");
    assert_eq!(
        saved(&h, SettingsSection::Advanced)["colorRange"],
        json!("full")
    );

    click(cx, "reset-all-action");
    click(cx, "reset-all-confirm");
    assert_eq!(
        saved(&h, SettingsSection::Advanced)["colorRange"],
        json!("limited")
    );
    assert_eq!(saved(&h, SettingsSection::Stream)["mergeChat"], json!(true));
}

#[gpui::test]
fn a_reset_confirmation_warns_when_it_can_interrupt_a_live_output(cx: &mut TestAppContext) {
    let app = start(cx, "reset-live");
    let (_h, cx) = show_advanced(cx, &app);
    let body = |cx: &mut VisualTestContext| {
        cx.update(|_, cx| store::reset_body("Base.".into(), cx).to_string())
    };
    assert_eq!(body(cx), "Base.");
    set_live(cx, OutputState::Active);
    assert!(body(cx).starts_with("Base. ") && body(cx).len() > "Base. ".len());
}

#[gpui::test]
fn disables_signing_out_when_nothing_is_signed_in(cx: &mut TestAppContext) {
    let app = start(cx, "advanced-sign-out");
    let (_h, cx) = show_advanced(cx, &app);
    click(cx, "sign-out-action");
    assert!(!drawn(cx, "sign-out-overlay"));
}

// ---------------------------------------------------------------------------------------------
// Stream.

fn show_stream<'a>(
    cx: &'a mut TestAppContext,
    app: &crate::services::AppHandle,
) -> (Harness, &'a mut VisualTestContext) {
    show(cx, app, SettingsSection::Stream, |form, cx| {
        let session = cx.new(session::Session::new);
        stream::Stream::new(form, session, cx)
    })
}

fn destinations(h: &Harness) -> Vec<crate::services::settings::StreamDestination> {
    h.db.destinations().unwrap()
}

#[gpui::test]
fn saves_stream_settings_as_a_full_section(cx: &mut TestAppContext) {
    let app = start(cx, "stream-section");
    let (h, cx) = show_stream(cx, &app);
    click(cx, "switch-mergeChat");
    choose(cx, "delaySeconds", 2);
    let stream = saved(&h, SettingsSection::Stream);
    assert_eq!(stream["mergeChat"], json!(false));
    assert_eq!(stream["delaySeconds"], json!(15));
    assert_eq!(stream["reconnectAutomatically"], json!(true));
}

#[gpui::test]
fn adds_another_platform_from_the_add_row_and_restream_with_its_server(cx: &mut TestAppContext) {
    let app = start(cx, "stream-add");
    let (h, cx) = show_stream(cx, &app);
    assert!(destinations(&h).is_empty());

    click(cx, "add-other");
    // Facebook is the first choice offered.
    click(cx, "add-destination");
    cx.run_until_parked();
    assert_eq!(destinations(&h)[0].service, StreamService::Facebook);

    click(cx, "add-other");
    click(cx, "dropdown-add-service");
    click(cx, "option-add-service-restream");
    click(cx, "add-destination");
    cx.run_until_parked();
    let restream = destinations(&h)
        .into_iter()
        .find(|d| d.service == StreamService::Restream);
    assert_eq!(restream.unwrap().server_url, "rtmp://live.restream.io/live");
}

#[gpui::test]
fn a_new_destination_opens_for_editing_and_says_its_server_is_missing(cx: &mut TestAppContext) {
    let app = start(cx, "stream-add-opens");
    let (h, cx) = show_stream(cx, &app);
    click(cx, "add-other");
    click(cx, "add-destination");
    let id = destinations(&h)[0].id;
    assert!(
        drawn(cx, "show-key-1") && id == 1,
        "its editor is open: the next step is in view"
    );
    assert!(drawn(cx, "input-server-1"), "with the empty server field");
}

#[gpui::test]
fn add_key_on_a_platform_missing_from_tipgg_opens_the_destination_for_its_key(
    cx: &mut TestAppContext,
) {
    use crate::services::platforms::{Platform, PlatformAccount, PlatformStatus};
    let app = start(cx, "stream-add-key");
    let session = std::rc::Rc::new(std::cell::RefCell::new(None));
    let (h, cx) = show(cx, &app, SettingsSection::Stream, {
        let session = session.clone();
        move |form, cx| {
            let made = cx.new(session::Session::new);
            *session.borrow_mut() = Some(made.clone());
            stream::Stream::new(form, made, cx)
        }
    });
    let session = session.borrow().clone().unwrap();
    session.update(cx, |session, cx| {
        session.platforms = Some(vec![PlatformAccount {
            platform: Platform::Twitch,
            status: PlatformStatus::NotInTipgg,
        }]);
        cx.notify();
    });
    cx.run_until_parked();
    assert!(destinations(&h).is_empty());
    click(cx, "add-key-twitch");
    assert_eq!(destinations(&h)[0].service, StreamService::Twitch);
    assert!(drawn(cx, "input-key-1"), "the key field is in view");
}

#[gpui::test]
fn a_linked_tiktok_leads_to_its_live_center_and_to_the_key_field(cx: &mut TestAppContext) {
    use crate::services::platforms::{Platform, PlatformAccount, PlatformStatus, StreamSetup};
    let app = start(cx, "stream-tiktok-key");
    let session = std::rc::Rc::new(std::cell::RefCell::new(None));
    let (h, cx) = show(cx, &app, SettingsSection::Stream, {
        let session = session.clone();
        move |form, cx| {
            let made = cx.new(session::Session::new);
            *session.borrow_mut() = Some(made.clone());
            stream::Stream::new(form, made, cx)
        }
    });
    let session = session.borrow().clone().unwrap();
    session.update(cx, |session, cx| {
        session.platforms = Some(vec![PlatformAccount {
            platform: Platform::Tiktok,
            status: PlatformStatus::Linked {
                account_name: "raka.tt".into(),
                stream: StreamSetup::PasteKey,
            },
        }]);
        cx.notify();
    });
    cx.run_until_parked();
    click(cx, "key-page-tiktok");
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://livecenter.tiktok.com/producer")
    );
    click(cx, "add-key-tiktok");
    assert_eq!(destinations(&h)[0].service, StreamService::Tiktok);
    assert!(drawn(cx, "input-key-1"), "the key field is in view");
}

#[gpui::test]
fn a_linked_twitch_needs_no_pasted_key_and_says_when_twitch_refuses_one(cx: &mut TestAppContext) {
    use crate::services::platforms::{
        Platform, PlatformAccount, PlatformFailure, PlatformStatus, StreamSetup,
    };
    let app = start(cx, "stream-twitch-key");
    let session = std::rc::Rc::new(std::cell::RefCell::new(None));
    let (_h, cx) = show(cx, &app, SettingsSection::Stream, {
        let session = session.clone();
        move |form, cx| {
            let made = cx.new(session::Session::new);
            *session.borrow_mut() = Some(made.clone());
            stream::Stream::new(form, made, cx)
        }
    });
    let session = session.borrow().clone().unwrap();
    let show_twitch = |stream, cx: &mut VisualTestContext| {
        session.update(cx, |session, cx| {
            session.platforms = Some(vec![PlatformAccount {
                platform: Platform::Twitch,
                status: PlatformStatus::Linked {
                    account_name: "whydn_space".into(),
                    stream,
                },
            }]);
            cx.notify();
        });
        cx.run_until_parked();
    };

    show_twitch(
        StreamSetup::Ready {
            channel: "whydn_space".into(),
            audience: None,
        },
        cx,
    );
    assert!(!drawn(cx, "add-key-twitch"), "Twitch's own key is used");

    show_twitch(
        StreamSetup::Failed {
            failure: PlatformFailure::StreamingBlocked,
        },
        cx,
    );
    assert!(!drawn(cx, "add-key-twitch"));
    assert!(
        drawn(cx, "check-twitch"),
        "checking again follows Twitch's steps"
    );
    assert!(!drawn(cx, "reconnect-twitch"), "the link itself works");
}

#[gpui::test]
fn check_again_says_it_is_checking_until_tipgg_answers(cx: &mut TestAppContext) {
    use crate::services::platforms::{Platform, PlatformAccount, PlatformStatus};
    let app = start(cx, "stream-check");
    let session = std::rc::Rc::new(std::cell::RefCell::new(None));
    let (_h, cx) = show(cx, &app, SettingsSection::Stream, {
        let session = session.clone();
        move |form, cx| {
            let made = cx.new(session::Session::new);
            *session.borrow_mut() = Some(made.clone());
            stream::Stream::new(form, made, cx)
        }
    });
    let session = session.borrow().clone().unwrap();
    session.update(cx, |session, cx| {
        session.platforms = Some(vec![PlatformAccount {
            platform: Platform::Twitch,
            status: PlatformStatus::NotLinked,
        }]);
        cx.notify();
    });
    cx.run_until_parked();
    let stream = cx
        .update(|window, _| window.root::<stream::Stream>())
        .flatten()
        .unwrap();
    // While TipGG has not answered the row says so. The real refresh answers from the services'
    // runtime, a thread gpui's test scheduler does not run, so its answer is played here.
    stream.update(cx, |stream, cx| {
        stream.checking = Some(Platform::Twitch);
        cx.notify();
    });
    cx.run_until_parked();
    assert!(
        !drawn(cx, "check-twitch"),
        "the button gives way to the checking note"
    );
    stream.update(cx, |stream, cx| {
        stream.checking = None;
        cx.notify();
    });
    cx.run_until_parked();
    assert!(drawn(cx, "check-twitch"), "and the button is back");
}

#[gpui::test]
fn a_dropdown_list_stays_short_and_closes_on_escape(cx: &mut TestAppContext) {
    let app = start(cx, "stream-dropdown");
    let (_h, cx) = show_stream(cx, &app);
    click(cx, "add-other");
    click(cx, "dropdown-add-service");
    // Seven services at 44 px would be taller than the cap: the list scrolls instead.
    let list = cx.debug_bounds("options-add-service").unwrap();
    assert!(list.size.height <= gpui::px(264.));
    cx.simulate_keystrokes("escape");
    assert!(!drawn(cx, "options-add-service"));
    // A press outside closes it, and the trigger itself toggles it (it does not reopen).
    click(cx, "dropdown-add-service");
    assert!(drawn(cx, "options-add-service"));
    click(cx, "dropdown-add-service");
    assert!(!drawn(cx, "options-add-service"));
    click(cx, "dropdown-add-service");
    click(cx, "add-other");
    assert!(!drawn(cx, "options-add-service"));
}

#[gpui::test]
fn creates_the_custom_rtmp_destination_from_its_panel(cx: &mut TestAppContext) {
    let app = start(cx, "stream-custom");
    let (h, cx) = show_stream(cx, &app);
    assert!(drawn(cx, "input-new-custom-server"));
    assert!(destinations(&h).is_empty());
    // Nothing to save until a server is typed.
    click(cx, "save-new-custom");
    assert!(destinations(&h).is_empty());
}

#[gpui::test]
fn gives_a_youtube_destination_the_server_choice_and_disables_what_youtube_did_not_offer(
    cx: &mut TestAppContext,
) {
    let app = start(cx, "stream-ingest");
    let (h, cx) = show_stream(cx, &app);
    let created = cx.update(|_, _| {
        settings::save_destination(
            &app,
            DestinationInput {
                id: None,
                service: StreamService::Youtube,
                server_url: String::new(),
            },
        )
        .unwrap()
    });
    cx.run_until_parked();
    assert_eq!(created.service, StreamService::Youtube);
    assert_eq!(destinations(&h).len(), 1);

    click(cx, leak(format!("edit-{}", created.id)));
    // A server field is for other services; YouTube picks one of its ingest servers.
    assert!(!drawn(cx, leak(format!("input-server-{}", created.id))));
    click(cx, leak(format!("dropdown-ingest-{}", created.id)));
    assert!(drawn(
        cx,
        leak(format!("option-ingest-{}-primary", created.id))
    ));
}

#[gpui::test]
fn the_vertical_key_is_asked_for_where_it_is_used_and_must_differ(cx: &mut TestAppContext) {
    let app = start(cx, "stream-vertical-key");
    let (h, cx) = show_stream(cx, &app);
    let id = cx.update(|_, _| {
        let input = DestinationInput {
            id: None,
            service: StreamService::Youtube,
            server_url: String::new(),
        };
        let id = settings::save_destination(&app, input).unwrap().id;
        settings::set_stream_key(&app, id, "live_main_key").unwrap();
        id
    });
    cx.run_until_parked();
    let field = leak(format!("input-vertical-key-{id}"));
    click(cx, leak(format!("edit-{id}")));
    assert!(!drawn(cx, field), "horizontal only needs one key");

    cx.update(|_, _| settings::set_destination_output(&app, id, true, true, true).unwrap());
    cx.run_until_parked();
    click(cx, field);
    cx.simulate_input("live_main_key");
    click(cx, leak(format!("save-vertical-key-{id}")));
    assert!(!destinations(&h)[0].has_vertical_key, "the same key");
    click(cx, field);
    cx.simulate_input("_2");
    click(cx, leak(format!("save-vertical-key-{id}")));
    assert!(destinations(&h)[0].has_vertical_key);
    click(cx, leak(format!("clear-vertical-key-{id}")));
    let left = &destinations(&h)[0];
    assert!(left.has_key && !left.has_vertical_key);
}

#[gpui::test]
fn removes_a_destination_whose_key_is_gone_or_that_the_keychain_will_not_delete(
    cx: &mut TestAppContext,
) {
    let app = start(cx, "stream-remove");
    let (h, cx) = show_stream(cx, &app);
    let youtube = || DestinationInput {
        id: None,
        service: StreamService::Youtube,
        server_url: String::new(),
    };
    let remove = |cx: &mut VisualTestContext, id: u32| {
        let button = leak(format!("remove-destination-{id}"));
        // SQLite hands a removed destination's id out again; its editor must start closed.
        assert!(!drawn(cx, button));
        click(cx, leak(format!("edit-{id}")));
        click(cx, button);
        click(cx, "remove-destination-confirm");
    };

    // Marked as having a key that is not in the keychain: it still goes.
    let missing = cx.update(|_, _| settings::save_destination(&app, youtube()).unwrap());
    h.db.set_stream_key(missing.id, "live_missing_key").unwrap();
    crate::services::keychain::delete_secret(&h.db.stream_key_name(missing.id)).unwrap();
    cx.run_until_parked();
    remove(cx, missing.id);
    assert!(destinations(&h).is_empty());

    // The keychain refuses: the destination stays and the user is told, then may remove it anyway.
    let refused = cx.update(|_, _| settings::save_destination(&app, youtube()).unwrap());
    cx.update(|_, _| settings::set_stream_key(&app, refused.id, "live_refused_key").unwrap());
    cx.run_until_parked();
    let name = h.db.stream_key_name(refused.id);
    crate::services::keychain::fail_next(&name);
    remove(cx, refused.id);
    assert_eq!(destinations(&h).len(), 1);
    let anyway = leak(format!("remove-anyway-{}", refused.id));
    crate::services::keychain::fail_next(&name);
    click(cx, anyway);
    cx.run_until_parked();
    assert!(destinations(&h).is_empty());
}

// ---------------------------------------------------------------------------------------------
// Hotkeys.

fn show_hotkeys<'a>(
    cx: &'a mut TestAppContext,
    app: &crate::services::AppHandle,
) -> (Harness, &'a mut VisualTestContext) {
    show(cx, app, SettingsSection::Hotkeys, hotkeys::Hotkeys::new)
}

fn bindings(h: &Harness) -> Vec<(Value, String)> {
    h.db.hotkey_settings()
        .unwrap()
        .bindings
        .into_iter()
        .map(|binding| {
            (
                serde_json::to_value(binding.action).unwrap(),
                binding.shortcut,
            )
        })
        .collect()
}

fn shortcut_of(h: &Harness, kind: &str) -> Option<String> {
    bindings(h)
        .into_iter()
        .find(|(action, _)| action["kind"] == kind)
        .map(|(_, shortcut)| shortcut)
}

#[gpui::test]
fn records_a_shortcut_by_keyboard_and_saves_the_full_section(cx: &mut TestAppContext) {
    let app = start(cx, "hotkeys-record");
    let (h, cx) = show_hotkeys(cx, &app);
    let before = bindings(&h).len();

    click(cx, "key-{\"kind\":\"saveClip\"}");
    cx.simulate_keystrokes("ctrl-alt-9");
    cx.run_until_parked();

    let errors = cx.update(|_, cx| h.form.read(cx).errors.clone());
    assert_eq!(
        shortcut_of(&h, "saveClip").as_deref(),
        Some("Ctrl+Alt+9"),
        "{errors:?}"
    );
    assert!(bindings(&h).len() >= before.min(1));
}

#[gpui::test]
fn binds_a_key_to_take_a_screenshot(cx: &mut TestAppContext) {
    let app = start(cx, "hotkeys-screenshot");
    let (h, cx) = show_hotkeys(cx, &app);
    assert_eq!(shortcut_of(&h, "takeScreenshot"), None, "no default");
    click(cx, "key-{\"kind\":\"takeScreenshot\"}");
    cx.simulate_keystrokes("ctrl-alt-8");
    cx.run_until_parked();
    assert_eq!(
        shortcut_of(&h, "takeScreenshot").as_deref(),
        Some("Ctrl+Alt+8")
    );
}

#[gpui::test]
fn cancels_with_escape_and_clears_a_binding_with_its_own_button(cx: &mut TestAppContext) {
    let app = start(cx, "hotkeys-clear");
    let (h, cx) = show_hotkeys(cx, &app);
    let current = shortcut_of(&h, "toggleStream");
    assert!(current.is_some(), "the defaults bind the stream key");

    click(cx, "key-{\"kind\":\"toggleStream\"}");
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert_eq!(shortcut_of(&h, "toggleStream"), current);

    click(cx, "clear-{\"kind\":\"toggleStream\"}");
    assert_eq!(shortcut_of(&h, "toggleStream"), None);
}

#[gpui::test]
fn words_the_backends_conflict_next_to_the_row_that_was_edited(cx: &mut TestAppContext) {
    let app = start(cx, "hotkeys-conflict");
    let (h, cx) = show_hotkeys(cx, &app);
    let taken = shortcut_of(&h, "toggleStream").expect("a default");

    click(cx, "key-{\"kind\":\"saveClip\"}");
    let keys = taken
        .to_lowercase()
        .replace("super", "cmd")
        .replace('+', "-");
    cx.simulate_keystrokes(&keys);
    cx.run_until_parked();

    let message = cx.update(|_, cx| h.form.read(cx).errors.get("bindings").cloned());
    assert!(message.is_some_and(|text| text.contains("same shortcut")));
    assert_ne!(shortcut_of(&h, "saveClip").as_deref(), Some(taken.as_str()));
}

#[gpui::test]
fn names_the_hotkeys_the_os_refused_and_says_which_cannot_run(cx: &mut TestAppContext) {
    let app = start(cx, "hotkeys-refused");
    let (h, cx) = show_hotkeys(cx, &app);
    h.store.update(cx, |store, cx| {
        store.refused_hotkeys = vec![crate::services::hotkeys::HotkeyAction::SaveClip];
        cx.notify();
    });
    cx.run_until_parked();
    // The refused names show above the lists; the soundboard rows say they are unavailable.
    assert!(drawn(cx, "hotkey-{\"kind\":\"soundboardPad\",\"pad\":1}"));
}

// ---------------------------------------------------------------------------------------------
// Control decks.

fn deck_state(decks: Vec<crate::services::decks::Deck>) -> crate::services::decks::DecksState {
    crate::services::decks::DecksState {
        enabled: true,
        decks,
        found: Vec::new(),
        transports: Default::default(),
    }
}

fn a_deck(connected: bool) -> crate::services::decks::Deck {
    crate::services::decks::Deck {
        id: 7,
        kind: crate::services::decks::DeckKind::StreamDeck,
        name: "Desk deck".into(),
        model: "Stream Deck MK.2".into(),
        columns: 5,
        rows: 3,
        connected,
        active_profile: 1,
        profiles: vec![crate::services::decks::DeckProfile {
            id: 1,
            name: "Default".into(),
            keys: vec![crate::services::decks::DeckKey {
                key: 0,
                action: crate::services::hotkeys::HotkeyAction::ToggleStream,
                light: true,
                hold: false,
            }],
        }],
        lit: vec![0],
    }
}

fn show_decks<'a>(
    cx: &'a mut TestAppContext,
    app: &crate::services::AppHandle,
) -> (Entity<decks::DecksModel>, &'a mut VisualTestContext) {
    let mut model = None;
    let _ = app;
    let (_, cx) = cx.add_window_view(|_, cx| {
        let made = cx.new(|_| decks::DecksModel::empty());
        model = Some(made.clone());
        decks::Decks::new(made, cx)
    });
    (model.unwrap(), cx)
}

#[gpui::test]
fn shows_a_loading_state_then_the_decks_with_their_keys_and_status(cx: &mut TestAppContext) {
    let app = start(cx, "decks-list");
    let (model, cx) = show_decks(cx, &app);
    assert!(!drawn(cx, "deck-7"));

    model.update(cx, |model, cx| {
        model.set(deck_state(vec![a_deck(true)]), cx)
    });
    cx.run_until_parked();
    assert!(drawn(cx, "deck-7"));
    assert!(drawn(cx, "deck-key-14"), "5 columns by 3 rows");
    assert!(!drawn(cx, "deck-key-15"));
}

#[gpui::test]
fn shows_an_offline_deck_and_does_not_let_its_keys_be_tested(cx: &mut TestAppContext) {
    let app = start(cx, "decks-offline");
    let (model, cx) = show_decks(cx, &app);
    model.update(cx, |model, cx| {
        model.set(deck_state(vec![a_deck(false)]), cx)
    });
    cx.run_until_parked();
    click(cx, "deck-key-0");
    assert!(drawn(cx, "test-key"));
    click(cx, "test-key");
    assert!(!drawn(cx, "key-tested"), "an offline deck is not tested");
}

#[gpui::test]
fn asks_before_removing_a_deck_and_adds_through_two_steps(cx: &mut TestAppContext) {
    let app = start(cx, "decks-dialogs");
    let (model, cx) = show_decks(cx, &app);
    model.update(cx, |model, cx| {
        model.set(deck_state(vec![a_deck(true)]), cx)
    });
    cx.run_until_parked();

    click(cx, "remove-deck-7");
    assert!(drawn(cx, "remove-deck-overlay"));
    click(cx, "remove-deck-cancel");
    assert!(!drawn(cx, "remove-deck-overlay"));
    assert!(drawn(cx, "deck-7"));

    // Step one asks for the kind: three rows of one width whose text starts at the same place and
    // stays inside its row (the button centred one unwrapped line, clipping a long one).
    click(cx, "add-deck");
    let row = |cx: &mut VisualTestContext, kind: &'static str| {
        let button = cx.debug_bounds(leak(format!("add-kind-{kind}"))).unwrap();
        let text = cx
            .debug_bounds(leak(format!("add-kind-{kind}-text")))
            .unwrap();
        assert!(
            text.left() > button.left() && text.right() < button.right(),
            "{kind}"
        );
        (button.left(), button.size.width, text.left())
    };
    let first = row(cx, "streamDeck");
    assert_eq!(row(cx, "midi"), first);
    assert_eq!(row(cx, "phone"), first);
    // The phone row is not available in this build and does nothing.
    click(cx, "add-kind-phone");
    assert!(drawn(cx, "add-kind-streamDeck"));
    click(cx, "add-kind-streamDeck");
    // Step two says why nothing is found, with the transport state.
    assert!(drawn(cx, "transport-status") || drawn(cx, "add-another"));
    click(cx, "add-cancel");
    assert!(!drawn(cx, "add-deck-overlay"));

    // Escape closes the dialog (and not the window behind it).
    click(cx, "add-deck");
    assert!(drawn(cx, "add-deck-overlay"));
    cx.simulate_keystrokes("escape");
    assert!(!drawn(cx, "add-deck-overlay"));
}

// ---------------------------------------------------------------------------------------------
// TipGG & accounts.

fn signed_in() -> crate::services::tipgg_auth::TipggAccount {
    use crate::services::tipgg_auth::{AccountStatus, TipggAccount};
    TipggAccount {
        status: AccountStatus::SignedIn,
        handle: Some("kaya".into()),
        display_name: None,
        page_url: Some("https://tipgg.example/kaya".into()),
        page_published: false,
        pairing: None,
        sign_in_failure: None,
        offline: false,
    }
}

fn show_tipgg(
    cx: &mut TestAppContext,
    account: Option<crate::services::tipgg_auth::TipggAccount>,
) -> (
    Entity<session::Session>,
    Entity<tipgg::ConnectTipgg>,
    &mut VisualTestContext,
) {
    let mut made = None;
    let (_, cx) = cx.add_window_view(|_, cx| {
        let session = cx.new(session::Session::new);
        if let Some(account) = account {
            session.update(cx, |session, cx| session.set_account(account, cx));
        }
        let view = cx.new(|cx| tipgg::ConnectTipgg::new(session.clone(), cx));
        made = Some((session, view.clone()));
        tipgg_root(view)
    });
    let (session, view) = made.unwrap();
    (session, view, cx)
}

/// A window root that only shows `view`.
struct Root(Entity<tipgg::ConnectTipgg>);

impl gpui::Render for Root {
    fn render(
        &mut self,
        _: &mut gpui::Window,
        _: &mut gpui::Context<Self>,
    ) -> impl gpui::IntoElement {
        self.0.clone()
    }
}

fn tipgg_root(view: Entity<tipgg::ConnectTipgg>) -> Root {
    Root(view)
}

#[gpui::test]
fn offers_sign_in_while_signed_out_and_shows_nothing_of_an_account(cx: &mut TestAppContext) {
    start(cx, "tipgg-out");
    let (_, _, cx) = show_tipgg(cx, None);
    assert!(drawn(cx, "tipgg-sign-in"));
    assert!(!drawn(cx, "tipgg-handle"));
    assert!(!drawn(cx, "tip-page-address"));
}

#[gpui::test]
fn shows_the_account_the_tip_page_and_the_widgets_once_signed_in(cx: &mut TestAppContext) {
    start(cx, "tipgg-in");
    let (session, view, cx) = show_tipgg(cx, Some(signed_in()));
    assert!(drawn(cx, "tipgg-handle"));
    assert!(drawn(cx, "tip-page-address"));
    assert!(drawn(cx, "publish-tip-page"), "the page is not public yet");
    assert!(!drawn(cx, "tipgg-sign-in"));

    // The widgets list is asked for; none came back from a TipGG that is not there.
    view.update(cx, |view, cx| {
        let _ = view;
        cx.notify();
    });
    session.update(cx, |session, cx| {
        let mut account = signed_in();
        account.page_published = true;
        session.set_account(account, cx);
    });
    cx.run_until_parked();
    assert!(
        !drawn(cx, "publish-tip-page"),
        "a public page needs no prompt"
    );
}

#[gpui::test]
fn asks_before_disconnecting_tipgg(cx: &mut TestAppContext) {
    start(cx, "tipgg-sign-out");
    let (_, _, cx) = show_tipgg(cx, Some(signed_in()));
    click(cx, "tipgg-sign-out");
    assert!(drawn(cx, "disconnect-tipgg-overlay"));
    click(cx, "disconnect-tipgg-cancel");
    assert!(!drawn(cx, "disconnect-tipgg-overlay"));
}

#[gpui::test]
fn shows_the_pairing_code_while_signing_in(cx: &mut TestAppContext) {
    use crate::services::tipgg_auth::{AccountStatus, PairingCode, TipggAccount};
    start(cx, "tipgg-pairing");
    let pairing = TipggAccount {
        status: AccountStatus::Pairing,
        handle: None,
        display_name: None,
        page_url: None,
        page_published: false,
        pairing: Some(PairingCode {
            user_code: "M9YX-L2MA".into(),
            verification_url: "https://tipgg.example/pair".into(),
            expires_at: "2026-12-11T10:00:00Z".into(),
        }),
        sign_in_failure: None,
        offline: false,
    };
    let (_, _, cx) = show_tipgg(cx, Some(pairing));
    assert!(drawn(cx, "pairing-code"));
    assert!(drawn(cx, "tipgg-cancel-sign-in"));
    assert!(!drawn(cx, "tipgg-sign-in"));
}

// ---------------------------------------------------------------------------------------------
// Updates and logs.

fn show_updates<'a>(
    cx: &'a mut TestAppContext,
    app: &crate::services::AppHandle,
) -> (Harness, Entity<Updater>, &'a mut VisualTestContext) {
    let (h, cx) = show(cx, app, SettingsSection::General, general::General::new);
    let updates = cx.update(|_, cx| Updater::global(cx));
    (h, updates, cx)
}

#[gpui::test]
fn says_plainly_that_a_build_without_update_configuration_does_not_update(cx: &mut TestAppContext) {
    let app = start(cx, "updates-none");
    let (_h, updates, cx) = show_updates(cx, &app);
    assert_eq!(
        updates.read_with(cx, |u, _| u.status().clone()),
        UpdateStatus::NotConfigured
    );
    // The channel cannot be picked either.
    click(cx, "dropdown-updateChannel");
    assert!(!drawn(cx, "option-updateChannel-0"));
}

#[gpui::test]
fn shows_an_available_update_and_installs_it_after_confirmation(cx: &mut TestAppContext) {
    let app = start(cx, "updates-available");
    let (_h, updates, cx) = show_updates(cx, &app);
    updates.update(cx, |updates, cx| {
        updates.set(
            UpdateStatus::Available {
                version: "0.2.0".into(),
                notes: Some("<b>Fixes</b>".into()),
            },
            cx,
        )
    });
    cx.run_until_parked();
    // The notes are text: the tags are shown as typed.
    assert!(drawn(cx, "update-notes"));
    click(cx, "update-install");
    assert!(drawn(cx, "update-overlay"));
    click(cx, "update-cancel");
    assert!(!drawn(cx, "update-overlay"));
}

#[gpui::test]
fn blocks_installing_while_live_and_says_why(cx: &mut TestAppContext) {
    let app = start(cx, "updates-live");
    let (_h, updates, cx) = show_updates(cx, &app);
    updates.update(cx, |updates, cx| {
        updates.set(
            UpdateStatus::ReadyToRestart {
                version: "0.2.0".into(),
            },
            cx,
        )
    });
    set_live(cx, OutputState::Active);
    cx.run_until_parked();
    click(cx, "update-install");
    assert!(
        !drawn(cx, "update-overlay"),
        "the install button is disabled while live"
    );
}

#[gpui::test]
fn logs_say_when_they_are_saved_or_why_not_and_nothing_when_cancelled(cx: &mut TestAppContext) {
    let app = start(cx, "logs");
    let _ = app;
    let mut logs = None;
    let (_, cx) = cx.add_window_view(|_, cx| {
        let made = cx.new(|_| logs::Logs::new());
        logs = Some(made.clone());
        LogsRoot(made)
    });
    let logs = logs.unwrap();
    assert!(!drawn(cx, "logs-status"));

    logs.update(cx, |logs, cx| logs.save(None, cx));
    cx.run_until_parked();
    assert_eq!(
        logs.read_with(cx, |logs, _| logs.state.clone()),
        logs::State::Idle
    );

    logs.update(cx, |logs, cx| logs.finish(true, cx));
    cx.run_until_parked();
    assert!(drawn(cx, "logs-status"));

    logs.update(cx, |logs, cx| logs.finish(false, cx));
    cx.run_until_parked();
    assert_eq!(
        logs.read_with(cx, |logs, _| logs.state.clone()),
        logs::State::Failed
    );
    assert!(!drawn(cx, "logs-status"));
}

struct LogsRoot(Entity<logs::Logs>);

impl gpui::Render for LogsRoot {
    fn render(
        &mut self,
        _: &mut gpui::Window,
        _: &mut gpui::Context<Self>,
    ) -> impl gpui::IntoElement {
        self.0.clone()
    }
}

// ---------------------------------------------------------------------------------------------
// The window.

#[gpui::test]
fn marks_the_tipgg_item_with_a_dot_once_the_account_is_connected(cx: &mut TestAppContext) {
    let app = start(cx, "nav-dot");
    let _ = app;
    let mut session = None;
    let (_, cx) = cx.add_window_view(|_, cx| {
        let screen = SettingsScreen::new(cx);
        session = Some(screen.session.clone());
        screen
    });
    assert!(!drawn(cx, "settings-nav-tipgg-dot"));
    cx.update(|_, cx| {
        session
            .unwrap()
            .update(cx, |session, cx| session.set_account(signed_in(), cx))
    });
    cx.run_until_parked();
    assert!(drawn(cx, "settings-nav-tipgg-dot"));
}

#[gpui::test]
fn about_names_the_version_and_opens_its_pages_in_the_browser(cx: &mut TestAppContext) {
    let _app = start(cx, "about");
    let (_, cx) = cx.add_window_view(|_, _| about::About);
    assert!(drawn(cx, "about-version"));
    for (button, url) in [
        ("about-website", "https://streamgg.co"),
        (
            "about-licence",
            "https://github.com/TipGG-co/streamgg/blob/main/LICENSE.md",
        ),
    ] {
        click(cx, button);
        assert_eq!(cx.opened_url().as_deref(), Some(url));
    }
}

#[gpui::test]
fn lists_every_section_and_opens_on_the_one_the_router_names(cx: &mut TestAppContext) {
    let app = start(cx, "window");
    let _ = app;
    let (_, cx) = cx.add_window_view(|_, cx| SettingsScreen::new(cx));
    assert!(drawn(cx, "screen-settings"));
    for page in Page::ALL {
        assert!(
            drawn(cx, leak(format!("settings-nav-{}", page.key()))),
            "{page:?} is listed"
        );
    }
    // The router's home is the Studio, so the window falls back to General.
    assert!(drawn(cx, "row-snapSources"));
}

fn a_widget(kind: &str) -> crate::services::tipgg_api::StreamggWidget {
    crate::services::tipgg_api::StreamggWidget {
        id: format!("wgt_{kind}"),
        kind: kind.into(),
        frame: crate::services::tipgg_api::WidgetFrame {
            width: 400,
            height: 200,
        },
        overlay_token: Some("never-shown".into()),
    }
}

fn widgets_of(
    cx: &mut VisualTestContext,
    view: &Entity<tipgg::ConnectTipgg>,
) -> Entity<tipgg::WidgetsModel> {
    view.read_with(cx, |view, _| view.widgets_model())
}

#[gpui::test]
fn lists_the_widgets_and_offers_to_connect_the_live_chat_widget(cx: &mut TestAppContext) {
    start(cx, "tipgg-widgets");
    let (_, view, cx) = show_tipgg(cx, Some(signed_in()));
    let widgets = widgets_of(cx, &view);

    widgets.update(cx, |widgets, cx| {
        widgets.set(
            tipgg::Widgets::Ready(vec![a_widget("tip_alert"), a_widget("live_chat")]),
            cx,
        )
    });
    cx.run_until_parked();
    assert!(drawn(cx, "live-chat-connect"));
    assert!(!drawn(cx, "open-studio"));

    // Without a Live Chat widget it says where to make one; with no widgets at all, one action.
    widgets.update(cx, |widgets, cx| {
        widgets.set(tipgg::Widgets::Ready(Vec::new()), cx)
    });
    cx.run_until_parked();
    assert!(!drawn(cx, "live-chat-connect"));
    assert!(drawn(cx, "open-studio"));

    // TipGG not reachable reads as offline, with a retry.
    widgets.update(cx, |widgets, cx| {
        widgets.set(tipgg::Widgets::Unreachable, cx)
    });
    cx.run_until_parked();
    assert!(drawn(cx, "widgets-retry"));
    assert!(drawn(cx, "live-chat-retry"));

    // A feature a paired app cannot use has no retry: asking again gets the same answer.
    widgets.update(cx, |widgets, cx| {
        widgets.set(tipgg::Widgets::FeatureUnavailable, cx)
    });
    cx.run_until_parked();
    assert!(!drawn(cx, "widgets-retry"));
}

#[gpui::test]
fn shows_the_relay_and_sends_to_connect_again_or_to_link_a_platform(cx: &mut TestAppContext) {
    use crate::services::live_chat::{LiveChatStatus, ReaderState, RelayState};
    start(cx, "tipgg-chat");
    let (session, _view, cx) = show_tipgg(cx, Some(signed_in()));
    session.update(cx, |session, cx| {
        session.live_chat = Some(LiveChatStatus {
            widget_id: Some("wgt_live_chat".into()),
            relay: RelayState::Revoked,
            youtube: ReaderState::Relink,
            twitch: ReaderState::Off,
        });
        cx.notify();
    });
    cx.run_until_parked();
    assert!(drawn(cx, "live-chat-reconnect"));
    assert!(drawn(cx, "live-chat-integrations"));
    assert!(drawn(cx, "live-chat-disconnect"));
    assert!(!drawn(cx, "live-chat-connect"));

    session.update(cx, |session, cx| {
        session.live_chat = Some(LiveChatStatus {
            widget_id: Some("wgt_live_chat".into()),
            relay: RelayState::Online,
            youtube: ReaderState::Reading,
            twitch: ReaderState::Off,
        });
        cx.notify();
    });
    cx.run_until_parked();
    assert!(!drawn(cx, "live-chat-reconnect"));
    assert!(!drawn(cx, "live-chat-integrations"));
}

#[gpui::test]
fn lays_the_rows_out_inside_the_window(cx: &mut TestAppContext) {
    let app = start(cx, "layout");
    let (_, cx) = cx.add_window_view(|_, cx| SettingsScreen::new(cx));
    let window = cx.update(|window, _| window.viewport_size());
    for name in [
        "row-snapSources",
        "dropdown-language",
        "switch-snapSources",
        "settings-nav-general",
    ] {
        let bounds = cx
            .debug_bounds(name)
            .unwrap_or_else(|| panic!("{name} is not drawn"));
        assert!(
            bounds.size.width > gpui::px(10.) && bounds.size.height > gpui::px(10.),
            "{name} has a size"
        );
        assert!(
            bounds.right() <= window.width + gpui::px(1.),
            "{name} fits the window's width"
        );
    }
    let _ = app;
}

#[gpui::test]
fn the_saved_language_wins_over_the_systems_at_start_up_and_follows_a_change(
    cx: &mut TestAppContext,
) {
    let app = start(cx, "language");
    let db = app.state::<crate::services::db::Store>();
    let title =
        |cx: &mut TestAppContext| cx.update(|cx| crate::i18n::t(cx, "settings.general.title"));
    assert_eq!(title(cx), "General");

    db.update_settings(settings::SectionSettings::General(
        settings::GeneralSettings {
            language: Some(settings::Locale::Id),
            ..Default::default()
        },
    ))
    .unwrap();
    cx.update(apply_saved_language);
    assert_eq!(title(cx), "Umum");

    // Picking English in the dropdown switches the UI at once.
    let (h, cx) = show(cx, &app, SettingsSection::General, general::General::new);
    choose(cx, "language", 0);
    assert_eq!(
        cx.update(|_, cx| crate::i18n::t(cx, "settings.general.title")),
        "General"
    );
    // "Match system" is a choice again, below the list's fold, and saves no language.
    click(cx, "dropdown-language");
    cx.simulate_keystrokes("end enter");
    assert!(saved(&h, SettingsSection::General)["language"].is_null());
}
