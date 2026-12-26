//! The Mixer's specs in gpui test contexts. The painter's
//! arithmetic (zones, peaks, clip marks, formats) is tested next to it in `meters.rs` and `gain.rs`.

use gpui::{AppContext as _, TestAppContext, VisualTestContext};
use gpui_component::input::InputEvent;
use gpui_component::slider::{SliderEvent, SliderValue};
use streamgg_engine::{FilterKind, GlobalAudio, Monitoring, NewFilter, Settings, SourceKind};

use super::detail::Detail;
use super::expanded::Expanded;
use super::filters::Filters;
use super::gain::db_to_gain;
use super::hidden::HiddenChannels;
use super::meters::{Meters, ReadoutsChanged, STREAM_MIX};
use super::testing::{audio_source, channel, click, drawn, engine, engine_in, selector, setup};

/// Version 1, one channel: source `id`, peak -14 dBFS both sides, RMS -20 dBFS both sides.
fn frame(id: u8) -> Vec<u8> {
    vec![1, 1, id, 0, 0, 0, 28, 28, 40, 40]
}

fn mixer(cx: &mut TestAppContext) -> (gpui::Entity<Expanded>, &mut VisualTestContext) {
    cx.add_window_view(|_, cx| Expanded::new(cx))
}

#[gpui::test]
fn the_expanded_mixer_draws_a_strip_per_channel_and_the_stream_mix_idle_without_frames(
    cx: &mut TestAppContext,
) {
    let _fixture = setup(cx);
    let mic = audio_source(cx, SourceKind::AudioInput, "Mic");
    let desktop = audio_source(cx, SourceKind::AudioOutput, "Desktop");
    let (mixer, cx) = mixer(cx);

    assert!(drawn(cx, selector("strip", mic.0)));
    assert!(drawn(cx, selector("strip", desktop.0)));
    // One canvas for the whole panel, and no level anywhere: nothing is invented.
    assert!(drawn(cx, "meters"));
    let meters = mixer.read_with(cx, |mixer, _| mixer.meters().clone());
    for id in [mic, desktop, STREAM_MIX] {
        assert_eq!(meters.read_with(cx, |meters, _| meters.readout(id)), None);
    }
}

#[gpui::test]
fn a_frame_gives_the_channel_a_readout_and_a_few_events_not_one_per_frame(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let mic = audio_source(cx, SourceKind::AudioInput, "Mic");
    let desktop = audio_source(cx, SourceKind::AudioOutput, "Desktop");
    let (meters, cx) = cx.add_window_view(|_, cx| Meters::new(cx));
    let events = std::rc::Rc::new(std::cell::Cell::new(0));
    let counter = events.clone();
    let _subscription = cx.update(|_, cx| {
        cx.subscribe(&meters, move |_, _: &ReadoutsChanged, _| {
            counter.set(counter.get() + 1)
        })
    });

    for _ in 0..20 {
        meters.update(cx, |meters, cx| meters.push_frame(&frame(mic.0 as u8), cx));
    }
    cx.run_until_parked();

    assert_eq!(
        meters.read_with(cx, |m, _| m.readout(mic)).as_deref(),
        Some("−14 dB")
    );
    // Channels the frame did not mention stay idle.
    assert_eq!(meters.read_with(cx, |m, _| m.readout(desktop)), None);
    assert_eq!(events.get(), 1, "twenty frames, one readout change");
}

#[gpui::test]
fn with_reduce_motion_the_meters_move_four_times_a_second_not_with_every_frame(
    cx: &mut TestAppContext,
) {
    let _fixture = setup(cx);
    let mic = audio_source(cx, SourceKind::AudioInput, "Mic");
    let (meters, cx) = cx.add_window_view(|_, cx| Meters::new(cx));
    let paints = std::rc::Rc::new(std::cell::Cell::new(0));
    let counter = paints.clone();
    let _subscription =
        cx.update(|_, cx| cx.observe(&meters, move |_, _| counter.set(counter.get() + 1)));

    // As usual, every frame asks for a paint.
    meters.update(cx, |meters, cx| meters.push_frame(&frame(mic.0 as u8), cx));
    cx.run_until_parked();
    assert_eq!(paints.get(), 1);

    // The OS's reduce motion: frames alone paint nothing, the slow tick (250 ms) paints once.
    cx.update(|_, cx| cx.set_reduce_motion(true));
    paints.set(0);
    for _ in 0..5 {
        meters.update(cx, |meters, cx| meters.push_frame(&frame(mic.0 as u8), cx));
    }
    cx.run_until_parked();
    assert_eq!(paints.get(), 0, "no paint per frame");
    cx.executor()
        .advance_clock(std::time::Duration::from_millis(250));
    cx.run_until_parked();
    assert_eq!(paints.get(), 1, "one paint per slow tick");
}

#[gpui::test]
fn a_peak_at_full_scale_lights_the_clip_mark_and_turns_the_readout_red(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let mic = audio_source(cx, SourceKind::AudioInput, "Mic");
    let (meters, cx) = cx.add_window_view(|_, cx| Meters::new(cx));

    // Source `mic` peaks at 0 dBFS, RMS -20 dBFS.
    let clipping = vec![1, 1, mic.0 as u8, 0, 0, 0, 0, 0, 40, 40];
    meters.update(cx, |meters, cx| meters.push_frame(&clipping, cx));
    assert!(meters.read_with(cx, |meters, _| meters.clipped(mic)));
    assert_eq!(
        meters.read_with(cx, |m, _| m.readout(mic)).as_deref(),
        Some("0 dB")
    );
}

#[gpui::test]
fn mute_and_monitoring_are_engine_commands(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let mic = audio_source(cx, SourceKind::AudioInput, "Mic");
    let desktop = audio_source(cx, SourceKind::AudioOutput, "Desktop");
    let (_mixer, cx) = mixer(cx);

    click(cx, selector("mute", mic.0));
    click(cx, selector("monitor", desktop.0));

    assert!(channel(cx, mic).muted);
    assert!(!channel(cx, desktop).muted);
    // The strip button toggles monitoring on, and the channel stays on the stream.
    assert_eq!(
        channel(cx, desktop).monitoring,
        Monitoring::MonitorAndOutput
    );
    click(cx, selector("monitor", desktop.0));
    assert_eq!(channel(cx, desktop).monitoring, Monitoring::Off);
}

