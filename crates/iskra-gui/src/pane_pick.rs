//! Pane arrangement & "Swap with…" picker (`Ctrl+b S`): labels every tiled pane of the active
//! tab so a single key press (or click) swaps with the focused pane, and dragging any pane docks
//! it onto another pane (center = swap, edges = split beside) or along an outer edge of the tab.
//!
//! Pure state and drop-zone geometry over a `LayoutSnapshot`; the GUI renders the labels and
//! preview and sends `ClientMsg::SwapPanes` or `ClientMsg::MovePane`. The server owns the tree,
//! so the picker never mutates layout itself.

use iskra_proto::{Direction, LayoutSnapshot, PaneId, TabId};

use crate::pane_geom::Area;

/// Home row first, then the rows above and below (same feel as flash labels).
const LABELS: &str = "asdfghjklqwertyuiopzxcvbnm";

/// Outer fraction of a target pane's width/height that docks beside it; the middle is Swap.
const PANE_EDGE_FRAC: f32 = 0.28;

/// Where releasing a dragged pane will place it in the active tab's split tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropTarget {
    /// Swap the dragged pane with `target`.
    Swap(PaneId),
    /// Remove the dragged pane from its old slot and split `target` on `side`.
    Beside { target: PaneId, side: Direction },
    /// Remove the dragged pane and wrap the remaining tree so it spans `side` of the tab.
    Edge(Direction),
}

impl DropTarget {
    /// Short pill label drawn inside the drop preview rectangle.
    pub fn badge_label(self) -> &'static str {
        match self {
            Self::Swap(_) => " SWAP ",
            Self::Beside { side, .. } => match side {
                Direction::Left => " SPLIT LEFT ",
                Direction::Right => " SPLIT RIGHT ",
                Direction::Up => " SPLIT TOP ",
                Direction::Down => " SPLIT BOTTOM ",
            },
            Self::Edge(side) => match side {
                Direction::Left => " FULL LEFT ",
                Direction::Right => " FULL RIGHT ",
                Direction::Up => " FULL TOP ",
                Direction::Down => " FULL BOTTOM ",
            },
        }
    }
}

/// An in-progress left-button press/drag inside [`PanePick`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PaneDrag {
    /// The pane the user pressed down on.
    pub pane: PaneId,
    /// Scene coordinates (physical pixels, below title bar) where the left button went down.
    pub origin: (f32, f32),
    /// Current pointer scene coordinates.
    pub cursor: (f32, f32),
    /// `true` once the pointer has moved past the drag threshold from `origin`.
    pub active: bool,
    /// Resolved drop destination under `cursor` while `active`.
    pub drop: Option<DropTarget>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PanePick {
    pub tab: TabId,
    /// The pane being swapped by keyboard/click (stays focused after the swap).
    pub source: PaneId,
    /// Swap candidates with their labels, in reading order (top-to-bottom, left-to-right).
    pub targets: Vec<(PaneId, char)>,
    /// Active or pending pointer drag of any tiled pane in the tab.
    pub drag: Option<PaneDrag>,
}

/// Why a picker could not be opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickUnavailable {
    /// The tab is zoomed, so only one pane is visible.
    Zoomed,
    /// The tab has a single pane (or the source isn't a tiled pane in it).
    NothingToSwap,
}

impl PanePick {
    /// Label every tiled pane of `layout`'s active tab except `source`.
    pub fn new(layout: &LayoutSnapshot, source: PaneId) -> Result<Self, PickUnavailable> {
        if layout.zoomed {
            return Err(PickUnavailable::Zoomed);
        }
        let mut tiled: Vec<_> = layout.panes.iter().filter(|p| !p.floating).collect();
        if !tiled.iter().any(|p| p.pane == source) {
            return Err(PickUnavailable::NothingToSwap);
        }
        tiled.sort_by_key(|p| (p.area.y, p.area.x));
        let targets: Vec<(PaneId, char)> = tiled
            .iter()
            .filter(|p| p.pane != source)
            .zip(LABELS.chars())
            .map(|(p, label)| (p.pane, label))
            .collect();
        if targets.is_empty() {
            return Err(PickUnavailable::NothingToSwap);
        }
        Ok(Self {
            tab: layout.active_tab,
            source,
            targets,
            drag: None,
        })
    }

