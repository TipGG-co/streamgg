//! Placing a box-sized item on a canvas. (The Studio
//! carries the same two functions in `screens/studio/transform.rs`; keep one).

use streamgg_engine::{CanvasSize, Sizing, Transform};

/// The transform that makes a box-sized item cover the whole canvas; `None` when the item's size
/// follows its source.
pub fn fit_to_canvas(transform: Transform, canvas: CanvasSize) -> Option<Transform> {
    let Sizing::Box { fit, .. } = transform.sizing else {
        return None;
    };
    Some(Transform {
        x: 0.,
        y: 0.,
        sizing: Sizing::Box {
            width: canvas.width.into(),
            height: canvas.height.into(),
            fit,
        },
        ..transform
    })
}

/// The transform that puts a box-sized item's middle on the canvas's middle, in whole canvas
/// pixels; `None` when the item's size follows its source. The engine turns an item clockwise
/// around its top-left corner (`x`, `y`), so the box's middle sits at that corner plus its half
/// size turned.
pub fn center_on_canvas(transform: Transform, canvas: CanvasSize) -> Option<Transform> {
    let Sizing::Box { width, height, .. } = transform.sizing else {
        return None;
    };
    let (sin, cos) = transform.rotation.to_radians().sin_cos();
    Some(Transform {
        x: (f64::from(canvas.width) / 2. - (width / 2. * cos - height / 2. * sin)).round(),
        y: (f64::from(canvas.height) / 2. - (width / 2. * sin + height / 2. * cos)).round(),
        ..transform
    })
}

#[cfg(test)]
mod tests {
    use streamgg_engine::{CanvasSize, Fit, Sizing, Transform};

    use super::{center_on_canvas, fit_to_canvas};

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
    fn has_no_centre_or_fit_for_an_item_sized_by_its_source() {
        let scaled = Transform {
            sizing: Sizing::Scale { x: 1., y: 1. },
            ..boxed(1., 1., 0.)
        };
        assert!(center_on_canvas(scaled, CANVAS).is_none());
        assert!(fit_to_canvas(scaled, CANVAS).is_none());
        let fitted = fit_to_canvas(boxed(400., 300., 0.), CANVAS).unwrap();
        assert_eq!((fitted.x, fitted.y), (0., 0.));
        assert_eq!(
            fitted.sizing,
            Sizing::Box {
                width: 1920.,
                height: 1080.,
                fit: Fit::Contain
            }
        );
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
    fn fits_and_centres_a_box_and_leaves_a_scaled_item_alone() {
        let fitted = fit_to_canvas(offset_box(100., 50., 0.), CANVAS).unwrap();
        assert_eq!((fitted.x, fitted.y), (0., 0.));
        assert_eq!(
            fitted.sizing,
            Sizing::Box {
                width: 1920.,
                height: 1080.,
                fit: Fit::Contain
            }
        );
        let centered = center_on_canvas(offset_box(100., 50., 0.), CANVAS).unwrap();
        assert_eq!((centered.x, centered.y), (910., 515.));
        // Turned a quarter clockwise around its corner, the box hangs to the left of it.
        let turned = center_on_canvas(offset_box(100., 50., 90.), CANVAS).unwrap();
        assert_eq!((turned.x, turned.y), (985., 490.));
        let scaled = Transform {
            sizing: Sizing::Scale { x: 1., y: 1. },
            ..offset_box(1., 1., 0.)
        };
        assert!(
            fit_to_canvas(scaled, CANVAS).is_none() && center_on_canvas(scaled, CANVAS).is_none()
        );
    }
}
