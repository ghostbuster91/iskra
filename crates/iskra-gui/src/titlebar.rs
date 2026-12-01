//! Client-side window decorations: the GPU title bar and the invisible resize border.
//!
//! Compositors without `xdg-decoration` (GNOME/mutter) never draw a title bar, so iskra
//! draws its own (ADR-0012). This module is pure geometry in physical surface pixels;
//! `renderer.rs` paints it and `main.rs` turns hits into `xdg_toplevel` requests.

/// Title bar height in logical pixels (grown to fit the label font if needed).
pub const TITLEBAR_HEIGHT_LOGICAL: f32 = 30.0;
/// Width of the invisible edge band that starts an interactive resize.
pub const RESIZE_BORDER_LOGICAL: f32 = 5.0;
/// Length along each edge, measured from a corner, that resizes diagonally.
pub const RESIZE_CORNER_LOGICAL: f32 = 14.0;
/// Double-click window on the title bar that toggles maximize.
pub const DOUBLE_CLICK_MS: u64 = 400;
/// Maximum pointer travel (logical pixels) between clicks to count as a double-click.
pub const DOUBLE_CLICK_MAX_DIST_LOGICAL: f32 = 8.0;

/// Which window edges accept interactive resize drags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResizableEdges {
    pub top: bool,
    pub bottom: bool,
    pub left: bool,
    pub right: bool,
}

impl ResizableEdges {
    pub const ALL: Self = Self {
        top: true,
        bottom: true,
        left: true,
        right: true,
    };

    pub const NONE: Self = Self {
        top: false,
        bottom: false,
        left: false,
        right: false,
    };

