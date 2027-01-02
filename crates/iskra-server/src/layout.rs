//! Pure binary split-tree layout engine and floating viewport geometry, in layout pixels
//! (`iskra_proto::WireViewport`); turning an area into a grid is the viewport's job.
//!
//! No I/O, no PTYs, no global state—every layout invariant is unit-testable directly.

use iskra_proto::{Direction, PaneId, PxRect, SplitAxis};

const MIN_RATIO: f32 = 0.1;
const MAX_RATIO: f32 = 0.9;

#[derive(Debug, Clone, PartialEq)]
pub enum SplitNode {
    Leaf(PaneId),
    Split {
        axis: SplitAxis,
        /// Fraction `[0.1..=0.9]` given to `first`.
        ratio: f32,
        first: Box<SplitNode>,
        second: Box<SplitNode>,
    },
}

/// Outcome of removing a pane from a `SplitNode`.
#[derive(Debug, Clone, PartialEq)]
pub enum RemoveOutcome {
    /// Target pane was not in this subtree.
    NotFound,
    /// Target pane was the sole leaf; the entire subtree is now empty.
    Empty,
    /// Target pane was removed; the subtree still has panes, with a suggested neighbor to focus.
    Removed { next_focus: PaneId },
}

impl SplitNode {
    pub fn leaf(pane: PaneId) -> Self {
        Self::Leaf(pane)
    }

    /// Two subtrees side by side, `first` taking `ratio` of the space.
    pub fn split_of(axis: SplitAxis, ratio: f32, first: Self, second: Self) -> Self {
        let ratio = if ratio.is_finite() { ratio } else { 0.5 };
        Self::Split {
            axis,
            ratio: ratio.clamp(MIN_RATIO, MAX_RATIO),
            first: Box::new(first),
            second: Box::new(second),
        }
    }

    pub fn contains(&self, pane: PaneId) -> bool {
        match self {
            Self::Leaf(id) => *id == pane,
            Self::Split { first, second, .. } => first.contains(pane) || second.contains(pane),
        }
    }

    pub fn first_pane(&self) -> PaneId {
        match self {
            Self::Leaf(id) => *id,
            Self::Split { first, .. } => first.first_pane(),
        }
    }

    pub fn last_pane(&self) -> PaneId {
        match self {
            Self::Leaf(id) => *id,
            Self::Split { second, .. } => second.last_pane(),
        }
    }

    pub fn pane_count(&self) -> u16 {
        match self {
            Self::Leaf(_) => 1,
            Self::Split { first, second, .. } => first.pane_count() + second.pane_count(),
        }
    }

    pub fn panes(&self) -> Vec<PaneId> {
        let mut out = Vec::new();
        self.collect_panes(&mut out);
        out
    }

    fn collect_panes(&self, out: &mut Vec<PaneId>) {
        match self {
            Self::Leaf(id) => out.push(*id),
            Self::Split { first, second, .. } => {
                first.collect_panes(out);
                second.collect_panes(out);
            }
        }
    }

    /// Replace `Leaf(target)` with `Split { axis, ratio, first: Leaf(target), second: Leaf(new_pane) }`.
    pub fn split(&mut self, target: PaneId, new_pane: PaneId, axis: SplitAxis, ratio: f32) -> bool {
        let side = match axis {
            SplitAxis::Horizontal => Direction::Right,
            SplitAxis::Vertical => Direction::Down,
        };
        self.split_beside(target, new_pane, side, ratio)
    }

