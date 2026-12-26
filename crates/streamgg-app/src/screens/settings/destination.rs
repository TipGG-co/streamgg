//! A destination's server and write-only stream key, with its remove action.
//! A saved key can never be read back: it leaves the field
//! as soon as it is sent and only "has a key" is shown.

use gpui::{
    AnyElement, App, Context, Div, Entity, IntoElement, ParentElement, SharedString, Styled,
    Window, div, px,
};
use gpui_component::button::ButtonVariants;
use gpui_component::{Disableable, h_flex, v_flex};

use super::ui::{
    Choice, Commit, Confirm, Dropdown, Field, alert, button, error_text, field, input, note,
};
use crate::i18n::{t, t_args};
use crate::services::AppHandle;
use crate::services::error::ServiceError;
use crate::services::settings::{
    self, DestinationInput, StreamDestination, StreamKey, StreamService, YoutubeIngest,
};
use crate::theme::Palette;

/// The id the select gives a saved server that is none of YouTube's: an address typed before the
/// choice existed.
const SAVED_SERVER: &str = "saved";
/// OBS's order.
const INGESTS: [YoutubeIngest; 4] = [
    YoutubeIngest::Primary,
    YoutubeIngest::Backup,
    YoutubeIngest::PrimaryRtmp,
    YoutubeIngest::BackupRtmp,
];

/// The catalogue's key of a serialised enum value (`customRtmp`, `primaryRtmp`).
pub fn key_of<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Where {
    Url,
    Key(StreamKey),
    Remove,
}

pub struct DestinationEditor {
    pub id: u32,
    /// The board's bare "Server" and "Stream key" labels instead of naming the service.
    plain: bool,
    show_key: bool,
    ingest_open: bool,
    confirm_remove: bool,
    /// Removing failed because the keychain would not delete the key: offer to remove anyway.
    key_stuck: bool,
    /// Set when the editor was just opened for a new destination: its next draw focuses the server
    /// field if that is empty, else the key field.
    pub focus_first_empty: bool,
    error: Option<(Where, SharedString)>,
}

impl DestinationEditor {
    pub fn new(id: u32, plain: bool) -> Self {
        Self {
            id,
            plain,
            show_key: false,
            ingest_open: false,
            confirm_remove: false,
            key_stuck: false,
            focus_first_empty: false,
            error: None,
        }
    }

    fn run<T>(
        &mut self,
        place: Where,
        result: Result<T, ServiceError>,
        cx: &mut Context<Self>,
    ) -> bool {
        match result {
            Ok(_) => {
                self.error = None;
                cx.notify();
                true
            }
            Err(error) => {
                self.error = Some((place, error_text(cx, &error)));
                cx.notify();
                false
            }
        }
    }

    fn app(cx: &App) -> Option<AppHandle> {
        AppHandle::try_global(cx).cloned()
    }

    /// Saves the server when it changed. The text stays where it is if it is rejected.
    fn save_url(
        &mut self,
        service: StreamService,
        current: &str,
        typed: &str,
        cx: &mut Context<Self>,
    ) {
        if typed == current {
            return;
        }
        let Some(app) = Self::app(cx) else { return };
        let result = settings::save_destination(
            &app,
            DestinationInput {
                id: Some(self.id),
                service,
                server_url: typed.to_owned(),
            },
        );
        self.run(Where::Url, result, cx);
    }

    /// Sends the key to the keychain. True when it left the field.
    fn save_key(&mut self, which: StreamKey, key: &str, cx: &mut Context<Self>) -> bool {
        let Some(app) = Self::app(cx) else {
            return false;
        };
        let result = match which {
            StreamKey::Main => settings::set_stream_key(&app, self.id, key),
            StreamKey::Vertical => settings::set_vertical_key(&app, self.id, key),
        };
        self.run(Where::Key(which), result, cx)
    }