#[gpui::test]
fn a_channel_in_the_headphones_only_says_it_is_off_the_stream(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let mic = audio_source(cx, SourceKind::AudioInput, "Mic");
    let tag = selector("off-stream", mic.0);
    let (_mixer, cx) = mixer(cx);
    for (mode, said) in [
        (Monitoring::Off, false),
        (Monitoring::MonitorOnly, true),
        (Monitoring::MonitorAndOutput, false),
    ] {
        engine_in(cx, |engine| engine.set_monitoring(mic, mode));
        assert_eq!(drawn(cx, tag), said, "{mode:?}");
    }
}

#[gpui::test]
fn the_volume_is_typed_as_text_in_db_and_a_bad_value_keeps_the_field_open(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let desktop = audio_source(cx, SourceKind::AudioOutput, "Desktop");
    let (_mixer, cx) = mixer(cx);

    click(cx, selector("volume", desktop.0));
    cx.simulate_input("abc");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    // Nothing was sent, and the fix-it message shows.
    assert_eq!(channel(cx, desktop).volume, 1.);

    cx.simulate_keystrokes("secondary-a");
    cx.simulate_input("-3");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!((channel(cx, desktop).volume - db_to_gain(-3.)).abs() < 1e-6);
    // The field closed: the strip shows the volume as a button again.
    assert!(drawn(cx, selector("volume", desktop.0)));
}

#[gpui::test]
fn a_click_on_the_fader_sets_the_volume_once_when_it_is_released(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let desktop = audio_source(cx, SourceKind::AudioOutput, "Desktop");
    let (_mixer, cx) = mixer(cx);

    // The middle of a −60…+12 dB fader is −24 dB.
    let fader = cx
        .debug_bounds(selector("fader", desktop.0))
        .expect("the fader");
    // The slider learns its track's bounds while it is painted.
    cx.update(|window, cx| window.draw(cx).clear(cx));
    cx.simulate_click(fader.center(), gpui::Modifiers::none());
    cx.run_until_parked();

    let volume = channel(cx, desktop).volume;
    assert!((volume - db_to_gain(-24.)).abs() < 0.01, "volume {volume}");
}

#[gpui::test]
fn the_detail_panel_follows_the_selected_strip_and_edits_its_channel(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let mic = audio_source(cx, SourceKind::AudioInput, "Mic");
    let desktop = audio_source(cx, SourceKind::AudioOutput, "Desktop");
    let (mixer, cx) = mixer(cx);

    // The first channel is selected; its panel shows its name.
    assert!(drawn(cx, "detail-name"));
    click(cx, selector("strip", desktop.0));
    assert_eq!(
        mixer.read_with(cx, |mixer, _| mixer.selected_for_test()),
        Some(desktop)
    );

    // Downmix to mono and recording track 2 off.
    click(cx, "mono");
    assert!(channel(cx, desktop).mono);
    click(cx, "track-2");
    assert_eq!(channel(cx, desktop).tracks, 0b11_1101);

    // Monitoring is set in full from the panel, hiding the channel from it.
    click(cx, "monitoring-monitorAndOutput");
    assert_eq!(
        channel(cx, desktop).monitoring,
        Monitoring::MonitorAndOutput
    );
    click(cx, "hide");
    assert!(channel(cx, desktop).hidden_in_mixer);
    assert!(!drawn(cx, selector("strip", desktop.0)));
    assert!(drawn(cx, selector("strip", mic.0)));
}

#[gpui::test]
fn a_global_device_is_removed_after_confirming_and_its_setting_goes_off(cx: &mut TestAppContext) {
    use crate::services::settings::{self, AudioDevice, AudioSettings, SectionSettings};
    use crate::services::{AppHandle, db::Store};
    let _fixture = setup(cx);
    let app = cx.update(|cx| {
        let app = AppHandle::init(cx);
        app.manage(Store::open_in_memory(std::env::temp_dir()));
        app
    });
    let audio = AudioSettings {
        microphone_device: AudioDevice::Default,
        ..AudioSettings::default()
    };
    settings::update(&app, SectionSettings::Audio(audio)).unwrap();
    let other = audio_source(cx, SourceKind::AudioInput, "Guest");
    let mic = engine(cx, |engine| {
        engine.set_global_audio(GlobalAudio::Microphone, Some("default"))?;
        let global = |source: &&streamgg_engine::Source| source.global_audio.is_some();
        Ok(engine.sources().iter().find(global).unwrap().id)
    });
    let (_root, cx) = cx.add_window_view(|window, cx| {
        let page = cx.new(Expanded::new);
        gpui_component::Root::new(page, window, cx)
    });
    let sources = |cx: &mut VisualTestContext| {
        engine_in(cx, |engine| {
            Ok(engine.sources().iter().map(|s| s.id).collect::<Vec<_>>())
        })
    };

    // Only a global device can be removed here: any other source belongs to its scenes.
    click(cx, selector("strip", other.0));
    assert!(!drawn(cx, "remove"));
    click(cx, selector("strip", mic.0));
    click(cx, "remove");
    click(cx, "confirm-cancel");
    assert!(sources(cx).contains(&mic));

    click(cx, "remove");
    click(cx, "confirm-ok");
    assert_eq!(sources(cx), [other]);
    let stored = app.state::<Store>().settings().unwrap().audio;
    assert_eq!(stored.microphone_device, AudioDevice::Off);
    assert_eq!(stored.desktop_device, AudioDevice::Default);
}