    /// Replace `Leaf(target)` with a split putting `new_pane` on `side` of `target`.
    pub fn split_beside(
        &mut self,
        target: PaneId,
        new_pane: PaneId,
        side: Direction,
        ratio: f32,
    ) -> bool {
        match self {
            Self::Leaf(id) if *id == target => {
                let (axis, first, second) = match side {
                    Direction::Left => (
                        SplitAxis::Horizontal,
                        Self::Leaf(new_pane),
                        Self::Leaf(target),
                    ),
                    Direction::Right => (
                        SplitAxis::Horizontal,
                        Self::Leaf(target),
                        Self::Leaf(new_pane),
                    ),
                    Direction::Up => (
                        SplitAxis::Vertical,
                        Self::Leaf(new_pane),
                        Self::Leaf(target),
                    ),
                    Direction::Down => (
                        SplitAxis::Vertical,
                        Self::Leaf(target),
                        Self::Leaf(new_pane),
                    ),
                };
                *self = Self::split_of(axis, ratio, first, second);
                true
            }
            Self::Leaf(_) => false,
            Self::Split { first, second, .. } => {
                first.split_beside(target, new_pane, side, ratio)
                    || second.split_beside(target, new_pane, side, ratio)
            }
        }
    }

    /// Remove `pane` from its current slot and split `target` so `pane` sits on `side` of it.
    pub fn move_beside(&mut self, pane: PaneId, target: PaneId, side: Direction) -> bool {
        if pane == target || !self.contains(pane) || !self.contains(target) {
            return false;
        }
        if !matches!(self.remove(pane), RemoveOutcome::Removed { .. }) {
            return false;
        }
        self.split_beside(target, pane, side, 0.5)
    }

    /// Remove `pane` from its current slot and wrap the surviving tree so `pane` spans `side`.
    pub fn move_to_edge(&mut self, pane: PaneId, side: Direction) -> bool {
        if !self.contains(pane) || self.pane_count() < 2 {
            return false;
        }
        if !matches!(self.remove(pane), RemoveOutcome::Removed { .. }) {
            return false;
        }
        let rest = std::mem::replace(self, Self::Leaf(pane));
        let (axis, first, second) = match side {
            Direction::Left => (SplitAxis::Horizontal, Self::Leaf(pane), rest),
            Direction::Right => (SplitAxis::Horizontal, rest, Self::Leaf(pane)),
            Direction::Up => (SplitAxis::Vertical, Self::Leaf(pane), rest),
            Direction::Down => (SplitAxis::Vertical, rest, Self::Leaf(pane)),
        };
        *self = Self::split_of(axis, 0.5, first, second);
        true
    }

    /// Swap the tree positions of two leaves `a` and `b` in place.
    pub fn swap(&mut self, a: PaneId, b: PaneId) -> bool {
        if a == b || !self.contains(a) || !self.contains(b) {
            return false;
        }
        self.swap_leaves(a, b);
        true
    }

    fn swap_leaves(&mut self, a: PaneId, b: PaneId) {
        match self {
            Self::Leaf(id) => {
                if *id == a {
                    *id = b;
                } else if *id == b {
                    *id = a;
                }
            }
            Self::Split { first, second, .. } => {
                first.swap_leaves(a, b);
                second.swap_leaves(a, b);
            }
        }
    }

    /// Remove `target` from the tree, collapsing its parent split to the surviving sibling.
    pub fn remove(&mut self, target: PaneId) -> RemoveOutcome {
        match self {
            Self::Leaf(id) => {
                if *id == target {
                    RemoveOutcome::Empty
                } else {
                    RemoveOutcome::NotFound
                }
            }
            Self::Split { first, second, .. } => {
                match first.remove(target) {
                    RemoveOutcome::Empty => {
                        let next_focus = second.first_pane();
                        let surviving = std::mem::replace(second.as_mut(), Self::Leaf(PaneId(0)));
                        *self = surviving;
                        return RemoveOutcome::Removed { next_focus };
                    }
                    r @ RemoveOutcome::Removed { .. } => return r,
                    RemoveOutcome::NotFound => {}
                }
                match second.remove(target) {
                    RemoveOutcome::Empty => {
                        let next_focus = first.last_pane();
                        let surviving = std::mem::replace(first.as_mut(), Self::Leaf(PaneId(0)));
                        *self = surviving;
                        RemoveOutcome::Removed { next_focus }
                    }
                    r @ RemoveOutcome::Removed { .. } => r,
                    RemoveOutcome::NotFound => RemoveOutcome::NotFound,
                }
            }
        }
    }