    fn clear_key(&mut self, which: StreamKey, cx: &mut Context<Self>) {
        let Some(app) = Self::app(cx) else { return };
        let result = match which {
            StreamKey::Main => settings::clear_stream_key(&app, self.id),
            StreamKey::Vertical => settings::clear_vertical_key(&app, self.id),
        };
        self.run(Where::Key(which), result, cx);
    }

    /// One write-only key: its field with Show, then Save and Remove. The key leaves the field as soon as it is sent;
    /// it is never kept or shown again.
    fn key_entry(
        this: &Entity<Self>,
        which: StreamKey,
        saved: bool,
        label: SharedString,
        window: &mut Window,
        cx: &mut App,
    ) -> (Entity<Field>, AnyElement, Div) {
        let editor = this.read(cx);
        let (id, show_key, error) = (editor.id, editor.show_key, editor.error.clone());
        let slug = match which {
            StreamKey::Main => format!("key-{id}"),
            StreamKey::Vertical => format!("vertical-key-{id}"),
        };
        let d = |cx: &App, key: &str| t(cx, &format!("settings.stream.destinations.{key}"));
        let entry = field(
            window,
            cx,
            SharedString::from(format!("field-{slug}")),
            "",
            saved.then(|| d(cx, "keyReplace")),
            !show_key,
            Commit::OnEnter,
            {
                let target = this.clone();
                move |typed, _, cx| {
                    !typed.is_empty()
                        && target.update(cx, |editor, cx| editor.save_key(which, typed, cx))
                }
            },
        );
        let empty = entry.read(cx).text(cx).is_empty();
        let (toggle, save, clear) = (this.clone(), this.clone(), this.clone());
        let row = v_flex()
            .gap(px(4.))
            .child(note(label, cx))
            .child(
                h_flex()
                    .gap(px(8.))
                    .items_center()
                    .child(div().flex_1().child(input(&entry, slug.clone(), cx)))
                    .child(button(
                        format!("show-{slug}"),
                        d(cx, if show_key { "hideKey" } else { "showKey" }),
                        move |_, cx| {
                            toggle.update(cx, |editor, cx| {
                                editor.show_key = !editor.show_key;
                                cx.notify();
                            })
                        },
                    )),
            )
            .children(
                error
                    .filter(|(place, _)| *place == Where::Key(which))
                    .map(|(_, message)| alert(message, cx)),
            )
            .into_any_element();
        let actions = h_flex()
            .flex_wrap()
            .gap(px(8.))
            .child(
                button(format!("save-{slug}"), d(cx, "saveKey"), {
                    let entry = entry.clone();
                    move |window, cx| {
                        let typed = entry.read(cx).text(cx);
                        // Taken out of the field first, then sent.
                        if save.update(cx, |editor, cx| editor.save_key(which, &typed, cx)) {
                            entry.update(cx, |field, cx| field.clear(window, cx));
                        }
                    }
                })
                .disabled(empty),
            )
            .children(saved.then(|| {
                button(format!("clear-{slug}"), d(cx, "clearKey"), move |_, cx| {
                    clear.update(cx, |editor, cx| editor.clear_key(which, cx))
                })
            }));
        (entry, row, actions)
    }

    /// Removes the destination; `keep_key` once the user chose to leave a key the keychain refused to delete.
    fn remove(&mut self, keep_key: bool, cx: &mut Context<Self>) {
        let Some(app) = Self::app(cx) else { return };
        let result = settings::remove_destination(&app, self.id, keep_key);
        self.key_stuck = matches!(result, Err(ServiceError::Keychain { .. }));
        self.run(Where::Remove, result, cx);
    }