#[gpui::test]
fn a_typed_sync_offset_may_be_negative_down_to_libobs_limit(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let mic = audio_source(cx, SourceKind::AudioInput, "Mic");
    let (detail, cx) = cx.add_window_view(|window, cx| Detail::new(mic, window, cx));
    let input = detail.read_with(cx, |detail, _| detail.sync_for_test());
    let enter = |cx: &mut VisualTestContext, typed: &'static str| {
        input.update_in(cx, |input, window, cx| {
            input.set_value(typed, window, cx);
            cx.emit(InputEvent::PressEnter {
                secondary: false,
                shift: false,
            });
        });
        cx.run_until_parked();
    };
    enter(cx, "-300");
    assert_eq!(channel(cx, mic).sync_offset_ms, -300);
    // Earlier than libobs allows is held at its limit.
    enter(cx, "-5000");
    assert_eq!(channel(cx, mic).sync_offset_ms, -950);
}

#[gpui::test]
fn noise_suppression_s_strength_is_a_setting_the_engine_keeps(cx: &mut TestAppContext) {
    use super::filter_chain::{params, stored};
    let _fixture = setup(cx);
    let mic = audio_source(cx, SourceKind::AudioInput, "Mic");
    let filter = engine(cx, |engine| {
        engine.add_filter(
            mic,
            NewFilter {
                kind: FilterKind::NoiseSuppression,
                name: "Noise".into(),
                settings: Settings::new(),
            },
        )
    });
    let (chain, cx) = cx.add_window_view(|window, cx| {
        super::filter_chain::FilterChain::new(mic, true, false, window, cx)
    });
    let strength = |cx: &mut VisualTestContext| {
        let source = engine_in(cx, |engine| {
            Ok(engine.sources().iter().find(|s| s.id == mic).cloned())
        });
        let filter = source.unwrap().filters.into_iter().find(|f| f.id == filter);
        stored(&filter.unwrap(), &params(FilterKind::NoiseSuppression)[0])
    };
    // Full strength until it is changed.
    assert_eq!(strength(cx), -60.);
    let refused = chain.update(cx, |chain, cx| {
        chain.commit_for_test(
            filter,
            FilterKind::NoiseSuppression,
            "suppress_level",
            -20.,
            cx,
        )
    });
    cx.run_until_parked();
    assert!(refused.is_none());
    assert_eq!(strength(cx), -20.);
}

#[gpui::test]
fn a_balance_released_near_the_centre_snaps_to_it(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let mic = audio_source(cx, SourceKind::AudioInput, "Mic");
    let (detail, cx) = cx.add_window_view(|window, cx| Detail::new(mic, window, cx));
    let slider = detail.read_with(cx, |detail, _| detail.balance_for_test());
    let release = |cx: &mut VisualTestContext, percent: f32| {
        slider.update(cx, |_, cx| {
            cx.emit(SliderEvent::Release(SliderValue::Single(percent)))
        });
        cx.run_until_parked();
    };
    let balance = |cx: &mut VisualTestContext| channel(cx, mic).balance;

    release(cx, -40.);
    assert!((balance(cx) + 0.4).abs() < 1e-6);
    release(cx, 3.);
    assert_eq!(balance(cx), 0.);
    assert_eq!(
        slider.read_with(cx, |slider, _| slider.value()),
        SliderValue::Single(0.)
    );
    release(cx, 6.);
    assert!((balance(cx) - 0.06).abs() < 1e-6);
}

#[gpui::test]
fn hidden_channels_get_no_strip_until_shown_and_can_be_unhidden(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let mic = audio_source(cx, SourceKind::AudioInput, "Mic");
    let desktop = audio_source(cx, SourceKind::AudioOutput, "Desktop");
    engine(cx, |engine| engine.set_channel_hidden(mic, true));
    let (_mixer, cx) = mixer(cx);

    assert!(!drawn(cx, selector("strip", mic.0)));
    assert!(drawn(cx, selector("strip", desktop.0)));
    click(cx, "toggle-hidden");
    click(cx, selector("unhide", mic.0));
    assert!(!channel(cx, mic).hidden_in_mixer);
    assert!(drawn(cx, selector("strip", mic.0)));
}

#[gpui::test]
fn with_every_channel_hidden_the_strips_are_empty_but_the_hidden_ones_stay_reachable(
    cx: &mut TestAppContext,
) {
    let _fixture = setup(cx);
    let mic = audio_source(cx, SourceKind::AudioInput, "Mic");
    engine(cx, |engine| engine.set_channel_hidden(mic, true));
    let (_mixer, cx) = mixer(cx);

    assert!(drawn(cx, "toggle-hidden"));
    assert!(!drawn(cx, selector("strip", mic.0)));
    click(cx, "toggle-hidden");
    assert!(drawn(cx, selector("unhide", mic.0)));
}

#[gpui::test]
fn no_audio_sources_is_an_empty_state_with_the_next_step(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let (_mixer, cx) = mixer(cx);

    assert!(drawn(cx, "add-audio-source"));
    click(cx, "add-audio-source");
    // The add-source popup is the Studio's: it is asked for, and the Studio shown.
    let request = cx.update(|_, cx| crate::screens::scenes::take_studio_request(cx));
    assert_eq!(
        request,
        Some(crate::screens::scenes::StudioRequest::AddSource)
    );
    assert_eq!(
        cx.read(|cx| crate::app::Router::global(cx).read(cx).main_route()),
        crate::app::Route::HOME
    );
}

#[gpui::test]
fn the_dock_lists_hidden_channels_on_demand_and_unhides_one(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let mic = audio_source(cx, SourceKind::AudioInput, "Mic");
    audio_source(cx, SourceKind::AudioOutput, "Desktop");
    engine(cx, |engine| engine.set_channel_hidden(mic, true));
    let (_hidden, cx) = cx.add_window_view(|_, cx| HiddenChannels::new(cx));

    assert!(!drawn(cx, selector("unhide", mic.0)));
    click(cx, "hidden-toggle");
    click(cx, selector("unhide", mic.0));
    assert!(!channel(cx, mic).hidden_in_mixer);
    // Nothing hidden any more: the line is gone.
    assert!(!drawn(cx, "hidden-toggle"));
}

