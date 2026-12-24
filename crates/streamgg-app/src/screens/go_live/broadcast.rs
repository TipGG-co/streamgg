//! Go Live › YouTube broadcast: what the stream is called on YouTube and who can watch it, or a
//! broadcast already scheduled there. The values are saved in Settings (the stream section) so the
//! next stream starts from them; the broadcast itself is made by the service when the stream
//! starts (`services::platforms::broadcast`). Shown only when a linked YouTube channel is ready.

use std::path::PathBuf;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    Context, Entity, InteractiveElement, IntoElement, ParentElement, PathPromptOptions, Render,
    SharedString, Styled, Subscription, Task, Window, div, px,
};
use gpui_component::{Disableable as _, h_flex, v_flex};

use crate::components::format::{format_date, format_time, parse_rfc3339_millis};
use crate::components::platform_rows::PlatformsMirror;
use crate::components::settings_mirror::SettingsMirror;
use crate::components::tipgg::run_async;
use crate::i18n::t;
use crate::screens::settings::ui::{self, Choice as Pick, Commit, Dropdown};
use crate::services::db::Store;
use crate::services::handle::AppHandle;
use crate::services::platforms::broadcast::{self, Choice, Upcoming};
use crate::services::settings::{
    self, BROADCAST_DESCRIPTION_MAX, BROADCAST_TITLE_MAX, BroadcastPrivacy, SectionSettings,
    YoutubeBroadcast,
};
use crate::state::EngineState;
use crate::theme::Palette;

use super::session::is_running;

/// The picker's entry for a broadcast made from the fields below it.
const NEW: &str = "new";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Menu {
    Which,
    Privacy,
}

enum Listing {
    Loading,
    Loaded(Vec<Upcoming>),
    Failed,
}

const PRIVACIES: [(BroadcastPrivacy, &str); 3] = [
    (BroadcastPrivacy::Public, "public"),
    (BroadcastPrivacy::Unlisted, "unlisted"),
    (BroadcastPrivacy::Private, "private"),
];

pub struct BroadcastCard {
    settings: Entity<SettingsMirror>,
    open: Option<Menu>,
    /// The scheduled broadcast the stream goes to; `None` makes a new one.
    picked: Option<String>,
    thumbnail: Option<PathBuf>,
    /// The broadcasts scheduled on YouTube; `None` until they are asked for.
    listing: Option<Listing>,
    error: Option<SharedString>,
    load: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl BroadcastCard {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let settings = SettingsMirror::global(cx);
        let platforms = PlatformsMirror::global(cx);
        let outputs = EngineState::global(cx).outputs.clone();
        Self {
            _subscriptions: vec![
                cx.observe(&settings, |_, _, cx| cx.notify()),
                // Linking or unlinking YouTube shows or hides the card.
                cx.observe(&platforms, |_, _, cx| cx.notify()),
                cx.observe(&outputs, |_, _, cx| cx.notify()),
            ],
            settings,
            open: None,
            picked: None,
            thumbnail: None,
            listing: None,
            error: None,
            load: None,
        }
    }

    /// Which broadcast the stream goes to, as the card stands now.
    pub fn choice(&self) -> Choice {
        match &self.picked {
            Some(id) => Choice::Scheduled(id.clone()),
            None => Choice::New {
                thumbnail: self.thumbnail.clone(),
            },
        }
    }

    /// Asks YouTube for the scheduled broadcasts (1 quota unit).
    fn load(&mut self, cx: &mut Context<Self>) {
        let Some(app) = AppHandle::try_global(cx).cloned() else {
            return;
        };
        self.listing = Some(Listing::Loading);
        let answer = run_async(async move { broadcast::upcoming(&app).await });
        self.load = Some(cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| {
                this.listing = Some(match answer {
                    Ok(Ok(list)) => Listing::Loaded(list),
                    _ => Listing::Failed,
                });
                // A broadcast that started or was deleted on YouTube is no longer a choice.
                if let (Some(Listing::Loaded(list)), Some(picked)) = (&this.listing, &this.picked)
                    && !list.iter().any(|each| each.id == *picked)
                {
                    this.picked = None;
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    /// Saves one change to the next broadcast's values.
    fn save(&mut self, change: impl FnOnce(&mut YoutubeBroadcast), cx: &mut Context<Self>) {
        let Some(app) = AppHandle::try_global(cx).cloned() else {
            return;
        };
        // From the store, not the mirror: two changes in a row must not undo each other.
        let saved = app.state::<Store>().settings().and_then(|all| {
            let mut stream = all.stream;
            change(&mut stream.youtube);
            settings::update(&app, SectionSettings::Stream(stream))
        });
        self.error = saved
            .err()
            .map(|error| crate::components::error_text::error_text(cx, &error).into());
        cx.notify();
    }

    fn pick_thumbnail(&mut self, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                // What the file holds is checked when the stream starts, before anything is made
                // on YouTube.
                this.thumbnail = paths.into_iter().next();
                cx.notify();
            });
        })
        .detach();
    }

