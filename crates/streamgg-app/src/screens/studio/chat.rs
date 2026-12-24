//! The Studio's Chat panel: the YouTube and Twitch chat of the running stream, newest first, with
//! a box to write to the YouTube chat and, on each YouTube line, a menu to delete it or to time
//! out or ban its author. The lines come from the readers of `services::live_chat` and stay in
//! memory only; names and messages are untrusted text and are drawn as plain strings.

use std::collections::VecDeque;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Entity, Global, InteractiveElement, IntoElement, ParentElement,
    Render, SharedString, Styled, Subscription, Window, div, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_component::{Disableable as _, Sizable as _, h_flex, v_flex};

use crate::components::confirm::{self, Confirm};
use crate::components::tipgg::run_async;
use crate::components::{EmptyState, MonoTag};
use crate::i18n::{t, t_args};
use crate::screens::go_live::is_running;
use crate::services::handle::{AppHandle, ServiceEvents};
use crate::services::live_chat::{
    self, Badge, Ban, ChatFailure, ChatLine, ChatReceived, Kind, LiveChat, LiveChatChanged,
    ReaderState,
};
use crate::services::platforms::Platform;
use crate::state::EngineState;
use crate::theme::{CONTROL_HEIGHT, Palette};

/// How many lines the panel keeps; older ones are dropped.
const KEPT: usize = 200;

/// The chat lines read since the app started, newest first, and the YouTube reader's state.
pub struct ChatLog {
    pub lines: VecDeque<ChatLine>,
    pub youtube: ReaderState,
    _subscriptions: Vec<Subscription>,
}

struct Shared(Entity<ChatLog>);
impl Global for Shared {}

impl ChatLog {
    /// The one log, shared by the panel in the Studio and the one in a window of its own.
    pub fn global(cx: &mut App) -> Entity<Self> {
        if let Some(shared) = cx.try_global::<Shared>() {
            return shared.0.clone();
        }
        let log = cx.new(Self::new);
        cx.set_global(Shared(log.clone()));
        log
    }

    fn new(cx: &mut Context<Self>) -> Self {
        let app = AppHandle::try_global(cx).cloned();
        let youtube = app
            .as_ref()
            .and_then(|app| app.try_state::<LiveChat>())
            .map_or(ReaderState::Off, |chat| chat.status().youtube);
        let mut subscriptions = Vec::new();
        if let Some(app) = app {
            let events = app.events().clone();
            subscriptions.push(cx.subscribe(
                &events,
                |log, _: Entity<ServiceEvents>, event: &ChatReceived, cx| {
                    log.lines.push_front(event.0.clone());
                    log.lines.truncate(KEPT);
                    cx.notify();
                },
            ));
            subscriptions.push(cx.subscribe(
                &events,
                |log, _: Entity<ServiceEvents>, event: &LiveChatChanged, cx| {
                    log.youtube = event.0.youtube;
                    cx.notify();
                },
            ));
        }
        Self {
            lines: VecDeque::new(),
            youtube,
            _subscriptions: subscriptions,
        }
    }
}

#[derive(Clone)]
enum Act {
    Delete {
        id: String,
    },
    Ban {
        author: String,
        name: String,
        ban: Ban,
    },
}

pub struct ChatPanel {
    log: Entity<ChatLog>,
    input: Entity<InputState>,
    sending: bool,
    /// What the last action answered: an error, or what a timeout or ban did.
    notice: Option<(bool, SharedString)>,
    _subscriptions: Vec<Subscription>,
}