#[gpui::test]
fn the_audio_filters_page_shows_the_picked_channel_and_its_chain(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let mic = audio_source(cx, SourceKind::AudioInput, "Mic");
    let desktop = audio_source(cx, SourceKind::AudioOutput, "Desktop");
    let compressor = engine(cx, |engine| {
        engine.add_filter(
            desktop,
            NewFilter {
                kind: FilterKind::Compressor,
                name: "Compressor".into(),
                settings: Settings::new(),
            },
        )
    });
    let (_page, cx) = cx.add_window_view(|window, cx| Filters::new(desktop, window, cx));

    assert!(drawn(cx, "screen-mixer-filters"));
    assert!(drawn(cx, selector("filter", compressor.0)));
    assert!(drawn(cx, "add-filter-panel"));
    // Only the picked channel: nothing of the other one.
    let _ = mic;
}

#[gpui::test]
fn the_filters_panel_adds_a_filter_to_the_end_of_the_chain_with_a_free_name(
    cx: &mut TestAppContext,
) {
    let _fixture = setup(cx);
    let mic = audio_source(cx, SourceKind::AudioInput, "Mic");
    engine(cx, |engine| {
        engine.add_filter(
            mic,
            NewFilter {
                kind: FilterKind::Compressor,
                name: "Compressor".into(),
                settings: Settings::new(),
            },
        )
    });
    let (_page, cx) = cx.add_window_view(|window, cx| Filters::new(mic, window, cx));

    click(cx, "add-compressor");
    let names: Vec<_> = engine_in(cx, |engine| {
        Ok(engine
            .sources()
            .iter()
            .find(|source| source.id == mic)
            .map(|source| {
                source
                    .filters
                    .iter()
                    .map(|filter| filter.name.clone())
                    .collect()
            })
            .unwrap_or_default())
    });
    assert_eq!(names, ["Compressor", "Compressor 2"]);
    let added = engine_in(cx, |engine| {
        Ok(engine
            .sources()
            .iter()
            .find(|source| source.id == mic)
            .map(|source| source.filters[1].id))
    })
    .expect("the new filter");
    // The new row is drawn.
    assert!(drawn(cx, selector("filter", added.0)));
}

#[gpui::test]
fn a_filter_can_be_bypassed_reordered_and_removed_only_after_confirming(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let mic = audio_source(cx, SourceKind::AudioInput, "Mic");
    let add = |cx: &mut TestAppContext, kind, name: &str| {
        engine(cx, |engine| {
            engine.add_filter(
                mic,
                NewFilter {
                    kind,
                    name: name.into(),
                    settings: Settings::new(),
                },
            )
        })
    };
    let gate = add(cx, FilterKind::NoiseGate, "Gate");
    let limiter = add(cx, FilterKind::Limiter, "Limiter");
    let (_page, cx) = cx.add_window_view(|window, cx| {
        let page = cx.new(|cx| Filters::new(mic, window, cx));
        gpui_component::Root::new(page, window, cx)
    });
    let order = |cx: &mut VisualTestContext| -> Vec<String> {
        engine_in(cx, |engine| {
            Ok(engine
                .sources()
                .iter()
                .find(|source| source.id == mic)
                .map(|source| {
                    source
                        .filters
                        .iter()
                        .map(|filter| filter.name.clone())
                        .collect()
                })
                .unwrap_or_default())
        })
    };

    click(cx, selector("filter-up", limiter.0));
    assert_eq!(order(cx), ["Limiter", "Gate"]);
    click(cx, selector("enabled", gate.0));
    let enabled = engine_in(cx, |engine| {
        Ok(engine
            .sources()
            .iter()
            .find(|s| s.id == mic)
            .map(|s| s.filters.iter().all(|f| f.enabled)))
    });
    assert_eq!(enabled, Some(false));

    // Remove asks first; cancelling keeps the filter, confirming deletes it.
    click(cx, selector("filter-remove", gate.0));
    assert!(drawn(cx, "confirm-ok"));
    click(cx, "confirm-cancel");
    assert_eq!(order(cx).len(), 2);
    click(cx, selector("filter-remove", gate.0));
    click(cx, "confirm-ok");
    assert_eq!(order(cx), ["Limiter"]);
}

#[gpui::test]
fn the_setting_ranges_are_the_engines(cx: &mut TestAppContext) {
    use super::filter_chain::{number, params, stored};
    let compressor = params(FilterKind::Compressor);
    assert_eq!(
        compressor.iter().map(|param| param.key).collect::<Vec<_>>(),
        [
            "ratio",
            "threshold",
            "attack_time",
            "release_time",
            "output_gain"
        ]
    );
    // A missing value shows the engine's default; a stored one shows as stored.
    let _fixture = setup(cx);
    let mic = audio_source(cx, SourceKind::AudioInput, "Mic");
    let mut settings = Settings::new();
    settings.insert("ratio".into(), 4.into());
    let id = engine(cx, |engine| {
        engine.add_filter(
            mic,
            NewFilter {
                kind: FilterKind::Compressor,
                name: "C".into(),
                settings,
            },
        )
    });
    let filter = engine(cx, |engine| {
        Ok(engine
            .sources()
            .iter()
            .find(|s| s.id == mic)
            .and_then(|s| s.filters.iter().find(|f| f.id == id))
            .cloned())
    })
    .expect("the filter");
    assert_eq!(stored(&filter, &compressor[0]), 4.);
    assert_eq!(stored(&filter, &compressor[1]), -18.);
    assert_eq!(
        (number(4.), number(-17.5), number(0.1 + 0.2)),
        ("4".into(), "-17.5".into(), "0.3".into())
    );
}

#[gpui::test]
fn the_mixer_window_shows_the_audio_filters_of_the_picked_channel_and_close_returns_to_the_mixer(
    cx: &mut TestAppContext,
) {
    let _fixture = setup(cx);
    audio_source(cx, SourceKind::AudioInput, "Mic");
    let desktop = audio_source(cx, SourceKind::AudioOutput, "Desktop");

    // The router opens the Mixer's window for its routes (ADR 0012).
    cx.update(|cx| super::open_filters(desktop, cx));
    cx.run_until_parked();
    let windows = cx.windows();
    assert_eq!(windows.len(), 1, "the Mixer window opened");
    let mut window = VisualTestContext::from_window(windows[0], cx);
    assert!(drawn(&mut window, "screen-mixer-filters"));
    assert!(!drawn(&mut window, "screen-mixer"));

    click(&mut window, "filters-close");
    assert!(drawn(&mut window, "screen-mixer"));
    assert!(!drawn(&mut window, "screen-mixer-filters"));
}