    pub fn any(self) -> bool {
        self.top || self.bottom || self.left || self.right
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitlebarButton {
    Minimize,
    Maximize,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResizeEdge {
    Top,
    Bottom,
    Left,
    Right,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

/// What the pointer is over, from the decorations' point of view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecorationHit {
    Resize(ResizeEdge),
    Button(TitlebarButton),
    /// Empty title bar area: drag to move, double-click to maximize, right-click for menu.
    Titlebar,
    /// Everything below the title bar (the regular scene).
    Content,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ButtonRect {
    pub button: TitlebarButton,
    pub x0: f32,
    pub x1: f32,
}

/// Decoration geometry for one surface size, in physical pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Decorations {
    pub width: f32,
    pub height: f32,
    pub scale: f32,
    /// `0.0` when no title bar is drawn (hidden, server-side decorations, or fullscreen).
    pub titlebar_h: f32,
    /// Which edge bands start resizes (all off when maximized or fullscreen; tiled edges off).
    pub resizable: ResizableEdges,
    pub minimize: bool,
    pub maximize: bool,
}

impl Decorations {
    /// No client-side decorations at all.
    pub fn none(width: f32, height: f32, scale: f32) -> Self {
        Self {
            width,
            height,
            scale,
            titlebar_h: 0.0,
            resizable: ResizableEdges::NONE,
            minimize: false,
            maximize: false,
        }
    }

    /// Title bar height for a scale factor and the chrome label line height.
    pub fn titlebar_height(scale: f32, label_h: f32) -> f32 {
        (TITLEBAR_HEIGHT_LOGICAL * scale)
            .round()
            .max((label_h + 8.0 * scale).round())
    }

    /// Visible buttons, laid out right to left (close is always the rightmost).
    pub fn buttons(&self) -> Vec<ButtonRect> {
        if self.titlebar_h <= 0.0 {
            return Vec::new();
        }
        let w = self.titlebar_h;
        let order = [
            Some(TitlebarButton::Close),
            self.maximize.then_some(TitlebarButton::Maximize),
            self.minimize.then_some(TitlebarButton::Minimize),
        ];
        let mut x1 = self.width;
        order
            .into_iter()
            .flatten()
            .map(|button| {
                let rect = ButtonRect {
                    button,
                    x0: (x1 - w).max(0.0),
                    x1,
                };
                x1 = rect.x0;
                rect
            })
            .collect()
    }

    /// Left edge of the button cluster (the title must stay left of it).
    pub fn buttons_x0(&self) -> f32 {
        self.buttons().last().map_or(self.width, |b| b.x0)
    }

    pub fn hit(&self, x: f32, y: f32) -> DecorationHit {
        if let Some(edge) = self.resize_edge(x, y) {
            return DecorationHit::Resize(edge);
        }
        if y < self.titlebar_h {
            return self
                .buttons()
                .into_iter()
                .find(|b| x >= b.x0 && x < b.x1)
                .map_or(DecorationHit::Titlebar, |b| DecorationHit::Button(b.button));
        }
        DecorationHit::Content
    }

    fn resize_edge(&self, x: f32, y: f32) -> Option<ResizeEdge> {
        let edges = self.resizable;
        if !edges.any() {
            return None;
        }
        let border = (RESIZE_BORDER_LOGICAL * self.scale).round();
        let corner = (RESIZE_CORNER_LOGICAL * self.scale).round();
        let (w, h) = (self.width, self.height);
        let left = edges.left && x < border;
        let right = edges.right && x >= w - border;
        let top = edges.top && y < border;
        let bottom = edges.bottom && y >= h - border;
        if !(left || right || top || bottom) {
            return None;
        }
        let near_left = edges.left && x < corner;
        let near_right = edges.right && x >= w - corner;
        let near_top = edges.top && y < corner;
        let near_bottom = edges.bottom && y >= h - corner;
        Some(if (top && near_left) || (left && near_top) {
            ResizeEdge::TopLeft
        } else if (top && near_right) || (right && near_top) {
            ResizeEdge::TopRight
        } else if (bottom && near_left) || (left && near_bottom) {
            ResizeEdge::BottomLeft
        } else if (bottom && near_right) || (right && near_bottom) {
            ResizeEdge::BottomRight
        } else if top {
            ResizeEdge::Top
        } else if bottom {
            ResizeEdge::Bottom
        } else if left {
            ResizeEdge::Left
        } else {
            ResizeEdge::Right
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deco() -> Decorations {
        Decorations {
            width: 800.0,
            height: 600.0,
            scale: 1.0,
            titlebar_h: 30.0,
            resizable: ResizableEdges::ALL,
            minimize: true,
            maximize: true,
        }
    }

    #[test]
    fn buttons_are_right_aligned_close_last() {
        let b = deco().buttons();
        assert_eq!(b.len(), 3);
        assert_eq!(b[0].button, TitlebarButton::Close);
        assert_eq!((b[0].x0, b[0].x1), (770.0, 800.0));
        assert_eq!(b[1].button, TitlebarButton::Maximize);
        assert_eq!(b[2].button, TitlebarButton::Minimize);
        assert_eq!(deco().buttons_x0(), 710.0);
    }

    #[test]
    fn missing_capabilities_drop_buttons() {
        let d = Decorations {
            minimize: false,
            maximize: false,
            ..deco()
        };
        let b = d.buttons();
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].button, TitlebarButton::Close);
    }

    #[test]
    fn hit_classifies_regions() {
        let d = deco();
        assert_eq!(d.hit(400.0, 15.0), DecorationHit::Titlebar);
        assert_eq!(
            d.hit(785.0, 15.0),
            DecorationHit::Button(TitlebarButton::Close)
        );
        assert_eq!(d.hit(400.0, 300.0), DecorationHit::Content);
        assert_eq!(d.hit(400.0, 2.0), DecorationHit::Resize(ResizeEdge::Top));
        assert_eq!(d.hit(2.0, 300.0), DecorationHit::Resize(ResizeEdge::Left));
        assert_eq!(
            d.hit(798.0, 598.0),
            DecorationHit::Resize(ResizeEdge::BottomRight)
        );
        assert_eq!(d.hit(2.0, 10.0), DecorationHit::Resize(ResizeEdge::TopLeft));
        assert_eq!(
            d.hit(790.0, 1.0),
            DecorationHit::Resize(ResizeEdge::TopRight)
        );
    }

    #[test]
    fn not_resizable_means_no_edges() {
        let d = Decorations {
            resizable: ResizableEdges::NONE,
            ..deco()
        };
        assert_eq!(d.hit(400.0, 2.0), DecorationHit::Titlebar);
        assert_eq!(d.hit(2.0, 300.0), DecorationHit::Content);
    }

    #[test]
    fn half_tiled_keeps_free_edge_resizable() {
        // Left-snapped window (top/bottom/left tiled, right edge free).
        let d = Decorations {
            resizable: ResizableEdges {
                top: false,
                bottom: false,
                left: false,
                right: true,
            },
            ..deco()
        };
        assert_eq!(d.hit(2.0, 300.0), DecorationHit::Content);
        assert_eq!(d.hit(400.0, 2.0), DecorationHit::Titlebar);
        assert_eq!(d.hit(400.0, 598.0), DecorationHit::Content);
        assert_eq!(
            d.hit(798.0, 300.0),
            DecorationHit::Resize(ResizeEdge::Right)
        );
        // Corner near tiled top stays plain Right rather than diagonal TopRight.
        assert_eq!(d.hit(798.0, 2.0), DecorationHit::Resize(ResizeEdge::Right));
        assert_eq!(
            d.hit(790.0, 2.0),
            DecorationHit::Button(TitlebarButton::Close)
        );
    }

    #[test]
    fn no_titlebar_is_all_content() {
        let d = Decorations::none(800.0, 600.0, 1.0);
        assert!(d.buttons().is_empty());
        assert_eq!(d.hit(400.0, 5.0), DecorationHit::Content);
    }

    #[test]
    fn titlebar_height_scales_and_fits_label() {
        assert_eq!(Decorations::titlebar_height(1.0, 16.0), 30.0);
        assert_eq!(Decorations::titlebar_height(2.0, 32.0), 60.0);
        assert_eq!(Decorations::titlebar_height(1.0, 40.0), 48.0);
    }
}
