//! The selection box: where it is for an item, and resizing it from one of its handles.

use streamgg_engine::{Sizing, Transform};

/// A selection handle: a corner or an edge midpoint, by compass direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handle {
    Nw,
    N,
    Ne,
    E,
    Se,
    S,
    Sw,
    W,
}

impl Handle {
    pub const ALL: [Self; 8] = [
        Self::Nw,
        Self::Ne,
        Self::Sw,
        Self::Se,
        Self::N,
        Self::S,
        Self::W,
        Self::E,
    ];

    pub fn west(self) -> bool {
        matches!(self, Self::Nw | Self::Sw | Self::W)
    }

    pub fn east(self) -> bool {
        matches!(self, Self::Ne | Self::Se | Self::E)
    }

    pub fn north(self) -> bool {
        matches!(self, Self::Nw | Self::N | Self::Ne)
    }

    pub fn south(self) -> bool {
        matches!(self, Self::Sw | Self::S | Self::Se)
    }
}

/// A box in canvas pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Whether an item stands upright or on its side, so that its box is a rectangle on the canvas.
pub fn square(transform: &Transform) -> bool {
    transform.rotation % 90. == 0.
}

/// The rectangle around an item's turned box; `None` for an item without a box.
pub fn outline(transform: &Transform) -> Option<Rect> {
    let Sizing::Box { width, height, .. } = transform.sizing else {
        return None;
    };
    let (sin, cos) = transform.rotation.to_radians().sin_cos();
    // The engine turns the box clockwise around its top-left corner.
    let xs = [0., width * cos, -height * sin, width * cos - height * sin];
    let ys = [0., width * sin, height * cos, width * sin + height * cos];
    let span = |ends: [f64; 4]| {
        let (from, to) = ends.iter().fold((0_f64, 0_f64), |(from, to), end| {
            (from.min(*end), to.max(*end))
        });
        (from, to - from)
    };
    let ((x, width), (y, height)) = (span(xs), span(ys));
    Some(Rect {
        x: transform.x + x,
        y: transform.y + y,
        width,
        height,
    })
}

/// `transform` with its [`outline`] at `rect`. Only an item that is [`square`] takes another size.
pub fn within(transform: Transform, rect: Rect) -> Option<Transform> {
    let (from, Sizing::Box { width, height, fit }) = (outline(&transform)?, transform.sizing)
    else {
        return None;
    };
    let resized = (from.width, from.height) != (rect.width, rect.height);
    let (width, height) = match resized && square(&transform) {
        false => (width, height),
        true if transform.rotation % 180. == 0. => (rect.width, rect.height),
        true => (rect.height, rect.width),
    };
    let sized = Transform {
        x: 0.,
        y: 0.,
        sizing: Sizing::Box { width, height, fit },
        ..transform
    };
    let corner = outline(&sized)?;
    Some(Transform {
        x: rect.x - corner.x,
        y: rect.y - corner.y,
        ..sized
    })
}

/// The box after dragging `handle` by (`dx`, `dy`) preview pixels, `scale` canvas pixels per
/// preview pixel. The opposite side or corner stays put. Corners keep the aspect ratio unless
/// `free_aspect` (Shift); edges change one dimension. Whole canvas pixels, at least 1 × 1; a bad
/// scale or delta leaves the box as it was.
pub fn resize(rect: Rect, handle: Handle, dx: f64, dy: f64, scale: f64, free_aspect: bool) -> Rect {
    if !scale.is_finite() || scale <= 0. || !dx.is_finite() || !dy.is_finite() {
        return rect;
    }
    let (west, east, north, south) = (handle.west(), handle.east(), handle.north(), handle.south());
    let horizontal = if east {
        dx
    } else if west {
        -dx
    } else {
        0.
    };
    let vertical = if south {
        dy
    } else if north {
        -dy
    } else {
        0.
    };
    let mut width = rect.width + horizontal * scale;
    let mut height = rect.height + vertical * scale;
    if (west || east) && (north || south) && !free_aspect && rect.width > 0. && rect.height > 0. {
        // Follow whichever side the pointer stretched more, and scale both by it.
        let (x, y) = (width / rect.width, height / rect.height);
        let stretched = if (x - 1.).abs() >= (y - 1.).abs() {
            x
        } else {
            y
        };
        // The factor is clamped, not each side, so shrinking to the 1 px minimum keeps the ratio.
        let factor = stretched.max(1. / rect.width.min(rect.height));
        width = rect.width * factor;
        height = rect.height * factor;
    }
    let width = width.round().max(1.);
    let height = height.round().max(1.);
    Rect {
        x: if west {
            rect.x + rect.width - width
        } else {
            rect.x
        },
        y: if north {
            rect.y + rect.height - height
        } else {
            rect.y
        },
        width,
        height,
    }
}

#[cfg(test)]
mod tests {
    use streamgg_engine::{Fit, Sizing, Transform};

