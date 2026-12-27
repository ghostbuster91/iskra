//! Procedural rasterization of Unicode Box Drawing (U+2500–U+257F).
//!
//! Font box-drawing glyphs are sized for the font's ascent+descent, not for iskra's taller line
//! height, and their advance rarely equals the rounded cell width, so `│` columns and `─` rows
//! break into dashes. Like Alacritty's builtin font, every line is drawn here into an exactly
//! cell-sized alpha mask with arms that reach the cell edges, so neighbours always connect.
//!
//! Most characters are described by four arms (up, right, down, left), each light, heavy or
//! double. Strokes sit at the same integer offsets for every character, so `─` in one cell lines
//! up with `┼`, `├` or `╴` in the next. Dashes, rounded corners and diagonals are special-cased.

/// Returns `true` for code points handled by [`rasterize`].
pub fn is_box_drawing(ch: char) -> bool {
    ('\u{2500}'..='\u{257F}').contains(&ch)
}

const NONE: u8 = 0;
const LIGHT: u8 = 1;
const HEAVY: u8 = 2;
const DOUBLE: u8 = 3;

/// Arm weights in `[up, right, down, left]` order.
type Arms = [u8; 4];

enum Shape {
    Arms(Arms),
    Dash {
        heavy: bool,
        vertical: bool,
        segments: u32,
    },
    /// Rounded corner; `sx`/`sy` are the directions (+1 right/down, -1 left/up) of its two arms.
    Arc {
        sx: f32,
        sy: f32,
    },
    Diagonal {
        rising: bool,
        falling: bool,
    },
}

fn arms(u: u8, r: u8, d: u8, l: u8) -> Shape {
    Shape::Arms([u, r, d, l])
}

