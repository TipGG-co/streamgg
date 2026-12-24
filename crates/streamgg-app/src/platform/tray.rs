//! The tray icon (the Windows notification area, the macOS menu bar) while Settings › General
//! keeps StreamGG running in the tray. It shows whether StreamGG is idle, recording or live, and
//! its menu runs what the header and the hotkeys run, through the same service
//! (`services::hotkeys::dispatch`). With the tray shown, closing the main window hides StreamGG
//! here instead of quitting (`app::router`).
//!
//! Tests build the tray without its native icon: the OS cannot show one there.

use gpui::{App, Global};
use streamgg_engine::{OutputState, Outputs};

use crate::i18n::t;
use crate::services::AppHandle;
use crate::services::hotkeys::{self, HotkeyAction};
use crate::services::settings::{SectionSettings, SettingsChanged};
use crate::state::EngineState;

/// What the icon shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Look {
    Idle,
    Recording,
    Live,
}

impl Look {
    /// Live wins over recording: it is what the audience sees.
    pub fn of(outputs: &Outputs) -> Self {
        if outputs.stream != OutputState::Idle {
            Look::Live
        } else if outputs.recording != OutputState::Idle {
            Look::Recording
        } else {
            Look::Idle
        }
    }
}

/// The tray's menu items, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Item {
    Show,
    Stream,
    Recording,
    Replay,
    Quit,
}

/// The text of each item and whether it can be picked, for `outputs`.
pub fn menu(outputs: &Outputs, cx: &App) -> Vec<(Item, String, bool)> {
    let running = |state: OutputState| state != OutputState::Idle;
    let key = |on: bool, start: &str, stop: &str| {
        t(
            cx,
            &format!("common.tray.{}", if on { stop } else { start }),
        )
        .to_string()
    };
    vec![
        (Item::Show, t(cx, "common.tray.show").to_string(), true),
        (
            Item::Stream,
            key(running(outputs.stream), "startStreaming", "stopStreaming"),
            true,
        ),
        (
            Item::Recording,
            key(
                running(outputs.recording),
                "startRecording",
                "stopRecording",
            ),
            true,
        ),
        (
            Item::Replay,
            t(cx, "common.tray.saveReplay").to_string(),
            outputs.replay_buffer == OutputState::Active,
        ),
        (Item::Quit, t(cx, "common.tray.quit").to_string(), true),
    ]
}

/// The tray while it is shown.
struct Tray {
    look: Option<Look>,
    #[cfg(not(test))]
    native: native::Native,
}

#[derive(Default)]
struct TrayGlobal(Option<Tray>);

impl Global for TrayGlobal {}

/// Whether the tray icon is shown, so closing the main window keeps StreamGG running.
pub fn is_shown(cx: &App) -> bool {
    cx.try_global::<TrayGlobal>()
        .is_some_and(|tray| tray.0.is_some())
}

/// Shows the tray while the setting is on and follows the setting, the outputs and the
/// language. Call after the services started, before the main window opens.
pub fn init(cx: &mut App) {
    cx.set_global(TrayGlobal::default());
    #[cfg(not(test))]
    native::listen(cx);
    let outputs = EngineState::global(cx).outputs.clone();
    cx.observe(&outputs, |_, cx| refresh(cx)).detach();
    if let Some(events) = AppHandle::try_global(cx).map(|app| app.events().clone()) {
        cx.subscribe(&events, |_, event: &SettingsChanged, cx| {
            if let SectionSettings::General(general) = &event.0 {
                let shown = general.keep_running_in_tray;
                // Deferred and reworded: a new language is in place once the other listeners ran.
                cx.defer(move |cx| set_shown(shown, true, cx));
            }
        })
        .detach();
    }
    set_shown(setting(cx), false, cx);
}

/// Settings › General › keep running in the tray, off when the settings cannot be read.
fn setting(cx: &App) -> bool {
    AppHandle::try_global(cx)
        .and_then(|app| app.try_state::<crate::services::db::Store>())
        .and_then(|store| store.settings().ok())
        .is_some_and(|settings| settings.general.keep_running_in_tray)
}

fn set_shown(shown: bool, reword: bool, cx: &mut App) {
    match (shown, is_shown(cx)) {
        (true, false) => {
            #[cfg(not(test))]
            let Some(native) = native::Native::new()
                .inspect_err(|error| log::warn!("the tray icon is unavailable: {error}"))
                .ok()
            else {
                return;
            };
            cx.global_mut::<TrayGlobal>().0 = Some(Tray {
                look: None,
                #[cfg(not(test))]
                native,
            });
        }
        (false, true) => cx.global_mut::<TrayGlobal>().0 = None,
        _ if reword => {
            if let Some(tray) = cx.global_mut::<TrayGlobal>().0.as_mut() {
                tray.look = None;
            }
        }
        _ => {}
    }
    refresh(cx);
}

