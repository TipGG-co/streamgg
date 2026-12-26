//! From the state model to what the mixer does: which channels sound, how loud, and where each
//! one goes. Nothing here touches a device; [`audio_spec`] runs on the main thread whenever the
//! model changes.

use std::collections::HashSet;
use std::sync::Arc;

use super::super::compose::SourceSpec;
use super::super::plugin::Plugin;
use super::filters::{FilterSpec, Params};
use crate::collection::Document;
use crate::{Filter, FilterKind, Monitoring, Source, SourceId, SourceKind, TipggWidget};

/// One mixer channel that sounds.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ChannelSpec {
    /// What is captured. A change here opens the device again; a change below does not.
    pub source: SourceSpec,
    /// The enabled audio filters in the order they run, before the fader.
    pub filters: Vec<FilterSpec>,
    /// The fader, linear: 0 for a muted channel.
    pub gain: f32,
    /// Muted by hand: `gain` is 0 then, and the mixer listens for a voice it would hide.
    pub muted: bool,
    /// What the channel does in alert ducking.
    pub duck: Duck,
    /// The TipGG widget the channel plays, if it is one: the app's alert settings reach it.
    pub widget: Option<TipggWidget>,
    /// Whether the stream mix gets the channel.
    pub in_mix: bool,
    /// Whether the monitor output gets it.
    pub monitor: bool,
    /// Frames the channel's sound is held back: its sync offset, plus what every channel is held
    /// back for the earliest negative one.
    pub delay: usize,
    /// `-1.0` left, `0.0` centre, `1.0` right.
    pub balance: f32,
    /// Both sides get the average of the two.
    pub mono: bool,
    /// The tracks it is mixed into, when it is in the mix: bit 0 is track 1, the stream mix.
    pub tracks: u8,
}

/// A channel's part in alert ducking: while an alert sounds, the game is turned down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Duck {
    None,
    /// A TipGG tip alert or soundboard.
    Alert,
    /// What a game is heard through: the desktop's sound, an application's, a captured window,
    /// game or display.
    Game,
}

impl Duck {
    fn of(source: &Source) -> Self {
        let alert = matches!(
            source.tipgg_widget,
            Some(TipggWidget::TipAlert | TipggWidget::Soundboard)
        );
        match source.kind {
            _ if alert => Self::Alert,
            SourceKind::AudioOutput
            | SourceKind::AppAudio
            | SourceKind::Game
            | SourceKind::Window
            | SourceKind::Display => Self::Game,
            _ => Self::None,
        }
    }
}

/// Everything the mixer does, replaced as a whole when the model changes.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct AudioSpec {
    /// In the order of the model's sources.
    pub channels: Vec<ChannelSpec>,
    /// The output device the monitor plays on, by id: `None` for the system's default output.
    /// An app setting, not the model's: see `Engine::set_monitor_device`.
    pub monitor_device: Option<String>,
}

impl AudioSpec {
    /// Whether some channel is heard in the monitor output.
    pub(crate) fn monitors(&self) -> bool {
        self.channels.iter().any(|channel| channel.monitor)
    }

    /// Turns each TipGG widget's channel by the app's volume for that widget (linear, 0 to 1), on
    /// top of its fader: the mixer glides there like a fader that moved.
    pub(crate) fn widget_volumes(&mut self, volume: impl Fn(TipggWidget) -> f32) {
        for channel in &mut self.channels {
            if let Some(widget) = channel.widget {
                channel.gain *= volume(widget);
            }
        }
    }

    /// Leaves alert ducking out unless the app's setting asks for it.
    pub(crate) fn duck_alerts(&mut self, on: bool) {
        if !on {
            for channel in &mut self.channels {
                channel.duck = Duck::None;
            }
        }
    }

    /// Decides what the monitor output hears. With `stream_mix` it is exactly the stream mix
    /// (track 1, after the filters and the faders), in place of the channels' own monitoring: a
    /// channel monitored on its own is not heard twice, and a monitor-only channel, which is not
    /// in the mix, is not heard at all. `hear_alerts`, the app's "hear alerts in my headphones",
    /// then sends the TipGG widgets that sound there or keeps them out, whatever their own
    /// monitoring says; `None` leaves them to it. Either way a channel that records the
    /// monitor's own device is never sent there: what the monitor plays would come back through
    /// it, again and again (see `device::records_monitor`). That device plays the channel's
    /// sound already.
    pub(crate) fn route_monitor(&mut self, stream_mix: bool, hear_alerts: Option<bool>) {
        let monitor = self.monitor_device.as_deref();
        for channel in &mut self.channels {
            if stream_mix {
                channel.monitor = channel.in_mix && channel.tracks & 1 != 0;
            }
            if let Some(hear) = hear_alerts.filter(|_| channel.widget.is_some()) {
                channel.monitor = hear;
            }
            if super::device::records_monitor(&channel.source, monitor) {
                channel.monitor = false;
            }
        }
    }
}