    /// The remove confirmation, drawn over the whole section.
    pub fn overlay(
        this: &Entity<Self>,
        destination: &StreamDestination,
        cx: &App,
    ) -> Option<AnyElement> {
        let editor = this.read(cx);
        if !editor.confirm_remove {
            return None;
        }
        let name = t(
            cx,
            &format!(
                "settings.stream.destinations.services.{}",
                key_of(&destination.service)
            ),
        );
        let (yes, no) = (this.clone(), this.clone());
        Some(
            Confirm::new(
                "remove-destination",
                t_args(
                    cx,
                    "settings.stream.destinations.removeTitle",
                    &[("name", &name)],
                ),
                t(cx, "settings.stream.destinations.removeBody"),
                t(cx, "settings.stream.destinations.remove"),
                t(cx, "settings.cancel"),
                move |_, cx| {
                    yes.update(cx, |editor, cx| {
                        editor.confirm_remove = false;
                        editor.remove(false, cx);
                    })
                },
                move |_, cx| {
                    no.update(cx, |editor, cx| {
                        editor.confirm_remove = false;
                        cx.notify();
                    })
                },
            )
            .destructive()
            .into_any_element(),
        )
    }

    pub fn render_for(
        this: &Entity<Self>,
        destination: &StreamDestination,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let editor = this.read(cx);
        let (plain, ingest_open) = (editor.plain, editor.ingest_open);
        let key_stuck = editor.key_stuck;
        let error = editor.error.clone();
        let d = |cx: &App, key: &str| t(cx, &format!("settings.stream.destinations.{key}"));
        let name = d(cx, &format!("services.{}", key_of(&destination.service)));
        let id = destination.id;

        // YouTube picks one of its ingest servers; another server is a Custom RTMP destination.
        let ingest = destination
            .ingest
            .as_ref()
            .filter(|_| destination.service == StreamService::Youtube);
        let mut server_field = None;
        let server: AnyElement = match ingest {
            Some(ingest) => {
                let mut choices = Vec::new();
                if ingest.choice.is_none() {
                    choices.push(Choice::new(SAVED_SERVER, destination.server_url.clone()));
                }
                for each in INGESTS {
                    let offered = ingest.available.contains(&each);
                    let label = d(cx, &format!("ingest.{}", key_of(&each)));
                    let legacy =
                        matches!(each, YoutubeIngest::PrimaryRtmp | YoutubeIngest::BackupRtmp);
                    choices.push(Choice {
                        id: key_of(&each).into(),
                        label: if offered {
                            label
                        } else {
                            t_args(
                                cx,
                                "settings.stream.destinations.ingest.notOffered",
                                &[("label", &label)],
                            )
                        },
                        disabled: !offered,
                        group: legacy.then(|| d(cx, "ingest.legacy")),
                    });
                }
                let selected = ingest
                    .choice
                    .map_or(SAVED_SERVER.to_owned(), |choice| key_of(&choice));
                let (toggle, pick) = (this.clone(), this.clone());
                v_flex()
                    .gap(px(4.))
                    .child(note(d(cx, "ingest.label"), cx))
                    .child(
                        Dropdown::new(
                            format!("ingest-{id}"),
                            choices,
                            Some(selected.into()),
                            move |_, cx| {
                                toggle.update(cx, |editor, cx| {
                                    editor.ingest_open = !editor.ingest_open;
                                    cx.notify();
                                })
                            },
                            move |chosen, _, cx| {
                                let Some(choice) =
                                    INGESTS.iter().find(|each| key_of(*each) == chosen.as_ref())
                                else {
                                    return;
                                };
                                pick.update(cx, |editor, cx| {
                                    editor.ingest_open = false;
                                    if let Some(app) = Self::app(cx) {
                                        let result =
                                            settings::set_destination_ingest(&app, id, *choice);
                                        editor.run(Where::Url, result, cx);
                                    }
                                })
                            },
                        )
                        .open(ingest_open),
                    )
                    .children(
                        error
                            .as_ref()
                            .filter(|(place, _)| *place == Where::Url)
                            .map(|(_, message)| alert(message.clone(), cx)),
                    )
                    .into_any_element()
            }
            None => {
                let (target, current, service) = (
                    this.clone(),
                    destination.server_url.clone(),
                    destination.service,
                );
                let entry = field(
                    window,
                    cx,
                    SharedString::from(format!("field-server-{id}")),
                    &destination.server_url,
                    Some("rtmp://".into()),
                    false,
                    Commit::EnterOrBlur,
                    move |typed, _, cx| {
                        target.update(cx, |editor, cx| {
                            editor.save_url(service, &current, typed, cx)
                        });
                        false
                    },
                );
                server_field = Some(entry.clone());
                let label = if plain {
                    d(cx, "serverPlain")
                } else {
                    t_args(
                        cx,
                        "settings.stream.destinations.server",
                        &[("name", &name)],
                    )
                };
                v_flex()
                    .gap(px(4.))
                    .child(note(label, cx))
                    .child(input(&entry, format!("server-{id}"), cx))
                    .children(
                        error
                            .as_ref()
                            .filter(|(place, _)| *place == Where::Url)
                            .map(|(_, message)| alert(message.clone(), cx)),
                    )
                    .into_any_element()
            }
        };

        let key_label = if plain {
            d(cx, "keyPlain")
        } else {
            t_args(cx, "settings.stream.destinations.key", &[("name", &name)])
        };
        let (key_field, key_row, key_actions) = Self::key_entry(
            this,
            StreamKey::Main,
            destination.has_key,
            key_label,
            window,
            cx,
        );
        // The second key is asked for only where it is used.
        let vertical = (destination.vertical || destination.has_vertical_key).then(|| {
            let label = d(cx, "verticalKey");
            let (_, row, actions) = Self::key_entry(
                this,
                StreamKey::Vertical,
                destination.has_vertical_key,
                label,
                window,
                cx,
            );
            v_flex()
                .gap(px(8.))
                .child(row)
                .child(actions)
                .child(note(d(cx, "verticalKeyHelp"), cx))
        });
        if this.update(cx, |editor, _| {
            std::mem::take(&mut editor.focus_first_empty)
        }) {
            let target = server_field
                .filter(|field| field.read(cx).text(cx).is_empty())
                .unwrap_or_else(|| key_field.clone());
            target
                .read(cx)
                .input
                .clone()
                .update(cx, |input, cx| input.focus(window, cx));
        }
        let (remove, anyway) = (this.clone(), this.clone());
        // A refused key gets its own message and the way out; any other remove error is shown as is.
        let remove_error = error
            .as_ref()
            .filter(|(place, _)| *place == Where::Remove)
            .map(|(_, message)| {
                let message = if key_stuck {
                    d(cx, "keyStuck")
                } else {
                    message.clone()
                };
                v_flex()
                    .gap(px(8.))
                    .child(alert(message, cx))
                    .children(key_stuck.then(|| {
                        div().child(
                            button(
                                format!("remove-anyway-{id}"),
                                d(cx, "removeAnyway"),
                                move |_, cx| {
                                    anyway.update(cx, |editor, cx| editor.remove(true, cx))
                                },
                            )
                            .danger(),
                        )
                    }))
            });
        let p = *Palette::global(cx);
        v_flex()
            .gap(px(12.))
            .px(px(16.))
            .py(px(12.))
            .child(server)
            .child(
                v_flex()
                    .gap(px(8.))
                    .child(key_row)
                    .child(
                        key_actions.child(div().flex_1()).child(
                            button(
                                format!("remove-destination-{id}"),
                                d(cx, "remove"),
                                move |_, cx| {
                                    remove.update(cx, |editor, cx| {
                                        editor.confirm_remove = true;
                                        cx.notify();
                                    })
                                },
                            )
                            .danger(),
                        ),
                    )
                    .children(remove_error)
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(p.text_2)
                            .child(d(cx, if plain { "hiddenHint" } else { "keyHelp" })),
                    ),
            )
            .children(vertical)
            .into_any_element()
    }
}

