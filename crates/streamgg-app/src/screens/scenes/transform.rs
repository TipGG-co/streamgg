//! Placing an item on a canvas.

use streamgg_engine::{CanvasSize, Crop, Fit, Sizing, Transform};

/// The transform that puts a box-sized item's middle on the canvas's middle, in whole canvas
/// pixels; `None` when the item's size follows its source. The engine turns an item clockwise
/// around its top-left corner (`x`, `y`), so the box's middle sits at that corner plus its half
/// size turned.
pub fn center_on_canvas(transform: Transform, canvas: CanvasSize) -> Option<Transform> {
    let Sizing::Box { width, height, .. } = transform.sizing else {
        return None;
    };
    Some(center(transform, (width, height), canvas, true, true))
}

/// The size of an item on its canvas before its rotation: its box, or its scale times what
/// `crop` leaves of its `source` pixels. `None` while that is not known.
pub fn item_size(
    transform: &Transform,
    crop: Crop,
    source: Option<(u32, u32)>,
) -> Option<(f64, f64)> {
    match transform.sizing {
        Sizing::Box { width, height, .. } => Some((width, height)),
        Sizing::Scale { x, y } => {
            let (width, height) = source?;
            let width = width.checked_sub(crop.left.saturating_add(crop.right))?;
            let height = height.checked_sub(crop.top.saturating_add(crop.bottom))?;
            (width > 0 && height > 0)
                .then(|| (f64::from(width) * x.abs(), f64::from(height) * y.abs()))
        }
    }
}

/// From an item's top-left corner to its middle, turned with it.
fn to_middle(rotation: f64, (width, height): (f64, f64)) -> (f64, f64) {
    let (sin, cos) = rotation.to_radians().sin_cos();
    (
        width / 2. * cos - height / 2. * sin,
        width / 2. * sin + height / 2. * cos,
    )
}

/// An item of `size` ([`item_size`]) with its middle on the canvas's middle from left to right
/// (`across`), from top to bottom (`down`) or both, in whole canvas pixels.
pub fn center(
    transform: Transform,
    size: (f64, f64),
    canvas: CanvasSize,
    across: bool,
    down: bool,
) -> Transform {
    let (dx, dy) = to_middle(transform.rotation, size);
    let mut centered = transform;
    if across {
        centered.x = (f64::from(canvas.width) / 2. - dx).round();
    }
    if down {
        centered.y = (f64::from(canvas.height) / 2. - dy).round();
    }
    centered
}

/// The item over the whole canvas, its picture put into it by `fit`. Its mirroring stays, and so
/// does a rotation by quarter turns; any other goes to the nearest of those, as a tilted box
/// cannot cover a canvas exactly.
pub fn full_screen(transform: Transform, canvas: CanvasSize, fit: Fit) -> Transform {
    let quarters = (transform.rotation / 90.).round().rem_euclid(4.);
    let (mut width, mut height) = (f64::from(canvas.width), f64::from(canvas.height));
    if quarters % 2. != 0. {
        (width, height) = (height, width);
    }
    let (flip_horizontal, flip_vertical) = flips(&transform);
    let boxed = Transform {
        rotation: quarters * 90.,
        sizing: Sizing::Box { width, height, fit },
        flip_horizontal,
        flip_vertical,
        ..transform
    };
    center(boxed, (width, height), canvas, true, true)
}

/// An item of `size` turned clockwise by `degrees` around its middle.
pub fn turn(transform: Transform, size: (f64, f64), degrees: f64) -> Transform {
    let rotation = (transform.rotation + degrees).rem_euclid(360.);
    let (from, to) = (
        to_middle(transform.rotation, size),
        to_middle(rotation, size),
    );
    // Without the residue of the sines, so that turning back gives the same numbers.
    let clean = |value: f64| (value * 1000.).round() / 1000.;
    Transform {
        x: clean(transform.x + from.0 - to.0),
        y: clean(transform.y + from.1 - to.1),
        rotation,
        ..transform
    }
}

/// Whether an item is mirrored left to right and top to bottom; one sized by its scale is with a
/// negative one.
pub fn flips(transform: &Transform) -> (bool, bool) {
    match transform.sizing {
        Sizing::Box { .. } => (transform.flip_horizontal, transform.flip_vertical),
        Sizing::Scale { x, y } => (x < 0., y < 0.),
    }
}

