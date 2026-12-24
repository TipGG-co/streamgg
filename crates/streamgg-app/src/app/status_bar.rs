//! The status bar under every studio screen: connection health and stream rate,
//! the stream and recording clocks, the app's CPU use, the frames the engine draws against the
//! configured rate and the space left for recordings. Numbers come from `services::stats` once a
//! second; one it cannot give reads "—". The warnings are in words as well as colour: a muted
//! microphone picks up a voice while live or recording (unless push-to-talk is on, which mutes it
//! on purpose), drawing a frame takes longer than the frame rate leaves, the video is encoded on
//! the CPU while an output runs, and the disk is nearly full. While recording, the recording
//! clock says when it is paused (and stands still), and the disk cell about how long the free
//! space lasts at the recording's bitrate.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    Anchor, AnyElement, Context, Entity, Hsla, InteractiveElement, IntoElement, ParentElement,
    Render, SharedString, StatefulInteractiveElement as _, Styled, Subscription, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::popover::Popover;
use gpui_component::{h_flex, v_flex};
use streamgg_engine::OutputNotice;

use crate::components::format::{format_bytes, format_clock};
use crate::components::icon;
use crate::components::settings_mirror::SettingsMirror;
use crate::i18n::{t, t_args};
use crate::screens::go_live::{Session, is_running};
use crate::services::handle::{AppHandle, ServiceEvents};
use crate::services::settings::{RecordingQuality, VideoEncoder};
use crate::services::stats::StudioStats;
use crate::state::EngineState;
use crate::theme::{MONO, Palette};

/// Dropped frames as a share of the frames sent: up to this is a good connection, up to `POOR` a
/// fair one.
const GOOD: f32 = 0.005;
const POOR: f32 = 0.02;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    Off,
    Good,
    Fair,
    Poor,
}

impl Health {
    fn key(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Good => "good",
            Self::Fair => "fair",
            Self::Poor => "poor",
        }
    }
}

pub fn connection_health(streaming: bool, dropped: u32, sent: u32) -> Health {
    if !streaming {
        return Health::Off;
    }
    let total = sent + dropped;
    let share = if total == 0 {
        0.
    } else {
        dropped as f32 / total as f32
    };
    if share <= GOOD {
        Health::Good
    } else if share <= POOR {
        Health::Fair
    } else {
        Health::Poor
    }
}

/// Whether drawing does not keep up: the median time the engine took for a frame is over the time
/// one frame has at `fps` frames a second.
pub fn over_budget(render_ms: Option<f32>, fps: Option<u8>) -> bool {
    match (render_ms, fps) {
        (Some(ms), Some(fps)) if fps > 0 => ms > 1000. / f32::from(fps),
        _ => false,
    }
}

/// About how many seconds of recording `free` bytes hold at `kbps` (video and audio together),
/// in whole minutes; `None` without a bitrate.
pub fn recording_time_left(free: u64, kbps: u32) -> Option<u64> {
    let bytes_a_second = u64::from(kbps) * 1000 / 8;
    let seconds = free.checked_div(bytes_a_second)?;
    Some(seconds / 60 * 60)
}

/// Free space under which recordings have little room left (well under an hour at a high bitrate),
/// and under which they are about to stop.
const DISK_LOW: u64 = 5 << 30;
const DISK_FULL: u64 = 1 << 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskRoom {
    Fine,
    Low,
    Full,
}

pub fn disk_room(free: u64) -> DiskRoom {
    if free < DISK_FULL {
        DiskRoom::Full
    } else if free < DISK_LOW {
        DiskRoom::Low
    } else {
        DiskRoom::Fine
    }
}

