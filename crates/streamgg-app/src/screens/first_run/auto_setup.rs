//! First run, step 3, also opened from Settings › General. Asks the engine which
//! encoders work here, measures the upload speed and proposes output settings; nothing is saved
//! until the user applies them.

use gpui::{
    Context, Entity, InteractiveElement, IntoElement, ParentElement, Render, SharedString, Styled,
    Subscription, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants};
use gpui_component::{Disableable as _, h_flex, v_flex};
use streamgg_engine::Encoder;

use super::frame::frame;
use super::{Page, Route};
use crate::app::navigate;
use crate::components::error_text::error_text;
use crate::components::platform_rows::PlatformsMirror;
use crate::components::settings_mirror::SettingsMirror;
use crate::components::states::loading;
use crate::components::tipgg::run_async;
use crate::i18n::{t, t_args};
use crate::screens::settings;
use crate::services::engine::EngineService;
use crate::services::handle::AppHandle;
use crate::services::platforms::{Platform, PlatformStatus};
use crate::services::settings::{
    self as service, EncoderPreset, SectionSettings, Size, StreamService, VideoEncoder,
};
use crate::services::upload_test;
use crate::theme::{CONTROL_HEIGHT, Palette};

/// The most H.264 video bitrate each platform takes at 1080p60, in kbps:
/// - YouTube recommends 12 Mbps or more at 1080p60 ("Choose live encoder settings, bitrates, and
///   resolutions", https://support.google.com/youtube/answer/2853702; its table names 12 and 17 Mbps
///   for 1080p60, the higher for H.264). The lower of the two is taken.
/// - Twitch asks for 6000 kbps at 1080p60 and no more ("Broadcasting Guidelines",
///   https://help.twitch.tv/s/article/broadcasting-guidelines).
/// - The others (TikTok, Facebook, Kick, Restream, a custom server) publish no higher figure that
///   holds for every account: 6000 kbps, what every one of them takes.
fn platform_cap(service: StreamService) -> u32 {
    match service {
        StreamService::Youtube => 12_000,
        _ => 6000,
    }
}

const USUAL_CAP: u32 = 6000;

/// The most bitrate the platforms in `services` all take: the lowest of their caps, the usual one
/// when none.
pub fn platform_cap_of(services: &[StreamService]) -> u32 {
    services
        .iter()
        .map(|service| platform_cap(*service))
        .min()
        .unwrap_or(USUAL_CAP)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub encoder: Encoder,
    pub video_encoder: VideoEncoder,
    /// Measured upload speed; `None` when the speed test could not be reached.
    pub upload_kbps: Option<u32>,
    /// The line is too slow even for the lowest bitrate auto-setup picks.
    pub slow: bool,
    pub width: u32,
    pub height: u32,
    pub fps: u8,
    pub bitrate_kbps: u32,
    pub preset: EncoderPreset,
    /// Why the bitrate stays under what the measured upload could carry; `None` when the upload
    /// (or its absence) decided it.
    pub capped: Option<Cap>,
}

/// What holds the bitrate under 70% of the upload.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Cap {
    /// Only the OS software encoder: 3000 kbps so the CPU keeps up.
    Software,
    /// The platform streamed to that takes the least ([`platform_cap`]).
    Platform(StreamService),
    /// Nowhere to stream known yet: what every platform takes.
    Usual,
}

/// Output size and frame rate by bitrate, best first: `(width, height, fps, least kbps)`.
const TIERS: [(u32, u32, u8, u32); 4] = [
    (1920, 1080, 60, 6000),
    (1280, 720, 60, 4500),
    (1280, 720, 30, 2500),
    (854, 480, 30, 0),
];

