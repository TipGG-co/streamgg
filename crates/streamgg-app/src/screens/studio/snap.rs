//! Smart alignment guides: a box being moved snaps its edges and centre to the canvas's and to
//! the other boxes' edges and centres.

use super::resize::Rect;

/// Where a moved box may line up, in canvas pixels: x lines (vertical guides) and y lines.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Lines {
    pub xs: Vec<f64>,
    pub ys: Vec<f64>,
}

impl Lines {
    /// The canvas's edges and centre, then each other box's.
    pub fn new(canvas: (f64, f64), others: impl IntoIterator<Item = Rect>) -> Self {
        let mut lines = Self {
            xs: vec![0., canvas.0 / 2., canvas.0],
            ys: vec![0., canvas.1 / 2., canvas.1],
        };
        for other in others {
            lines.xs.extend(spots(other.x, other.width));
            lines.ys.extend(spots(other.y, other.height));
        }
        lines
    }
}

/// A box's start, centre and end along one axis.
fn spots(start: f64, length: f64) -> [f64; 3] {
    [start, start + length / 2., start + length]
}

/// `rect` moved by at most `reach` canvas pixels on each axis so that one of its edges or its
/// centre sits on the nearest line, and the lines it then sits on (the guides to draw).
pub fn snap(rect: Rect, lines: &Lines, reach: f64) -> (Rect, Lines) {
    let (dx, xs) = nearest(spots(rect.x, rect.width), &lines.xs, reach);
    let (dy, ys) = nearest(spots(rect.y, rect.height), &lines.ys, reach);
    let moved = Rect {
        x: rect.x + dx,
        y: rect.y + dy,
        ..rect
    };
    (moved, Lines { xs, ys })
}

/// The smallest shift within `reach` that puts one of `spots` on a line, and every line one of
/// the shifted spots then sits on.
fn nearest(spots: [f64; 3], lines: &[f64], reach: f64) -> (f64, Vec<f64>) {
    let shift = spots
        .iter()
        .flat_map(|spot| lines.iter().map(move |line| line - spot))
        .filter(|shift| shift.abs() <= reach)
        .min_by(|a, b| a.abs().total_cmp(&b.abs()));
    let Some(shift) = shift else {
        return (0., Vec::new());
    };
    let mut hit: Vec<f64> = lines
        .iter()
        .copied()
        .filter(|line| spots.iter().any(|spot| (spot + shift - line).abs() < 0.5))
        .collect();
    hit.sort_by(f64::total_cmp);
    hit.dedup();
    (shift, hit)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f64, y: f64, width: f64, height: f64) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn a_box_near_the_centre_snaps_to_it_and_far_from_everything_stays() {
        let lines = Lines::new((1920., 1080.), []);
        // Centre at 963 × 545: 3 and 5 px off the canvas's centre.
        let (moved, guides) = snap(rect(863., 495., 200., 100.), &lines, 8.);
        assert_eq!((moved.x, moved.y), (860., 490.));
        assert_eq!(
            guides,
            Lines {
                xs: vec![960.],
                ys: vec![540.]
            }
        );

        let (moved, guides) = snap(rect(300., 300., 200., 100.), &lines, 8.);
        assert_eq!((moved.x, moved.y), (300., 300.));
        assert_eq!(guides, Lines::default());
    }

    #[test]
    fn edges_line_up_with_other_boxes_and_the_nearest_line_wins() {
        let other = rect(100., 100., 400., 300.);
        let lines = Lines::new((1920., 1080.), [other]);
        // Left edge 4 px right of the other's right edge (500); 2 px above its rows.
        let (moved, guides) = snap(rect(504., 98., 300., 300.), &lines, 8.);
        assert_eq!((moved.x, moved.y), (500., 100.));
        assert_eq!(guides.xs, vec![500.]);
        // Same height: top, centre and bottom all land on the other's.
        assert_eq!(guides.ys, vec![100., 250., 400.]);
    }
}