fn shape(ch: char) -> Option<Shape> {
    let cp = ch as u32;
    Some(match cp {
        0x2500 => arms(0, 1, 0, 1),
        0x2501 => arms(0, 2, 0, 2),
        0x2502 => arms(1, 0, 1, 0),
        0x2503 => arms(2, 0, 2, 0),
        // ┄┅┆┇ triple, ┈┉┊┋ quadruple, ╌╍╎╏ double dashes: light/heavy × horizontal/vertical.
        0x2504..=0x250B | 0x254C..=0x254F => {
            let (base, segments) = match cp {
                0x2504..=0x2507 => (0x2504, 3),
                0x2508..=0x250B => (0x2508, 4),
                _ => (0x254C, 2),
            };
            let i = cp - base;
            Shape::Dash {
                heavy: i % 2 == 1,
                vertical: i >= 2,
                segments,
            }
        }
        0x250C => arms(0, 1, 1, 0),
        0x250D => arms(0, 2, 1, 0),
        0x250E => arms(0, 1, 2, 0),
        0x250F => arms(0, 2, 2, 0),
        0x2510 => arms(0, 0, 1, 1),
        0x2511 => arms(0, 0, 1, 2),
        0x2512 => arms(0, 0, 2, 1),
        0x2513 => arms(0, 0, 2, 2),
        0x2514 => arms(1, 1, 0, 0),
        0x2515 => arms(1, 2, 0, 0),
        0x2516 => arms(2, 1, 0, 0),
        0x2517 => arms(2, 2, 0, 0),
        0x2518 => arms(1, 0, 0, 1),
        0x2519 => arms(1, 0, 0, 2),
        0x251A => arms(2, 0, 0, 1),
        0x251B => arms(2, 0, 0, 2),
        0x251C => arms(1, 1, 1, 0),
        0x251D => arms(1, 2, 1, 0),
        0x251E => arms(2, 1, 1, 0),
        0x251F => arms(1, 1, 2, 0),
        0x2520 => arms(2, 1, 2, 0),
        0x2521 => arms(2, 2, 1, 0),
        0x2522 => arms(1, 2, 2, 0),
        0x2523 => arms(2, 2, 2, 0),
        0x2524 => arms(1, 0, 1, 1),
        0x2525 => arms(1, 0, 1, 2),
        0x2526 => arms(2, 0, 1, 1),
        0x2527 => arms(1, 0, 2, 1),
        0x2528 => arms(2, 0, 2, 1),
        0x2529 => arms(2, 0, 1, 2),
        0x252A => arms(1, 0, 2, 2),
        0x252B => arms(2, 0, 2, 2),
        0x252C => arms(0, 1, 1, 1),
        0x252D => arms(0, 1, 1, 2),
        0x252E => arms(0, 2, 1, 1),
        0x252F => arms(0, 2, 1, 2),
        0x2530 => arms(0, 1, 2, 1),
        0x2531 => arms(0, 1, 2, 2),
        0x2532 => arms(0, 2, 2, 1),
        0x2533 => arms(0, 2, 2, 2),
        0x2534 => arms(1, 1, 0, 1),
        0x2535 => arms(1, 1, 0, 2),
        0x2536 => arms(1, 2, 0, 1),
        0x2537 => arms(1, 2, 0, 2),
        0x2538 => arms(2, 1, 0, 1),
        0x2539 => arms(2, 1, 0, 2),
        0x253A => arms(2, 2, 0, 1),
        0x253B => arms(2, 2, 0, 2),
        0x253C => arms(1, 1, 1, 1),
        0x253D => arms(1, 1, 1, 2),
        0x253E => arms(1, 2, 1, 1),
        0x253F => arms(1, 2, 1, 2),
        0x2540 => arms(2, 1, 1, 1),
        0x2541 => arms(1, 1, 2, 1),
        0x2542 => arms(2, 1, 2, 1),
        0x2543 => arms(2, 1, 1, 2),
        0x2544 => arms(2, 2, 1, 1),
        0x2545 => arms(1, 1, 2, 2),
        0x2546 => arms(1, 2, 2, 1),
        0x2547 => arms(2, 2, 1, 2),
        0x2548 => arms(1, 2, 2, 2),
        0x2549 => arms(2, 1, 2, 2),
        0x254A => arms(2, 2, 2, 1),
        0x254B => arms(2, 2, 2, 2),
        0x2550 => arms(0, 3, 0, 3),
        0x2551 => arms(3, 0, 3, 0),
        0x2552 => arms(0, 3, 1, 0),
        0x2553 => arms(0, 1, 3, 0),
        0x2554 => arms(0, 3, 3, 0),
        0x2555 => arms(0, 0, 1, 3),
        0x2556 => arms(0, 0, 3, 1),
        0x2557 => arms(0, 0, 3, 3),
        0x2558 => arms(1, 3, 0, 0),
        0x2559 => arms(3, 1, 0, 0),
        0x255A => arms(3, 3, 0, 0),
        0x255B => arms(1, 0, 0, 3),
        0x255C => arms(3, 0, 0, 1),
        0x255D => arms(3, 0, 0, 3),
        0x255E => arms(1, 3, 1, 0),
        0x255F => arms(3, 1, 3, 0),
        0x2560 => arms(3, 3, 3, 0),
        0x2561 => arms(1, 0, 1, 3),
        0x2562 => arms(3, 0, 3, 1),
        0x2563 => arms(3, 0, 3, 3),
        0x2564 => arms(0, 3, 1, 3),
        0x2565 => arms(0, 1, 3, 1),
        0x2566 => arms(0, 3, 3, 3),
        0x2567 => arms(1, 3, 0, 3),
        0x2568 => arms(3, 1, 0, 1),
        0x2569 => arms(3, 3, 0, 3),
        0x256A => arms(1, 3, 1, 3),
        0x256B => arms(3, 1, 3, 1),
        0x256C => arms(3, 3, 3, 3),
        0x256D => Shape::Arc { sx: 1.0, sy: 1.0 },
        0x256E => Shape::Arc { sx: -1.0, sy: 1.0 },
        0x256F => Shape::Arc { sx: -1.0, sy: -1.0 },
        0x2570 => Shape::Arc { sx: 1.0, sy: -1.0 },
        0x2571 => Shape::Diagonal {
            rising: true,
            falling: false,
        },
        0x2572 => Shape::Diagonal {
            rising: false,
            falling: true,
        },
        0x2573 => Shape::Diagonal {
            rising: true,
            falling: true,
        },
        0x2574 => arms(0, 0, 0, 1),
        0x2575 => arms(1, 0, 0, 0),
        0x2576 => arms(0, 1, 0, 0),
        0x2577 => arms(0, 0, 1, 0),
        0x2578 => arms(0, 0, 0, 2),
        0x2579 => arms(2, 0, 0, 0),
        0x257A => arms(0, 2, 0, 0),
        0x257B => arms(0, 0, 2, 0),
        0x257C => arms(0, 2, 0, 1),
        0x257D => arms(1, 0, 2, 0),
        0x257E => arms(0, 1, 0, 2),
        0x257F => arms(2, 0, 1, 0),
        _ => return None,
    })
}