/// The channels that sound for `doc`. `capturable` says which sources the backend can hear; the
/// others are left out.
///
/// A source with a mixer channel that no scene has an item of is a global audio source and
/// always sounds. One that scenes have items of sounds while the programme scene shows it: an
/// item of it there that is visible on the horizontal canvas, which is the picture the mix
/// belongs to.
///
/// `plugin` gives the plugin of a VST3 filter.
pub(crate) fn audio_spec(
    doc: &Document,
    capturable: &dyn Fn(&Source) -> bool,
    plugin: &dyn Fn(&Filter) -> Arc<Plugin>,
) -> AudioSpec {
    let lead = lead_ms(doc);
    let items = doc.scenes.iter().flat_map(|scene| &scene.items);
    let in_a_scene: HashSet<SourceId> = items.map(|item| item.source).collect();
    let programme = doc.studio.program_scene;
    let programme = doc.scenes.iter().find(|scene| scene.id == programme);
    let items = programme.into_iter().flat_map(|scene| &scene.items);
    let visible = items.filter(|item| item.horizontal.visible);
    let on_air: HashSet<SourceId> = visible.map(|item| item.source).collect();

    let channel = |source: &Source| {
        let audio = source.audio?;
        let sounds = on_air.contains(&source.id) || !in_a_scene.contains(&source.id);
        (sounds && capturable(source)).then(|| ChannelSpec {
            source: SourceSpec {
                id: source.id,
                kind: source.kind,
                obs_id: source.obs_id.clone(),
                settings: source.settings.clone(),
            },
            filters: source
                .filters
                .iter()
                .filter(|filter| filter.enabled)
                .filter_map(|filter| {
                    let params = match filter.kind {
                        FilterKind::Vst3 => Params::Plugin(plugin(filter)),
                        kind => Params::parse(kind, &filter.settings)?,
                    };
                    Some(FilterSpec {
                        id: filter.id,
                        params,
                    })
                })
                .collect(),
            gain: if audio.muted {
                0.0
            } else {
                audio.volume as f32
            },
            muted: audio.muted,
            duck: Duck::of(source),
            widget: source.tipgg_widget.filter(|widget| widget.has_audio()),
            in_mix: audio.monitoring != Monitoring::MonitorOnly,
            monitor: audio.monitoring != Monitoring::Off,
            delay: frames(audio.sync_offset_ms + lead),
            balance: audio.balance as f32,
            mono: audio.mono,
            tracks: audio.tracks,
        })
    };
    AudioSpec {
        channels: doc.sources.iter().filter_map(channel).collect(),
        monitor_device: None,
    }
}

/// How long every channel is held back so that the one with the most negative sync offset can
/// play that much early: nothing of a device's sound is buffered ahead of what it just delivered.
/// Every channel of the model counts, sounding or not, so a scene change does not move the others.
pub(crate) fn lead_ms(doc: &Document) -> i32 {
    let offsets = doc.sources.iter().filter_map(|source| source.audio);
    -offsets.map(|audio| audio.sync_offset_ms).fold(0, i32::min)
}

/// Milliseconds as frames at the mixer's rate; nothing below 0.
pub(crate) fn frames(ms: i32) -> usize {
    ms.max(0) as usize * (super::RATE as usize / 1000)
}

#[cfg(test)]
mod tests {
    use serde_json::{Map, json};

    use super::*;
    use crate::{CanvasKind, Engine, FilterKind, NewSource, SceneId, SourceKind};

