//! Procedural rasterization of Unicode Block Elements (U+2580–U+259F).
//!
//! Font-provided block glyphs rarely match the terminal cell: the advance is narrower than the
//! rounded cell width and the ascent+descent is shorter than the line height, so adjacent `█`
//! cells leave background seams. Like Alacritty's builtin font, these are drawn as exact
//! cell-sized alpha masks instead, so neighbours tile seamlessly at any size or scale.
//!
//! All boundaries sit on a shared eighths grid (`round(len * k / 8)`), so complementary pieces
//! (`▀` + `▄`, `▌` + `▐`, `▘` + `▗` …) meet exactly with no gap or overlap.

/// Returns `true` for code points handled by [`rasterize`].
pub fn is_block_element(ch: char) -> bool {
    ('\u{2580}'..='\u{259F}').contains(&ch)
}

/// Rect in eighths of the cell: `(x0, y0, x1, y1)`, each in `0..=8`.
type Eighths = (u8, u8, u8, u8);

const UL: u8 = 1;
const UR: u8 = 2;
const LL: u8 = 4;
const LR: u8 = 8;

enum Shape {
    Rect(Eighths),
    Quadrants(u8),
    Shade(u8),
}

fn shape(ch: char) -> Option<Shape> {
    let cp = ch as u32;
    Some(match cp {
        0x2580 => Shape::Rect((0, 0, 8, 4)),
        // ▁..▇ lower n/8, █ full.
        0x2581..=0x2588 => {
            let n = (cp - 0x2580) as u8;
            Shape::Rect((0, 8 - n, 8, 8))
        }
        // ▉..▏ left n/8 (n = 7 down to 1).
        0x2589..=0x258F => {
            let n = 8 - (cp - 0x2588) as u8;
            Shape::Rect((0, 0, n, 8))
        }
        0x2590 => Shape::Rect((4, 0, 8, 8)),
        0x2591 => Shape::Shade(64),
        0x2592 => Shape::Shade(128),
        0x2593 => Shape::Shade(191),
        0x2594 => Shape::Rect((0, 0, 8, 1)),
        0x2595 => Shape::Rect((7, 0, 8, 8)),
        0x2596 => Shape::Quadrants(LL),
        0x2597 => Shape::Quadrants(LR),
        0x2598 => Shape::Quadrants(UL),
        0x2599 => Shape::Quadrants(UL | LL | LR),
        0x259A => Shape::Quadrants(UL | LR),
        0x259B => Shape::Quadrants(UL | UR | LL),
        0x259C => Shape::Quadrants(UL | UR | LR),
        0x259D => Shape::Quadrants(UR),
        0x259E => Shape::Quadrants(UR | LL),
        0x259F => Shape::Quadrants(UR | LL | LR),
        _ => return None,
    })
}

fn grid(len: u32, k: u8) -> u32 {
    ((len as f32 * f32::from(k)) / 8.0).round() as u32
}

fn fill(mask: &mut [u8], w: u32, h: u32, r: Eighths, alpha: u8) {
    let (x0, x1) = (grid(w, r.0), grid(w, r.2));
    let (y0, y1) = (grid(h, r.1), grid(h, r.3));
    for y in y0..y1 {
        let row = (y * w) as usize;
        mask[row + x0 as usize..row + x1 as usize].fill(alpha);
    }
}

/// Rasterize `ch` into a `w * h` row-major alpha mask, or `None` if it is not a block element.
pub fn rasterize(ch: char, w: u32, h: u32) -> Option<Vec<u8>> {
    let shape = shape(ch)?;
    let mut mask = vec![0u8; (w * h) as usize];
    match shape {
        Shape::Rect(r) => fill(&mut mask, w, h, r, 255),
        Shape::Shade(a) => mask.fill(a),
        Shape::Quadrants(q) => {
            let quads = [
                (UL, (0, 0, 4, 4)),
                (UR, (4, 0, 8, 4)),
                (LL, (0, 4, 4, 8)),
                (LR, (4, 4, 8, 8)),
            ];
            for (bit, r) in quads {
                if q & bit != 0 {
                    fill(&mut mask, w, h, r, 255);
                }
            }
        }
    }
    Some(mask)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn covered(mask: &[u8]) -> usize {
        mask.iter().filter(|&&a| a == 255).count()
    }

    #[test]
    fn every_block_element_rasterizes() {
        for cp in 0x2580..=0x259F {
            let ch = char::from_u32(cp).unwrap();
            assert!(is_block_element(ch));
            assert!(rasterize(ch, 10, 23).is_some(), "U+{cp:04X}");
        }
        assert!(!is_block_element('\u{257F}'));
        assert!(!is_block_element('\u{25A0}'));
        assert!(rasterize('A', 10, 23).is_none());
    }

    #[test]
    fn full_block_covers_whole_cell() {
        for (w, h) in [(9, 19), (10, 23), (13, 31), (17, 41)] {
            let m = rasterize('█', w, h).unwrap();
            assert_eq!(covered(&m), (w * h) as usize, "{w}x{h}");
        }
    }

    #[test]
    fn complementary_pieces_tile_exactly() {
        // Odd sizes are the interesting case: halves must split at one shared row/column.
        for (w, h) in [(9, 19), (10, 23), (11, 25)] {
            let pairs = [
                ('▀', '▄'),
                ('▌', '▐'),
                ('▘', '▟'),
                ('▝', '▙'),
                ('▖', '▜'),
                ('▗', '▛'),
                ('▚', '▞'),
                ('▔', '▇'),
                ('▕', '▉'),
            ];
            for (a, b) in pairs {
                let ma = rasterize(a, w, h).unwrap();
                let mb = rasterize(b, w, h).unwrap();
                for (i, (pa, pb)) in ma.iter().zip(&mb).enumerate() {
                    assert!(
                        (*pa == 255) ^ (*pb == 255),
                        "{a}+{b} at {w}x{h}: pixel {i} covered {} times",
                        u8::from(*pa == 255) + u8::from(*pb == 255)
                    );
                }
            }
        }
    }

    #[test]
    fn eighths_grow_monotonically() {
        let lower: Vec<usize> = ('▁'..='█')
            .map(|c| covered(&rasterize(c, 10, 24).unwrap()))
            .collect();
        assert_eq!(lower, (1..=8).map(|n| 10 * 3 * n).collect::<Vec<_>>());
        let left: Vec<usize> = ('▉'..='▏')
            .map(|c| covered(&rasterize(c, 16, 10).unwrap()))
            .collect();
        assert_eq!(left, (1..=7).rev().map(|n| 2 * n * 10).collect::<Vec<_>>());
    }
}
