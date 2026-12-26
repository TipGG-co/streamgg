//! The text source's part of the properties dialog: what it says, its font, its colours and its
//! outline, and the settings the two systems' text sources keep them in.

use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, Context, InteractiveElement as _, IntoElement, ParentElement, SharedString,
    Styled, Window, div, px,
};
use gpui_component::color_picker::ColorPicker;
use gpui_component::input::Textarea;
use gpui_component::select::Select;
use gpui_component::switch::Switch;
use gpui_component::{h_flex, v_flex};
use serde_json::{Value, json};
use streamgg_engine::{Settings, Source};

use super::{Field, PropertiesPanel, setting_bool, unpack};
use crate::components::ErrorLine;
use crate::i18n::t;
use crate::screens::mixer::ui::Choice;
use crate::screens::studio::source_file::FileKind;
use crate::theme::{CONTROL_HEIGHT, DISPLAY, MONO, Palette, SANS};

/// What an absent setting of a text source is: the engine's default face and size here.
#[cfg(target_os = "windows")]
pub(super) const TEXT_DEFAULTS: (&str, f64) = ("Arial", 36.);
#[cfg(not(target_os = "windows"))]
pub(super) const TEXT_DEFAULTS: (&str, f64) = ("Helvetica", 32.);

/// The bits of a text source's `font.flags`.
const BOLD: u64 = 1;
const ITALIC: u64 = 2;

/// The settings that make a text source show a file's text: the switch and the file, which the
/// source types of the two systems name differently.
#[cfg(target_os = "windows")]
const TEXT_FILE: (&str, &str) = ("read_from_file", "file");
#[cfg(not(target_os = "windows"))]
const TEXT_FILE: (&str, &str) = ("from_file", "text_file");

/// The outline's colour when the settings name none, as each system's source type draws it:
/// white in GDI+'s, black in FreeType's.
#[cfg(target_os = "windows")]
pub(super) const OUTLINE_COLOR: u64 = 0xFF_FFFF;
#[cfg(not(target_os = "windows"))]
pub(super) const OUTLINE_COLOR: u64 = 0;

/// A colour (`0xAABBGGRR`) as the settings `color` (`0xBBGGRR`) and `opacity` (%) keep it.
pub(super) fn color_with_opacity(packed: u64, (color, opacity): (&str, &str)) -> Settings {
    let mut settings = Settings::new();
    settings.insert(color.into(), json!(packed & 0xFF_FFFF));
    let percent = ((packed >> 24) & 0xFF) as f64 / 255. * 100.;
    settings.insert(opacity.into(), json!(percent.round()));
    settings
}

/// The colour that `color` (`0xBBGGRR`, `fallback` when absent) and `opacity` (%) keep, as
/// `0xAABBGGRR`.
pub(super) fn stored_color_with_opacity(
    settings: &Settings,
    (color, opacity): (&str, &str),
    fallback: u64,
) -> u64 {
    let rgb = settings
        .get(color)
        .and_then(Value::as_u64)
        .unwrap_or(fallback)
        & 0xFF_FFFF;
    let percent = settings.get(opacity).and_then(Value::as_f64);
    let alpha = (percent.unwrap_or(100.).clamp(0., 100.) / 100. * 255.).round() as u64;
    rgb | alpha << 24
}

/// The settings of a text source's outline colour, on both systems.
pub(super) const OUTLINE_KEYS: (&str, &str) = ("outline_color", "outline_opacity");

/// The settings a text source's colour (`0xAABBGGRR`) is kept in on this system: the Windows
/// text source reads `color` (`0xBBGGRR`) and `opacity` (%).
#[cfg(target_os = "windows")]
pub(super) fn text_color(packed: u64) -> Settings {
    color_with_opacity(packed, ("color", "opacity"))
}

/// The macOS text source reads the two ends of a gradient, `color1` and `color2`; one colour here.
#[cfg(not(target_os = "windows"))]
pub(super) fn text_color(packed: u64) -> Settings {
    let mut settings = Settings::new();
    settings.insert("color1".into(), json!(packed));
    settings.insert("color2".into(), json!(packed));
    settings
}

