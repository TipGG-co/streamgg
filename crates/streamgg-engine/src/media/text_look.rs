//! An outline and a drop shadow around drawn text, the same on both systems: each draws the
//! text into a picture with room around it ([`Look::margins`]), and [`Look::apply`] puts the
//! outline and the shadow under the letters. It runs once per picture, when the text or its
//! settings change, never per frame.
//!
//! The keys are those of the scene collection format: `outline`, `outline_size`, `outline_color`
//! (`0xBBGGRR`) and `outline_opacity` (%) of `text_gdiplus`, and `outline` and `drop_shadow` of
//! `text_ft2_source`. Each system's source reads all of them, so a source made in StreamGG has
//! both on either system.

use serde_json::Value;

use crate::Settings;

/// The widest outline, in pixels: as OBS offers it.
const WIDEST: u32 = 20;

/// Straight red, green, blue and alpha in 0..=1.
pub(crate) type Rgba = [f32; 4];

/// What is drawn around a text source's letters.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct Look {
    /// The width in pixels and the colour.
    pub outline: Option<(u32, Rgba)>,
    /// How far the shadow falls right and down, in pixels; black.
    pub shadow: Option<u32>,
}

/// A colour of the settings, `0xBBGGRR`, with its opacity in percent.
pub(crate) fn color(packed: u64, percent: f64) -> Rgba {
    let channel = |shift: u32| ((packed >> shift) & 0xFF) as f32 / 255.0;
    let alpha = (percent / 100.0).clamp(0.0, 1.0) as f32;
    [channel(0), channel(8), channel(16), alpha]
}

impl Look {
    /// Reads a text source's settings for letters `size` pixels high. `outline_color` is the
    /// outline's colour when the settings name none: the source types differ in it.
    pub(crate) fn read(settings: &Settings, size: f32, outline_color: u64) -> Self {
        let on = |key: &str| settings.get(key).and_then(Value::as_bool) == Some(true);
        let number = |key: &str| settings.get(key).and_then(Value::as_f64);
        let width = number("outline_size").unwrap_or(2.0).round() as u32;
        let packed = settings.get("outline_color").and_then(Value::as_u64);
        let outline_color = color(
            packed.unwrap_or(outline_color),
            number("outline_opacity").unwrap_or(100.0),
        );
        Self {
            outline: on("outline").then_some((width.clamp(1, WIDEST), outline_color)),
            // A shadow that grows with the letters, as a fixed offset would vanish under large
            // ones and swallow small ones.
            shadow: on("drop_shadow").then(|| (size / 16.0).round().clamp(2.0, 32.0) as u32),
        }
    }

    /// The room the picture needs around the letters: before them (left and top) and after them
    /// (right and bottom), in pixels.
    pub(crate) fn margins(&self) -> (u32, u32) {
        let outline = self.outline.map_or(0, |(width, _)| width);
        (outline, outline + self.shadow.unwrap_or(0))
    }