    /// Compute non-overlapping pixel areas tiling `bounds` for every leaf pane.
    pub fn compute_rects(&self, bounds: PxRect) -> Vec<(PaneId, PxRect)> {
        let mut out = Vec::new();
        self.collect_rects(bounds, &mut out);
        out
    }

    fn collect_rects(&self, bounds: PxRect, out: &mut Vec<(PaneId, PxRect)>) {
        match self {
            Self::Leaf(id) => out.push((*id, bounds)),
            Self::Split {
                axis,
                ratio,
                first,
                second,
            } => {
                let (r1, r2) = split_rect(bounds, *axis, *ratio);
                first.collect_rects(r1, out);
                second.collect_rects(r2, out);
            }
        }
    }

    /// Find the adjacent pane in `dir` sharing an edge with `from`, maximizing edge overlap.
    pub fn find_neighbor(&self, bounds: PxRect, from: PaneId, dir: Direction) -> Option<PaneId> {
        let rects = self.compute_rects(bounds);
        let (_, src) = rects.iter().find(|(id, _)| *id == from)?;
        let src = *src;

        let mut best: Option<(u32, u64, PaneId)> = None;
        for &(id, r) in &rects {
            if id == from {
                continue;
            }
            let candidate = match dir {
                Direction::Right if r.x == src.x + src.w => {
                    let ov = overlap(src.y, src.y + src.h, r.y, r.y + r.h);
                    (ov > 0).then_some((ov, dist_center(src.y, src.h, r.y, r.h)))
                }
                Direction::Left if r.x + r.w == src.x => {
                    let ov = overlap(src.y, src.y + src.h, r.y, r.y + r.h);
                    (ov > 0).then_some((ov, dist_center(src.y, src.h, r.y, r.h)))
                }
                Direction::Down if r.y == src.y + src.h => {
                    let ov = overlap(src.x, src.x + src.w, r.x, r.x + r.w);
                    (ov > 0).then_some((ov, dist_center(src.x, src.w, r.x, r.w)))
                }
                Direction::Up if r.y + r.h == src.y => {
                    let ov = overlap(src.x, src.x + src.w, r.x, r.x + r.w);
                    (ov > 0).then_some((ov, dist_center(src.x, src.w, r.x, r.w)))
                }
                _ => None,
            };

            if let Some((ov, dist)) = candidate {
                let better = match best {
                    None => true,
                    Some((best_ov, best_dist, _)) => {
                        ov > best_ov || (ov == best_ov && dist < best_dist)
                    }
                };
                if better {
                    best = Some((ov, dist, id));
                }
            }
        }
        best.map(|(_, _, id)| id)
    }

    /// Resize `target` along `dir` by `delta` fraction (adjusting the nearest ancestor split
    /// on the matching axis).
    pub fn resize_pane(&mut self, target: PaneId, dir: Direction, delta: f32) -> bool {
        if !delta.is_finite() {
            return false;
        }
        let wanted_axis = match dir {
            Direction::Left | Direction::Right => SplitAxis::Horizontal,
            Direction::Up | Direction::Down => SplitAxis::Vertical,
        };
        let signed = match dir {
            Direction::Right | Direction::Down => delta.abs(),
            Direction::Left | Direction::Up => -delta.abs(),
        };
        self.resize_nearest(target, wanted_axis, signed)
    }

    /// Rebalance every split so panes sharing a row/column get equal space.
    ///
    /// Each split's ratio is weighted by how many cells its children occupy along the split's
    /// axis: a chain of same-axis splits (`a | b | c`) becomes thirds rather than `1/2, 1/4, 1/4`,
    /// while a nested cross-axis subtree counts as a single cell. Returns `true` if any ratio
    /// changed.
    pub fn equalize(&mut self) -> bool {
        match self {
            Self::Leaf(_) => false,
            Self::Split {
                axis,
                ratio,
                first,
                second,
            } => {
                let a = first.span(*axis) as f32;
                let b = second.span(*axis) as f32;
                let next = (a / (a + b)).clamp(MIN_RATIO, MAX_RATIO);
                let changed = !ratio.is_finite() || (*ratio - next).abs() > f32::EPSILON;
                *ratio = next;
                let first_changed = first.equalize();
                let second_changed = second.equalize();
                changed || first_changed || second_changed
            }
        }
    }