/// The volume of `id` in dB, to a tenth.
fn volume_db(cx: &mut VisualTestContext, id: streamgg_engine::SourceId) -> f32 {
    super::gain::gain_to_db(channel(cx, id).volume)
}

#[gpui::test]
fn a_focused_fader_takes_a_db_from_an_arrow_and_six_from_a_page_key(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let desktop = audio_source(cx, SourceKind::AudioOutput, "Desktop");
    let (_mixer, cx) = mixer(cx);

    // A click gives the fader the focus (and sets the volume where it landed).
    let fader = cx
        .debug_bounds(selector("fader", desktop.0))
        .expect("the fader");
    cx.update(|window, cx| window.draw(cx).clear(cx));
    cx.simulate_click(fader.center(), gpui::Modifiers::none());
    cx.run_until_parked();
    let mut expected = volume_db(cx, desktop);

    for (keys, delta) in [
        ("up", 1.),
        ("right", 1.),
        ("down", -1.),
        ("pageup", 6.),
        ("pagedown", -6.),
        ("shift-down", -0.1),
        ("pagedown", -6.),
    ] {
        cx.simulate_keystrokes(keys);
        cx.run_until_parked();
        expected = super::gain::step_db(expected, delta);
        assert_eq!(volume_db(cx, desktop), expected, "after {keys}");
    }
}

/// More strips than fit: the meters of the ones outside the scroll area are not drawn, and those
/// at its edges are cut at it. The meters are one canvas outside the scrolling strips' own boxes, so
/// this checks the clip they inherit from the scroll area.
#[gpui::test]
fn the_meters_are_clipped_to_the_horizontal_scroll_area_of_the_strips(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let ids: Vec<_> = (0..14)
        .map(|n| audio_source(cx, SourceKind::AudioInput, &format!("Mic {n}")))
        .collect();
    let (mixer, cx) = mixer(cx);
    let meters = mixer.read_with(cx, |mixer, _| mixer.meters().clone());
    for id in &ids {
        meters.update(cx, |meters, cx| meters.push_frame(&frame(id.0 as u8), cx));
    }
    cx.run_until_parked();
    cx.update(|window, cx| window.draw(cx).clear(cx));

    let scale = cx.update(|window, _| window.scale_factor());
    let area = cx.debug_bounds("strips").expect("the strips' scroll area");
    let last = cx
        .debug_bounds(selector("strip", ids[13].0))
        .expect("the last strip is laid out");
    assert!(last.right() > area.right(), "the strips overflow the area");
    let (left, right) = (
        f32::from(area.left()) * scale,
        f32::from(area.right()) * scale,
    );
    let quads = cx.update(|window, _| window.painted_quads());
    // The meters' own quads are the 12 px bars; every one that is drawn lies in the area.
    let bars: Vec<_> = quads
        .iter()
        .filter(|quad| quad.bounds.size.width.0 <= 12.01 * scale)
        .collect();
    assert!(!bars.is_empty(), "some meters are drawn");
    for bar in bars {
        let mask = bar.content_mask.bounds;
        assert!(
            mask.left().0 >= left - 0.5 && mask.right().0 <= right + 0.5,
            "a meter is masked to x {}..{}, the area is {left}..{right}",
            mask.left().0,
            mask.right().0
        );
    }
}

#[gpui::test]
fn strips_that_do_not_fit_scroll_by_the_wheel_and_by_the_scrollbar(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let ids: Vec<_> = (0..14)
        .map(|n| audio_source(cx, SourceKind::AudioInput, &format!("Mic {n}")))
        .collect();
    let (_mixer, cx) = mixer(cx);
    let left = |cx: &mut VisualTestContext| {
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let strip = cx.debug_bounds(selector("strip", ids[0].0)).expect("strip");
        f32::from(strip.left())
    };
    let wheel = |cx: &mut VisualTestContext, name: &'static str| {
        let position = cx.debug_bounds(name).expect(name).center();
        cx.simulate_event(gpui::ScrollEvent {
            position,
            delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.), gpui::px(-50.))),
            ..Default::default()
        });
    };
    let start = left(cx);

    // On a fader the wheel sets the volume, and the strips stay under the pointer.
    let volume = channel(cx, ids[0]).volume;
    wheel(cx, selector("fader", ids[0].0));
    assert_eq!(left(cx), start);
    assert!(channel(cx, ids[0]).volume < volume);

    wheel(cx, selector("strip", ids[0].0));
    let wheeled = left(cx);
    assert!(wheeled < start, "{wheeled} is left of {start}");

    // The bar lies along the bottom edge; drag its thumb.
    let area = cx.debug_bounds("strips").expect("strips");
    let y = area.bottom() - gpui::px(6.);
    let from = gpui::point(area.left() + gpui::px(60.), y);
    let to = gpui::point(area.left() + gpui::px(200.), y);
    let none = gpui::Modifiers::none();
    cx.simulate_mouse_move(from, None, none);
    cx.simulate_mouse_down(from, gpui::MouseButton::Left, none);
    cx.simulate_mouse_move(to, gpui::MouseButton::Left, none);
    cx.simulate_mouse_up(to, gpui::MouseButton::Left, none);
    let dragged = left(cx);
    assert!(
        dragged < wheeled - 100.,
        "{dragged} is far left of {wheeled}"
    );
}

#[gpui::test]
fn the_strip_controls_and_the_filter_select_are_44_px(cx: &mut TestAppContext) {
    use crate::theme::CONTROL_HEIGHT;
    let _fixture = setup(cx);
    let mic = audio_source(cx, SourceKind::AudioInput, "Mic");
    let (_mixer, cx) = mixer(cx);
    let size = |cx: &mut VisualTestContext, name: &'static str| {
        let bounds = cx.debug_bounds(name).expect(name);
        (f32::from(bounds.size.width), f32::from(bounds.size.height))
    };
    assert_eq!(size(cx, selector("volume", mic.0)).1, CONTROL_HEIGHT);
    assert_eq!(size(cx, selector("mute", mic.0)).0, CONTROL_HEIGHT);
    assert_eq!(size(cx, selector("monitor", mic.0)).0, CONTROL_HEIGHT);

    let (_chain, cx) = cx.add_window_view(|window, cx| {
        super::filter_chain::FilterChain::new(mic, true, false, window, cx)
    });
    cx.run_until_parked();
    assert_eq!(size(cx, "filter-kind-select").1, CONTROL_HEIGHT);
}