    /// Re-derive labels after a `LayoutUpdate`; `None` means the pick no longer applies
    /// (tab switched, floating popup opened, source closed, zoomed, or only one pane left)
    /// and should be cancelled.
    pub fn refreshed(&self, layout: &LayoutSnapshot) -> Option<Self> {
        if layout.active_tab != self.tab || layout.panes.iter().any(|p| p.floating) {
            return None;
        }
        let mut next = Self::new(layout, self.source).ok()?;
        if let Some(mut drag) = self.drag
            && next.is_draggable(drag.pane)
        {
            // Clear any cached target id until the next motion re-resolves against new areas.
            drag.drop = None;
            next.drag = Some(drag);
        }
        Some(next)
    }

    pub fn label_for(&self, pane: PaneId) -> Option<char> {
        self.targets
            .iter()
            .find(|(p, _)| *p == pane)
            .map(|(_, l)| *l)
    }

    /// The sole swap target in a 2-pane tab, if there is only one.
    pub fn only_target(&self) -> Option<PaneId> {
        (self.targets.len() == 1).then(|| self.targets[0].0)
    }

    /// The target whose label is `text` (case-insensitive, single character).
    pub fn target_for_text(&self, text: &str) -> Option<PaneId> {
        let mut chars = text.chars();
        let ch = chars.next()?.to_ascii_lowercase();
        if chars.next().is_some() {
            return None;
        }
        self.targets.iter().find(|(_, l)| *l == ch).map(|(p, _)| *p)
    }

    /// Whether `pane` is a valid click-to-swap target.
    pub fn is_target(&self, pane: PaneId) -> bool {
        self.label_for(pane).is_some()
    }

    /// Whether `pane` can be grabbed and dragged (any tiled pane in the tab).
    pub fn is_draggable(&self, pane: PaneId) -> bool {
        pane == self.source || self.is_target(pane)
    }

    /// Whether the user has passed the drag threshold and is actively dragging a pane.
    pub fn is_dragging(&self) -> bool {
        self.drag.is_some_and(|d| d.active)
    }

    /// Record a left-button press on `pane` at `origin`.
    pub fn begin_drag(&mut self, pane: PaneId, origin: (f32, f32)) {
        self.drag = Some(PaneDrag {
            pane,
            origin,
            cursor: origin,
            active: false,
            drop: None,
        });
    }

    /// Advance an in-progress drag on pointer motion.
    /// Returns `(became_active, visual_changed)`.
    pub fn update_drag(
        &mut self,
        cursor: (f32, f32),
        panes: &[(PaneId, Area)],
        tab_area: Area,
        threshold_px: f32,
        edge_band_px: f32,
    ) -> (bool, bool) {
        let Some(ref mut drag) = self.drag else {
            return (false, false);
        };
        drag.cursor = cursor;
        let mut became_active = false;
        if !drag.active {
            let dx = cursor.0 - drag.origin.0;
            let dy = cursor.1 - drag.origin.1;
            if dx * dx + dy * dy < threshold_px * threshold_px {
                return (false, false);
            }
            drag.active = true;
            became_active = true;
        }
        let next_drop = resolve_drop_target(drag.pane, cursor, panes, tab_area, edge_band_px);
        let changed = became_active || next_drop != drag.drop;
        drag.drop = next_drop;
        (became_active, changed)
    }

    /// Clear the hovered drop preview (e.g. when the pointer leaves the window mid-drag).
    pub fn clear_drag_drop(&mut self) -> bool {
        if let Some(ref mut drag) = self.drag
            && drag.drop.take().is_some()
        {
            return true;
        }
        false
    }
}

/// Bounding box covering every tiled pane area in the active tab.
pub fn tab_bounds(panes: &[(PaneId, Area)]) -> Option<Area> {
    let (_, first) = *panes.first()?;
    let mut x0 = first.x;
    let mut y0 = first.y;
    let mut x1 = first.x + first.w;
    let mut y1 = first.y + first.h;
    for &(_, a) in &panes[1..] {
        x0 = x0.min(a.x);
        y0 = y0.min(a.y);
        x1 = x1.max(a.x + a.w);
        y1 = y1.max(a.y + a.h);
    }
    Some(Area {
        x: x0,
        y: y0,
        w: (x1 - x0).max(0.0),
        h: (y1 - y0).max(0.0),
    })
}

