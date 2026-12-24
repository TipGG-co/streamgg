//! One module per screen, each in its own folder. A screen's task changes only its folder: its
//! pages (`Page`), its view and any sub-views. The shell builds a screen's view through [`view`].

pub mod clips;
pub mod first_run;
pub mod go_live;
pub mod mixer;
pub mod overlays;
pub mod scenes;
pub mod settings;
pub mod studio;
pub mod tip_control;

use gpui::{AnyView, App, Entity, Window};

use crate::app::{HeaderSlots, Screen};

/// The view of `screen`, which may fill the header through `header`.
pub fn view(
    screen: Screen,
    header: &Entity<HeaderSlots>,
    window: &mut Window,
    cx: &mut App,
) -> AnyView {
    match screen {
        Screen::Studio => studio::view(header, window, cx),
        Screen::GoLive => go_live::view(header, window, cx),
        Screen::Settings => settings::view(header, window, cx),
        Screen::Mixer => mixer::view(header, window, cx),
        Screen::Clips => clips::view(header, window, cx),
        Screen::Scenes => scenes::view(header, window, cx),
        Screen::Overlays => overlays::view(header, window, cx),
        Screen::TipControl => tip_control::view(header, window, cx),
        Screen::FirstRun => first_run::view(header, window, cx),
    }
}