    /// Number of equal cells this subtree occupies along `axis` (see [`Self::equalize`]).
    fn span(&self, axis: SplitAxis) -> u16 {
        match self {
            Self::Split {
                axis: node_axis,
                first,
                second,
                ..
            } if *node_axis == axis => first.span(axis) + second.span(axis),
            _ => 1,
        }
    }

    fn resize_nearest(&mut self, target: PaneId, axis: SplitAxis, signed_delta: f32) -> bool {
        match self {
            Self::Leaf(_) => false,
            Self::Split {
                axis: node_axis,
                ratio,
                first,
                second,
            } => {
                let in_first = first.contains(target);
                let in_second = !in_first && second.contains(target);
                if !in_first && !in_second {
                    return false;
                }
                // Try deeper matching split first (innermost ancestor owns the pane's boundary).
                let adjusted_child = if in_first {
                    first.resize_nearest(target, axis, signed_delta)
                } else {
                    second.resize_nearest(target, axis, signed_delta)
                };
                if adjusted_child {
                    return true;
                }
                if *node_axis == axis {
                    let base = if ratio.is_finite() { *ratio } else { 0.5 };
                    let next = (base + signed_delta).clamp(MIN_RATIO, MAX_RATIO);
                    *ratio = next;
                    return true;
                }
                false
            }
        }
    }
}

/// Compute a centered floating popup area as a percentage of `bounds`.
pub fn centered_popup_rect(bounds: PxRect, width_pct: u8, height_pct: u8) -> PxRect {
    let scale = |extent: u32, pct: u8| {
        ((u64::from(extent) * u64::from(pct.clamp(20, 98)) + 50) / 100)
            .clamp(1, u64::from(extent.max(1))) as u32
    };
    let w = scale(bounds.w, width_pct);
    let h = scale(bounds.h, height_pct);
    PxRect {
        x: bounds.x + bounds.w.saturating_sub(w) / 2,
        y: bounds.y + bounds.h.saturating_sub(h) / 2,
        w,
        h,
    }
}

fn split_rect(bounds: PxRect, axis: SplitAxis, ratio: f32) -> (PxRect, PxRect) {
    match axis {
        SplitAxis::Horizontal => {
            if bounds.w <= 1 {
                return (bounds, bounds);
            }
            let first_w = ((bounds.w as f32 * ratio).round() as u32).clamp(1, bounds.w - 1);
            (
                PxRect {
                    w: first_w,
                    ..bounds
                },
                PxRect {
                    x: bounds.x + first_w,
                    w: bounds.w - first_w,
                    ..bounds
                },
            )
        }
        SplitAxis::Vertical => {
            if bounds.h <= 1 {
                return (bounds, bounds);
            }
            let first_h = ((bounds.h as f32 * ratio).round() as u32).clamp(1, bounds.h - 1);
            (
                PxRect {
                    h: first_h,
                    ..bounds
                },
                PxRect {
                    y: bounds.y + first_h,
                    h: bounds.h - first_h,
                    ..bounds
                },
            )
        }
    }
}

fn overlap(a0: u32, a1: u32, b0: u32, b1: u32) -> u32 {
    let start = a0.max(b0);
    let end = a1.min(b1);
    end.saturating_sub(start)
}