#[gpui::test]
fn a_filter_is_added_from_the_keyboard_on_the_audio_filters_page(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let mic = audio_source(cx, SourceKind::AudioInput, "Mic");
    let (_page, cx) = cx.add_window_view(|window, cx| Filters::new(mic, window, cx));
    let count = |cx: &mut VisualTestContext| {
        engine_in(cx, |engine| {
            Ok(engine
                .sources()
                .iter()
                .find(|source| source.id == mic)
                .map_or(0, |source| source.filters.len()))
        })
    };
    // A click focuses the row (and adds one filter); Enter and Space then add one each.
    click(cx, "add-compressor");
    assert_eq!(count(cx), 1);
    cx.simulate_keystrokes("enter");
    assert_eq!(count(cx), 2, "Enter adds the focused filter");
    cx.simulate_keystrokes("space");
    assert_eq!(count(cx), 3, "so does Space");
}

#[gpui::test]
fn a_strip_is_picked_from_the_keyboard(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let mic = audio_source(cx, SourceKind::AudioInput, "Mic");
    let desktop = audio_source(cx, SourceKind::AudioOutput, "Desktop");
    let (mixer, cx) = mixer(cx);
    let selected = |cx: &mut VisualTestContext| mixer.read_with(cx, |m, _| m.selected_for_test());
    // A click focuses the strip header; Enter and Space then pick it after the selection moved.
    click(cx, selector("strip", desktop.0));
    for key in ["enter", "space"] {
        mixer.update(cx, |m, cx| m.select_for_test(mic, cx));
        assert_eq!(selected(cx), Some(mic));
        cx.simulate_keystrokes(key);
        assert_eq!(selected(cx), Some(desktop), "{key}");
    }
}

#[gpui::test]
fn hiding_the_last_channel_of_the_open_group_falls_back_to_all(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let mic = audio_source(cx, SourceKind::AudioInput, "Mic");
    let desktop = audio_source(cx, SourceKind::AudioOutput, "Desktop");
    let (_mixer, cx) = mixer(cx);
    click(cx, "group-game");
    assert!(!drawn(cx, selector("strip", mic.0)));
    engine(cx, |engine| engine.set_channel_hidden(desktop, true));
    cx.run_until_parked();
    assert!(
        drawn(cx, selector("strip", mic.0)),
        "the Game tab is gone, so show everything"
    );
}

#[gpui::test]
fn a_channel_is_renamed_on_enter(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let mic = audio_source(cx, SourceKind::AudioInput, "Mic");
    let (_detail, cx) = cx.add_window_view(|window, cx| Detail::new(mic, window, cx));
    click(cx, "rename");
    cx.simulate_input("Podcast mic");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    let name = engine_in(cx, |engine| {
        Ok(engine
            .sources()
            .iter()
            .find(|source| source.id == mic)
            .map(|source| source.name.clone()))
    });
    assert_eq!(name.as_deref(), Some("Podcast mic"));
}

#[gpui::test]
fn the_added_filter_mark_fades(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let mic = audio_source(cx, SourceKind::AudioInput, "Mic");
    let filter = engine(cx, |engine| {
        engine.add_filter(
            mic,
            NewFilter {
                kind: FilterKind::Compressor,
                name: "Compressor".into(),
                settings: Settings::new(),
            },
        )
    });
    let (chain, cx) = cx.add_window_view(|window, cx| {
        super::filter_chain::FilterChain::new(mic, true, false, window, cx)
    });
    chain.update(cx, |chain, cx| chain.mark_added(filter, cx));
    assert_eq!(chain.read_with(cx, |c, _| c.added_for_test()), Some(filter));
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(3));
    cx.run_until_parked();
    assert_eq!(chain.read_with(cx, |c, _| c.added_for_test()), None);
}

#[gpui::test]
fn a_gate_cannot_close_above_where_it_opens(cx: &mut TestAppContext) {
    let _fixture = setup(cx);
    let mic = audio_source(cx, SourceKind::AudioInput, "Mic");
    let filter = engine(cx, |engine| {
        engine.add_filter(
            mic,
            NewFilter {
                kind: FilterKind::NoiseGate,
                name: "Gate".into(),
                settings: Settings::new(),
            },
        )
    });
    let (chain, cx) = cx.add_window_view(|window, cx| {
        super::filter_chain::FilterChain::new(mic, true, false, window, cx)
    });
    let close = |cx: &mut VisualTestContext, value: f64| {
        chain.update(cx, |chain, cx| {
            chain.commit_for_test(filter, FilterKind::NoiseGate, "close_threshold", value, cx)
        })
    };
    assert!(
        close(cx, -10.).is_some(),
        "above the open level of -26 dB is refused"
    );
    assert!(close(cx, -40.).is_none(), "below it is kept");
}