impl ChatPanel {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        // Chat is read for the panel from the first time it is on screen.
        if let Some(app) = AppHandle::try_global(cx) {
            live_chat::show_in_app(app);
        }
        let log = ChatLog::global(cx);
        let outputs = EngineState::global(cx).outputs.clone();
        let placeholder = t(cx, "studio.chat.placeholder");
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        Self {
            _subscriptions: vec![
                cx.observe(&log, |_, _, cx| cx.notify()),
                cx.observe(&outputs, |_, _, cx| cx.notify()),
                cx.subscribe_in(
                    &input,
                    window,
                    |panel, _, event: &InputEvent, window, cx| {
                        if matches!(event, InputEvent::PressEnter { .. }) {
                            panel.send(window, cx);
                        }
                    },
                ),
            ],
            log,
            input,
            sending: false,
            notice: None,
        }
    }

    fn failed(&mut self, failure: ChatFailure, cx: &mut Context<Self>) {
        let key = match failure {
            ChatFailure::NoChat => "noChat",
            ChatFailure::Relink => "relink",
            ChatFailure::Limited => "limited",
            ChatFailure::Refused => "refused",
            ChatFailure::Failed => "failed",
        };
        self.notice = Some((true, t(cx, &format!("studio.chat.failure.{key}"))));
        cx.notify();
    }

    /// Sends what is in the box to the YouTube chat. The text stays when YouTube refuses it.
    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.input.read(cx).value().to_string();
        let Some(app) = AppHandle::try_global(cx).cloned() else {
            return;
        };
        if self.sending || text.trim().is_empty() {
            return;
        }
        self.sending = true;
        self.notice = None;
        let answer = run_async(async move { live_chat::send_message(&app, text).await });
        cx.spawn_in(window, async move |panel, cx| {
            let answer = answer.await;
            let _ = panel.update_in(cx, |panel, window, cx| {
                panel.sending = false;
                match answer {
                    Ok(Ok(())) => panel
                        .input
                        .update(cx, |input, cx| input.set_value("", window, cx)),
                    Ok(Err(failure)) => panel.failed(failure, cx),
                    Err(_) => panel.failed(ChatFailure::Failed, cx),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn act(&mut self, act: Act, cx: &mut Context<Self>) {
        let Some(app) = AppHandle::try_global(cx).cloned() else {
            return;
        };
        self.notice = None;
        let asked = act.clone();
        let answer = run_async(async move {
            match asked {
                Act::Delete { id } => live_chat::delete_message(&app, id).await,
                Act::Ban { author, ban, .. } => live_chat::ban(&app, author, ban).await,
            }
        });
        cx.spawn(async move |panel, cx| {
            let answer = answer.await;
            let _ = panel.update(cx, |panel, cx| match answer {
                Ok(Ok(())) => {
                    match act {
                        Act::Delete { id } => panel.log.update(cx, |log, cx| {
                            log.lines.retain(|line| line.id != id);
                            cx.notify();
                        }),
                        Act::Ban { name, ban, .. } => {
                            let key = match ban {
                                Ban::Timeout => "studio.chat.timedOut",
                                Ban::Permanent => "studio.chat.banned",
                            };
                            panel.notice = Some((false, t_args(cx, key, &[("name", &name)])));
                        }
                    }
                    cx.notify();
                }
                Ok(Err(failure)) => panel.failed(failure, cx),
                Err(_) => panel.failed(ChatFailure::Failed, cx),
            });
        })
        .detach();
        cx.notify();
    }

    /// A ban cannot be undone from here, so it asks first.
    fn ask_ban(
        &mut self,
        author: String,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.entity();
        let spec = Confirm {
            title: t_args(cx, "studio.chat.banTitle", &[("name", &name)]),
            body: t(cx, "studio.chat.banBody"),
            confirm: t(cx, "studio.chat.ban"),
            cancel: t(cx, "studio.chat.cancel"),
            destructive: true,
        };
        confirm::open(window, cx, spec, move |_, cx| {
            let act = Act::Ban {
                author: author.clone(),
                name: name.clone(),
                ban: Ban::Permanent,
            };
            this.update(cx, |panel, cx| panel.act(act, cx));
        });
    }

    fn line_row(&self, index: usize, line: &ChatLine, cx: &mut Context<Self>) -> gpui::AnyElement {
        let p = *Palette::global(cx);
        let tag = match line.platform {
            Platform::Youtube => "YT",
            Platform::Twitch => "TW",
            Platform::Tiktok => "TT",
        };
        let role = [
            (Badge::Owner, "owner"),
            (Badge::Moderator, "moderator"),
            (Badge::Member, "member"),
        ]
        .into_iter()
        .find(|(badge, _)| line.badges.contains(badge))
        .map(|(_, key)| t(cx, &format!("studio.chat.badges.{key}")));
        // Only YouTube takes these calls, and nobody moderates the channel's owner.
        let moderated = line.platform == Platform::Youtube;
        let bannable =
            moderated && !line.author_id.is_empty() && !line.badges.contains(&Badge::Owner);
        let menu = moderated.then(|| {
            let this = cx.entity();
            let (id, author, name) = (line.id.clone(), line.author_id.clone(), line.author.clone());
            let label = t_args(cx, "studio.chat.actions", &[("name", &line.author)]);
            Button::new(("chat-actions", index))
                .ghost()
                .small()
                .label("⋯")
                .tooltip(label)
                .debug_selector(move || format!("chat-actions-{index}"))
                .dropdown_menu(move |menu, _, cx| {
                    let (delete, timeout, ban) = (this.clone(), this.clone(), this.clone());
                    let id = id.clone();
                    let menu = menu.item(PopupMenuItem::new(t(cx, "studio.chat.delete")).on_click(
                        move |_, _, cx| {
                            let act = Act::Delete { id: id.clone() };
                            delete.update(cx, |panel, cx| panel.act(act, cx));
                        },
                    ));
                    if !bannable {
                        return menu;
                    }
                    let (timed, timed_name) = (author.clone(), name.clone());
                    let (banned, banned_name) = (author.clone(), name.clone());
                    menu.item(PopupMenuItem::new(t(cx, "studio.chat.timeout")).on_click(
                        move |_, _, cx| {
                            let act = Act::Ban {
                                author: timed.clone(),
                                name: timed_name.clone(),
                                ban: Ban::Timeout,
                            };
                            timeout.update(cx, |panel, cx| panel.act(act, cx));
                        },
                    ))
                    .separator()
                    .item(
                        PopupMenuItem::new(t(cx, "studio.chat.ban"))
                            .danger()
                            .on_click(move |_, window, cx| {
                                let (author, name) = (banned.clone(), banned_name.clone());
                                ban.update(cx, |panel, cx| panel.ask_ban(author, name, window, cx));
                            }),
                    )
                })
        });
        h_flex()
            .id(("chat-line", index))
            .debug_selector(move || format!("chat-line-{index}"))
            .px(px(16.))
            .py(px(8.))
            .gap(px(8.))
            .items_start()
            .border_b_1()
            .border_color(p.border)
            .child(MonoTag::new(tag, Some(p.text_3)))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .text_size(px(12.))
                            .child(
                                div()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child(line.author.clone()),
                            )
                            .children(role.map(|role| div().text_color(p.text_3).child(role)))
                            // A Super Chat's amount or a gift, in the platform's words.
                            .when(line.kind != Kind::Chat && !line.detail.is_empty(), |this| {
                                this.child(div().text_color(p.accent).child(line.detail.clone()))
                            }),
                    )
                    .when(!line.text.is_empty(), |this| {
                        this.child(div().child(line.text.clone()))
                    }),
            )
            .children(menu)
            .into_any_element()
    }
}

impl Render for ChatPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let live = is_running(EngineState::global(cx).outputs.read(cx).outputs.stream);
        let (lines, youtube) = {
            let log = self.log.read(cx);
            (log.lines.clone(), log.youtube)
        };
        if !live && lines.is_empty() {
            return div()
                .id("chat-idle")
                .debug_selector(|| "chat-idle".into())
                .child(EmptyState::new(
                    t(cx, "studio.aside.chatTitle"),
                    t(cx, "studio.aside.chatBody"),
                ))
                .into_any_element();
        }
        // What the YouTube reader is doing, when it is not simply reading.
        let state = match youtube {
            ReaderState::Reading => None,
            ReaderState::Off if !live => None,
            ReaderState::Off | ReaderState::Connecting => Some("connecting"),
            ReaderState::NoBroadcast => Some("noBroadcast"),
            ReaderState::NotLinked | ReaderState::Relink => Some("relink"),
            ReaderState::Limited => Some("limited"),
            ReaderState::Retrying => Some("retrying"),
            ReaderState::Failed => Some("failed"),
        }
        .map(|key| t(cx, &format!("studio.chat.state.{key}")));
        let can_send = live && youtube == ReaderState::Reading && !self.sending;
        let rows: Vec<_> = lines
            .iter()
            .enumerate()
            .map(|(index, line)| self.line_row(index, line, cx))
            .collect();
        v_flex()
            .id("chat")
            .debug_selector(|| "chat".into())
            .child(
                v_flex()
                    .p(px(16.))
                    .gap(px(8.))
                    .border_b_1()
                    .border_color(p.border)
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .child(
                                div().flex_1().debug_selector(|| "chat-input".into()).child(
                                    Input::new(&self.input)
                                        .h(px(CONTROL_HEIGHT))
                                        .disabled(!can_send),
                                ),
                            )
                            .child(
                                Button::new("chat-send")
                                    .primary()
                                    .label(t(cx, "studio.chat.send"))
                                    .h(px(CONTROL_HEIGHT))
                                    .disabled(!can_send)
                                    .debug_selector(|| "chat-send".into())
                                    .on_click(
                                        cx.listener(|panel, _, window, cx| panel.send(window, cx)),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.text_3)
                            .child(t(cx, "studio.chat.sendsTo")),
                    )
                    .children(state.map(|state| {
                        div()
                            .id("chat-state")
                            .debug_selector(|| "chat-state".into())
                            .text_size(px(12.))
                            .text_color(p.text_2)
                            .child(state)
                    }))
                    .children(self.notice.clone().map(|(error, text)| {
                        div()
                            .id("chat-notice")
                            .debug_selector(|| "chat-notice".into())
                            .text_size(px(12.))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(if error { p.danger } else { p.text_2 })
                            .child(text)
                    })),
            )
            .when(rows.is_empty(), |this| {
                this.child(
                    div()
                        .p(px(16.))
                        .text_size(px(12.))
                        .text_color(p.text_2)
                        .child(t(cx, "studio.chat.empty")),
                )
            })
            .children(rows)
            .into_any_element()
    }
}