/// Determine where releasing `source` at `cursor` will dock or swap it.
pub fn resolve_drop_target(
    source: PaneId,
    cursor: (f32, f32),
    panes: &[(PaneId, Area)],
    tab_area: Area,
    edge_band_px: f32,
) -> Option<DropTarget> {
    if !tab_area.contains(cursor.0, cursor.1) {
        return None;
    }

    let source_area = panes.iter().find(|(id, _)| *id == source).map(|(_, a)| *a);

    // Outer tab-edge docking: only meaningful with 3+ panes (with 2 panes, Beside and Edge
    // produce the exact same split tree).
    if panes.len() >= 3 && edge_band_px > 0.0 {
        let band = edge_band_px.min(tab_area.w * 0.1).min(tab_area.h * 0.1);
        let candidates = [
            (cursor.0 - tab_area.x, Direction::Left),
            ((tab_area.x + tab_area.w) - cursor.0, Direction::Right),
            (cursor.1 - tab_area.y, Direction::Up),
            ((tab_area.y + tab_area.h) - cursor.1, Direction::Down),
        ];
        if let Some((dist, dir)) = candidates.into_iter().min_by(|a, b| a.0.total_cmp(&b.0))
            && dist <= band
            && !source_area.is_some_and(|src| spans_full_edge(src, tab_area, dir))
        {
            return Some(DropTarget::Edge(dir));
        }
    }

    let &(target, area) = panes.iter().find(|(_, a)| a.contains(cursor.0, cursor.1))?;
    if target == source {
        return None;
    }
    if area.w <= 0.0 || area.h <= 0.0 {
        return Some(DropTarget::Swap(target));
    }
    let u = (cursor.0 - area.x) / area.w;
    let v = (cursor.1 - area.y) / area.h;
    if (PANE_EDGE_FRAC..=1.0 - PANE_EDGE_FRAC).contains(&u)
        && (PANE_EDGE_FRAC..=1.0 - PANE_EDGE_FRAC).contains(&v)
    {
        return Some(DropTarget::Swap(target));
    }
    let edges = [
        (u, Direction::Left),
        (1.0 - u, Direction::Right),
        (v, Direction::Up),
        (1.0 - v, Direction::Down),
    ];
    let side = edges
        .into_iter()
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map_or(Direction::Left, |(_, d)| d);
    Some(DropTarget::Beside { target, side })
}

/// Preview rectangle in scene pixels showing where `drop` will place the dragged pane.
pub fn drop_preview_area(
    drop: DropTarget,
    panes: &[(PaneId, Area)],
    tab_area: Area,
) -> Option<Area> {
    match drop {
        DropTarget::Swap(target) => panes.iter().find(|(id, _)| *id == target).map(|(_, a)| *a),
        DropTarget::Beside { target, side } => {
            let area = panes
                .iter()
                .find(|(id, _)| *id == target)
                .map(|(_, a)| *a)?;
            Some(half_area(area, side))
        }
        DropTarget::Edge(side) => Some(half_area(tab_area, side)),
    }
}

fn half_area(a: Area, side: Direction) -> Area {
    let half_w = (a.w * 0.5).floor();
    let half_h = (a.h * 0.5).floor();
    match side {
        Direction::Left => Area {
            x: a.x,
            y: a.y,
            w: half_w,
            h: a.h,
        },
        Direction::Right => Area {
            x: a.x + half_w,
            y: a.y,
            w: a.w - half_w,
            h: a.h,
        },
        Direction::Up => Area {
            x: a.x,
            y: a.y,
            w: a.w,
            h: half_h,
        },
        Direction::Down => Area {
            x: a.x,
            y: a.y + half_h,
            w: a.w,
            h: a.h - half_h,
        },
    }
}