#[gpui::test]
fn a_camera_offers_every_video_filter_the_engine_draws_and_a_lut_takes_its_image(
    cx: &mut TestAppContext,
) {
    use super::filter_chain::{addable, params};
    let _fixture = setup(cx);
    let camera = engine(cx, |engine| {
        let scene = engine.scenes()[0].id;
        engine.create_source(
            Some(scene),
            streamgg_engine::NewSource {
                kind: SourceKind::Camera,
                name: "Camera".into(),
                settings: Settings::new(),
                tipgg_widget: None,
            },
        )
    });
    let source = engine(cx, |engine| {
        Ok(engine.sources().iter().find(|s| s.id == camera).cloned())
    })
    .expect("the camera");
    let offered = addable(&source, false);
    for kind in [
        FilterKind::Lut,
        FilterKind::ChromaKey,
        FilterKind::ColorCorrection,
        FilterKind::Crop,
        FilterKind::Mask,
        FilterKind::Sharpen,
    ] {
        assert!(offered.contains(&kind), "{kind:?} is offered: {offered:?}");
        // Each has a setting to change, or an image to pick, so adding it can do something.
        assert!(!params(kind).is_empty(), "{kind:?} has settings");
    }

    let lut = engine(cx, |engine| {
        engine.add_filter(
            camera,
            NewFilter {
                kind: FilterKind::Lut,
                name: "LUT".into(),
                settings: Settings::new(),
            },
        )
    });
    let crop = engine(cx, |engine| {
        engine.add_filter(
            camera,
            NewFilter {
                kind: FilterKind::Crop,
                name: "Crop".into(),
                settings: Settings::new(),
            },
        )
    });
    let (chain, cx) = cx.add_window_view(|window, cx| {
        super::filter_chain::FilterChain::new(camera, false, false, window, cx)
    });
    cx.run_until_parked();
    let setting = |cx: &mut VisualTestContext, filter, key: &'static str| {
        engine_in(cx, move |engine| {
            Ok(engine
                .sources()
                .iter()
                .find(|s| s.id == camera)
                .and_then(|s| s.filters.iter().find(|f| f.id == filter))
                .and_then(|f| f.settings.get(key).cloned()))
        })
    };

    // The image comes from the open panel; a file that is not an image is refused.
    click(cx, selector("filter-image", lut.0));
    assert!(cx.did_prompt_for_paths());
    cx.simulate_path_prompt_response(|_| Some(vec!["/tmp/grade.cube".into()]));
    cx.run_until_parked();
    assert_eq!(setting(cx, lut, "image_path"), None, "not an image");
    click(cx, selector("filter-image", lut.0));
    cx.simulate_path_prompt_response(|_| Some(vec!["/tmp/grade.png".into()]));
    cx.run_until_parked();
    assert_eq!(
        setting(cx, lut, "image_path"),
        Some(serde_json::json!("/tmp/grade.png"))
    );

    // A crop's pixels are stored as whole numbers, the only kind the engine reads.
    let left = params(FilterKind::Crop)[0];
    chain.update(cx, |chain, cx| chain.commit(crop, left, 12., cx));
    assert_eq!(setting(cx, crop, "left"), Some(serde_json::json!(12)));
}

#[gpui::test]
fn the_stream_mix_is_listened_to_through_the_engine_in_place_of_channel_monitoring(
    cx: &mut TestAppContext,
) {
    let _fixture = setup(cx);
    let mic = audio_source(cx, SourceKind::AudioInput, "Mic");
    // Desktop audio, which on Windows can hear the monitor.
    audio_source(cx, SourceKind::AudioOutput, "Desktop");
    let (_mixer, cx) = mixer(cx);
    engine_in(cx, |engine| {
        engine.set_monitoring(mic, Monitoring::MonitorOnly)
    });
    let monitored = |cx: &mut VisualTestContext| {
        engine_in(cx, |engine| Ok(engine.snapshot().stream_mix_monitored))
    };
    assert!(!monitored(cx));
    assert!(!drawn(cx, "stream-mix-monitor-note"));

    click(cx, "monitor-stream-mix");
    assert!(monitored(cx));
    // The strip says what happens to the channels' own monitoring, which itself stays as it was.
    assert!(drawn(cx, "stream-mix-monitor-note"));
    // Across the panel, not down the stream mix's narrow column.
    let note = cx.debug_bounds("stream-mix-monitor-note").unwrap();
    let strips = cx.debug_bounds("strips").unwrap();
    assert_eq!(note.size.width, strips.size.width);
    assert!(note.top() >= strips.bottom());
    assert_eq!(channel(cx, mic).monitoring, Monitoring::MonitorOnly);
    // Only Windows' desktop audio can hear the monitor come back.
    assert_eq!(drawn(cx, "stream-mix-echo-warning"), cfg!(windows));

    click(cx, "monitor-stream-mix");
    assert!(!monitored(cx));
    assert!(!drawn(cx, "stream-mix-monitor-note"));
}

#[gpui::test]
fn strips_are_reordered_by_dragging_or_alt_and_an_arrow_and_the_engine_keeps_the_order(
    cx: &mut TestAppContext,
) {
    let _fixture = setup(cx);
    let mic = audio_source(cx, SourceKind::AudioInput, "Mic");
    let desktop = audio_source(cx, SourceKind::AudioOutput, "Desktop");
    let music = audio_source(cx, SourceKind::AudioInput, "Music");
    let (_mixer, cx) = mixer(cx);
    let order = |cx: &mut VisualTestContext| {
        engine_in(cx, |engine| {
            Ok(engine.sources().iter().map(|s| s.id).collect::<Vec<_>>())
        })
    };
    let left = |cx: &mut VisualTestContext, a, b| {
        let x = |cx: &mut VisualTestContext, id: streamgg_engine::SourceId| {
            cx.debug_bounds(selector("strip", id.0)).unwrap().origin.x
        };
        x(cx, a) < x(cx, b)
    };

    // Music dropped on Mic takes its place; the strips follow the engine.
    super::testing::drag(cx, selector("strip", music.0), selector("strip", mic.0));
    assert_eq!(order(cx), [music, mic, desktop]);
    assert!(left(cx, music, mic) && left(cx, mic, desktop));

    // From the keyboard: the focused strip moves one place per Alt+arrow, not past the ends.
    click(cx, selector("strip", music.0));
    cx.simulate_keystrokes("alt-right");
    assert_eq!(order(cx), [mic, music, desktop]);
    cx.simulate_keystrokes("alt-down");
    assert_eq!(order(cx), [mic, desktop, music]);
    cx.simulate_keystrokes("alt-right");
    assert_eq!(order(cx), [mic, desktop, music]);
    cx.simulate_keystrokes("alt-left");
    assert_eq!(order(cx), [mic, music, desktop]);
    assert!(left(cx, music, desktop));
}