/// Frames lost while streaming, by cause, in the order the popover lists them.
fn causes(stats: &StudioStats) -> [(&'static str, u32); 4] {
    [
        ("network", stats.dropped_frames),
        ("encoder", stats.skipped_frames),
        ("bitrateHeld", stats.held_frames),
        ("render", stats.late_frames),
    ]
}

pub fn lost_frames(stats: &StudioStats) -> u32 {
    causes(stats).iter().map(|(_, count)| count).sum()
}

/// The muted microphones that hear a voice while the stream or a recording runs: the ones the
/// user may have forgotten to unmute. None while push-to-talk is on, which mutes them on purpose.
pub fn forgotten_mics(
    stats: Option<&StudioStats>,
    cx: &mut gpui::App,
) -> Vec<streamgg_engine::SourceId> {
    let outputs = EngineState::global(cx).outputs.read(cx).outputs;
    let push_to_talk = SettingsMirror::global(cx)
        .read(cx)
        .settings
        .as_ref()
        .is_some_and(|settings| settings.audio.push_to_talk);
    let running = is_running(outputs.stream) || is_running(outputs.recording);
    match stats {
        Some(stats) if running && !push_to_talk => stats.muted_mics.clone(),
        _ => Vec::new(),
    }
}

pub struct StatusBar {
    session: Entity<Session>,
    settings: Entity<SettingsMirror>,
    stats: Option<StudioStats>,
    details_open: bool,
    _subscriptions: Vec<Subscription>,
}

impl StatusBar {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let session = Session::global(cx);
        let settings = SettingsMirror::global(cx);
        let outputs = EngineState::global(cx).outputs.clone();
        let mut subscriptions = vec![
            cx.observe(&session, |_, _, cx| cx.notify()),
            cx.observe(&settings, |_, _, cx| cx.notify()),
            cx.observe(&outputs, |_, _, cx| cx.notify()),
        ];
        // The stats arrive once a second while the media backend runs, which also ticks the clocks.
        if let Some(events) = AppHandle::try_global(cx).map(|app| app.events().clone()) {
            subscriptions.push(cx.subscribe(
                &events,
                |this, _: Entity<ServiceEvents>, stats: &StudioStats, cx| {
                    this.stats = Some(stats.clone());
                    cx.notify();
                },
            ));
        }
        Self {
            session,
            settings,
            stats: None,
            details_open: false,
            _subscriptions: subscriptions,
        }
    }

    #[cfg(test)]
    pub fn set_stats(&mut self, stats: StudioStats, cx: &mut Context<Self>) {
        self.stats = Some(stats);
        cx.notify();
    }

    /// While streaming: health, rate and lost frames, as a button whose popover splits the frames
    /// by cause with what to do about each, and says when the video bitrate is lowered.
    fn stream_details(
        &self,
        health: Health,
        configured: Option<u32>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let p = *Palette::global(cx);
        let stats = self.stats.clone();
        let mut label = t(cx, &format!("common.statusBar.connection.{}", health.key())).to_string();
        if let Some(stats) = &stats {
            let kbps = stats.stream_kbps.round() as i64;
            label += &format!(
                " · {}",
                t_args(cx, "common.statusBar.kbps", &[("kbps", &kbps)])
            );
            let lost = lost_frames(stats);
            if lost > 0 {
                label += &format!(
                    " · {}",
                    t_args(cx, "common.statusBar.dropped", &[("count", &lost)])
                );
            }
        }
        let lost_key = |key: &str| t(cx, &format!("common.statusBar.lost.{key}"));
        let mut rows = v_flex().gap(px(4.)).child(
            div()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child(lost_key("title")),
        );
        let counts = stats.as_ref().map(causes);
        for (index, cause) in ["network", "encoder", "bitrateHeld", "render"]
            .into_iter()
            .enumerate()
        {
            let count: SharedString = counts
                .map(|counts| counts[index].1.to_string().into())
                .unwrap_or("—".into());
            rows = rows.child(
                v_flex()
                    .child(
                        h_flex().justify_between().child(lost_key(cause)).child(
                            div()
                                .debug_selector(move || format!("lost-{cause}"))
                                .child(count),
                        ),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.text_soft)
                            .child(lost_key(&format!("{cause}Help"))),
                    ),
            );
        }
        if let Some(stats) = stats.filter(|stats| stats.video_kbps > 0) {
            let lowered = configured.is_some_and(|configured| stats.video_kbps < configured);
            rows = rows.child(
                v_flex()
                    .mt(px(4.))
                    .pt(px(8.))
                    .border_t_1()
                    .border_color(p.border)
                    .child(t_args(
                        cx,
                        "common.statusBar.lost.bitrate",
                        &[("kbps", &stats.video_kbps)],
                    ))
                    .when(lowered, |this| {
                        this.child(
                            div()
                                .debug_selector(|| "bitrate-lowered".into())
                                .text_size(px(12.))
                                .text_color(p.text_soft)
                                .child(t_args(
                                    cx,
                                    "common.statusBar.lost.lowered",
                                    &[("configured", &configured.unwrap_or_default())],
                                )),
                        )
                    }),
            );
        }
        Popover::new("stream-details")
            .anchor(Anchor::BottomLeft)
            .open(self.details_open)
            .on_open_change(cx.listener(|this, open: &bool, _, cx| {
                this.details_open = *open;
                cx.notify();
            }))
            .trigger(
                Button::new("stream-details-button")
                    .ghost()
                    .compact()
                    .label(label)
                    .tooltip(t(cx, "common.statusBar.lost.open"))
                    .debug_selector(|| "stream-details".into())
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.details_open = true;
                        cx.notify();
                    })),
            )
            .child(div().w(px(360.)).p(px(12.)).child(rows))
            .into_any_element()
    }
}