struct Canvas {
    w: i32,
    h: i32,
    px: Vec<u8>,
}

impl Canvas {
    fn new(w: u32, h: u32) -> Self {
        Self {
            w: w as i32,
            h: h as i32,
            px: vec![0; (w * h) as usize],
        }
    }

    /// Fill `[x0, x1) × [y0, y1)` (clamped to the cell) with full coverage.
    fn rect(&mut self, x0: i32, x1: i32, y0: i32, y1: i32) {
        let (x0, x1) = (x0.clamp(0, self.w), x1.clamp(0, self.w));
        let (y0, y1) = (y0.clamp(0, self.h), y1.clamp(0, self.h));
        if x0 >= x1 {
            return;
        }
        for y in y0..y1 {
            let row = (y * self.w) as usize;
            self.px[row + x0 as usize..row + x1 as usize].fill(255);
        }
    }

    /// Antialiased coverage from a per-pixel-center distance function (max-blended).
    fn stroke_sdf(&mut self, half_width: f32, dist: impl Fn(f32, f32) -> Option<f32>) {
        for y in 0..self.h {
            for x in 0..self.w {
                let Some(d) = dist(x as f32 + 0.5, y as f32 + 0.5) else {
                    continue;
                };
                let a = ((half_width + 0.5 - d).clamp(0.0, 1.0) * 255.0).round() as u8;
                let p = &mut self.px[(y * self.w + x) as usize];
                *p = (*p).max(a);
            }
        }
    }
}

/// Integer stroke geometry shared by every character, so strokes line up across cells.
struct Strokes {
    light: i32,
    heavy: i32,
}

impl Strokes {
    fn for_cell(w: u32) -> Self {
        let light = ((w as f32) / 9.0).round().max(1.0) as i32;
        Self {
            light,
            heavy: light * 2,
        }
    }

    /// Cross-section thickness of an arm (a double arm is two light strokes plus a light gap).
    fn thickness(&self, weight: u8) -> i32 {
        match weight {
            LIGHT => self.light,
            HEAVY => self.heavy,
            DOUBLE => self.light * 3,
            _ => 0,
        }
    }
}

/// How thick a light line is in cells `cell_w` pixels wide.
pub fn light_stroke(cell_w: f32) -> f32 {
    Strokes::for_cell(cell_w as u32).light as f32
}

/// Start of a `thickness`-wide band centered in `len`.
fn centered(len: i32, thickness: i32) -> i32 {
    (len - thickness).max(0) / 2
}