/// Brings the icon and the menu up to date with the outputs.
fn refresh(cx: &mut App) {
    if !is_shown(cx) {
        return;
    }
    let outputs = EngineState::global(cx).outputs.read(cx).outputs;
    let look = Look::of(&outputs);
    #[cfg(not(test))]
    {
        let items = menu(&outputs, cx);
        let tooltip = tooltip(look, cx);
        if let Some(tray) = cx.global_mut::<TrayGlobal>().0.as_mut() {
            tray.native
                .update(look, tray.look != Some(look), &items, &tooltip);
        }
    }
    if let Some(tray) = cx.global_mut::<TrayGlobal>().0.as_mut() {
        tray.look = Some(look);
    }
}

#[cfg_attr(test, allow(dead_code))]
fn tooltip(look: Look, cx: &App) -> String {
    let key = match look {
        Look::Idle => "common.tray.tooltip.idle",
        Look::Recording => "common.tray.tooltip.recording",
        Look::Live => "common.tray.tooltip.live",
    };
    t(cx, key).to_string()
}

/// Runs a menu item.
#[cfg_attr(test, allow(dead_code))]
fn run(item: Item, cx: &mut App) {
    let action = match item {
        Item::Show => return crate::app::show_main_window(cx),
        Item::Quit => return crate::app::quit(cx),
        Item::Stream => HotkeyAction::ToggleStream,
        Item::Recording => HotkeyAction::ToggleRecording,
        Item::Replay => HotkeyAction::SaveClip,
    };
    let Some(app) = AppHandle::try_global(cx).cloned() else {
        return;
    };
    if let Err(error) = hotkeys::dispatch(&app, &action, true) {
        // shortcut: like a hotkey, a tray action that fails is only logged; show it once the UI has a place for it
        log::warn!("the tray's {item:?} failed: {error}");
    }
}

/// The icon: the app's boxed "GG" with a round red dot while recording, a bar in the LIVE badge's
/// colour while live.
pub fn icon_rgba(look: Look) -> (Vec<u8>, u32, u32) {
    const RED: [u8; 4] = [0xE5, 0x30, 0x2A, 0xFF];
    const LIVE: [u8; 4] = [0xFF, 0x5A, 0x4D, 0xFF];
    let decoder = png::Decoder::new(std::io::Cursor::new(
        &include_bytes!("../../../../packaging/icons/32x32.png")[..],
    ));
    let mut reader = decoder.read_info().expect("the bundled tray icon is a PNG");
    let mut rgba = vec![0; reader.output_buffer_size().expect("a 32 × 32 icon")];
    let info = reader
        .next_frame(&mut rgba)
        .expect("the bundled tray icon decodes");
    debug_assert_eq!(info.color_type, png::ColorType::Rgba);
    let (width, height) = (info.width, info.height);
    let mut paint = |inside: &dyn Fn(f32, f32) -> bool, colour: [u8; 4]| {
        for y in 0..height {
            for x in 0..width {
                if inside(x as f32 + 0.5, y as f32 + 0.5) {
                    let at = ((y * width + x) * 4) as usize;
                    rgba[at..at + 4].copy_from_slice(&colour);
                }
            }
        }
    };
    let (w, h) = (width as f32, height as f32);
    match look {
        Look::Idle => {}
        Look::Recording => {
            let (cx, cy, r) = (w * 0.75, h * 0.75, w * 0.22);
            paint(&|x, y| (x - cx).powi(2) + (y - cy).powi(2) <= r * r, RED);
        }
        Look::Live => paint(&|_, y| y >= h * 0.75, LIVE),
    }
    (rgba, width, height)
}