    fn toggle(&mut self, menu: Menu, cx: &mut Context<Self>) {
        self.open = (self.open != Some(menu)).then_some(menu);
        cx.notify();
    }
}

/// "Friday stream · 18 Dec, 19:00": the title is untrusted text, shown as is.
fn upcoming_label(each: &Upcoming) -> SharedString {
    let when = each
        .scheduled
        .as_deref()
        .and_then(parse_rfc3339_millis)
        .map(|at| format!("{}, {}", format_date(at), format_time(at)));
    match when {
        Some(when) => format!("{} · {when}", each.title).into(),
        None => each.title.clone().into(),
    }
}

fn b(cx: &gpui::App, key: &str) -> SharedString {
    t(cx, &format!("goLive.broadcast.{key}"))
}

fn labelled(label: SharedString, control: impl IntoElement, cx: &gpui::App) -> gpui::Div {
    v_flex()
        .gap(px(4.))
        .child(ui::note(label, cx))
        .child(control)
}

impl Render for BroadcastCard {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *Palette::global(cx);
        let available = AppHandle::try_global(cx).is_some_and(broadcast::available);
        let Some(info) = self
            .settings
            .read(cx)
            .settings
            .as_ref()
            .map(|settings| settings.stream.youtube.clone())
            .filter(|_| available)
        else {
            // No linked YouTube channel: the stream's title is set on each platform.
            return div()
                .id("stream-info-note")
                .debug_selector(|| "stream-info-note".into())
                .text_size(px(12.))
                .text_color(p.text_2)
                .child(t(cx, "goLive.setup.streamInfoNote"))
                .into_any_element();
        };
        if self.listing.is_none() {
            self.load(cx);
        }
        let live = is_running(EngineState::global(cx).outputs.read(cx).outputs.stream);
        let this = cx.entity().downgrade();