fn draw_arms(c: &mut Canvas, s: &Strokes, [u, r, d, l]: Arms) {
    let (w, h, t) = (c.w, c.h, s.light);
    let tv = s.thickness(u).max(s.thickness(d));
    let th = s.thickness(r).max(s.thickness(l));
    let v_double = u == DOUBLE || d == DOUBLE;
    let h_double = r == DOUBLE || l == DOUBLE;
    // Origins of the 3-stroke double bands (outer stroke, gap, inner stroke).
    let x_dbl = centered(w, 3 * t);
    let y_dbl = centered(h, 3 * t);
    // Extent of the perpendicular lines that a double arm's strokes run up against.
    let v_band = if v_double || tv == 0 {
        (x_dbl, x_dbl + 3 * t)
    } else {
        (centered(w, tv), centered(w, tv) + tv)
    };
    let h_band = if h_double || th == 0 {
        (y_dbl, y_dbl + 3 * t)
    } else {
        (centered(h, th), centered(h, th) + th)
    };

    // Horizontal arms.
    for (weight, right) in [(r, true), (l, false)] {
        match weight {
            NONE => {}
            DOUBLE => {
                // Each stroke stops at the inner stroke of a double perpendicular arm on its side,
                // otherwise it runs to the far edge of whatever crosses it.
                for (y0, side_double) in [(y_dbl, u == DOUBLE), (y_dbl + 2 * t, d == DOUBLE)] {
                    let (x0, x1) = match (right, side_double) {
                        (true, true) => (x_dbl + 2 * t, w),
                        (true, false) => (v_band.0, w),
                        (false, true) => (0, x_dbl + t),
                        (false, false) => (0, v_band.1),
                    };
                    c.rect(x0, x1, y0, y0 + t);
                }
            }
            _ => {
                let sw = s.thickness(weight);
                let y0 = centered(h, sw);
                // A single arm forming a tee off a straight double line attaches to its near stroke.
                let tee_on_double = v_double && u != NONE && d != NONE;
                let band = tv.max(sw);
                let (x0, x1) = if right {
                    if tee_on_double && l == NONE {
                        (x_dbl + 2 * t, w)
                    } else {
                        (centered(w, band), w)
                    }
                } else if tee_on_double && r == NONE {
                    (0, x_dbl + t)
                } else {
                    (0, centered(w, band) + band)
                };
                c.rect(x0, x1, y0, y0 + sw);
            }
        }
    }

    // Vertical arms (mirror of the above with axes swapped).
    for (weight, down) in [(d, true), (u, false)] {
        match weight {
            NONE => {}
            DOUBLE => {
                for (x0, side_double) in [(x_dbl, l == DOUBLE), (x_dbl + 2 * t, r == DOUBLE)] {
                    let (y0, y1) = match (down, side_double) {
                        (true, true) => (y_dbl + 2 * t, h),
                        (true, false) => (h_band.0, h),
                        (false, true) => (0, y_dbl + t),
                        (false, false) => (0, h_band.1),
                    };
                    c.rect(x0, x0 + t, y0, y1);
                }
            }
            _ => {
                let sw = s.thickness(weight);
                let x0 = centered(w, sw);
                let tee_on_double = h_double && l != NONE && r != NONE;
                let band = th.max(sw);
                let (y0, y1) = if down {
                    if tee_on_double && u == NONE {
                        (y_dbl + 2 * t, h)
                    } else {
                        (centered(h, band), h)
                    }
                } else if tee_on_double && d == NONE {
                    (0, y_dbl + t)
                } else {
                    (0, centered(h, band) + band)
                };
                c.rect(x0, x0 + sw, y0, y1);
            }
        }
    }
}

fn draw_dash(c: &mut Canvas, s: &Strokes, heavy: bool, vertical: bool, segments: u32) {
    let sw = if heavy { s.heavy } else { s.light };
    let (len, across) = if vertical { (c.h, c.w) } else { (c.w, c.h) };
    let n = segments as i32;
    let seg = len as f32 / n as f32;
    let gap = (seg / 3.0).round().max(1.0) as i32;
    let off = centered(across, sw);
    for i in 0..n {
        let a = (i as f32 * seg).round() as i32 + gap / 2;
        let b = ((i + 1) as f32 * seg).round() as i32 - (gap - gap / 2);
        if vertical {
            c.rect(off, off + sw, a, b);
        } else {
            c.rect(a, b, off, off + sw);
        }
    }
}

