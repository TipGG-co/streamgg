//! How the Studio is laid out: the docks' height and whether the side panel is folded. A global
//! for the app's session, so leaving the Studio and coming back keeps both.
// shortcut: not saved across restarts; save it with the settings once creators ask for that.

use gpui::{App, Global, Pixels, Window, px};

/// The docks' height until the user changes it.
pub const DOCK_HEIGHT: Pixels = px(268.);
/// The least the docks keep: their heading and about two rows.
const MIN_DOCK: Pixels = px(160.);
/// What the window keeps beside the docks at the least: the header, the status bar and the canvas
/// area's own least height.
const AROUND: Pixels = px(56. + 28. + 240.);
/// One step of the arrow keys on the docks' edge.
pub const DOCK_STEP: Pixels = px(16.);

#[derive(Default)]
struct Layout {
    dock_height: Option<Pixels>,
    /// `None` follows the window: folded while it is narrow.
    aside_folded: Option<bool>,
}

impl Global for Layout {}

/// The docks' height, within what the window leaves.
pub fn dock_height(window: &Window, cx: &App) -> Pixels {
    let wanted = cx
        .try_global::<Layout>()
        .and_then(|layout| layout.dock_height)
        .unwrap_or(DOCK_HEIGHT);
    within(wanted, window.viewport_size().height)
}

pub fn set_dock_height(height: Pixels, window: &Window, cx: &mut App) {
    cx.default_global::<Layout>().dock_height = Some(within(height, window.viewport_size().height));
}

/// Whether the side panel shows only its strip: as the user left it, else while the window is
/// narrow.
pub fn aside_folded(window: &Window, cx: &App) -> bool {
    cx.try_global::<Layout>()
        .and_then(|layout| layout.aside_folded)
        .unwrap_or_else(|| super::narrow(window))
}

pub fn set_aside_folded(folded: bool, cx: &mut App) {
    cx.default_global::<Layout>().aside_folded = Some(folded);
}

/// `height` kept between the docks' least and what a window `tall` leaves for them.
fn within(height: Pixels, tall: Pixels) -> Pixels {
    let most = if tall - AROUND > MIN_DOCK {
        tall - AROUND
    } else {
        MIN_DOCK
    };
    if height < MIN_DOCK {
        MIN_DOCK
    } else if height > most {
        most
    } else {
        height
    }
}

#[cfg(test)]
mod tests {
    use gpui::px;

    use super::{DOCK_HEIGHT, MIN_DOCK, within};

    #[test]
    fn the_docks_keep_their_least_and_leave_the_canvas_its_room() {
        // A 1366x768 laptop leaves a window about 700px tall.
        assert_eq!(within(DOCK_HEIGHT, px(700.)), DOCK_HEIGHT);
        assert_eq!(within(px(600.), px(700.)), px(700. - 324.));
        assert_eq!(within(px(40.), px(700.)), MIN_DOCK);
        // A window too short for both still shows the docks' least.
        assert_eq!(within(px(400.), px(300.)), MIN_DOCK);
    }
}
