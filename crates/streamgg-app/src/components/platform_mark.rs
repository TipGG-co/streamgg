//! The square mark of a platform: its own logo, or centred mono text ("RTMP") where there is none.

use gpui::{App, FontWeight, IntoElement, ParentElement, Styled, StyledImage as _, div, img, px};

use crate::theme::{MONO, Palette};

/// The logo of the platform with this tag. Custom RTMP is no platform: it keeps its text.
fn logo(tag: &str) -> Option<&'static str> {
    Some(match tag {
        "YT" => "platforms/youtube.svg",
        "TW" => "platforms/twitch.svg",
        "TT" => "platforms/tiktok.svg",
        "FB" => "platforms/facebook.svg",
        "KI" => "platforms/kick.svg",
        "RS" => "platforms/restream.svg",
        _ => return None,
    })
}

/// A `size` px square holding the logo of `tag`, or `tag` itself; longer tags get a smaller size so
/// "RTMP" fits. The platform's name stands next to it, so the logo has no label of its own.
pub fn platform_mark(tag: &'static str, size: f32, cx: &App) -> impl IntoElement {
    let p = Palette::global(cx);
    let square = div()
        .size(px(size))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .border_1()
        .border_color(p.border_strong)
        .bg(p.ground);
    match logo(tag) {
        Some(path) => square.child(
            img(path)
                .size(px(size * 0.55))
                .object_fit(gpui::ObjectFit::Contain),
        ),
        None => square
            .text_color(p.text_soft)
            .font_family(MONO)
            .font_weight(FontWeight::MEDIUM)
            .text_size(px(if tag.len() > 2 { 10. } else { 12. }))
            .child(tag),
    }
}

#[cfg(test)]
mod tests {
    use gpui::AssetSource as _;

    use super::logo;
    use crate::services::settings::StreamService;

    #[test]
    fn every_platform_with_a_logo_has_its_file() {
        use StreamService::*;
        for service in [Youtube, Twitch, Tiktok, Facebook, Kick, Restream] {
            let path = logo(crate::screens::settings::service_tag(service)).expect("a logo");
            assert!(
                crate::assets::Assets.load(path).unwrap().is_some(),
                "{path}"
            );
        }
        assert_eq!(
            logo(crate::screens::settings::service_tag(CustomRtmp)),
            None
        );
    }
}