        let mut choices = vec![Pick::new(NEW, b(cx, "new"))];
        if let Some(Listing::Loaded(list)) = &self.listing {
            choices.extend(
                list.iter()
                    .map(|each| Pick::new(each.id.clone(), upcoming_label(each))),
            );
        }
        let selected: SharedString = self.picked.clone().map_or(NEW.into(), Into::into);
        let (toggle, pick) = (this.clone(), this.clone());
        let which = Dropdown::new(
            "broadcast",
            choices,
            Some(selected),
            move |_, cx| {
                let _ = toggle.update(cx, |card, cx| card.toggle(Menu::Which, cx));
            },
            move |chosen, _, cx| {
                let _ = pick.update(cx, |card, cx| {
                    card.picked = (chosen.as_ref() != NEW).then(|| chosen.to_string());
                    card.open = None;
                    cx.notify();
                });
            },
        )
        .open(self.open == Some(Menu::Which))
        .disabled(live);
        let refresh = this.clone();
        let listing_note = match &self.listing {
            Some(Listing::Loading) => Some(b(cx, "loading")),
            Some(Listing::Failed) => Some(b(cx, "listFailed")),
            _ => None,
        };
        let card = ui::group(b(cx, "title"), false, cx)
            .id("youtube-broadcast")
            .debug_selector(|| "youtube-broadcast".into())
            .child(
                v_flex()
                    .p(px(16.))
                    .gap(px(16.))
                    .child(
                        labelled(b(cx, "which"), which, cx)
                            .children(listing_note.map(|text| ui::note(text, cx)))
                            .child(
                                h_flex().child(
                                    ui::small_button("refresh-broadcasts", b(cx, "refresh"), {
                                        move |_, cx| {
                                            let _ = refresh.update(cx, |card, cx| card.load(cx));
                                        }
                                    })
                                    .disabled(
                                        live || matches!(self.listing, Some(Listing::Loading)),
                                    ),
                                ),
                            ),
                    )
                    .map(|body| {
                        if self.picked.is_some() {
                            return body.child(ui::note(b(cx, "scheduledNote"), cx));
                        }
                        let (title_card, description_card) = (this.clone(), this.clone());
                        let placeholder = b(cx, "titlePlaceholder");
                        let title = ui::field(
                            window,
                            cx,
                            "broadcast-title",
                            &info.title,
                            Some(placeholder),
                            false,
                            Commit::EnterOrBlur,
                            move |text, _, cx| {
                                let text = text.trim().to_owned();
                                let _ = title_card.update(cx, |card, cx| {
                                    if text.chars().count() > BROADCAST_TITLE_MAX {
                                        card.error = Some(t(cx, "goLive.broadcast.titleTooLong"));
                                        return cx.notify();
                                    }
                                    card.save(|info| info.title = text, cx);
                                });
                                false
                            },
                        );
                        let description = ui::area(
                            window,
                            cx,
                            "broadcast-description",
                            &info.description,
                            4,
                            move |text, _, cx| {
                                let text = text.to_owned();
                                let _ = description_card.update(cx, |card, cx| {
                                    if text.chars().count() > BROADCAST_DESCRIPTION_MAX {
                                        card.error =
                                            Some(t(cx, "goLive.broadcast.descriptionTooLong"));
                                        return cx.notify();
                                    }
                                    card.save(|info| info.description = text, cx);
                                });
                            },
                        );
                        let privacy_key = PRIVACIES
                            .iter()
                            .find(|(privacy, _)| *privacy == info.privacy)
                            .map_or("public", |(_, key)| key);
                        let (toggle, pick, kids, choose, remove) = (
                            this.clone(),
                            this.clone(),
                            this.clone(),
                            this.clone(),
                            this.clone(),
                        );
                        let privacy = Dropdown::new(
                            "broadcast-privacy",
                            PRIVACIES
                                .iter()
                                .map(|(_, key)| Pick::new(*key, b(cx, &format!("privacies.{key}"))))
                                .collect(),
                            Some(privacy_key.into()),
                            move |_, cx| {
                                let _ =
                                    toggle.update(cx, |card, cx| card.toggle(Menu::Privacy, cx));
                            },
                            move |chosen, _, cx| {
                                let Some((privacy, _)) =
                                    PRIVACIES.iter().find(|(_, key)| *key == chosen.as_ref())
                                else {
                                    return;
                                };
                                let _ = pick.update(cx, |card, cx| {
                                    card.open = None;
                                    card.save(|info| info.privacy = *privacy, cx);
                                });
                            },
                        )
                        .open(self.open == Some(Menu::Privacy))
                        .disabled(live);
                        let file = self.thumbnail.as_ref().map(|path| {
                            path.file_name()
                                .map(|name| name.to_string_lossy().into_owned())
                                .unwrap_or_default()
                        });
                        body.child(
                            labelled(
                                b(cx, "titleLabel"),
                                ui::input(&title, "broadcast-title", cx),
                                cx,
                            )
                            .when(info.title.trim().is_empty(), |this| {
                                this.child(ui::note(b(cx, "noTitleNote"), cx))
                            }),
                        )
                        .child(labelled(
                            b(cx, "description"),
                            ui::area_input(&description, "broadcast-description", cx),
                            cx,
                        ))
                        .child(labelled(b(cx, "privacy"), privacy, cx))
                        .child(
                            h_flex()
                                .gap(px(12.))
                                .items_center()
                                .child(ui::switch(
                                    "made-for-kids",
                                    info.made_for_kids,
                                    live,
                                    b(cx, "madeForKids"),
                                    move |on, _, cx| {
                                        let _ = kids.update(cx, |card, cx| {
                                            card.save(|info| info.made_for_kids = on, cx);
                                        });
                                    },
                                ))
                                .child(div().child(b(cx, "madeForKids"))),
                        )
                        .child(
                            labelled(
                                b(cx, "thumbnail"),
                                h_flex()
                                    .gap(px(12.))
                                    .items_center()
                                    .child(
                                        ui::small_button(
                                            "choose-thumbnail",
                                            b(cx, "chooseThumbnail"),
                                            move |_, cx| {
                                                let _ = choose
                                                    .update(cx, |card, cx| card.pick_thumbnail(cx));
                                            },
                                        )
                                        .disabled(live),
                                    )
                                    // A file name from the disk: shown as plain text.
                                    .when_some(file, |row, file| {
                                        row.child(
                                            div()
                                                .id("thumbnail-file")
                                                .debug_selector(|| "thumbnail-file".into())
                                                .text_size(px(12.))
                                                .child(file),
                                        )
                                        .child(
                                            ui::small_button(
                                                "remove-thumbnail",
                                                b(cx, "removeThumbnail"),
                                                move |_, cx| {
                                                    let _ = remove.update(cx, |card, cx| {
                                                        card.thumbnail = None;
                                                        cx.notify();
                                                    });
                                                },
                                            )
                                            .disabled(live),
                                        )
                                    }),
                                cx,
                            )
                            .child(ui::note(b(cx, "thumbnailNote"), cx)),
                        )
                    })
                    .children(self.error.clone().map(|error| {
                        div()
                            .id("broadcast-error")
                            .debug_selector(|| "broadcast-error".into())
                            .child(ui::alert(error, cx))
                    }))
                    .child(ui::note(b(cx, "otherPlatforms"), cx)),
            );
        card.into_any_element()
    }
}
