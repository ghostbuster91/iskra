//! Where the server's pixel layout (ADR-0013) lands in this window.
//!
//! The server splits the tiled area of the window that sized the session, in that window's
//! pixels, and gives every pane `padding_px` around its grid. This window maps those pixels
//! 1:1 when it is that window. When its font differs, it scales them so each grid (same columns
//! and rows) lines up with its own cells.

use iskra_proto::{PanePlacement, SUBPIXELS, WireViewport};

/// A rectangle in surface pixels (scene space: below the title bar).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Area {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Area {
    pub fn contains(&self, px: f32, py: f32) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

/// A cell extent in [`SUBPIXELS`], rounded up so the server never fits more cells than we draw.
fn subpixels(cell_px: f32) -> u32 {
    ((cell_px * SUBPIXELS as f32).ceil() as u32).max(SUBPIXELS)
}

/// The viewport this window asks the server to lay its session out in: the tiled area (window
/// minus sidebar, tab bar and title bar), its cell size, and the padding around every grid.
pub fn local_viewport(
    width_px: f32,
    height_px: f32,
    cell: (f32, f32),
    padding_px: f32,
) -> WireViewport {
    WireViewport {
        width_px: width_px.max(1.0).floor() as u32,
        height_px: height_px.max(1.0).floor() as u32,
        cell_width: subpixels(cell.0),
        cell_height: subpixels(cell.1),
        padding_px: padding_px.max(0.0).round() as u32,
    }
}

/// Maps a [`WireViewport`]'s pixels into this window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PaneGeom {
    origin_x: f32,
    scale_x: f32,
    scale_y: f32,
    pad_x: f32,
    pad_y: f32,
}

impl PaneGeom {
    /// `cell` is this window's cell size; `origin_x` is where the tiled area starts (right of
    /// the sidebar).
    pub fn new(viewport: &WireViewport, cell: (f32, f32), origin_x: f32) -> Self {
        let scale_x = subpixels(cell.0) as f32 / viewport.cell_width.max(1) as f32;
        let scale_y = subpixels(cell.1) as f32 / viewport.cell_height.max(1) as f32;
        Self {
            origin_x,
            scale_x,
            scale_y,
            pad_x: (viewport.padding_px as f32 * scale_x).round(),
            pad_y: (viewport.padding_px as f32 * scale_y).round(),
        }
    }

    /// The pane's whole area, padding included. Edges are rounded on their own, so split
    /// neighbours still share an edge exactly.
    pub fn area(&self, p: &PanePlacement) -> Area {
        let x0 = (self.origin_x + p.area.x as f32 * self.scale_x).round();
        let x1 = (self.origin_x + (p.area.x + p.area.w) as f32 * self.scale_x).round();
        let y0 = (p.area.y as f32 * self.scale_y).round();
        let y1 = ((p.area.y + p.area.h) as f32 * self.scale_y).round();
        Area {
            x: x0,
            y: y0,
            w: x1 - x0,
            h: y1 - y0,
        }
    }

    /// Top-left of the pane's grid.
    pub fn grid_origin(&self, p: &PanePlacement) -> (f32, f32) {
        let a = self.area(p);
        (a.x + self.pad_x, a.y + self.pad_y)
    }

    /// Width of the padding left and right of a pane's grid.
    pub fn pad_x(&self) -> f32 {
        self.pad_x
    }

    /// Layout-pixel to local-window-pixel scale factors (1.0 on the sizing window).
    pub fn scale(&self) -> (f32, f32) {
        (self.scale_x, self.scale_y)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iskra_proto::{PaneId, PxRect};

    fn placement(area: PxRect, cols: u16, rows: u16) -> PanePlacement {
        PanePlacement {
            pane: PaneId(1),
            area,
            cols,
            rows,
            focused: false,
            floating: false,
            title: String::new(),
            cwd: None,
            process: None,
            agent: None,
        }
    }

    #[test]
    fn the_sizing_window_maps_layout_pixels_one_to_one() {
        let cell = (9.6, 19.2);
        let vp = local_viewport(1000.0, 500.0, cell, 6.0);
        let geom = PaneGeom::new(&vp, cell, 40.0);
        let right = PxRect {
            x: 500,
            y: 0,
            w: 500,
            h: 500,
        };
        let (cols, rows) = vp.grid(right);
        let p = placement(right, cols, rows);
        assert_eq!(
            geom.area(&p),
            Area {
                x: 540.0,
                y: 0.0,
                w: 500.0,
                h: 500.0
            }
        );
        assert_eq!(geom.grid_origin(&p), (546.0, 6.0));
        // The grid this window draws ends inside the pane's right padding.
        assert!(546.0 + cols as f32 * cell.0 <= 540.0 + 500.0 - 6.0);
    }

    #[test]
    fn another_windows_layout_is_scaled_so_its_grid_fits_our_cells() {
        // Laid out by a window with 10 × 20 px cells and 8 px padding…
        let vp = WireViewport {
            width_px: 1000,
            height_px: 600,
            cell_width: 10 * SUBPIXELS,
            cell_height: 20 * SUBPIXELS,
            padding_px: 8,
        };
        let (cols, rows) = vp.grid(vp.bounds());
        assert_eq!((cols, rows), (98, 29));
        // …shown by one with 5 × 10 px cells: everything at half size.
        let geom = PaneGeom::new(&vp, (5.0, 10.0), 0.0);
        let p = placement(vp.bounds(), cols, rows);
        let area = geom.area(&p);
        assert_eq!((area.w, area.h), (500.0, 300.0));
        let (gx, gy) = geom.grid_origin(&p);
        assert_eq!((gx, gy), (4.0, 4.0));
        assert!(gx + cols as f32 * 5.0 <= area.w);
        assert!(gy + rows as f32 * 10.0 <= area.h);
    }
}