    /// An engine on an empty collection, in a folder that is removed with the returned guard.
    fn engine(name: &str) -> (Engine, impl Drop) {
        struct Remove(std::path::PathBuf);
        impl Drop for Remove {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let folder = format!("streamgg-audio-spec-{}-{name}", std::process::id());
        let dir = std::env::temp_dir().join(folder);
        (Engine::open(&dir, |_| {}).unwrap(), Remove(dir))
    }

    fn add(engine: &mut Engine, scene: Option<SceneId>, kind: SourceKind, name: &str) -> SourceId {
        let new = NewSource {
            kind,
            name: name.into(),
            settings: Map::new(),
            tipgg_widget: None,
        };
        engine.create_source(scene, new).unwrap()
    }

    fn sounding(engine: &Engine) -> Vec<SourceId> {
        let spec = audio_spec(
            &engine.doc,
            &|source| source.kind != SourceKind::AppAudio,
            &|filter| engine.plugins.of(filter),
        );
        spec.channels
            .iter()
            .map(|channel| channel.source.id)
            .collect()
    }

    #[test]
    fn a_source_in_no_scene_always_sounds_and_one_in_a_scene_while_it_is_on_air() {
        let (mut engine, _dir) = engine("scenes");
        let first = engine.snapshot().studio.program_scene;
        let second = engine.create_scene("Second").unwrap();
        let global = add(&mut engine, None, SourceKind::AudioInput, "Mic");
        let in_first = add(&mut engine, Some(first), SourceKind::AudioInput, "Guest");
        let in_second = add(
            &mut engine,
            Some(second),
            SourceKind::AudioOutput,
            "Desktop",
        );
        // No mixer channel, and one the backend cannot capture.
        add(&mut engine, Some(first), SourceKind::Color, "Colour");
        add(&mut engine, None, SourceKind::AppAudio, "Game audio");

        assert_eq!(sounding(&engine), [global, in_first]);
        engine.set_current_scene(second).unwrap();
        assert_eq!(sounding(&engine), [global, in_second]);

        // In studio mode the scene being prepared is not heard until it is on air.
        engine.set_studio_mode(true);
        engine.set_current_scene(first).unwrap();
        assert_eq!(sounding(&engine), [global, in_second]);
        engine.transition().unwrap();
        assert_eq!(sounding(&engine), [global, in_first]);

        // A hidden item is silent; hiding it on the vertical canvas only changes nothing.
        let item = engine.snapshot().scenes[0].items[1].id;
        assert_eq!(engine.snapshot().scenes[0].items[1].source, in_first);
        engine
            .set_item_visible(first, item, CanvasKind::Horizontal, false)
            .unwrap();
        assert_eq!(sounding(&engine), [global]);
    }

    #[test]
    fn the_fader_mute_and_monitoring_become_a_gain_and_two_routes() {
        let (mut engine, _dir) = engine("routes");
        let mic = add(&mut engine, None, SourceKind::AudioInput, "Mic");
        let patch = json!({ "device_id": "usb" }).as_object().cloned().unwrap();
        engine.update_source_settings(mic, patch).unwrap();
        let channel = |engine: &Engine| {
            audio_spec(&engine.doc, &|_| true, &|filter| engine.plugins.of(filter))
                .channels
                .remove(0)
        };

        let default = channel(&engine);
        assert_eq!(
            (default.gain, default.in_mix, default.monitor),
            (1.0, true, false)
        );
        assert_eq!(
            default.source.obs_id,
            crate::collection::new_source_type(SourceKind::AudioInput)
                .unwrap()
                .0
        );
        assert_eq!(default.source.settings["device_id"], "usb");

        engine.set_volume(mic, 2.5).unwrap();
        engine.set_monitoring(mic, Monitoring::MonitorOnly).unwrap();
        let only = channel(&engine);
        assert_eq!((only.gain, only.in_mix, only.monitor), (2.5, false, true));
        assert!(audio_spec(&engine.doc, &|_| true, &|filter| engine.plugins.of(filter)).monitors());

        engine
            .set_monitoring(mic, Monitoring::MonitorAndOutput)
            .unwrap();
        engine.set_muted(mic, true).unwrap();
        let both = channel(&engine);
        assert_eq!((both.gain, both.in_mix, both.monitor), (0.0, true, true));
        // The device is the same through all of it: the mixer does not open it again.
        assert_eq!(both.source, default.source);
    }

    #[test]
    fn the_sync_offset_balance_mono_and_tracks_reach_the_channel() {
        let (mut engine, _dir) = engine("extras");
        let mic = add(&mut engine, None, SourceKind::AudioInput, "Mic");
        engine.set_sync_offset(mic, 250).unwrap();
        engine.set_balance(mic, 0.5).unwrap();
        engine.set_mono(mic, true).unwrap();
        engine.set_audio_tracks(mic, 0b11).unwrap();
        let channel = audio_spec(&engine.doc, &|_| true, &|filter| engine.plugins.of(filter))
            .channels
            .remove(0);
        // 250 ms at 48 kHz.
        assert_eq!(
            (channel.delay, channel.balance, channel.mono, channel.tracks),
            (12_000, 0.5, true, 0b11)
        );
    }

    #[test]
    fn a_negative_sync_offset_holds_every_other_channel_back_instead() {
        let (mut engine, _dir) = engine("early");
        let mic = add(&mut engine, None, SourceKind::AudioInput, "Mic");
        let desktop = add(&mut engine, None, SourceKind::AudioOutput, "Desktop");
        let guest = add(&mut engine, None, SourceKind::AudioInput, "Guest");
        engine.set_sync_offset(mic, -200).unwrap();
        engine.set_sync_offset(desktop, 100).unwrap();
        assert!(engine.set_sync_offset(guest, -951).is_err());
        let delays = |engine: &Engine| -> Vec<usize> {
            let spec = audio_spec(&engine.doc, &|_| true, &|filter| engine.plugins.of(filter));
            spec.channels.iter().map(|channel| channel.delay).collect()
        };
        // The mic 200 ms early: the others 200 ms later than their own offsets. 1 ms is 48 frames.
        assert_eq!(delays(&engine), [0, 300 * 48, 200 * 48]);

        // A channel that does not sound still counts, so the others do not move with the scene.
        let scene = engine.snapshot().studio.program_scene;
        let early = add(&mut engine, Some(scene), SourceKind::AudioInput, "Early");
        engine.set_sync_offset(early, -950).unwrap();
        let spec = audio_spec(&engine.doc, &|source| source.id != early, &|filter| {
            engine.plugins.of(filter)
        });
        let delays: Vec<usize> = spec.channels.iter().map(|channel| channel.delay).collect();
        assert_eq!(delays, [750 * 48, 1050 * 48, 950 * 48]);
    }

    #[test]
    fn the_app_decides_whether_widgets_that_sound_are_monitored_and_how_loud() {
        let (mut engine, _dir) = engine("widgets");
        let scene = engine.snapshot().studio.program_scene;
        let mut widget = |widget, name: &str| {
            let new = NewSource {
                kind: SourceKind::Browser,
                name: name.into(),
                settings: Map::new(),
                tipgg_widget: Some(widget),
            };
            engine.create_source(Some(scene), new).unwrap()
        };
        let alert = widget(TipggWidget::TipAlert, "Alert");
        widget(TipggWidget::Mediashare, "Mediashare");
        add(&mut engine, None, SourceKind::AudioInput, "Mic");
        engine
            .set_monitoring(alert, Monitoring::MonitorAndOutput)
            .unwrap();
        engine.set_volume(alert, 0.5).unwrap();
        let routed = |hear: Option<bool>| {
            let mut spec = audio_spec(&engine.doc, &|_| true, &|filter| engine.plugins.of(filter));
            spec.route_monitor(false, hear);
            spec.widget_volumes(|widget| match widget {
                TipggWidget::TipAlert => 0.5,
                _ => 0.25,
            });
            spec.channels
                .iter()
                .map(|channel| (channel.monitor, channel.in_mix, channel.gain))
                .collect::<Vec<_>>()
        };
        // Until the app says, each channel's own monitoring; the volumes go on top of the faders
        // and leave the microphone alone.
        let mic_channel = (false, true, 1.0);
        assert_eq!(
            routed(None),
            [(true, true, 0.25), (false, true, 0.25), mic_channel]
        );
        assert_eq!(
            routed(Some(true)),
            [(true, true, 0.25), (true, true, 0.25), mic_channel]
        );
        // Off: viewers still hear them, the user does not.
        assert_eq!(
            routed(Some(false)),
            [(false, true, 0.25), (false, true, 0.25), mic_channel]
        );
        assert_eq!(
            engine.snapshot().sources[0].audio.unwrap().monitoring,
            Monitoring::MonitorAndOutput
        );
    }

    #[test]
    fn a_channel_gets_its_enabled_audio_filters_in_order() {
        let (mut engine, _dir) = engine("filters");
        let mic = add(&mut engine, None, SourceKind::AudioInput, "Mic");
        let mut filter = |kind, name: &str, settings: serde_json::Value| {
            let new = crate::NewFilter {
                kind,
                name: name.into(),
                settings: settings.as_object().cloned().unwrap(),
            };
            engine.add_filter(mic, new).unwrap()
        };
        let gain = filter(FilterKind::Gain, "Gain", json!({ "db": 6 }));
        let gate = filter(FilterKind::NoiseGate, "Gate", json!({}));
        let limiter = filter(FilterKind::Limiter, "Limiter", json!({ "threshold": -99 }));
        engine.set_filter_enabled(mic, gate, false).unwrap();
        engine.move_filter(mic, limiter, 0).unwrap();

        let spec = audio_spec(&engine.doc, &|_| true, &|filter| engine.plugins.of(filter));
        let filters = &spec.channels[0].filters;
        // The disabled gate is left out; the limiter moved first and its threshold is clamped.
        assert_eq!(
            filters,
            &[
                FilterSpec {
                    id: limiter,
                    params: Params::Limiter {
                        threshold: -60.0,
                        release: 60.0
                    }
                },
                FilterSpec {
                    id: gain,
                    params: Params::Gain { db: 6.0 }
                },
            ]
        );
    }
}