/// Whether `src` already occupies the entire `side` edge of `tab` on its own.
fn spans_full_edge(src: Area, tab: Area, side: Direction) -> bool {
    const EPS: f32 = 1.5;
    match side {
        Direction::Left => (src.x - tab.x).abs() <= EPS && (src.h - tab.h).abs() <= EPS,
        Direction::Right => {
            ((src.x + src.w) - (tab.x + tab.w)).abs() <= EPS && (src.h - tab.h).abs() <= EPS
        }
        Direction::Up => (src.y - tab.y).abs() <= EPS && (src.w - tab.w).abs() <= EPS,
        Direction::Down => {
            ((src.y + src.h) - (tab.y + tab.h)).abs() <= EPS && (src.w - tab.w).abs() <= EPS
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iskra_proto::{PanePlacement, PxRect, SessionId, WireViewport};

    fn placement(id: u64, x: u32, y: u32, floating: bool) -> PanePlacement {
        PanePlacement {
            pane: PaneId(id),
            area: PxRect { x, y, w: 10, h: 10 },
            cols: 10,
            rows: 10,
            focused: false,
            floating,
            title: String::new(),
            cwd: None,
            process: None,
            agent: None,
        }
    }

    fn layout(panes: Vec<PanePlacement>, zoomed: bool) -> LayoutSnapshot {
        LayoutSnapshot {
            session: SessionId(1),
            session_name: "s".to_string(),
            session_cwd: None,
            viewport: WireViewport::for_grid(40, 20, 1, 1),
            tabs: Vec::new(),
            active_tab: TabId(1),
            focused_pane: PaneId(1),
            zoomed,
            panes,
        }
    }

    fn area(x: f32, y: f32, w: f32, h: f32) -> Area {
        Area { x, y, w, h }
    }

    #[test]
    fn labels_follow_reading_order_and_skip_source_and_popup() {
        // Server order is tree order; labels must follow screen position instead.
        let l = layout(
            vec![
                placement(1, 0, 0, false),
                placement(3, 10, 10, false),
                placement(2, 10, 0, false),
                placement(4, 0, 10, false),
                placement(9, 5, 5, true),
            ],
            false,
        );
        let pick = PanePick::new(&l, PaneId(1)).unwrap();
        assert_eq!(
            pick.targets,
            vec![(PaneId(2), 'a'), (PaneId(4), 's'), (PaneId(3), 'd')]
        );
        assert_eq!(pick.target_for_text("s"), Some(PaneId(4)));
        assert_eq!(pick.target_for_text("D"), Some(PaneId(3)));
        assert_eq!(pick.target_for_text("x"), None);
        assert_eq!(pick.target_for_text("as"), None);
        assert!(!pick.is_target(PaneId(1)));
        assert!(pick.is_draggable(PaneId(1)));
        assert!(pick.is_draggable(PaneId(2)));
        assert!(!pick.is_target(PaneId(9)));
        assert!(!pick.is_draggable(PaneId(9)));
    }

    #[test]
    fn unavailable_when_zoomed_or_single_pane() {
        let two = vec![placement(1, 0, 0, false), placement(2, 10, 0, false)];
        assert_eq!(
            PanePick::new(&layout(two.clone(), true), PaneId(1)),
            Err(PickUnavailable::Zoomed)
        );
        assert_eq!(
            PanePick::new(&layout(vec![placement(1, 0, 0, false)], false), PaneId(1)),
            Err(PickUnavailable::NothingToSwap)
        );

        // Refresh cancels when the tab changes or the source pane goes away.
        let pick = PanePick::new(&layout(two.clone(), false), PaneId(1)).unwrap();
        assert_eq!(pick.only_target(), Some(PaneId(2)));
        let mut other_tab = layout(two, false);
        other_tab.active_tab = TabId(2);
        assert_eq!(pick.refreshed(&other_tab), None);
        let gone = layout(vec![placement(2, 0, 0, false)], false);
        assert_eq!(pick.refreshed(&gone), None);
    }

    #[test]
    fn resolve_drop_zones_for_two_panes_splits_all_four_edges_and_swaps_center() {
        let panes = vec![
            (PaneId(1), area(0.0, 0.0, 500.0, 400.0)),
            (PaneId(2), area(500.0, 0.0, 500.0, 400.0)),
        ];
        let tab = tab_bounds(&panes).unwrap();
        assert_eq!(tab, area(0.0, 0.0, 1000.0, 400.0));

        // Center of pane 2 -> Swap.
        assert_eq!(
            resolve_drop_target(PaneId(1), (750.0, 200.0), &panes, tab, 16.0),
            Some(DropTarget::Swap(PaneId(2)))
        );
        // Four outer zones of pane 2 -> Beside (and no Edge band with only 2 panes).
        assert_eq!(
            resolve_drop_target(PaneId(1), (520.0, 200.0), &panes, tab, 16.0),
            Some(DropTarget::Beside {
                target: PaneId(2),
                side: Direction::Left
            })
        );
        assert_eq!(
            resolve_drop_target(PaneId(1), (995.0, 200.0), &panes, tab, 16.0),
            Some(DropTarget::Beside {
                target: PaneId(2),
                side: Direction::Right
            })
        );
        assert_eq!(
            resolve_drop_target(PaneId(1), (750.0, 20.0), &panes, tab, 16.0),
            Some(DropTarget::Beside {
                target: PaneId(2),
                side: Direction::Up
            })
        );
        assert_eq!(
            resolve_drop_target(PaneId(1), (750.0, 380.0), &panes, tab, 16.0),
            Some(DropTarget::Beside {
                target: PaneId(2),
                side: Direction::Down
            })
        );
        // Hovering over the dragged pane itself or outside the tab -> None.
        assert_eq!(
            resolve_drop_target(PaneId(1), (200.0, 200.0), &panes, tab, 16.0),
            None
        );
        assert_eq!(
            resolve_drop_target(PaneId(1), (1050.0, 200.0), &panes, tab, 16.0),
            None
        );
    }

    #[test]
    fn resolve_drop_zones_for_three_panes_offers_outer_edge_except_sources_own_full_edge() {
        // 1 on left half, 2 top-right, 3 bottom-right.
        let panes = vec![
            (PaneId(1), area(0.0, 0.0, 600.0, 800.0)),
            (PaneId(2), area(600.0, 0.0, 600.0, 400.0)),
            (PaneId(3), area(600.0, 400.0, 600.0, 400.0)),
        ];
        let tab = tab_bounds(&panes).unwrap();

        // Dragging pane 3 to the far left outer strip docks full-height Left.
        assert_eq!(
            resolve_drop_target(PaneId(3), (6.0, 400.0), &panes, tab, 16.0),
            Some(DropTarget::Edge(Direction::Left))
        );
        assert_eq!(
            drop_preview_area(DropTarget::Edge(Direction::Left), &panes, tab),
            Some(area(0.0, 0.0, 600.0, 800.0))
        );

        // Moving slightly inward (past the 16px outer strip) splits beside pane 1.
        assert_eq!(
            resolve_drop_target(PaneId(3), (40.0, 400.0), &panes, tab, 16.0),
            Some(DropTarget::Beside {
                target: PaneId(1),
                side: Direction::Left
            })
        );
        assert_eq!(
            drop_preview_area(
                DropTarget::Beside {
                    target: PaneId(1),
                    side: Direction::Left
                },
                &panes,
                tab,
            ),
            Some(area(0.0, 0.0, 300.0, 800.0))
        );

        // Dragging pane 1 onto its own already-full Left edge is a no-op, not Edge(Left).
        assert_eq!(
            resolve_drop_target(PaneId(1), (6.0, 400.0), &panes, tab, 16.0),
            None
        );

        // Dragging pane 3 to the outer bottom strip IS valid (it only occupies the right half).
        assert_eq!(
            resolve_drop_target(PaneId(3), (900.0, 795.0), &panes, tab, 16.0),
            Some(DropTarget::Edge(Direction::Down))
        );
    }

    #[test]
    fn drag_activates_only_past_threshold() {
        let l = layout(
            vec![placement(1, 0, 0, false), placement(2, 10, 0, false)],
            false,
        );
        let mut pick = PanePick::new(&l, PaneId(1)).unwrap();
        let panes = vec![
            (PaneId(1), area(0.0, 0.0, 500.0, 400.0)),
            (PaneId(2), area(500.0, 0.0, 500.0, 400.0)),
        ];
        let tab = tab_bounds(&panes).unwrap();

        pick.begin_drag(PaneId(1), (100.0, 100.0));
        assert!(!pick.is_dragging());
        assert_eq!(
            pick.update_drag((103.0, 102.0), &panes, tab, 6.0, 16.0),
            (false, false)
        );
        assert!(!pick.is_dragging());

        assert_eq!(
            pick.update_drag((750.0, 200.0), &panes, tab, 6.0, 16.0),
            (true, true)
        );
        assert!(pick.is_dragging());
        assert_eq!(pick.drag.unwrap().drop, Some(DropTarget::Swap(PaneId(2))));
    }
}