#[cfg(not(test))]
mod native {
    use futures::StreamExt as _;
    use gpui::App;
    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, TrayIcon, TrayIconBuilder, TrayIconEvent};

    use super::{Item, Look, TrayGlobal, icon_rgba};

    pub struct Native {
        icon: TrayIcon,
        items: Vec<(Item, MenuItem)>,
    }

    fn icon(look: Look) -> Option<Icon> {
        let (rgba, width, height) = icon_rgba(look);
        Icon::from_rgba(rgba, width, height).ok()
    }

    impl Native {
        pub fn new() -> Result<Self, String> {
            let menu = Menu::new();
            let mut items = Vec::new();
            for item in [
                Item::Show,
                Item::Stream,
                Item::Recording,
                Item::Replay,
                Item::Quit,
            ] {
                if matches!(item, Item::Stream | Item::Quit) {
                    menu.append(&PredefinedMenuItem::separator())
                        .map_err(|error| error.to_string())?;
                }
                let entry = MenuItem::new("", true, None);
                menu.append(&entry).map_err(|error| error.to_string())?;
                items.push((item, entry));
            }
            let icon = TrayIconBuilder::new()
                .with_menu(Box::new(menu))
                .with_icon(icon(Look::Idle).expect("the bundled tray icon is valid"))
                .build()
                .map_err(|error| error.to_string())?;
            Ok(Self { icon, items })
        }

        pub fn update(
            &self,
            look: Look,
            new_look: bool,
            menu: &[(Item, String, bool)],
            tooltip: &str,
        ) {
            if new_look && let Err(error) = self.icon.set_icon(icon(look)) {
                log::warn!("could not change the tray icon: {error}");
            }
            let _ = self.icon.set_tooltip(Some(tooltip));
            for (item, text, enabled) in menu {
                if let Some((_, entry)) = self.items.iter().find(|(i, _)| i == item) {
                    entry.set_text(text);
                    entry.set_enabled(*enabled);
                }
            }
        }

        fn item(&self, id: &tray_icon::menu::MenuId) -> Option<Item> {
            self.items
                .iter()
                .find(|(_, entry)| entry.id() == id)
                .map(|(item, _)| *item)
        }
    }

    /// Carries menu clicks from the OS's callback to the UI thread.
    pub fn listen(cx: &mut App) {
        let (sender, mut clicks) = futures::channel::mpsc::unbounded();
        MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |event: MenuEvent| {
            let _ = sender.unbounded_send(event.id);
        })));
        // The icon's own clicks and hovers are not used; without a handler they would pile up
        // in the crate's channel for as long as the app runs.
        TrayIconEvent::set_event_handler(Some(|_| {}));
        cx.spawn(async move |cx| {
            while let Some(id) = clicks.next().await {
                cx.update(|cx| {
                    let item = cx
                        .try_global::<TrayGlobal>()
                        .and_then(|tray| tray.0.as_ref()?.native.item(&id));
                    if let Some(item) = item {
                        super::run(item, cx);
                    }
                });
            }
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_wins_over_recording_and_anything_running_counts() {
        let mut outputs = Outputs {
            stream: OutputState::Idle,
            stream_finishing_seconds: 0,
            recording: OutputState::Idle,
            recording_paused: false,
            replay_buffer: OutputState::Active,
        };
        assert_eq!(Look::of(&outputs), Look::Idle);
        outputs.recording = OutputState::Starting;
        assert_eq!(Look::of(&outputs), Look::Recording);
        outputs.stream = OutputState::Active;
        assert_eq!(Look::of(&outputs), Look::Live);
    }

    #[gpui::test]
    fn the_menu_names_what_each_item_does_now(cx: &mut gpui::TestAppContext) {
        let dir = crate::components::testing::start(cx, "tray-menu");
        cx.update(|cx| {
            let mut outputs = Outputs {
                stream: OutputState::Idle,
                stream_finishing_seconds: 0,
                recording: OutputState::Idle,
                recording_paused: false,
                replay_buffer: OutputState::Idle,
            };
            let items = menu(&outputs, cx);
            let texts: Vec<_> = items.iter().map(|(_, text, _)| text.as_str()).collect();
            assert_eq!(
                texts,
                [
                    "Show StreamGG",
                    "Start streaming",
                    "Start recording",
                    "Save replay",
                    "Quit StreamGG"
                ]
            );
            assert_eq!(items[3].0, Item::Replay);
            assert!(!items[3].2, "no replay buffer runs: nothing to save");

            outputs.stream = OutputState::Active;
            outputs.recording = OutputState::Active;
            outputs.replay_buffer = OutputState::Active;
            let items = menu(&outputs, cx);
            assert_eq!(items[1].1, "Stop streaming");
            assert_eq!(items[2].1, "Stop recording");
            assert!(items[3].2);
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn each_look_has_its_own_icon() {
        let (idle, width, height) = icon_rgba(Look::Idle);
        assert_eq!((width, height), (32, 32));
        assert_eq!(idle.len(), 32 * 32 * 4);
        let (recording, _, _) = icon_rgba(Look::Recording);
        let (live, _, _) = icon_rgba(Look::Live);
        assert_ne!(idle, recording);
        assert_ne!(idle, live);
        assert_ne!(recording, live);
        // The dot sits in the bottom-right corner; the top-left keeps the logo.
        assert_eq!(&recording[..4], &idle[..4]);
        let corner = ((24 * 32 + 24) * 4) as usize;
        assert_eq!(&recording[corner..corner + 4], &[0xE5, 0x30, 0x2A, 0xFF]);
    }
}