fn draw_arc(c: &mut Canvas, s: &Strokes, sx: f32, sy: f32) {
    let t = s.light;
    let (vx0, hy0) = (centered(c.w, t), centered(c.h, t));
    // Stroke center lines, identical to those of `│` and `─`.
    let xc = vx0 as f32 + t as f32 / 2.0;
    let yc = hy0 as f32 + t as f32 / 2.0;
    let to_x_edge = if sx > 0.0 { c.w as f32 - xc } else { xc };
    let to_y_edge = if sy > 0.0 { c.h as f32 - yc } else { yc };
    // One pixel short of the edge, so an opaque straight run (not the arc's antialiased tangent)
    // is what meets the neighbouring `─`/`│`.
    let r = (to_x_edge.min(to_y_edge) - 1.0).max(t as f32);
    let (acx, acy) = (xc + sx * r, yc + sy * r);

    // Straight runs from the arc's ends to the cell edges.
    if sx > 0.0 {
        c.rect(acx.floor() as i32, c.w, hy0, hy0 + t);
    } else {
        c.rect(0, acx.ceil() as i32, hy0, hy0 + t);
    }
    if sy > 0.0 {
        c.rect(vx0, vx0 + t, acy.floor() as i32, c.h);
    } else {
        c.rect(vx0, vx0 + t, 0, acy.ceil() as i32);
    }
    // Quarter circle in the quadrant between the arc center and the corner it rounds.
    c.stroke_sdf(t as f32 / 2.0, |x, y| {
        let (dx, dy) = (x - acx, y - acy);
        (dx * sx <= 0.0 && dy * sy <= 0.0).then(|| ((dx * dx + dy * dy).sqrt() - r).abs())
    });
}

fn draw_diagonal(c: &mut Canvas, s: &Strokes, rising: bool, falling: bool) {
    let (w, h) = (c.w as f32, c.h as f32);
    let norm = (w * w + h * h).sqrt();
    c.stroke_sdf(s.light as f32 / 2.0, |x, y| {
        // Distance to the corner-to-corner lines, so diagonals continue into neighbouring cells.
        let d_fall = (h * x - w * y).abs() / norm;
        let d_rise = (h * x + w * y - w * h).abs() / norm;
        match (rising, falling) {
            (true, true) => Some(d_fall.min(d_rise)),
            (true, false) => Some(d_rise),
            _ => Some(d_fall),
        }
    });
}