/// The item mirrored in its place, top to bottom (`vertical`) or left to right.
pub fn flip(transform: Transform, vertical: bool) -> Transform {
    let mut flipped = transform;
    match (&mut flipped.sizing, vertical) {
        (Sizing::Box { .. }, false) => flipped.flip_horizontal = !transform.flip_horizontal,
        (Sizing::Box { .. }, true) => flipped.flip_vertical = !transform.flip_vertical,
        (Sizing::Scale { x, .. }, false) => *x = -*x,
        (Sizing::Scale { y, .. }, true) => *y = -*y,
    }
    flipped
}

#[cfg(test)]
mod tests {
    use streamgg_engine::{CanvasSize, Crop, Fit, Sizing, Transform};

    use super::{center, center_on_canvas, flip, flips, full_screen, item_size, turn};

    const CANVAS: CanvasSize = CanvasSize {
        width: 1920,
        height: 1080,
    };

    fn boxed(width: f64, height: f64, rotation: f64) -> Transform {
        Transform {
            x: 0.,
            y: 0.,
            rotation,
            flip_horizontal: false,
            flip_vertical: false,
            sizing: Sizing::Box {
                width,
                height,
                fit: Fit::Contain,
            },
        }
    }

    fn at(transform: Option<Transform>) -> (f64, f64) {
        let transform = transform.expect("a box-sized item");
        (transform.x, transform.y)
    }

    #[test]
    fn centres_a_box_on_both_axes_by_the_canvas_width_and_its_height() {
        assert_eq!(
            at(center_on_canvas(boxed(400., 300., 0.), CANVAS)),
            (760., 390.)
        );
        // A tall box on a wide canvas: the height decides y, the width x.
        assert_eq!(
            at(center_on_canvas(boxed(300., 900., 0.), CANVAS)),
            (810., 90.)
        );
        assert_eq!(
            at(center_on_canvas(boxed(1920., 1080., 0.), CANVAS)),
            (0., 0.)
        );
        // Whole canvas pixels.
        assert_eq!(
            at(center_on_canvas(boxed(400., 301., 0.), CANVAS)),
            (760., 390.)
        );
        let portrait = CanvasSize {
            width: 1080,
            height: 1920,
        };
        assert_eq!(
            at(center_on_canvas(boxed(400., 300., 0.), portrait)),
            (340., 810.)
        );
    }

    #[test]
    fn centres_a_turned_box_by_its_middle_as_the_engine_turns_it_around_its_top_left_corner() {
        // Turned 90° clockwise, a 400 × 300 box spans 300 × 400 to the left of and below its corner.
        assert_eq!(
            at(center_on_canvas(boxed(400., 300., 90.), CANVAS)),
            (1110., 340.)
        );
    }

    #[test]
    fn has_no_centre_for_an_item_sized_by_its_source() {
        let scaled = scaled(1., 1.);
        assert!(center_on_canvas(scaled, CANVAS).is_none());
    }

    fn scaled(x: f64, y: f64) -> Transform {
        Transform {
            sizing: Sizing::Scale { x, y },
            ..boxed(1., 1., 0.)
        }
    }

    #[test]
    fn full_screen_covers_the_canvas_whatever_the_item_was() {
        let boxes = |transform: Transform| match transform.sizing {
            Sizing::Box { width, height, fit } => (width, height, fit),
            Sizing::Scale { .. } => panic!("a box"),
        };
        for fit in [Fit::Contain, Fit::Cover, Fit::Stretch] {
            let full = full_screen(offset_box(100., 50., 0.), CANVAS, fit);
            assert_eq!((full.x, full.y, full.rotation), (0., 0., 0.));
            assert_eq!(boxes(full), (1920., 1080., fit));
        }
        // A quarter turn stays: the box hangs to the left of its corner, on its side.
        let turned = full_screen(offset_box(100., 50., 90.), CANVAS, Fit::Contain);
        assert_eq!((turned.x, turned.y, turned.rotation), (1920., 0., 90.));
        assert_eq!(boxes(turned), (1080., 1920., Fit::Contain));
        // A tilt goes, and so does a scale, but not its mirroring.
        let straight = full_screen(offset_box(100., 50., -20.), CANVAS, Fit::Contain);
        assert_eq!((straight.x, straight.y, straight.rotation), (0., 0., 0.));
        let boxed = full_screen(scaled(-0.5, 2.), CANVAS, Fit::Contain);
        assert_eq!(flips(&boxed), (true, false));
        assert_eq!(boxes(boxed), (1920., 1080., Fit::Contain));
    }