/// What to stream with on this machine to `services`. The rule:
/// - Encoder: the engine lists hardware encoders first; one is taken when there is one, else the
///   OS software encoder.
/// - Bitrate: 70% of the measured upload in 500 kbps steps (room for spikes and everything else on
///   the line), at least 1000, and never more than the cap: 3000 kbps for the software encoder,
///   else the lowest [`platform_cap`] of `services` (6000 when none is known). Without a
///   measurement it is the cap. On a fast line the cap decides, so two fast lines get the same
///   number and a faster line can get less when it streams to a platform that takes less
///   (93 Mbps to Twitch: 6000; 84 Mbps to YouTube alone: 12000). [`Plan::capped`] says why.
/// - Size and frame rate: the best of [`TIERS`] the bitrate reaches (720p30 at most for the
///   software encoder), and with YouTube among `services` one YouTube recommends at least that
///   bitrate for, so YouTube Studio does not warn ([`settings::youtube_minimum`]): YouTube and
///   Twitch together at 6000 kbps stream 720p60, not 1080p60.
///
/// `None` when nothing can encode.
pub fn plan_for(
    encoders: &[Encoder],
    upload_kbps: Option<u32>,
    services: &[StreamService],
) -> Option<Plan> {
    let hardware = encoders.iter().find(|encoder| encoder.hardware);
    let encoder = hardware.or(encoders.first())?.clone();
    let (cap, why) = if hardware.is_some() {
        let lowest = services.iter().copied().min_by_key(|s| platform_cap(*s));
        (
            platform_cap_of(services),
            lowest.map_or(Cap::Usual, Cap::Platform),
        )
    } else {
        (3000, Cap::Software)
    };
    let budget = upload_kbps.map_or(cap, |kbps| (kbps as f64 * 0.7 / 500.).floor() as u32 * 500);
    let bitrate_kbps = cap.min(budget.max(1000));
    let (width, height, fps, _) = TIERS
        .into_iter()
        .find(|&(_, height, fps, least)| {
            (hardware.is_some() || fps == 30)
                && bitrate_kbps >= least
                && settings::youtube_minimum(services, height, fps)
                    .is_none_or(|minimum| bitrate_kbps >= minimum)
        })
        .unwrap_or(TIERS[3]);
    Some(Plan {
        capped: (budget > cap).then_some(why),
        video_encoder: if hardware.is_some() {
            VideoEncoder::HardwareH264
        } else {
            VideoEncoder::X264
        },
        upload_kbps,
        slow: budget < 1000,
        encoder,
        width,
        height,
        fps,
        bitrate_kbps,
        // H.264 even when the card also does HEVC or AV1: every platform takes H.264.
        preset: if hardware.is_some() {
            EncoderPreset::Quality
        } else {
            EncoderPreset::Performance
        },
    })
}

enum Detection {
    Detecting,
    Done {
        encoders: Vec<Encoder>,
        upload_kbps: Option<u32>,
    },
    Failed(String),
}

pub struct AutoSetup {
    settings: Entity<SettingsMirror>,
    platforms: Entity<PlatformsMirror>,
    detection: Detection,
    /// The measurement starts when this step is first drawn, not when the screen is built: the
    /// upload test is a network call and the user has not read what it is for before this step.
    detect_started: bool,
    error: Option<SharedString>,
    _subscriptions: Vec<Subscription>,
}