    use super::{Handle, Rect, outline, resize, within};

    const BOX: Rect = Rect {
        x: 100.,
        y: 50.,
        width: 400.,
        height: 200.,
    };

    fn rect(x: f64, y: f64, width: f64, height: f64) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn a_handle_keeps_the_opposite_side_in_place() {
        use Handle::*;
        for (handle, dx, dy, expected) in [
            (E, 30., 99., rect(100., 50., 430., 200.)),
            (W, 30., 99., rect(130., 50., 370., 200.)),
            (S, 99., 20., rect(100., 50., 400., 220.)),
            (N, 99., 20., rect(100., 70., 400., 180.)),
            (Se, 40., 20., rect(100., 50., 440., 220.)),
            (Nw, -40., -20., rect(60., 30., 440., 220.)),
            (Ne, 40., -20., rect(100., 30., 440., 220.)),
            (Sw, -40., 20., rect(60., 50., 440., 220.)),
        ] {
            assert_eq!(
                resize(BOX, handle, dx, dy, 1., false),
                expected,
                "{handle:?}"
            );
        }
    }

    #[test]
    fn the_outline_of_a_turned_item_moves_and_resizes_it() {
        let turned = |rotation| Transform {
            x: 500.,
            y: 100.,
            rotation,
            sizing: Sizing::Box {
                width: 400.,
                height: 200.,
                fit: Fit::Contain,
            },
            flip_horizontal: false,
            flip_vertical: false,
        };
        let near = |a: Rect, b: Rect| {
            let off = [a.x - b.x, a.y - b.y, a.width - b.width, a.height - b.height];
            assert!(off.iter().all(|off| off.abs() < 1e-6), "{a:?} is not {b:?}");
        };
        for (rotation, expected) in [
            (0., rect(500., 100., 400., 200.)),
            (90., rect(300., 100., 200., 400.)),
            (180., rect(100., -100., 400., 200.)),
            (270., rect(500., -300., 200., 400.)),
        ] {
            let start = turned(rotation);
            near(outline(&start).unwrap(), expected);
            let to = rect(10., 20., 300., 150.);
            near(outline(&within(start, to).unwrap()).unwrap(), to);
        }
        // A tilted box moves with its outline and keeps its size.
        let start = turned(30.);
        let from = outline(&start).unwrap();
        let moved = within(
            start,
            Rect {
                x: from.x + 7.,
                ..from
            },
        )
        .unwrap();
        assert!((moved.x - 507.).abs() < 1e-6 && (moved.y - 100.).abs() < 1e-6);
        assert_eq!(moved.sizing, start.sizing);
    }

    #[test]
    fn corners_keep_the_aspect_ratio_unless_shift_frees_it() {
        assert_eq!(
            resize(BOX, Handle::Se, 100., 0., 1., false),
            rect(100., 50., 500., 250.)
        );
        assert_eq!(
            resize(BOX, Handle::Se, 0., 100., 1., false),
            rect(100., 50., 600., 300.)
        );
        assert_eq!(
            resize(BOX, Handle::Se, 100., 0., 1., true),
            rect(100., 50., 500., 200.)
        );
    }

    #[test]
    fn converts_preview_pixels_with_the_scale() {
        assert_eq!(
            resize(BOX, Handle::E, 15., 0., 2., false),
            rect(100., 50., 430., 200.)
        );
        assert_eq!(
            resize(BOX, Handle::W, 15.3, 0., 2., false),
            rect(131., 50., 369., 200.)
        );
    }

    #[test]
    fn never_goes_below_one_pixel_and_keeps_the_ratio_there() {
        assert_eq!(
            resize(BOX, Handle::E, -5000., 0., 1., false),
            rect(100., 50., 1., 200.)
        );
        assert_eq!(
            resize(BOX, Handle::Se, -5000., -5000., 1., true),
            rect(100., 50., 1., 1.)
        );
        assert_eq!(
            resize(BOX, Handle::Nw, 5000., 5000., 1., false),
            rect(498., 249., 2., 1.)
        );
        let tiny = resize(
            rect(0., 0., 1920., 1080.),
            Handle::Se,
            1. - 1920.,
            0.,
            1.,
            false,
        );
        assert_eq!(tiny.height, 1.);
        assert!((tiny.width / tiny.height - 16. / 9.).abs() < 0.5);
    }

    #[test]
    fn leaves_the_box_alone_for_a_bad_scale_or_delta() {
        assert_eq!(resize(BOX, Handle::Se, 10., 10., f64::NAN, false), BOX);
        assert_eq!(resize(BOX, Handle::Se, 10., 10., 0., false), BOX);
        assert_eq!(resize(BOX, Handle::Se, f64::NAN, 10., 1., false), BOX);
        assert_eq!(resize(BOX, Handle::Se, 10., 10., f64::INFINITY, false), BOX);
    }
}