/// Rasterize `ch` into a `w * h` row-major alpha mask, or `None` if it is not box drawing.
pub fn rasterize(ch: char, w: u32, h: u32) -> Option<Vec<u8>> {
    let shape = shape(ch)?;
    let strokes = Strokes::for_cell(w);
    let mut c = Canvas::new(w, h);
    match shape {
        Shape::Arms(a) => draw_arms(&mut c, &strokes, a),
        Shape::Dash {
            heavy,
            vertical,
            segments,
        } => draw_dash(&mut c, &strokes, heavy, vertical, segments),
        Shape::Arc { sx, sy } => draw_arc(&mut c, &strokes, sx, sy),
        Shape::Diagonal { rising, falling } => draw_diagonal(&mut c, &strokes, rising, falling),
    }
    Some(c.px)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZES: [(u32, u32); 5] = [(8, 17), (9, 19), (10, 23), (13, 31), (17, 41)];

    fn on(mask: &[u8], w: u32, x: u32, y: u32) -> bool {
        mask[(y * w + x) as usize] == 255
    }

    /// Covered columns on row `y`, as a bitstring for readable assertions.
    fn row(mask: &[u8], w: u32, y: u32) -> Vec<bool> {
        (0..w).map(|x| on(mask, w, x, y)).collect()
    }

    fn col(mask: &[u8], w: u32, h: u32, x: u32) -> Vec<bool> {
        (0..h).map(|y| on(mask, w, x, y)).collect()
    }

    #[test]
    fn every_box_drawing_char_rasterizes_with_ink() {
        for (w, h) in SIZES {
            for cp in 0x2500..=0x257F {
                let ch = char::from_u32(cp).unwrap();
                assert!(is_box_drawing(ch));
                let m = rasterize(ch, w, h).unwrap();
                assert!(m.iter().any(|&a| a > 0), "U+{cp:04X} at {w}x{h} is empty");
            }
        }
        assert!(!is_box_drawing('\u{24FF}'));
        assert!(!is_box_drawing('\u{2580}'));
    }

    #[test]
    fn edge_profiles_match_so_neighbours_connect() {
        // Every character with a right arm must leave the same cross-section on its right edge as
        // `─`/`━`/`═` leave on their left edge (and likewise for the other three sides).
        for (w, h) in SIZES {
            let lines = [
                (
                    LIGHT,
                    rasterize('─', w, h).unwrap(),
                    rasterize('│', w, h).unwrap(),
                ),
                (
                    HEAVY,
                    rasterize('━', w, h).unwrap(),
                    rasterize('┃', w, h).unwrap(),
                ),
                (
                    DOUBLE,
                    rasterize('═', w, h).unwrap(),
                    rasterize('║', w, h).unwrap(),
                ),
            ];
            for cp in 0x2500..=0x257F {
                let ch = char::from_u32(cp).unwrap();
                let Some(Shape::Arms([u, r, d, l])) = shape(ch) else {
                    continue;
                };
                let m = rasterize(ch, w, h).unwrap();
                for (weight, hline, vline) in &lines {
                    let ctx = format!("{ch} (U+{cp:04X}) at {w}x{h}");
                    if r == *weight {
                        assert_eq!(col(&m, w, h, w - 1), col(hline, w, h, 0), "right of {ctx}");
                    }
                    if l == *weight {
                        assert_eq!(col(&m, w, h, 0), col(hline, w, h, w - 1), "left of {ctx}");
                    }
                    if d == *weight {
                        assert_eq!(row(&m, w, h - 1), row(vline, w, 0), "bottom of {ctx}");
                    }
                    if u == *weight {
                        assert_eq!(row(&m, w, 0), row(vline, w, h - 1), "top of {ctx}");
                    }
                }
                if r == NONE {
                    assert!(col(&m, w, h, w - 1).iter().all(|&b| !b), "{ch} leaks right");
                }
                if u == NONE {
                    assert!(row(&m, w, 0).iter().all(|&b| !b), "{ch} leaks up");
                }
            }
        }
    }

    #[test]
    fn straight_lines_span_the_whole_cell() {
        for (w, h) in SIZES {
            let m = rasterize('─', w, h).unwrap();
            let y = centered(h as i32, Strokes::for_cell(w).light) as u32;
            assert!(row(&m, w, y).iter().all(|&b| b), "─ at {w}x{h}");
            let m = rasterize('│', w, h).unwrap();
            let x = centered(w as i32, Strokes::for_cell(w).light) as u32;
            assert!(col(&m, w, h, x).iter().all(|&b| b), "│ at {w}x{h}");
        }
    }

    #[test]
    fn double_cross_keeps_its_gaps_open() {
        let (w, h) = (10, 23);
        let t = Strokes::for_cell(w).light as u32;
        let m = rasterize('╬', w, h).unwrap();
        let cx = centered(w as i32, 3 * t as i32) as u32 + t; // vertical gap column
        let cy = centered(h as i32, 3 * t as i32) as u32 + t; // horizontal gap row
        assert!(!on(&m, w, cx, cy), "center of ╬ must be open");
        assert!(col(&m, w, h, cx).iter().all(|&b| !b), "vertical gap of ╬");
        assert!(row(&m, w, cy).iter().all(|&b| !b), "horizontal gap of ╬");
    }

    #[test]
    fn rounded_corners_meet_straight_lines() {
        for (w, h) in SIZES {
            let t = Strokes::for_cell(w).light;
            let x = centered(w as i32, t) as u32;
            let y = centered(h as i32, t) as u32;
            let m = rasterize('╭', w, h).unwrap();
            assert!(on(&m, w, w - 1, y) && on(&m, w, x, h - 1), "╭ at {w}x{h}");
            let m = rasterize('╯', w, h).unwrap();
            assert!(on(&m, w, 0, y) && on(&m, w, x, 0), "╯ at {w}x{h}");
        }
    }

    #[test]
    fn dashes_have_gaps() {
        let (w, h) = (10, 23);
        let m = rasterize('┄', w, h).unwrap();
        let y = centered(h as i32, Strokes::for_cell(w).light) as u32;
        let r = row(&m, w, y);
        assert!(r.iter().any(|&b| b) && r.iter().any(|&b| !b));
    }
}