impl AutoSetup {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let settings = SettingsMirror::global(cx);
        let platforms = PlatformsMirror::global(cx);
        Self {
            _subscriptions: vec![
                cx.observe(&settings, |_, _, cx| cx.notify()),
                cx.observe(&platforms, |_, _, cx| cx.notify()),
            ],
            settings,
            platforms,
            detection: Detection::Detecting,
            detect_started: false,
            error: None,
        }
    }

    /// Runs the measurement again; ignored while one is running.
    fn rerun(&mut self, cx: &mut Context<Self>) {
        if matches!(self.detection, Detection::Detecting) {
            return;
        }
        self.error = None;
        self.set_detection(Detection::Detecting, cx);
        if !cfg!(test) {
            self.detect(cx);
        }
    }

    /// Which encoders work here, and how fast the upload is.
    fn detect(&mut self, cx: &mut Context<Self>) {
        // Off the UI thread: on Windows, listing the encoders makes COM calls that pump the UI
        // thread's messages, and a frame drawn in there finds the App borrowed and is lost.
        let service = EngineService::global(cx).clone();
        let encoders = cx
            .background_executor()
            .spawn(async move { service.with(|engine| engine.encoders()) });
        let answer = run_async(async { upload_test::measure().await });
        cx.spawn(async move |this, cx| {
            let encoders = encoders.await;
            let upload = answer.await.ok().flatten();
            this.update(cx, |this, cx| {
                this.set_detection(
                    match encoders {
                        Ok(encoders) => Detection::Done {
                            encoders,
                            upload_kbps: upload,
                        },
                        Err(error) => Detection::Failed(error_text(cx, &error.into())),
                    },
                    cx,
                )
            })
            .ok();
        })
        .detach();
    }

    fn set_detection(&mut self, detection: Detection, cx: &mut Context<Self>) {
        self.detection = detection;
        cx.notify();
    }

    /// Where the user streams: the destinations set up so far and the platforms linked in the step before.
    fn services(&self, cx: &gpui::App) -> Vec<StreamService> {
        let mut services: Vec<StreamService> = self
            .settings
            .read(cx)
            .destinations
            .iter()
            .flatten()
            .filter(|destination| destination.enabled)
            .map(|destination| destination.service)
            .collect();
        for account in self.platforms.read(cx).accounts.iter().flatten() {
            if matches!(account.status, PlatformStatus::Linked { .. }) {
                services.push(match account.platform {
                    Platform::Youtube => StreamService::Youtube,
                    Platform::Twitch => StreamService::Twitch,
                    Platform::Tiktok => StreamService::Tiktok,
                });
            }
        }
        services.dedup();
        services
    }

    fn plan(&self, cx: &gpui::App) -> Option<Plan> {
        match &self.detection {
            Detection::Done {
                encoders,
                upload_kbps,
            } => plan_for(encoders, *upload_kbps, &self.services(cx)),
            _ => None,
        }
    }

    /// Saves the plan, then goes to the layout step; a failure stays on this one.
    pub fn apply(&mut self, cx: &mut Context<Self>) {
        let (Some(plan), Some(values)) = (self.plan(cx), self.settings.read(cx).settings.clone())
        else {
            return;
        };
        let Some(app) = AppHandle::try_global(cx).cloned() else {
            return;
        };
        let video = service::VideoSettings {
            output_size: Size {
                width: plan.width,
                height: plan.height,
            },
            fps: plan.fps,
            ..values.video
        };
        let output = service::OutputSettings {
            video_encoder: plan.video_encoder,
            video_bitrate_kbps: plan.bitrate_kbps,
            encoder_preset: plan.preset,
            ..values.output
        };
        let saved = service::update(&app, SectionSettings::Video(video))
            .and_then(|_| service::update(&app, SectionSettings::Output(output)));
        match saved {
            Ok(_) => navigate(Route::FirstRun(Page::Layout), cx),
            Err(error) => {
                self.error = Some(t_args(
                    cx,
                    "firstRun.autoSetup.saveFailed",
                    &[("message", &error_text(cx, &error))],
                ));
                cx.notify();
            }
        }
    }
}