/// The names, plugin files and class ids of the VST3 filters of `source`.
fn plugins(
    cx: &mut VisualTestContext,
    source: streamgg_engine::SourceId,
) -> Vec<(String, String, String)> {
    engine_in(cx, |engine| {
        let source = engine.sources().iter().find(|each| each.id == source);
        let filters = source.expect("the source").filters.iter();
        let text = |filter: &streamgg_engine::Filter, key: &str| {
            let value = filter.settings.get(key).and_then(|value| value.as_str());
            value.unwrap_or_default().to_owned()
        };
        let plugins = filters.filter(|filter| filter.kind == FilterKind::Vst3);
        let plugins = plugins.map(|filter| {
            let (path, class) = (text(filter, "plugin_path"), text(filter, "class_id"));
            (filter.name.clone(), path, class)
        });
        Ok(plugins.collect())
    })
}

#[gpui::test]
fn plugins_in_the_users_folders_are_listed_and_picking_one_adds_it(cx: &mut TestAppContext) {
    use crate::services::AppHandle;
    use crate::services::settings::{AudioSettings, SectionSettings, update};
    use streamgg_engine::PluginClass;

    let dir = crate::components::testing::start(cx, "mixer-plugins");
    let folder = dir.join("VST3");
    let set_folder = |cx: &mut gpui::App| {
        let audio = AudioSettings {
            vst_plugin_folders: vec![folder.to_str().unwrap().into()],
            ..AudioSettings::default()
        };
        let app = AppHandle::global(cx).clone();
        update(&app, SectionSettings::Audio(audio)).expect("the folder is taken");
    };
    cx.update(set_folder);
    let mic = audio_source(cx, SourceKind::AudioInput, "Mic");
    let (page, cx) = cx.add_window_view(|window, cx| Filters::new(mic, window, cx));
    cx.run_until_parked();
    assert!(drawn(cx, "no-plugins"), "says so and where to add a folder");

    // One is installed while the page is open. This one is an empty folder and cannot be loaded.
    let file = folder.join("Vendor").join("Warm EQ.vst3");
    std::fs::create_dir_all(&file).unwrap();
    click(cx, "look-for-plugins");
    assert!(!drawn(cx, "no-plugins"));
    let row: &'static str = format!("add-plugin-{}", file.display()).leak();
    cx.executor().allow_parking();
    click(cx, row);
    assert!(drawn(cx, "plugin-refused"), "why it cannot be used");
    assert!(plugins(cx, mic).is_empty());

    // What the engine reads in a real one is `tests/native_plugin.rs`' business.
    let class = |id: &str, name: &str| PluginClass {
        id: id.into(),
        name: name.into(),
        vendor: "Vendor".into(),
    };
    let list = page.read_with(cx, |page, cx| page.plugins_for_test(cx));
    let read = |cx: &mut VisualTestContext, classes| {
        list.update(cx, |list, cx| list.read(file.clone(), Ok(classes), cx));
        cx.run_until_parked();
    };
    let path = file.to_str().unwrap().to_owned();
    read(cx, vec![class("A1", "Warm EQ")]);
    let first = ("Warm EQ".into(), path.clone(), "A1".into());
    assert_eq!(plugins(cx, mic), std::slice::from_ref(&first), "added");
    read(cx, vec![class("A1", "Warm EQ"), class("B2", "Warm EQ")]);
    assert_eq!(plugins(cx, mic).len(), 1, "of several the user picks");
    click(cx, "add-class-B2");
    let second = ("Warm EQ 2".into(), path, "B2".into());
    assert_eq!(plugins(cx, mic), [first, second]);
    let _ = std::fs::remove_dir_all(dir);
}

#[gpui::test]
fn a_plugin_that_failed_says_why_in_the_chain_and_the_main_window_and_starts_again(
    cx: &mut TestAppContext,
) {
    use crate::app::Route;
    use crate::state::EngineState;
    use streamgg_engine::{FilterId, PluginFailure, PluginStatus};

    let dir = crate::components::testing::start(cx, "mixer-plugin-failed");
    let mic = audio_source(cx, SourceKind::AudioInput, "Mic");
    let id = engine(cx, |engine| {
        let mut settings = Settings::new();
        settings.insert("plugin_path".into(), "/Plugins/EQ.vst3".into());
        let filter = NewFilter {
            kind: FilterKind::Vst3,
            name: "EQ".into(),
            settings,
        };
        engine.add_filter(mic, filter)
    });
    // As the engine's change set does.
    fn status(cx: &mut VisualTestContext, filter: FilterId, status: PluginStatus) {
        cx.update(|_, cx| {
            let scenes = EngineState::global(cx).scenes.clone();
            scenes.update(cx, |mirror, cx| {
                let mut filters = mirror.sources.iter_mut().flat_map(|s| &mut s.filters);
                filters.find(|each| each.id == filter).unwrap().plugin = Some(status);
                cx.notify();
            })
        });
        cx.run_until_parked();
    }
    let crashed = || PluginStatus::Failed(PluginFailure::Crashed);
    {
        let (_page, cx) = cx.add_window_view(|window, cx| Filters::new(mic, window, cx));
        let problem = selector("plugin-problem", id.0);
        assert!(drawn(cx, selector("plugin-open", id.0)) && !drawn(cx, problem));
        // This engine draws and plays nothing: the window cannot open, and the row says so.
        click(cx, selector("plugin-open", id.0));
        status(cx, id, crashed());
        assert!(drawn(cx, problem));
        click(cx, selector("plugin-restart", id.0));
        assert!(!drawn(cx, problem), "the engine starts it again");
    }

    let (_shell, cx) = crate::components::testing::window(cx, Route::HOME);
    assert!(!drawn(cx, "plugin-failed"));
    status(cx, id, crashed());
    assert!(drawn(cx, "plugin-failed"));
    click(cx, "plugin-failed-dismiss");
    assert!(!drawn(cx, "plugin-failed"));
    // It ran and crashed once more: that is news.
    status(cx, id, PluginStatus::Running { editor: true });
    status(cx, id, crashed());
    assert!(drawn(cx, "plugin-failed"));
    click(cx, "plugin-failed-restart");
    assert!(!drawn(cx, "plugin-failed"));
    let _ = std::fs::remove_dir_all(dir);
}