    /// Puts the outline, the shadow and then `background` under the letters drawn in `bgra`
    /// (premultiplied, `stride` bytes a row, top row first), which have [`Look::margins`] of
    /// transparent room around them.
    pub(crate) fn apply(
        &self,
        bgra: &mut [u8],
        stride: usize,
        (width, height): (usize, usize),
        background: Rgba,
    ) {
        if *self == Self::default() && background[3] == 0.0 {
            return;
        }
        let at = |x: usize, y: usize| y * stride + x * 4;
        let alpha: Vec<u8> = (0..height)
            .flat_map(|y| (0..width).map(move |x| (x, y)))
            .map(|(x, y)| bgra[at(x, y) + 3])
            .collect();
        // What the shadow is the shape of: the letters and their outline.
        let silhouette = match self.outline {
            Some((radius, _)) => grow(&alpha, width, height, radius),
            None => alpha,
        };
        let premultiplied = |[red, green, blue, alpha]: Rgba, coverage: u8| {
            let alpha = alpha * f32::from(coverage) / 255.0;
            [blue * alpha, green * alpha, red * alpha, alpha]
        };
        let over = |top: [f32; 4], under: [f32; 4]| {
            let through = 1.0 - top[3];
            std::array::from_fn(|channel| top[channel] + through * under[channel])
        };
        for y in 0..height {
            for x in 0..width {
                let here = y * width + x;
                let mut under = premultiplied(background, 255);
                if let Some(offset) = self.shadow.map(|offset| offset as usize)
                    && x >= offset
                    && y >= offset
                {
                    let cast = silhouette[here - offset * width - offset];
                    under = over(premultiplied([0.0, 0.0, 0.0, 1.0], cast), under);
                }
                if let Some((_, color)) = self.outline {
                    under = over(premultiplied(color, silhouette[here]), under);
                }
                let pixel = &mut bgra[at(x, y)..at(x, y) + 4];
                let text: [f32; 4] =
                    std::array::from_fn(|channel| f32::from(pixel[channel]) / 255.0);
                let shown: [f32; 4] = over(text, under);
                for (byte, value) in pixel.iter_mut().zip(shown) {
                    *byte = (value * 255.0).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
    }
}

/// `alpha` grown by `radius` pixels on every side: each pixel takes the most of its neighbours,
/// one pixel a step, a cross and a square in turn, which grows an octagon, near enough a circle.
fn grow(alpha: &[u8], width: usize, height: usize, radius: u32) -> Vec<u8> {
    const CROSS: [(isize, isize); 4] = [(-1, 0), (1, 0), (0, -1), (0, 1)];
    const SQUARE: [(isize, isize); 8] = [
        (-1, -1),
        (0, -1),
        (1, -1),
        (-1, 0),
        (1, 0),
        (-1, 1),
        (0, 1),
        (1, 1),
    ];
    let mut grown = alpha.to_vec();
    for step in 0..radius {
        let from = grown.clone();
        let near: &[(isize, isize)] = if step % 2 == 0 { &CROSS } else { &SQUARE };
        for y in 0..height {
            for x in 0..width {
                let neighbour = |&(dx, dy): &(isize, isize)| {
                    let (x, y) = (x.checked_add_signed(dx)?, y.checked_add_signed(dy)?);
                    (x < width && y < height).then(|| from[y * width + x])
                };
                let most = near.iter().filter_map(neighbour).max().unwrap_or(0);
                let here = &mut grown[y * width + x];
                *here = (*here).max(most);
            }
        }
    }
    grown
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const RED: Rgba = [1.0, 0.0, 0.0, 1.0];

    fn read(settings: Value) -> Look {
        Look::read(settings.as_object().unwrap(), 32.0, 0xFF_FFFF)
    }

    #[test]
    fn the_settings_say_the_outline_and_the_shadow() {
        assert_eq!(read(json!({})), Look::default());
        assert_eq!(read(json!({})).margins(), (0, 0));
        // The defaults of the format: two pixels, in the colour the source type gives.
        let outline = read(json!({ "outline": true }));
        assert_eq!(outline.outline, Some((2, [1.0; 4])));
        let styled = read(json!({
            "outline": true,
            "outline_size": 6,
            "outline_color": 0xFF_0000,
            "outline_opacity": 50,
            "drop_shadow": true,
        }));
        assert_eq!(styled.outline, Some((6, [0.0, 0.0, 1.0, 0.5])));
        assert_eq!(styled.shadow, Some(2), "a sixteenth of 32 pixels");
        assert_eq!(styled.margins(), (6, 8));
        let wide = read(json!({ "outline": true, "outline_size": 500 }));
        assert_eq!(wide.outline.map(|(width, _)| width), Some(WIDEST));
        // A size without `outline` on draws none.
        assert_eq!(read(json!({ "outline_size": 6 })).outline, None);
        let large = Look::read(
            json!({ "drop_shadow": true }).as_object().unwrap(),
            160.0,
            0,
        );
        assert_eq!(large.shadow, Some(10));
    }

    /// A picture `side` pixels square with a white block of `block` pixels in the middle.
    fn block(side: usize, block: std::ops::Range<usize>) -> Vec<u8> {
        let mut bgra = vec![0; side * side * 4];
        for y in block.clone() {
            for x in block.clone() {
                bgra[(y * side + x) * 4..][..4].copy_from_slice(&[255; 4]);
            }
        }
        bgra
    }

    fn pixel(bgra: &[u8], side: usize, x: usize, y: usize) -> [u8; 4] {
        bgra[(y * side + x) * 4..][..4].try_into().unwrap()
    }

    #[test]
    fn an_outline_rings_the_letters_in_its_colour() {
        let side = 20;
        let mut bgra = block(side, 8..12);
        let look = Look {
            outline: Some((3, RED)),
            shadow: None,
        };
        look.apply(&mut bgra, side * 4, (side, side), [0.0; 4]);
        // The letter stays white; around it, three pixels of red; beyond, nothing.
        assert_eq!(pixel(&bgra, side, 10, 10), [255; 4]);
        for x in [5, 6, 7, 12, 13, 14] {
            assert_eq!(pixel(&bgra, side, x, 10), [0, 0, 255, 255], "x {x}");
        }
        assert_eq!(pixel(&bgra, side, 4, 10), [0; 4]);
        assert_eq!(pixel(&bgra, side, 15, 10), [0; 4]);
        assert_eq!(pixel(&bgra, side, 10, 6), [0, 0, 255, 255], "above too");
        assert_eq!(pixel(&bgra, side, 1, 1), [0; 4], "not into the corners");
    }

    #[test]
    fn a_shadow_falls_right_and_down_under_the_letters_and_their_outline() {
        let side = 20;
        let mut bgra = block(side, 4..8);
        let look = Look {
            outline: Some((1, RED)),
            shadow: Some(4),
        };
        look.apply(&mut bgra, side * 4, (side, side), [0.0; 4]);
        assert_eq!(pixel(&bgra, side, 5, 5), [255; 4], "the letter on top");
        assert_eq!(
            pixel(&bgra, side, 8, 5),
            [0, 0, 255, 255],
            "the outline over the shadow"
        );
        // Below and right of both: the shadow of the letter, and of its outline.
        assert_eq!(pixel(&bgra, side, 10, 10), [0, 0, 0, 255]);
        assert_eq!(pixel(&bgra, side, 12, 11), [0, 0, 0, 255]);
        assert_eq!(pixel(&bgra, side, 13, 13), [0; 4]);
        assert_eq!(pixel(&bgra, side, 2, 2), [0; 4], "nothing above and left");
    }

    #[test]
    fn a_background_goes_under_everything_and_nothing_changes_nothing() {
        let side = 8;
        let plain = block(side, 2..4);
        let mut unchanged = plain.clone();
        Look::default().apply(&mut unchanged, side * 4, (side, side), [0.0; 4]);
        assert_eq!(unchanged, plain);
        let mut boxed = plain.clone();
        Look::default().apply(&mut boxed, side * 4, (side, side), [0.0, 0.0, 1.0, 1.0]);
        assert_eq!(pixel(&boxed, side, 0, 0), [255, 0, 0, 255]);
        assert_eq!(pixel(&boxed, side, 2, 2), [255; 4]);
    }
}