impl Render for AutoSetup {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !std::mem::replace(&mut self.detect_started, true) && !cfg!(test) {
            // Tests feed the detection in themselves: nothing there may wait on the network.
            self.detect(cx);
        }
        let p = *Palette::global(cx);
        let plan = self.plan(cx);
        let detecting = matches!(self.detection, Detection::Detecting);
        let body = match &self.detection {
            Detection::Detecting => t(cx, "firstRun.autoSetup.detecting"),
            Detection::Failed(message) => {
                t_args(cx, "firstRun.autoSetup.failed", &[("message", message)])
            }
            Detection::Done { .. } => match &plan {
                None => t(cx, "firstRun.autoSetup.noEncoder"),
                Some(plan) => {
                    let mut text = t(
                        cx,
                        if plan.encoder.hardware {
                            "firstRun.autoSetup.hardware"
                        } else {
                            "firstRun.autoSetup.software"
                        },
                    )
                    .to_string();
                    if plan.upload_kbps.is_none() {
                        text.push(' ');
                        text.push_str(&t(cx, "firstRun.autoSetup.uploadFailed"));
                    } else if plan.slow {
                        text.push(' ');
                        text.push_str(&t(cx, "firstRun.autoSetup.uploadSlow"));
                    }
                    text.into()
                }
            },
        };
        let row = |label: SharedString, value: SharedString| {
            h_flex()
                .justify_between()
                .p(px(12.))
                .border_b_1()
                .border_color(p.border)
                .child(label)
                .child(value)
        };
        let content = [
            v_flex()
                .gap(px(8.))
                .child(
                    div()
                        .text_size(px(30.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(t(cx, "firstRun.autoSetup.heading")),
                )
                .child(
                    div()
                        .id("auto-setup-status")
                        .debug_selector(|| "auto-setup-status".into())
                        .text_color(p.text_2)
                        .child(body),
                )
                .into_any_element(),
            if detecting {
                loading(cx, t(cx, "firstRun.autoSetup.detecting")).into_any_element()
            } else if let Some(plan) = &plan {
                v_flex()
                    .id("auto-setup-plan")
                    .debug_selector(|| "auto-setup-plan".into())
                    .border_1()
                    .border_color(p.border)
                    .bg(p.surface)
                    .child(
                        div()
                            .p(px(12.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(t(cx, "firstRun.autoSetup.checks.title")),
                    )
                    // The encoder's name comes from the OS driver: shown as text.
                    .child(row(
                        t(cx, "firstRun.autoSetup.checks.encoder"),
                        plan.encoder.name.clone().into(),
                    ))
                    .child(row(
                        t(cx, "firstRun.autoSetup.checks.upload"),
                        match plan.upload_kbps {
                            None => t(cx, "firstRun.autoSetup.checks.uploadUnknown"),
                            Some(kbps) => t_args(
                                cx,
                                "firstRun.autoSetup.checks.uploadValue",
                                &[(
                                    "mbps",
                                    &(f64::from((kbps as f32 / 100.).round() as u32) / 10.),
                                )],
                            ),
                        },
                    ))
                    .child(row(
                        t(cx, "firstRun.autoSetup.checks.video"),
                        t_args(
                            cx,
                            "firstRun.autoSetup.checks.videoValue",
                            &[
                                ("width", &plan.width),
                                ("height", &plan.height),
                                ("fps", &plan.fps),
                            ],
                        ),
                    ))
                    .child(row(
                        t(cx, "firstRun.autoSetup.checks.bitrate"),
                        t_args(
                            cx,
                            "firstRun.autoSetup.checks.bitrateValue",
                            &[("kbps", &plan.bitrate_kbps)],
                        ),
                    ))
                    .children(plan.capped.map(|cap| {
                        let kbps = &plan.bitrate_kbps;
                        div()
                            .id("auto-setup-cap")
                            .debug_selector(|| "auto-setup-cap".into())
                            .p(px(12.))
                            .text_size(px(12.))
                            .text_color(p.text_2)
                            .child(match cap {
                                Cap::Software => t_args(
                                    cx,
                                    "firstRun.autoSetup.checks.capSoftware",
                                    &[("kbps", kbps)],
                                ),
                                Cap::Usual => t_args(
                                    cx,
                                    "firstRun.autoSetup.checks.capUsual",
                                    &[("kbps", kbps)],
                                ),
                                Cap::Platform(service) => t_args(
                                    cx,
                                    "firstRun.autoSetup.checks.capPlatform",
                                    &[
                                        ("kbps", kbps),
                                        (
                                            "platform",
                                            &t(
                                                cx,
                                                &format!(
                                                    "settings.stream.destinations.services.{}",
                                                    settings::key_of(&service)
                                                ),
                                            ),
                                        ),
                                    ],
                                ),
                            })
                    }))
                    .into_any_element()
            } else {
                div().into_any_element()
            },
            div()
                .text_size(px(12.))
                .text_color(p.text_2)
                .child(t(cx, "firstRun.autoSetup.reason"))
                .into_any_element(),
            div()
                .children(self.error.clone().map(|message| {
                    div()
                        .id("auto-setup-error")
                        .debug_selector(|| "auto-setup-error".into())
                        .text_color(p.danger)
                        .child(message)
                }))
                .into_any_element(),
            h_flex()
                .gap(px(16.))
                .child(
                    Button::new("auto-setup-back")
                        .label(t(cx, "firstRun.autoSetup.back"))
                        .h(px(CONTROL_HEIGHT))
                        .debug_selector(|| "auto-setup-back".into())
                        .on_click(|_, _, cx| navigate(Route::FirstRun(Page::Platforms), cx)),
                )
                .child(div().flex_1())
                .child(
                    Button::new("auto-setup-again")
                        .label(t(cx, "firstRun.autoSetup.again"))
                        .h(px(CONTROL_HEIGHT))
                        .disabled(detecting)
                        .debug_selector(|| "auto-setup-again".into())
                        .on_click(cx.listener(|this, _, _, cx| this.rerun(cx))),
                )
                // Without a plan (still checking, or nothing to apply) the one way on is to continue unchanged.
                .child(
                    Button::new("auto-setup-next")
                        .primary()
                        .label(t(
                            cx,
                            if plan.is_some() {
                                "firstRun.autoSetup.apply"
                            } else {
                                "firstRun.autoSetup.continue"
                            },
                        ))
                        .h(px(CONTROL_HEIGHT))
                        .disabled(plan.is_some() && self.settings.read(cx).settings.is_none())
                        .debug_selector(|| "auto-setup-next".into())
                        .on_click(cx.listener(|this, _, _, cx| {
                            if this.plan(cx).is_some() {
                                this.apply(cx);
                            } else {
                                navigate(Route::FirstRun(Page::Layout), cx);
                            }
                        })),
                )
                .into_any_element(),
            Button::new("manual-settings")
                .ghost()
                .label(t(cx, "firstRun.autoSetup.manual"))
                .h(px(CONTROL_HEIGHT))
                .on_click(|_, _, cx| navigate(Route::Settings(settings::Page::Output), cx))
                .into_any_element(),
        ];
        frame(2, t(cx, "firstRun.autoSetup.skip"), content, cx).into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use gpui::{AppContext as _, Modifiers, TestAppContext};
    use streamgg_engine::Encoder;

    use super::*;
    use crate::app::{Route, Router};
    use crate::components::testing::start;
    use crate::services::db::Store;

    fn gpu() -> Encoder {
        Encoder {
            id: "gpu".into(),
            name: "Apple VideoToolbox".into(),
            hardware: true,
        }
    }

    fn os() -> Encoder {
        Encoder {
            id: "os".into(),
            name: "OS software".into(),
            hardware: false,
        }
    }

    #[test]
    fn plans_from_the_encoder_and_seventy_percent_of_the_measured_upload() {
        let plan = |encoders: &[Encoder], upload| plan_for(encoders, upload, &[]).unwrap();
        // Hardware and a fast line: 1080p60 at the usual 6000 kbps.
        let fast = plan(&[gpu(), os()], Some(50_000));
        assert_eq!(
            (
                fast.encoder.id.as_str(),
                fast.video_encoder,
                fast.height,
                fast.fps,
                fast.bitrate_kbps
            ),
            ("gpu", VideoEncoder::HardwareH264, 1080, 60, 6000)
        );
        // 7 Mbps up: 4.5 Mbps budget, 720p60.
        let seven = plan(&[gpu()], Some(7000));
        assert_eq!(
            (seven.height, seven.fps, seven.bitrate_kbps, seven.slow),
            (720, 60, 4500, false)
        );
        // 4 Mbps up: 2.5 Mbps budget, 720p30.
        let four = plan(&[gpu()], Some(4000));
        assert_eq!((four.height, four.fps, four.bitrate_kbps), (720, 30, 2500));
        // 3.5 Mbps up: 2 Mbps budget, too little for 720p: 480p30.
        let three = plan(&[gpu()], Some(3500));
        assert_eq!(
            (three.width, three.height, three.fps, three.bitrate_kbps),
            (854, 480, 30, 2000)
        );
        // Under 1.5 Mbps: the floor, flagged as slow, at 480p30.
        let slow = plan(&[gpu()], Some(1000));
        assert_eq!(
            (slow.height, slow.bitrate_kbps, slow.slow),
            (480, 1000, true)
        );
        // No measurement: the usual bitrate.
        let unknown = plan(&[gpu()], None);
        assert_eq!(
            (unknown.bitrate_kbps, unknown.upload_kbps, unknown.slow),
            (6000, None, false)
        );
        // Only the OS software encoder: 720p30 at 3000 kbps so the CPU keeps up.
        let software = plan(&[os()], Some(50_000));
        assert_eq!(
            (
                software.video_encoder,
                software.height,
                software.fps,
                software.bitrate_kbps,
                software.preset
            ),
            (
                VideoEncoder::X264,
                720,
                30,
                3000,
                EncoderPreset::Performance
            )
        );
        let slow_software = plan(&[os()], Some(3000));
        assert_eq!(
            (
                slow_software.height,
                slow_software.fps,
                slow_software.bitrate_kbps
            ),
            (480, 30, 2000)
        );
        assert!(
            plan_for(&[], Some(50_000), &[]).is_none(),
            "nothing can encode"
        );
    }

    #[test]
    fn takes_as_much_bitrate_as_every_platform_streamed_to_takes() {
        use StreamService::*;
        assert_eq!(platform_cap_of(&[]), 6000);
        assert_eq!(platform_cap_of(&[Youtube]), 12_000);
        assert_eq!(platform_cap_of(&[Twitch]), 6000);
        assert_eq!(platform_cap_of(&[Kick, Tiktok, CustomRtmp]), 6000);
        assert_eq!(platform_cap_of(&[Youtube, Twitch]), 6000);
        let youtube = plan_for(&[gpu()], Some(50_000), &[Youtube]).unwrap();
        assert_eq!(
            (youtube.height, youtube.fps, youtube.bitrate_kbps),
            (1080, 60, 12_000)
        );
        assert_eq!(
            plan_for(&[gpu()], Some(12_000), &[Youtube])
                .unwrap()
                .bitrate_kbps,
            8000
        );
        // YouTube and Twitch: Twitch's 6000, at 720p60 since YouTube wants 6800 for 1080p60.
        let both = plan_for(&[gpu()], Some(50_000), &[Youtube, Twitch]).unwrap();
        assert_eq!(
            (both.height, both.fps, both.bitrate_kbps, both.capped),
            (720, 60, 6000, Some(Cap::Platform(Twitch)))
        );
        assert_eq!(
            plan_for(&[os()], Some(50_000), &[Youtube])
                .unwrap()
                .bitrate_kbps,
            3000
        );
    }

    #[test]
    fn a_fast_line_gets_the_cap_and_says_which_one() {
        use StreamService::*;
        let plan = |encoders: &[Encoder], upload, services: &[StreamService]| {
            let plan = plan_for(encoders, Some(upload), services).unwrap();
            (plan.bitrate_kbps, plan.height, plan.fps, plan.capped)
        };
        // The two reports: the faster line streams to less because of where it streams.
        assert_eq!(
            plan(&[gpu()], 93_100, &[]),
            (6000, 1080, 60, Some(Cap::Usual))
        );
        assert_eq!(
            plan(&[gpu()], 93_100, &[Twitch]),
            (6000, 1080, 60, Some(Cap::Platform(Twitch)))
        );
        assert_eq!(
            plan(&[gpu()], 83_600, &[Youtube]),
            (12_000, 1080, 60, Some(Cap::Platform(Youtube)))
        );
        assert_eq!(
            plan(&[gpu()], 83_600, &[Kick]),
            (6000, 1080, 60, Some(Cap::Platform(Kick)))
        );
        assert_eq!(
            plan(&[os()], 93_100, &[Youtube]),
            (3000, 720, 30, Some(Cap::Software))
        );
        // The upload decides: no cap to explain.
        assert_eq!(plan(&[gpu()], 12_000, &[Youtube]), (8000, 1080, 60, None));
        assert_eq!(plan(&[gpu()], 7000, &[Twitch]), (4500, 720, 60, None));
        assert_eq!(plan(&[os()], 3000, &[]), (2000, 480, 30, None));
        // Exactly the cap: the upload and the cap agree, nothing is held back.
        assert_eq!(plan(&[gpu()], 8600, &[Twitch]), (6000, 1080, 60, None));
        // 7000 kbps to YouTube: over its 6800 for 1080p60.
        assert_eq!(plan(&[gpu()], 10_000, &[Youtube]), (7000, 1080, 60, None));
        // 6500 kbps to YouTube: under its 6800 for 1080p60, so 720p60.
        assert_eq!(plan(&[gpu()], 9300, &[Youtube]), (6500, 720, 60, None));
        // 2500 kbps to YouTube: under its 2750 for 720p30, so 480p30.
        assert_eq!(plan(&[gpu()], 4000, &[Youtube]), (2500, 480, 30, None));
        assert!(
            plan_for(&[gpu()], None, &[Twitch])
                .unwrap()
                .capped
                .is_none(),
            "without a measurement the cap is a guess, not a limit"
        );
    }

    #[test]
    fn the_plan_is_worded_from_the_catalogue() {
        let words = crate::i18n::I18n::new(crate::i18n::Locale::En);
        assert_eq!(
            words.format("firstRun.autoSetup.checks.bitrateValue", &[("kbps", &4500)]),
            "4500 kbps"
        );
        assert_eq!(
            words.format("firstRun.autoSetup.checks.uploadValue", &[("mbps", &7.5)]),
            "7.5 Mbps"
        );
        assert_eq!(
            words.format(
                "firstRun.autoSetup.checks.videoValue",
                &[("width", &1280), ("height", &720), ("fps", &60)]
            ),
            "1280×720 · 60 fps"
        );
    }

    #[gpui::test]
    fn measures_only_once_this_step_is_drawn(cx: &mut TestAppContext) {
        let dir = start(cx, "auto-setup-lazy");
        // First run builds every step up front; the Welcome step never draws this one.
        let setup = cx.new(AutoSetup::new);
        assert!(!setup.read_with(cx, |setup, _| setup.detect_started));
        let (setup, cx) = cx.add_window_view(|_, cx| AutoSetup::new(cx));
        cx.run_until_parked();
        assert!(setup.read_with(cx, |setup, _| setup.detect_started));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn shows_the_plan_and_saves_it_on_apply(cx: &mut TestAppContext) {
        let dir = start(cx, "auto-setup-apply");
        let (setup, cx) = cx.add_window_view(|_, cx| AutoSetup::new(cx));
        cx.simulate_resize(gpui::size(px(1400.), px(3000.)));
        assert!(cx.debug_bounds("loading").is_some(), "detecting");
        assert!(cx.debug_bounds("auto-setup-plan").is_none());
        setup.update(cx, |setup, cx| {
            setup.set_detection(
                Detection::Done {
                    encoders: vec![gpu(), os()],
                    upload_kbps: Some(7000),
                },
                cx,
            )
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("auto-setup-plan").is_some());
        assert!(
            cx.debug_bounds("auto-setup-cap").is_none(),
            "the upload decided"
        );
        // A fast line: the bitrate is the cap, and the plan says why.
        setup.update(cx, |setup, cx| {
            setup.set_detection(
                Detection::Done {
                    encoders: vec![gpu()],
                    upload_kbps: Some(93_100),
                },
                cx,
            )
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("auto-setup-cap").is_some());
        setup.update(cx, |setup, cx| {
            setup.set_detection(
                Detection::Done {
                    encoders: vec![gpu(), os()],
                    upload_kbps: Some(7000),
                },
                cx,
            )
        });
        cx.run_until_parked();
        let next = cx.debug_bounds("auto-setup-next").unwrap();
        cx.simulate_click(next.center(), Modifiers::none());
        let saved = cx.update(|_, cx| AppHandle::global(cx).state::<Store>().settings().unwrap());
        assert_eq!(
            (
                saved.video.output_size.width,
                saved.video.output_size.height,
                saved.video.fps
            ),
            (1280, 720, 60)
        );
        assert_eq!(
            (saved.output.video_encoder, saved.output.video_bitrate_kbps),
            (VideoEncoder::HardwareH264, 4500)
        );
        assert_eq!(
            cx.read(|cx| Router::global(cx).read(cx).main_route()),
            Route::FirstRun(Page::Layout)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn test_again_measures_anew_and_waits_while_running(cx: &mut TestAppContext) {
        let dir = start(cx, "auto-setup-again");
        let (setup, cx) = cx.add_window_view(|_, cx| AutoSetup::new(cx));
        cx.simulate_resize(gpui::size(px(1400.), px(3000.)));
        setup.update(cx, |setup, cx| {
            setup.set_detection(
                Detection::Done {
                    encoders: vec![gpu()],
                    upload_kbps: Some(7000),
                },
                cx,
            )
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("auto-setup-plan").is_some());
        let again = cx.debug_bounds("auto-setup-again").unwrap();
        cx.simulate_click(again.center(), Modifiers::none());
        assert!(cx.debug_bounds("loading").is_some(), "measuring again");
        assert!(cx.debug_bounds("auto-setup-plan").is_none());
        // Disabled while running: a click changes nothing and nothing is saved.
        let again = cx.debug_bounds("auto-setup-again").unwrap();
        cx.simulate_click(again.center(), Modifiers::none());
        assert!(cx.debug_bounds("loading").is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn without_a_plan_it_continues_unchanged(cx: &mut TestAppContext) {
        let dir = start(cx, "auto-setup-none");
        let (setup, cx) = cx.add_window_view(|_, cx| AutoSetup::new(cx));
        cx.simulate_resize(gpui::size(px(1400.), px(3000.)));
        setup.update(cx, |setup, cx| {
            setup.set_detection(Detection::Failed("no backend".into()), cx)
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("auto-setup-plan").is_none());
        let before = cx.update(|_, cx| AppHandle::global(cx).state::<Store>().settings().unwrap());
        let next = cx.debug_bounds("auto-setup-next").unwrap();
        cx.simulate_click(next.center(), Modifiers::none());
        let after = cx.update(|_, cx| AppHandle::global(cx).state::<Store>().settings().unwrap());
        assert_eq!(before, after, "nothing is saved");
        assert_eq!(
            cx.read(|cx| Router::global(cx).read(cx).main_route()),
            Route::FirstRun(Page::Layout)
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