fn cell(p: &Palette) -> gpui::Div {
    h_flex()
        .h_full()
        .items_center()
        .gap(px(8.))
        .px(px(16.))
        .border_l_1()
        .border_color(p.border)
}

impl Render for StatusBar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let mirror = EngineState::global(cx).outputs.read(cx).clone();
        let (streaming, recording) = (
            is_running(mirror.outputs.stream),
            is_running(mirror.outputs.recording),
        );
        let settings = self.settings.read(cx).settings.clone();
        let target_fps = settings.as_ref().map(|settings| settings.video.fps);
        let configured = settings
            .as_ref()
            .map(|settings| settings.output.video_bitrate_kbps);
        let chosen_software = settings
            .as_ref()
            .is_some_and(|settings| settings.output.video_encoder == VideoEncoder::X264);
        let fell_back =
            mirror.report.notices.iter().any(|notice| {
                matches!(notice, OutputNotice::EncoderFallback { software: true, .. })
            });
        let software = ((streaming || recording) && chosen_software) || fell_back;
        let stats = self.stats.clone();
        let render_ms = stats.as_ref().and_then(|stats| stats.render_ms);
        let slow = over_budget(render_ms, target_fps);
        let session = self.session.read(cx);
        let stream_seconds = session.stream.elapsed(streaming).unwrap_or(0);
        let record_seconds = session.recording.elapsed(recording).unwrap_or(0);
        let health = connection_health(
            streaming,
            stats.as_ref().map_or(0, |stats| stats.dropped_frames),
            stats.as_ref().map_or(0, |stats| stats.sent_frames),
        );
        let (lit, color): (usize, Hsla) = match health {
            Health::Off => (0, p.border_strong),
            Health::Good => (4, p.accent),
            Health::Fair => (3, p.pending),
            Health::Poor => (1, p.danger),
        };
        let dash = || SharedString::from("—");
        let on = |running: bool| if running { p.text } else { p.text_3 };

        let bars = h_flex()
            .h(px(12.))
            .items_end()
            .gap(px(2.))
            .children((1..=4).map(|bar| {
                div().w(px(3.)).h(px(3. * bar as f32)).bg(if bar <= lit {
                    color
                } else {
                    p.border_strong
                })
            }));
        let cpu = stats
            .as_ref()
            .and_then(|stats| stats.cpu_percent)
            .map_or_else(dash, |cpu| format!("{cpu:.1}%").into());
        let fps = stats
            .as_ref()
            .and_then(|stats| stats.fps)
            .map_or_else(dash, |fps| format!("{fps:.2}").into());
        let target = target_fps.map_or_else(dash, |fps| format!("{fps:.2}").into());
        let muted_mic = !forgotten_mics(stats.as_ref(), cx).is_empty();
        let disk_free = stats.as_ref().and_then(|stats| stats.disk_free_bytes);
        let recording_paused = recording && mirror.outputs.recording_paused;
        // The recording's bitrate, as the engine sets it from these settings: a higher quality
        // is a multiple of the stream's video bitrate.
        let recording_kbps = settings.as_ref().map(|settings| {
            let output = &settings.output;
            let times = match output.recording_quality {
                RecordingQuality::SameAsStream => 1,
                RecordingQuality::High => 3,
                RecordingQuality::NearLossless => 8,
            };
            output.video_bitrate_kbps * times + u32::from(output.audio_bitrate_kbps)
        });
        let time_left = disk_free
            .zip(recording_kbps)
            .filter(|_| recording)
            .and_then(|(free, kbps)| recording_time_left(free, kbps));
        let room = disk_free.map_or(DiskRoom::Fine, disk_room);
        let disk_color = match room {
            DiskRoom::Fine => p.text,
            DiskRoom::Low => p.pending,
            DiskRoom::Full => p.danger,
        };

        h_flex()
            .id("status-bar")
            .debug_selector(|| "status-bar".into())
            .h(px(28.))
            .flex_none()
            .items_center()
            .justify_end()
            .overflow_x_scroll()
            .border_t_1()
            .border_color(p.border)
            .bg(p.ground)
            .font_family(MONO)
            .text_size(px(12.))
            .text_color(p.text_soft)
            .whitespace_nowrap()
            .when(muted_mic, |this| {
                this.child(
                    cell(&p).child(
                        h_flex()
                            .debug_selector(|| "muted-mic".into())
                            .gap(px(6.))
                            .text_color(p.danger)
                            .child(icon("warning", 14.))
                            .child(t(cx, "common.statusBar.mutedMic")),
                    ),
                )
            })
            .child(cell(&p).child(bars).when(streaming, |this| {
                this.child(self.stream_details(health, configured, cx))
            }))
            .child(
                cell(&p)
                    .child(icon("broadcast", 14.).text_color(on(streaming)))
                    .child(
                        div()
                            .text_color(on(streaming))
                            .child(format_clock(stream_seconds)),
                    ),
            )
            .child(
                cell(&p)
                    .child(div().size(px(12.)).rounded_full().bg(
                        if recording && !recording_paused {
                            p.danger
                        } else {
                            p.text_3
                        },
                    ))
                    .child(
                        div()
                            .debug_selector(|| "status-recording-clock".into())
                            .text_color(on(recording))
                            .child(format_clock(record_seconds)),
                    )
                    .when(recording_paused, |this| {
                        this.child(
                            div()
                                .debug_selector(|| "recording-paused".into())
                                .text_color(p.pending)
                                .child(t(cx, "common.statusBar.paused")),
                        )
                    }),
            )
            .child(
                cell(&p).child(
                    div()
                        .debug_selector(|| "status-cpu".into())
                        .text_color(p.text)
                        .child(format!("{} {cpu}", t(cx, "common.statusBar.cpu"))),
                ),
            )
            .child(
                cell(&p)
                    .child(
                        div()
                            .debug_selector(|| "status-disk".into())
                            .text_color(disk_color)
                            .child(t_args(
                                cx,
                                "common.statusBar.disk",
                                &[(
                                    "free",
                                    &disk_free.map_or_else(
                                        || "—".to_owned(),
                                        |free| format_bytes(free.try_into().unwrap_or(i64::MAX)),
                                    ),
                                )],
                            )),
                    )
                    .when_some(time_left, |this, seconds| {
                        this.child(
                            div()
                                .id("recording-time-left")
                                .debug_selector(|| "recording-time-left".into())
                                .text_color(disk_color)
                                .tooltip({
                                    let help = t(cx, "common.statusBar.timeLeftHelp");
                                    move |window, cx| {
                                        gpui_component::tooltip::Tooltip::new(help.clone())
                                            .build(window, cx)
                                    }
                                })
                                .child(t_args(
                                    cx,
                                    "common.statusBar.timeLeft",
                                    &[("time", &format_clock(seconds))],
                                )),
                        )
                    })
                    .when(room != DiskRoom::Fine, |this| {
                        let key = if room == DiskRoom::Full {
                            "common.statusBar.diskFull"
                        } else {
                            "common.statusBar.diskLow"
                        };
                        this.child(
                            div()
                                .debug_selector(|| "disk-low".into())
                                .text_color(disk_color)
                                .child(t(cx, key)),
                        )
                    }),
            )
            .child(
                cell(&p)
                    .child(
                        div()
                            .debug_selector(|| "status-fps".into())
                            .text_color(p.text)
                            .child(format!(
                                "{fps} / {target} {}",
                                t(cx, "common.statusBar.fps")
                            )),
                    )
                    .when(slow, |this| {
                        let ms = format!("{:.1}", render_ms.unwrap_or_default());
                        let budget = format!("{:.1}", 1000. / f32::from(target_fps.unwrap_or(1)));
                        this.child(
                            div()
                                .debug_selector(|| "over-budget".into())
                                .text_color(p.pending)
                                .child(t_args(
                                    cx,
                                    "common.statusBar.overBudget",
                                    &[("ms", &ms), ("budget", &budget)],
                                )),
                        )
                    }),
            )
            .when(software, |this| {
                this.child(
                    cell(&p).child(
                        div()
                            .debug_selector(|| "software-encoder".into())
                            .text_color(p.pending)
                            .child(t(cx, "common.statusBar.softwareEncoder")),
                    ),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rates_the_connection_by_the_share_of_frames_dropped_only_while_streaming() {
        assert_eq!(connection_health(false, 500, 1000), Health::Off);
        assert_eq!(connection_health(true, 0, 0), Health::Good);
        assert_eq!(connection_health(true, 5, 995), Health::Good);
        assert_eq!(connection_health(true, 10, 990), Health::Fair);
        assert_eq!(connection_health(true, 30, 970), Health::Poor);
    }

    #[test]
    fn counts_the_frames_lost_to_every_cause_together() {
        let stats = StudioStats {
            dropped_frames: 1,
            skipped_frames: 2,
            held_frames: 3,
            late_frames: 4,
            ..StudioStats::default()
        };
        assert_eq!(lost_frames(&stats), 10);
    }

    #[test]
    fn is_over_the_frame_budget_when_drawing_takes_longer_than_the_frame_rate_leaves() {
        assert!(over_budget(Some(17.), Some(60)));
        assert!(!over_budget(Some(16.), Some(60)));
        assert!(!over_budget(None, Some(60)));
        assert!(!over_budget(Some(17.), None));
        assert!(!over_budget(Some(17.), Some(0)));
    }
}

#[cfg(test)]
mod view_tests {
    use gpui::TestAppContext;
    use streamgg_engine::OutputState;

    use super::*;
    use crate::components::testing::start;

    #[gpui::test]
    fn reads_dashes_until_numbers_come_then_warns_in_words(cx: &mut TestAppContext) {
        let dir = start(cx, "status-bar");
        let (bar, cx) = cx.add_window_view(|_, cx| StatusBar::new(cx));
        assert!(cx.debug_bounds("status-cpu").is_some());
        assert!(cx.debug_bounds("over-budget").is_none());
        assert!(
            cx.debug_bounds("stream-details").is_none(),
            "only while streaming"
        );
        bar.update(cx, |bar, cx| {
            bar.set_stats(
                StudioStats {
                    cpu_percent: Some(4.2),
                    fps: Some(58.),
                    render_ms: Some(30.),
                    ..StudioStats::default()
                },
                cx,
            )
        });
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("over-budget").is_some(),
            "30 ms a frame is over 60 fps' budget"
        );
        assert!(cx.debug_bounds("software-encoder").is_none());

        cx.update(|_, cx| {
            let outputs = EngineState::global(cx).outputs.clone();
            outputs.update(cx, |mirror, cx| {
                mirror.outputs.stream = OutputState::Active;
                mirror.report.notices = vec![OutputNotice::EncoderFallback {
                    used: "x264".into(),
                    software: true,
                }];
                cx.notify();
            })
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("software-encoder").is_some());
        assert!(cx.debug_bounds("stream-details").is_some());
        let _ = std::fs::remove_dir_all(dir);
    }
    #[gpui::test]
    fn warns_of_a_muted_mic_that_hears_a_voice_while_recording_and_of_a_nearly_full_disk(
        cx: &mut TestAppContext,
    ) {
        let dir = start(cx, "status-bar-mic-disk");
        let (bar, cx) = cx.add_window_view(|_, cx| StatusBar::new(cx));
        let stats = |free: u64| StudioStats {
            disk_free_bytes: Some(free),
            muted_mics: vec![streamgg_engine::SourceId(1)],
            ..StudioStats::default()
        };
        bar.update(cx, |bar, cx| bar.set_stats(stats(3 << 30), cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("status-disk").is_some());
        assert!(cx.debug_bounds("disk-low").is_some(), "3 GiB is little");
        assert!(
            cx.debug_bounds("muted-mic").is_none(),
            "a muted mic off air is no mistake"
        );

        cx.update(|_, cx| {
            let outputs = EngineState::global(cx).outputs.clone();
            outputs.update(cx, |mirror, cx| {
                mirror.outputs.recording = OutputState::Active;
                cx.notify();
            })
        });
        bar.update(cx, |bar, cx| bar.set_stats(stats(100 << 30), cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("muted-mic").is_some());
        assert!(cx.debug_bounds("disk-low").is_none(), "100 GiB is plenty");

        // Push-to-talk keeps the mic muted on purpose between presses.
        cx.update(|_, cx| {
            SettingsMirror::global(cx).update(cx, |mirror, cx| {
                let mut settings = mirror.settings.clone().unwrap_or_default();
                settings.audio.push_to_talk = true;
                mirror.settings = Some(settings);
                cx.notify();
            })
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("muted-mic").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn a_paused_recording_says_so_and_the_disk_says_how_long_it_lasts(cx: &mut TestAppContext) {
        let dir = start(cx, "status-bar-recording");
        let (bar, cx) = cx.add_window_view(|_, cx| StatusBar::new(cx));
        let stats = StudioStats {
            disk_free_bytes: Some(100 << 30),
            ..StudioStats::default()
        };
        bar.update(cx, |bar, cx| bar.set_stats(stats, cx));
        cx.run_until_parked();
        assert!(
            cx.debug_bounds("recording-time-left").is_none(),
            "only while recording"
        );
        assert!(cx.debug_bounds("recording-paused").is_none());
        cx.update(|_, cx| {
            SettingsMirror::global(cx).update(cx, |mirror, cx| {
                mirror.settings = Some(Default::default());
                cx.notify();
            });
            let outputs = EngineState::global(cx).outputs.clone();
            outputs.update(cx, |mirror, cx| {
                mirror.outputs.recording = OutputState::Active;
                mirror.outputs.recording_paused = true;
                cx.notify();
            })
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("recording-time-left").is_some());
        assert!(cx.debug_bounds("recording-paused").is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_time_left_is_the_free_space_at_the_recordings_bitrate_in_whole_minutes() {
        // 6000 + 160 kb/s is 770 000 bytes a second: 100 GiB hold 38 h 44 min.
        assert_eq!(recording_time_left(100 << 30, 6160), Some(139_440));
        assert_eq!(recording_time_left(1 << 20, 6160), Some(0));
        assert_eq!(recording_time_left(100 << 30, 0), None);
    }

    #[test]
    fn the_disk_is_low_under_5_gib_and_full_under_1_gib() {
        assert_eq!(disk_room(6 << 30), DiskRoom::Fine);
        assert_eq!(disk_room(5 << 30), DiskRoom::Fine);
        assert_eq!(disk_room((5 << 30) - 1), DiskRoom::Low);
        assert_eq!(disk_room((1 << 30) - 1), DiskRoom::Full);
    }
}