/// The panel of the window being drawn: each window keeps its own text box, both share the log.
pub fn panel(window: &mut Window, cx: &mut App) -> Entity<ChatPanel> {
    window.use_keyed_state("chat-panel", cx, ChatPanel::new)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use gpui::{Modifiers, TestAppContext, VisualTestContext};
    use streamgg_engine::OutputState;

    use super::*;
    use crate::app::Route;
    use crate::components::testing::{start, window};
    use crate::screens::studio::Page;
    use crate::services::live_chat::LiveChatStatus;

    fn line(platform: Platform, id: &str, author: &str, text: &str) -> ChatLine {
        ChatLine {
            platform,
            id: id.into(),
            author: author.into(),
            author_id: "UC123".into(),
            text: text.into(),
            kind: Kind::Chat,
            detail: String::new(),
            badges: Vec::new(),
        }
    }

    fn emit<E: 'static>(cx: &mut VisualTestContext, event: E)
    where
        ServiceEvents: gpui::EventEmitter<E>,
    {
        cx.update(|_, cx| {
            let events = AppHandle::global(cx).events().clone();
            events.update(cx, |_, cx| cx.emit(event));
        });
        cx.run_until_parked();
    }

    fn set_stream(cx: &mut VisualTestContext, state: OutputState) {
        cx.update(|_, cx| {
            let outputs = EngineState::global(cx).outputs.clone();
            outputs.update(cx, |mirror, cx| {
                mirror.outputs.stream = state;
                cx.notify();
            });
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    fn the_chat_panel_lists_lines_newest_first_and_moderates_only_youtube(cx: &mut TestAppContext) {
        let dir = start(cx, "studio-chat");
        let (_shell, cx) = window(cx, Route::Studio(Page::Main));
        let tab = cx.debug_bounds("tab-Chat").unwrap();
        cx.simulate_click(tab.center(), Modifiers::none());
        assert!(
            cx.debug_bounds("chat-idle").is_some(),
            "off air: nothing to show"
        );

        set_stream(cx, OutputState::Active);
        assert!(cx.debug_bounds("chat-send").is_some());
        assert!(
            cx.debug_bounds("chat-state").is_some(),
            "it says the YouTube chat is still connecting"
        );
        emit(
            cx,
            ChatReceived(line(Platform::Twitch, "t1", "Kiko", "hello")),
        );
        emit(
            cx,
            ChatReceived(line(Platform::Youtube, "y1", "Rara", "gg")),
        );
        assert!(cx.debug_bounds("chat-line-0").is_some());
        assert!(cx.debug_bounds("chat-line-1").is_some());
        assert!(
            cx.debug_bounds("chat-actions-0").is_some(),
            "the newest line, from YouTube, can be moderated"
        );
        assert!(
            cx.debug_bounds("chat-actions-1").is_none(),
            "a Twitch line cannot"
        );

        emit(
            cx,
            LiveChatChanged(LiveChatStatus {
                youtube: ReaderState::Reading,
                ..Default::default()
            }),
        );
        assert!(cx.debug_bounds("chat-state").is_none());

        // Nothing reads a YouTube chat in this test, so a message has nowhere to go: the panel
        // says so and keeps the text.
        let input = cx.debug_bounds("chat-input").unwrap();
        cx.simulate_click(input.center(), Modifiers::none());
        cx.simulate_input("hi chat");
        // The answer comes from the services' tokio runtime, not the test scheduler, and a busy
        // test run can take a while to give it.
        cx.executor().allow_parking();
        cx.simulate_keystrokes("enter");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while cx.debug_bounds("chat-notice").is_none() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            cx.run_until_parked();
        }
        assert!(cx.debug_bounds("chat-notice").is_some());

        // The lines stay after the stream ends, until the app closes.
        set_stream(cx, OutputState::Idle);
        assert!(cx.debug_bounds("chat-line-0").is_some());
        let _ = std::fs::remove_dir_all(dir);
    }
}