    #[test]
    fn centres_on_one_axis_and_an_item_sized_by_its_source() {
        let box_ = offset_box(100., 50., 0.);
        let across = center(box_, (100., 50.), CANVAS, true, false);
        assert_eq!((across.x, across.y), (910., 7.));
        let down = center(box_, (100., 50.), CANVAS, false, true);
        assert_eq!((down.x, down.y), (5., 515.));

        let half = scaled(-0.5, 0.5);
        let crop = Crop {
            left: 100,
            right: 300,
            ..Crop::default()
        };
        assert_eq!(item_size(&half, crop, None), None);
        let size = item_size(&half, crop, Some((1200, 600))).unwrap();
        assert_eq!(size, (400., 300.));
        let centered = center(half, size, CANVAS, true, true);
        assert_eq!((centered.x, centered.y), (760., 390.));
        assert_eq!(centered.sizing, half.sizing);
        // A source that became smaller than its crop has no size.
        assert_eq!(item_size(&half, crop, Some((400, 600))), None);
    }

    /// The engine mirrors a picture in its place, also with a negative scale: the corner stays.
    #[test]
    fn flips_a_scaled_item_in_its_place() {
        let item = scaled(0.5, 0.25);
        let flipped = flip(item, false);
        assert_eq!((flipped.x, flipped.y), (item.x, item.y));
        assert_eq!(flipped.sizing, Sizing::Scale { x: -0.5, y: 0.25 });
        assert_eq!(flip(flipped, false), item);
    }

    #[test]
    fn turns_around_the_middle_and_back_to_the_same_place() {
        let size = (400., 301.);
        let start = Transform {
            x: 100.,
            y: 50.,
            ..boxed(400., 301., 0.)
        };
        // The middle is at 300 × 200.5; on its side the box spans 301 × 400 around it.
        let right = turn(start, size, 90.);
        assert_eq!((right.x, right.y, right.rotation), (450.5, 0.5, 90.));
        assert_eq!(turn(right, size, -90.), start);
        assert_eq!(turn(start, size, -90.).rotation, 270.);
        let mut around = start;
        for _ in 0..4 {
            around = turn(around, size, 90.);
        }
        assert_eq!(around, start);
        // Resetting a tilt keeps the middle.
        let tilted = turn(start, size, 33.);
        assert_eq!(turn(tilted, size, -tilted.rotation), start);
    }

    #[test]
    fn mirrors_a_box_by_its_flags_and_a_scaled_item_by_its_sign() {
        for start in [boxed(400., 300., 90.), scaled(0.5, 0.25)] {
            assert_eq!(flips(&start), (false, false));
            assert_eq!(flips(&flip(start, false)), (true, false));
            assert_eq!(flips(&flip(start, true)), (false, true));
            assert_eq!(flip(flip(start, true), true), start);
        }
    }

    /// A box away from the origin, as the Studio's tests placed it.
    fn offset_box(width: f64, height: f64, rotation: f64) -> Transform {
        Transform {
            x: 5.,
            y: 7.,
            ..boxed(width, height, rotation)
        }
    }

    #[test]
    fn centres_a_box_and_leaves_a_scaled_item_alone() {
        let centered = center_on_canvas(offset_box(100., 50., 0.), CANVAS).unwrap();
        assert_eq!((centered.x, centered.y), (910., 515.));
        // Turned a quarter clockwise around its corner, the box hangs to the left of it.
        let turned = center_on_canvas(offset_box(100., 50., 90.), CANVAS).unwrap();
        assert_eq!((turned.x, turned.y), (985., 490.));
        let scaled = Transform {
            sizing: Sizing::Scale { x: 1., y: 1. },
            ..offset_box(1., 1., 0.)
        };
        assert!(center_on_canvas(scaled, CANVAS).is_none());
    }
}