/// A text source's colour as `0xAABBGGRR`, white when it has none.
#[cfg(target_os = "windows")]
pub(super) fn stored_text_color(settings: &Settings) -> u64 {
    stored_color_with_opacity(settings, ("color", "opacity"), 0xFF_FFFF)
}

#[cfg(not(target_os = "windows"))]
pub(super) fn stored_text_color(settings: &Settings) -> u64 {
    settings
        .get("color1")
        .and_then(Value::as_u64)
        .unwrap_or(0xFFFF_FFFF)
}

/// A key of a text source's `font` object.
pub(super) fn font_setting<'a>(settings: &'a Settings, key: &str) -> Option<&'a Value> {
    settings.get("font")?.as_object()?.get(key)
}

/// The font families the engine can draw a text source in: the system's. The app's bundled fonts
/// are registered with gpui only, so the engine would not find them.
pub(super) fn font_choices(stored: &str, cx: &App) -> Vec<Choice> {
    let mut names: Vec<String> = cx
        .text_system()
        .all_font_names()
        .into_iter()
        .filter(|name| ![SANS, MONO, DISPLAY].contains(&name.as_str()))
        .collect();
    if !names.iter().any(|name| name == stored) {
        names.insert(0, stored.to_owned());
    }
    names
        .into_iter()
        .map(|name| Choice {
            label: name.clone().into(),
            id: name,
        })
        .collect()
}

impl PropertiesPanel {
    /// Turns one of a text source's switches on or off. An outline turned on with no colour of
    /// its own gets black, which shows on the white text a source starts with.
    pub(super) fn set_text_switch(
        &mut self,
        key: &'static str,
        on: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(source) = self.source(cx) else {
            return;
        };
        let mut patch = Settings::new();
        patch.insert(key.into(), Value::Bool(on));
        if key == "outline" && on && !source.settings.contains_key(OUTLINE_KEYS.0) {
            patch.extend(color_with_opacity(0xFF00_0000, OUTLINE_KEYS));
            if let Some(outline) = &self.controls.outline {
                outline.update(cx, |outline, cx| {
                    outline.set_value(unpack(0xFF00_0000), window, cx)
                });
            }
        }
        self.pick_failed = false;
        self.patch_settings(patch, cx);
    }

