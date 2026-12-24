//! When a captured window is shown as its screen's picture instead of its own: the rules, without
//! the system calls, so that their tests run on every system.
//!
//! Windows Graphics Capture shows a game in exclusive full screen (an OpenGL game such as
//! Minecraft Java) as one frozen picture. While such a window fills its screen and nothing else
//! shows there, a picture of the screen is a picture of the window, and the screen can be
//! duplicated (`win/duplication.rs`) with no hook in the game's process.

use std::time::{Duration, Instant};

/// A rectangle on the desktop, in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rect {
    pub(crate) left: i32,
    pub(crate) top: i32,
    pub(crate) right: i32,
    pub(crate) bottom: i32,
}

impl Rect {
    fn overlaps(&self, other: &Rect) -> bool {
        self.left < other.right
            && other.left < self.right
            && self.top < other.bottom
            && other.top < self.bottom
    }
}

/// A shown window in front of the captured one.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Above {
    pub(crate) rect: Rect,
    /// It belongs to the captured window: a dialog of the game.
    pub(crate) owned: bool,
    /// Clicks go through it, as through the overlays drawn over games (Steam's, Discord's, the
    /// graphics card's). They show on the screen too, and a stream of the game has them anyway.
    pub(crate) click_through: bool,
}

/// Whether a window at `window` fills the screen at `screen` and a picture of that screen shows
/// nothing but it: it covers exactly the screen, and no window `above` it shows there but its own
/// and click-through overlays. A maximised window reaches past the screen's edges, so it is not
/// one; another app's window in front would be in the picture, which its user never put on a
/// stream. `above` is read only when the window covers the screen.
pub(crate) fn fills(window: Rect, screen: Rect, above: impl IntoIterator<Item = Above>) -> bool {
    window == screen
        && !above
            .into_iter()
            .any(|other| !other.owned && !other.click_through && other.rect.overlaps(&window))
}

/// The time between two looks at the window.
const LOOK: Duration = Duration::from_millis(250);
/// The looks in a row that have to find the window filling its screen: not while a window grows
/// from the taskbar to full screen, and not while a game is still changing the display's mode.
const LOOKS: u32 = 2;

/// How long a screen that could not be duplicated is left alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// The system is busy with the screen (a new display mode, the secure desktop).
    Soon,
    /// This cannot work as things are: the screen is on another graphics card than ours, or it
    /// is rotated.
    Later,
}

impl Refusal {
    fn wait(self) -> Duration {
        match self {
            Self::Soon => Duration::from_secs(2),
            Self::Later => Duration::from_secs(60),
        }
    }
}

/// Remembers the looks at one window. A screen is named by a number (its handle).
#[derive(Debug, Default)]
pub(crate) struct Watch {
    looked: Option<Instant>,
    /// The screen the window filled at the last look, and for how many looks in a row.
    filled: Option<(usize, u32)>,
    /// A screen that could not be duplicated, and until when it is not tried again.
    refused: Option<(usize, Instant)>,
}

impl Watch {
    /// Whether it is time to look again: four times a second.
    pub(crate) fn due(&mut self, now: Instant) -> bool {
        let due = self
            .looked
            .is_none_or(|looked| now.duration_since(looked) >= LOOK);
        if due {
            self.looked = Some(now);
        }
        due
    }

    /// Takes what a look found: the screen the window fills, if it fills one. Returns the screen
    /// to show instead of the window, once it filled the same screen for [`LOOKS`] looks; `None`
    /// as soon as one look finds it does not.
    pub(crate) fn look(&mut self, fills: Option<usize>, now: Instant) -> Option<usize> {
        if self.refused.is_some_and(|(_, until)| now >= until) {
            self.refused = None;
        }
        let fills =
            fills.filter(|screen| self.refused.is_none_or(|(refused, _)| refused != *screen));
        self.filled = fills.map(|screen| match self.filled {
            Some((filled, looks)) if filled == screen => (screen, (looks + 1).min(LOOKS)),
            _ => (screen, 1),
        });
        self.filled
            .filter(|(_, looks)| *looks >= LOOKS)
            .map(|(screen, _)| screen)
    }

