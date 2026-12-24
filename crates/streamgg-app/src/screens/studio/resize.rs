//! Resizing the selection box from one of its handles.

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
    use super::{Handle, Rect, resize};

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