fn dist_center(a0: u32, alen: u32, b0: u32, blen: u32) -> u64 {
    let ca = u64::from(a0) * 2 + u64::from(alen);
    let cb = u64::from(b0) * 2 + u64::from(blen);
    ca.abs_diff(cb)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px(x: u32, y: u32, w: u32, h: u32) -> PxRect {
        PxRect { x, y, w, h }
    }

    #[test]
    fn workmux_three_pane_layout_geometry_and_navigation() {
        // Matches user's workmux layout:
        //   Pane 1 (nvim) left 50%
        //   Pane 2 (agent) top-right 50%
        //   Pane 3 (shell) bottom-right 50%
        let mut tree = SplitNode::leaf(PaneId(1));
        assert!(tree.split(PaneId(1), PaneId(2), SplitAxis::Horizontal, 0.5));
        assert!(tree.split(PaneId(2), PaneId(3), SplitAxis::Vertical, 0.5));

        let bounds = px(0, 0, 1200, 800);
        assert_eq!(
            tree.compute_rects(bounds),
            vec![
                (PaneId(1), px(0, 0, 600, 800)),
                (PaneId(2), px(600, 0, 600, 400)),
                (PaneId(3), px(600, 400, 600, 400)),
            ]
        );

        // Directional navigation
        assert_eq!(
            tree.find_neighbor(bounds, PaneId(1), Direction::Right),
            Some(PaneId(2))
        );
        assert_eq!(tree.find_neighbor(bounds, PaneId(1), Direction::Left), None);
        assert_eq!(
            tree.find_neighbor(bounds, PaneId(2), Direction::Down),
            Some(PaneId(3))
        );
        assert_eq!(
            tree.find_neighbor(bounds, PaneId(3), Direction::Up),
            Some(PaneId(2))
        );
        assert_eq!(
            tree.find_neighbor(bounds, PaneId(3), Direction::Left),
            Some(PaneId(1))
        );

        // Resize left/right split wider
        assert!(tree.resize_pane(PaneId(1), Direction::Right, 0.1));
        let resized = tree.compute_rects(bounds);
        assert_eq!(resized[0].1.w, 720);
        assert_eq!(resized[1].1.w, 480);

        // Remove Pane 2 → Pane 3 takes the whole right half and becomes focus target
        assert_eq!(
            tree.remove(PaneId(2)),
            RemoveOutcome::Removed {
                next_focus: PaneId(3)
            }
        );
        let after = tree.compute_rects(bounds);
        assert_eq!(after.len(), 2);
        assert_eq!(after[1].0, PaneId(3));
        assert_eq!(after[1].1.h, 800);
    }

    #[test]
    fn split_areas_tile_bounds_exactly_with_odd_sizes() {
        let mut tree = SplitNode::leaf(PaneId(1));
        assert!(tree.split(PaneId(1), PaneId(2), SplitAxis::Horizontal, 0.5));
        assert!(tree.split(PaneId(2), PaneId(3), SplitAxis::Vertical, 0.3));
        let rects = tree.compute_rects(px(10, 20, 1001, 777));
        assert_eq!(
            rects,
            vec![
                (PaneId(1), px(10, 20, 501, 777)),
                (PaneId(2), px(511, 20, 500, 233)),
                (PaneId(3), px(511, 253, 500, 544)),
            ]
        );
    }

    #[test]
    fn equalize_gives_same_axis_chains_equal_cells() {
        // `1 | 2 | 3` built by repeatedly splitting the right pane, with `3` further split
        // top/bottom into `3` and `4`, then skewed by resizing.
        let mut tree = SplitNode::leaf(PaneId(1));
        assert!(tree.split(PaneId(1), PaneId(2), SplitAxis::Horizontal, 0.5));
        assert!(tree.split(PaneId(2), PaneId(3), SplitAxis::Horizontal, 0.5));
        assert!(tree.split(PaneId(3), PaneId(4), SplitAxis::Vertical, 0.5));
        assert!(tree.resize_pane(PaneId(1), Direction::Right, 0.3));
        assert!(tree.resize_pane(PaneId(3), Direction::Down, 0.3));

        assert!(tree.equalize());
        let rects = tree.compute_rects(px(0, 0, 900, 400));
        let widths: Vec<u32> = rects.iter().map(|(_, r)| r.w).collect();
        let heights: Vec<u32> = rects.iter().map(|(_, r)| r.h).collect();
        // Three equal columns; the cross-axis subtree counts as one column.
        assert_eq!(widths, vec![300, 300, 300, 300]);
        assert_eq!(heights, vec![400, 400, 200, 200]);

        // Already balanced: nothing changes.
        assert!(!tree.equalize());
        assert!(!SplitNode::leaf(PaneId(9)).equalize());
    }

    #[test]
    fn centered_popup_is_clamped_and_centered() {
        assert_eq!(
            centered_popup_rect(px(0, 0, 1000, 800), 80, 70),
            px(100, 120, 800, 560)
        );
        // Percentages are clamped to 20..=98.
        assert_eq!(
            centered_popup_rect(px(0, 0, 1000, 800), 100, 5),
            px(10, 320, 980, 160)
        );
    }

    #[test]
    fn move_beside_reorients_and_regroups_splits() {
        let bounds = px(0, 0, 1200, 800);

        // 2-pane horizontal `1 | 2` -> dock 2 above 1 -> `2 / 1`.
        let mut two = SplitNode::leaf(PaneId(1));
        assert!(two.split(PaneId(1), PaneId(2), SplitAxis::Horizontal, 0.5));
        assert!(two.move_beside(PaneId(2), PaneId(1), Direction::Up));
        assert_eq!(
            two.compute_rects(bounds),
            vec![
                (PaneId(2), px(0, 0, 1200, 400)),
                (PaneId(1), px(0, 400, 1200, 400)),
            ]
        );

        // 3 columns `1 | 2 | 3` -> dock 3 below 2 -> `1 | (2 / 3)`.
        let mut three = SplitNode::leaf(PaneId(1));
        assert!(three.split(PaneId(1), PaneId(2), SplitAxis::Horizontal, 0.5));
        assert!(three.split(PaneId(2), PaneId(3), SplitAxis::Horizontal, 0.5));
        assert!(three.move_beside(PaneId(3), PaneId(2), Direction::Down));
        assert_eq!(
            three.compute_rects(bounds),
            vec![
                (PaneId(1), px(0, 0, 600, 800)),
                (PaneId(2), px(600, 0, 600, 400)),
                (PaneId(3), px(600, 400, 600, 400)),
            ]
        );

        // Invalid moves leave the tree untouched.
        assert!(!three.move_beside(PaneId(1), PaneId(1), Direction::Left));
        assert!(!three.move_beside(PaneId(1), PaneId(99), Direction::Left));
        assert!(!three.move_beside(PaneId(99), PaneId(1), Direction::Left));
    }

    #[test]
    fn move_to_edge_wraps_remaining_tree_full_span() {
        let bounds = px(0, 0, 1200, 800);
        // 2x2 grid `(1 | 2) / (3 | 4)` -> dock 4 to Left edge -> `4 | ((1 | 2) / 3)`.
        let mut tree = SplitNode::leaf(PaneId(1));
        assert!(tree.split(PaneId(1), PaneId(3), SplitAxis::Vertical, 0.5));
        assert!(tree.split(PaneId(1), PaneId(2), SplitAxis::Horizontal, 0.5));
        assert!(tree.split(PaneId(3), PaneId(4), SplitAxis::Horizontal, 0.5));

        assert!(tree.move_to_edge(PaneId(4), Direction::Left));
        assert_eq!(
            tree.compute_rects(bounds),
            vec![
                (PaneId(4), px(0, 0, 600, 800)),
                (PaneId(1), px(600, 0, 300, 400)),
                (PaneId(2), px(900, 0, 300, 400)),
                (PaneId(3), px(600, 400, 600, 400)),
            ]
        );

        // Single-pane tree or missing pane cannot move to an edge.
        assert!(!SplitNode::leaf(PaneId(1)).move_to_edge(PaneId(1), Direction::Down));
        assert!(!tree.move_to_edge(PaneId(99), Direction::Down));
    }
}
