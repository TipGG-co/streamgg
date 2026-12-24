//! Routes: one variant per screen, each carrying that screen's page (`screens::<name>::Page`), so a
//! screen adds or changes its pages in its own folder and never here.

use crate::screens::{
    clips, first_run, go_live, mixer, overlays, scenes, settings, studio, tip_control,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Studio(studio::Page),
    GoLive(go_live::Page),
    Settings(settings::Page),
    Mixer(mixer::Page),
    Clips(clips::Page),
    Scenes(scenes::Page),
    Overlays(overlays::Page),
    TipControl(tip_control::Page),
    FirstRun(first_run::Page),
}

/// The screen a route shows. Moving between pages of one screen keeps the screen's view (the
/// Studio's docks and side panel stay mounted, as `StudioFrame` did).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Screen {
    Studio,
    GoLive,
    Settings,
    Mixer,
    Clips,
    Scenes,
    Overlays,
    TipControl,
    FirstRun,
}

/// The app frame around a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chrome {
    /// The header and the nav rail.
    Studio,
    /// The header and the nav rail; with `back`, "Return to studio" instead of Go Live.
    Plain { back: bool },
    /// The header without the nav rail.
    Focus { back: bool },
    /// Neither: the screen draws everything (first run).
    None,
    /// A native window of its own, without an app frame (ADR 0012, 0013, 0014).
    Window(ChildWindow),
}

impl Chrome {
    pub fn header(self) -> bool {
        matches!(self, Self::Studio | Self::Plain { .. } | Self::Focus { .. })
    }

    pub fn nav_rail(self) -> bool {
        matches!(self, Self::Studio | Self::Plain { .. })
    }

    pub fn back(self) -> bool {
        matches!(
            self,
            Self::Plain { back: true } | Self::Focus { back: true }
        )
    }
}

/// The windows besides the main one. Each exists only while it is open (ADR 0012, 0013).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChildWindow {
    Settings,
    Mixer,
    Chat,
    Tips,
}

impl ChildWindow {
    /// Its first size and its smallest, in logical pixels.
    pub fn sizes(self) -> ((f32, f32), (f32, f32)) {
        match self {
            Self::Settings => ((960., 680.), (560., 400.)),
            Self::Mixer => ((1200., 720.), (560., 400.)),
            Self::Chat | Self::Tips => ((380., 640.), (280., 240.)),
        }
    }

    /// The i18n key of its title bar.
    pub fn title_key(self) -> &'static str {
        match self {
            Self::Settings => settings::TITLE,
            Self::Mixer => mixer::TITLE,
            Self::Chat => "studio.aside.tab.chat",
            Self::Tips => "studio.aside.tab.tips",
        }
    }
}

impl Route {
    /// Where the app starts.
    pub const HOME: Self = Self::Studio(studio::Page::Main);

    pub fn screen(self) -> Screen {
        match self {
            Self::Studio(_) => Screen::Studio,
            Self::GoLive(_) => Screen::GoLive,
            Self::Settings(_) => Screen::Settings,
            Self::Mixer(_) => Screen::Mixer,
            Self::Clips(_) => Screen::Clips,
            Self::Scenes(_) => Screen::Scenes,
            Self::Overlays(_) => Screen::Overlays,
            Self::TipControl(_) => Screen::TipControl,
            Self::FirstRun(_) => Screen::FirstRun,
        }
    }

    pub fn chrome(self) -> Chrome {
        match self {
            Self::Studio(page) => page.chrome(),
            Self::GoLive(page) => page.chrome(),
            Self::Settings(page) => page.chrome(),
            Self::Mixer(page) => page.chrome(),
            Self::Clips(page) => page.chrome(),
            Self::Scenes(page) => page.chrome(),
            Self::Overlays(page) => page.chrome(),
            Self::TipControl(page) => page.chrome(),
            Self::FirstRun(page) => page.chrome(),
        }
    }

    /// The route's path (`/settings/general`).
    pub fn path(self) -> &'static str {
        match self {
            Self::Studio(page) => page.path(),
            Self::GoLive(page) => page.path(),
            Self::Settings(page) => page.path(),
            Self::Mixer(page) => page.path(),
            Self::Clips(page) => page.path(),
            Self::Scenes(page) => page.path(),
            Self::Overlays(page) => page.path(),
            Self::TipControl(page) => page.path(),
            Self::FirstRun(page) => page.path(),
        }
    }

    /// Every route, screen by screen.
    pub fn all() -> impl Iterator<Item = Self> {
        let studio = studio::Page::ALL.into_iter().map(Self::Studio);
        let go_live = go_live::Page::ALL.into_iter().map(Self::GoLive);
        let settings = settings::Page::ALL.into_iter().map(Self::Settings);
        let mixer = mixer::Page::ALL.into_iter().map(Self::Mixer);
        let clips = clips::Page::ALL.into_iter().map(Self::Clips);
        let scenes = scenes::Page::ALL.into_iter().map(Self::Scenes);
        let overlays = overlays::Page::ALL.into_iter().map(Self::Overlays);
        let tip_control = tip_control::Page::ALL.into_iter().map(Self::TipControl);
        let first_run = first_run::Page::ALL.into_iter().map(Self::FirstRun);
        studio
            .chain(go_live)
            .chain(settings)
            .chain(mixer)
            .chain(clips)
            .chain(scenes)
            .chain(overlays)
            .chain(tip_control)
            .chain(first_run)
    }

    /// The route at a path, for deep links, the app menu and the tray.
    #[allow(dead_code)] // Used once deep links and the app menu are ported.
    pub fn from_path(path: &str) -> Option<Self> {
        Self::all().find(|route| route.path() == path)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::Route;

    #[test]
    fn every_route_has_its_own_path_and_comes_back_from_it() {
        let paths: HashSet<_> = Route::all().map(Route::path).collect();
        assert_eq!(paths.len(), Route::all().count(), "two routes share a path");
        for route in Route::all() {
            assert_eq!(Route::from_path(route.path()), Some(route));
        }
        assert_eq!(Route::from_path("/"), Some(Route::HOME));
    }
}