    /// The file a text source reads, the button that chooses it, and what the source does with it.
    fn text_file_row(&self, path: &str, cx: &Context<Self>) -> impl IntoElement {
        let ids = ("text-file-path", "choose-text-file");
        v_flex()
            .gap(px(4.))
            .child(self.file_row(path, ids, FileKind::Text, TEXT_FILE.1, cx))
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(Palette::global(cx).text_2)
                    .child(t(cx, "studio.properties.text.fileNote")),
            )
    }

    /// Turns one bit of a text source's `font.flags` on or off.
    fn set_font_flag(&mut self, bit: u64, on: bool, cx: &mut Context<Self>) {
        let Some(source) = self.source(cx) else {
            return;
        };
        let flags = font_setting(&source.settings, "flags").and_then(Value::as_u64);
        let flags = flags.unwrap_or(0);
        let flags = if on { flags | bit } else { flags & !bit };
        self.patch_font("flags", json!(flags), cx);
    }

    /// Sets one key of a text source's `font`, keeping the others.
    pub(super) fn patch_font(
        &mut self,
        key: &'static str,
        value: Value,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(source) = self.source(cx) else {
            return false;
        };
        let font = source.settings.get("font").and_then(Value::as_object);
        let mut font = font.cloned().unwrap_or_default();
        font.insert(key.into(), value);
        self.patch("font", Value::Object(font), cx)
    }

    /// What a text source shows and how: its text or its file, font, colours, outline and shadow.
    pub(super) fn text_page(&self, source: &Source, cx: &Context<Self>) -> Option<AnyElement> {
        let state = self.text.as_ref()?;
        let text = |key: &str| t(cx, &format!("studio.properties.text.{key}"));
        let flags = font_setting(&source.settings, "flags").and_then(Value::as_u64);
        let flags = flags.unwrap_or(0);
        let flag = |id: &'static str, bit: u64, label: SharedString| {
            div().debug_selector(move || id.into()).child(
                Switch::new(id)
                    .checked(flags & bit != 0)
                    .label(label)
                    .on_click(cx.listener(move |panel, on: &bool, _, cx| {
                        panel.set_font_flag(bit, *on, cx)
                    })),
            )
        };
        let settings = &source.settings;
        let from_file = setting_bool(settings, TEXT_FILE.0, false);
        let outlined = setting_bool(settings, "outline", false);
        let switch = |id: &'static str, key: &'static str, on: bool, label: SharedString| {
            div().debug_selector(move || id.into()).child(
                Switch::new(id)
                    .checked(on)
                    .label(label)
                    .on_click(cx.listener(move |panel, on: &bool, window, cx| {
                        panel.set_text_switch(key, *on, window, cx)
                    })),
            )
        };
        let path = settings.get(TEXT_FILE.1).and_then(Value::as_str);
        let path = path.unwrap_or_default();
        let page = v_flex()
            .gap(px(12.))
            .child(switch(
                "text-from-file",
                TEXT_FILE.0,
                from_file,
                text("fromFile"),
            ))
            .when(!from_file, |this| {
                this.child(
                    div()
                        .debug_selector(|| "text-source-text".into())
                        .child(Textarea::new(state).aria_label(text("label"))),
                )
            })
            .when(from_file, |this| {
                this.child(self.text_file_row(path, cx))
                    .when(self.pick_failed, |this| {
                        this.child(ErrorLine(t(cx, "studio.properties.file.failed")))
                    })
            })
            .child(
                h_flex()
                    .gap(px(12.))
                    .items_end()
                    .children(self.controls.font.as_ref().map(|font| {
                        v_flex()
                            .gap(px(4.))
                            .flex_1()
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(Palette::global(cx).text_2)
                                    .child(text("font")),
                            )
                            .child(
                                div().debug_selector(|| "text-font".into()).child(
                                    Select::new(font)
                                        .search_placeholder(text("fontSearch"))
                                        .min_h(px(CONTROL_HEIGHT)),
                                ),
                            )
                    }))
                    .child(
                        div()
                            .w(px(120.))
                            .flex_none()
                            .debug_selector(|| "text-font-size".into())
                            .children(self.field(
                                Field::FontSize,
                                text("size"),
                                Some("px"),
                                false,
                                cx,
                            )),
                    ),
            )
            .child(
                h_flex()
                    .gap(px(16.))
                    .child(flag("text-bold", BOLD, text("bold")))
                    .child(flag("text-italic", ITALIC, text("italic"))),
            )
            .children(self.controls.color.as_ref().map(|color| {
                div().debug_selector(|| "text-source-color".into()).child(
                    ColorPicker::new(color)
                        .label(text("color"))
                        .accessibility_label(text("color")),
                )
            }))
            .child(
                h_flex()
                    .gap(px(16.))
                    .child(switch("text-outline", "outline", outlined, text("outline")))
                    .child(switch(
                        "text-shadow",
                        "drop_shadow",
                        setting_bool(settings, "drop_shadow", false),
                        text("shadow"),
                    )),
            )
            .when(outlined, |this| {
                this.child(
                    h_flex()
                        .gap(px(12.))
                        .items_end()
                        .child(div().w(px(120.)).flex_none().children(self.field(
                            Field::OutlineWidth,
                            text("outlineWidth"),
                            Some("px"),
                            false,
                            cx,
                        )))
                        .children(self.controls.outline.as_ref().map(|outline| {
                            div().debug_selector(|| "text-outline-color".into()).child(
                                ColorPicker::new(outline)
                                    .label(text("outlineColor"))
                                    .accessibility_label(text("outlineColor")),
                            )
                        })),
                )
            });
        Some(page.into_any_element())
    }
}