/// No custom destination yet: the same fields, saved by creating the destination and then its key.
pub struct NewCustomRtmp {
    show_key: bool,
    error: Option<SharedString>,
}

impl NewCustomRtmp {
    pub fn new() -> Self {
        Self {
            show_key: false,
            error: None,
        }
    }

    /// True when the destination and its key were saved: only then may the key leave the field.
    fn save(&mut self, url: &str, key: &str, cx: &mut Context<Self>) -> bool {
        let Some(app) = AppHandle::try_global(cx).cloned() else {
            return false;
        };
        let created = settings::save_destination(
            &app,
            DestinationInput {
                id: None,
                service: StreamService::CustomRtmp,
                server_url: url.to_owned(),
            },
        );
        let result = created.and_then(|created| {
            if key.is_empty() {
                Ok(())
            } else {
                settings::set_stream_key(&app, created.id, key).map(|_| ())
            }
        });
        let saved = result.is_ok();
        self.error = result.err().map(|error| error_text(cx, &error));
        cx.notify();
        saved
    }

    pub fn render_for(this: &Entity<Self>, window: &mut Window, cx: &mut App) -> AnyElement {
        let show_key = this.read(cx).show_key;
        let error = this.read(cx).error.clone();
        let d = |cx: &App, key: &str| t(cx, &format!("settings.stream.destinations.{key}"));
        let url = field(
            window,
            cx,
            "field-new-custom-server",
            "",
            Some("rtmp://".into()),
            false,
            Commit::OnEnter,
            |_, _, _| false,
        );
        let key = field(
            window,
            cx,
            "field-new-custom-key",
            "",
            None,
            !show_key,
            Commit::OnEnter,
            |_, _, _| false,
        );
        let empty = url.read(cx).text(cx).trim().is_empty();
        let (toggle, save) = (this.clone(), this.clone());
        v_flex()
            .gap(px(12.))
            .px(px(16.))
            .py(px(12.))
            .child(
                v_flex()
                    .gap(px(4.))
                    .child(note(d(cx, "serverPlain"), cx))
                    .child(input(&url, "new-custom-server", cx))
                    .children(error.map(|message| alert(message, cx))),
            )
            .child(
                v_flex()
                    .gap(px(4.))
                    .child(note(d(cx, "keyPlain"), cx))
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .items_center()
                            .child(div().flex_1().child(input(&key, "new-custom-key", cx)))
                            .child(button(
                                "show-new-custom-key",
                                d(cx, if show_key { "hideKey" } else { "showKey" }),
                                move |_, cx| {
                                    toggle.update(cx, |new, cx| {
                                        new.show_key = !new.show_key;
                                        cx.notify();
                                    })
                                },
                            )),
                    ),
            )
            .child(
                div().child(
                    button("save-new-custom", d(cx, "saveKey"), {
                        let (url, key) = (url.clone(), key.clone());
                        move |window, cx| {
                            let (typed_url, typed_key) =
                                (url.read(cx).text(cx), key.read(cx).text(cx));
                            let saved = save
                                .update(cx, |new, cx| new.save(typed_url.trim(), &typed_key, cx));
                            // The key leaves the field once it is sent; a refused save keeps it.
                            if saved {
                                key.update(cx, |field, cx| field.clear(window, cx));
                            }
                        }
                    })
                    .disabled(empty),
                ),
            )
            .child(note(d(cx, "hiddenHint"), cx))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use gpui::{AppContext as _, TestAppContext};

    use super::NewCustomRtmp;

    #[gpui::test]
    fn a_refused_new_custom_destination_says_so_so_the_key_stays_in_its_field(
        cx: &mut TestAppContext,
    ) {
        let _app = super::super::testing::start(cx, "destination-refused");
        let new = cx.new(|_| NewCustomRtmp::new());
        assert!(!new.update(cx, |new, cx| new.save("not a server", "secret", cx)));
        assert!(new.update(cx, |new, cx| new.save("rtmp://live.example/app", "", cx)));
    }
}