    /// Notes that `screen` could not be duplicated: it is not the answer again until the wait is
    /// over, and then only after [`LOOKS`] new looks.
    pub(crate) fn refuse(&mut self, screen: usize, refusal: Refusal, now: Instant) {
        self.refused = Some((screen, now + refusal.wait()));
        self.filled = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: Rect = Rect {
        left: 0,
        top: 0,
        right: 2560,
        bottom: 1440,
    };

    fn above(rect: Rect) -> Above {
        Above {
            rect,
            owned: false,
            click_through: false,
        }
    }

    #[test]
    fn only_a_window_that_covers_exactly_its_screen_fills_it() {
        assert!(fills(SCREEN, SCREEN, []));
        // A second screen to the left of the first.
        let left = Rect {
            left: -1920,
            right: 0,
            bottom: 1080,
            ..SCREEN
        };
        assert!(fills(left, left, []));
        // Maximised: eight pixels past every edge.
        let maximised = Rect {
            left: -8,
            top: -8,
            right: 2568,
            bottom: 1448,
        };
        assert!(!fills(maximised, SCREEN, []));
        // A window, and a borderless one that leaves the taskbar free.
        let windowed = Rect {
            left: 100,
            top: 100,
            right: 1380,
            bottom: 820,
        };
        assert!(!fills(windowed, SCREEN, []));
        let free = Rect {
            bottom: 1392,
            ..SCREEN
        };
        assert!(!fills(free, SCREEN, []));
    }

    #[test]
    fn a_window_in_front_ends_it_unless_it_is_its_own_or_an_overlay() {
        let chat = Rect {
            left: 2000,
            top: 900,
            right: 2500,
            bottom: 1400,
        };
        assert!(!fills(SCREEN, SCREEN, [above(chat)]));
        let dialog = Above {
            owned: true,
            ..above(chat)
        };
        let overlay = Above {
            click_through: true,
            ..above(SCREEN)
        };
        assert!(fills(SCREEN, SCREEN, [dialog, overlay]));
        assert!(!fills(SCREEN, SCREEN, [dialog, overlay, above(chat)]));
        // On another screen, and one that only touches the edge: neither shows on this one.
        let elsewhere = Rect {
            left: 2560,
            top: 0,
            right: 4480,
            bottom: 1080,
        };
        assert!(fills(SCREEN, SCREEN, [above(elsewhere)]));
        // One pixel into the screen is in the picture.
        let reaching = Rect {
            left: 2559,
            ..elsewhere
        };
        assert!(!fills(SCREEN, SCREEN, [above(reaching)]));
    }

    #[test]
    fn the_windows_in_front_are_not_asked_about_for_a_window_that_does_not_cover_its_screen() {
        let windowed = Rect {
            right: 1280,
            bottom: 720,
            ..SCREEN
        };
        let asked = std::iter::from_fn(|| -> Option<Above> { panic!("asked") });
        assert!(!fills(windowed, SCREEN, asked));
    }

    #[test]
    fn a_look_is_due_four_times_a_second() {
        let start = Instant::now();
        let mut watch = Watch::default();
        assert!(watch.due(start));
        assert!(!watch.due(start + Duration::from_millis(16)));
        assert!(!watch.due(start + Duration::from_millis(249)));
        assert!(watch.due(start + Duration::from_millis(250)));
        assert!(!watch.due(start + Duration::from_millis(400)));
        assert!(watch.due(start + Duration::from_millis(500)));
    }

    #[test]
    fn the_screen_is_shown_after_two_looks_in_a_row_and_the_window_after_one() {
        let now = Instant::now();
        let mut watch = Watch::default();
        assert_eq!(watch.look(Some(1), now), None);
        assert_eq!(watch.look(Some(1), now), Some(1));
        assert_eq!(watch.look(Some(1), now), Some(1));
        // Alt+Tab: back to the window at once, and two looks again after that.
        assert_eq!(watch.look(None, now), None);
        assert_eq!(watch.look(Some(1), now), None);
        // A look in between that finds it does not fill starts the count again.
        assert_eq!(watch.look(None, now), None);
        assert_eq!(watch.look(Some(1), now), None);
        assert_eq!(watch.look(Some(1), now), Some(1));
        // Moved to another screen: that one has to be seen twice too.
        assert_eq!(watch.look(Some(2), now), None);
        assert_eq!(watch.look(Some(2), now), Some(2));
    }

    #[test]
    fn a_screen_that_could_not_be_duplicated_is_left_alone_for_a_while() {
        let start = Instant::now();
        let after = |seconds: u64| start + Duration::from_secs(seconds);
        let mut watch = Watch::default();
        assert_eq!(watch.look(Some(1), start), None);
        assert_eq!(watch.look(Some(1), start), Some(1));
        watch.refuse(1, Refusal::Soon, start);
        assert_eq!(watch.look(Some(1), after(0)), None);
        assert_eq!(watch.look(Some(1), after(1)), None);
        assert_eq!(watch.look(Some(1), after(1)), None);
        // Another screen is not held back by it.
        assert_eq!(watch.look(Some(2), after(1)), None);
        assert_eq!(watch.look(Some(2), after(1)), Some(2));
        // After the wait: two looks again.
        assert_eq!(watch.look(Some(1), after(2)), None);
        assert_eq!(watch.look(Some(1), after(2)), Some(1));

        // A screen on another graphics card, or a rotated one, waits much longer.
        watch.refuse(1, Refusal::Later, after(2));
        assert_eq!(watch.look(Some(1), after(30)), None);
        assert_eq!(watch.look(Some(1), after(61)), None);
        assert_eq!(watch.look(Some(1), after(62)), None);
        assert_eq!(watch.look(Some(1), after(62)), Some(1));
    }
}
