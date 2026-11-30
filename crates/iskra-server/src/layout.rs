//! Pure binary split-tree layout engine and floating viewport geometry.
//!
//! No I/O, no PTYs, no global state—every layout invariant is unit-testable directly.

use iskra_proto::{Direction, PaneId, Rect, SplitAxis};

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
        match self {
            Self::Leaf(id) if *id == target => {
                let ratio = ratio.clamp(MIN_RATIO, MAX_RATIO);
                *self = Self::Split {
                    axis,
                    ratio,
                    first: Box::new(Self::Leaf(target)),
                    second: Box::new(Self::Leaf(new_pane)),
                };
                true
            }
            Self::Leaf(_) => false,
            Self::Split { first, second, .. } => {
                first.split(target, new_pane, axis, ratio)
                    || second.split(target, new_pane, axis, ratio)
            }
        }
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

    /// Compute non-overlapping cell rectangles covering `bounds` for every leaf pane.
    pub fn compute_rects(&self, bounds: Rect) -> Vec<(PaneId, Rect)> {
        let mut out = Vec::new();
        self.collect_rects(bounds, &mut out);
        out
    }

    fn collect_rects(&self, bounds: Rect, out: &mut Vec<(PaneId, Rect)>) {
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
    pub fn find_neighbor(&self, bounds: Rect, from: PaneId, dir: Direction) -> Option<PaneId> {
        let rects = self.compute_rects(bounds);
        let (_, src) = rects.iter().find(|(id, _)| *id == from)?;
        let src = *src;

        let mut best: Option<(u32, u32, PaneId)> = None;
        for &(id, r) in &rects {
            if id == from {
                continue;
            }
            let candidate = match dir {
                Direction::Right if r.x == src.x + src.cols => {
                    let ov = overlap(src.y, src.y + src.rows, r.y, r.y + r.rows);
                    (ov > 0).then_some((ov, dist_center(src.y, src.rows, r.y, r.rows)))
                }
                Direction::Left if r.x + r.cols == src.x => {
                    let ov = overlap(src.y, src.y + src.rows, r.y, r.y + r.rows);
                    (ov > 0).then_some((ov, dist_center(src.y, src.rows, r.y, r.rows)))
                }
                Direction::Down if r.y == src.y + src.rows => {
                    let ov = overlap(src.x, src.x + src.cols, r.x, r.x + r.cols);
                    (ov > 0).then_some((ov, dist_center(src.x, src.cols, r.x, r.cols)))
                }
                Direction::Up if r.y + r.rows == src.y => {
                    let ov = overlap(src.x, src.x + src.cols, r.x, r.x + r.cols);
                    (ov > 0).then_some((ov, dist_center(src.x, src.cols, r.x, r.cols)))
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
                let changed = (*ratio - next).abs() > f32::EPSILON;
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
                    let next = (*ratio + signed_delta).clamp(MIN_RATIO, MAX_RATIO);
                    *ratio = next;
                    return true;
                }
                false
            }
        }
    }
}

/// Compute a centered floating popup rectangle as a percentage of `bounds`.
pub fn centered_popup_rect(bounds: Rect, width_pct: u8, height_pct: u8) -> Rect {
    let wp = (width_pct.clamp(20, 98) as f32) / 100.0;
    let hp = (height_pct.clamp(20, 98) as f32) / 100.0;
    let cols = ((bounds.cols as f32 * wp).round() as u16)
        .max(1)
        .min(bounds.cols.max(1));
    let rows = ((bounds.rows as f32 * hp).round() as u16)
        .max(1)
        .min(bounds.rows.max(1));
    let x = bounds.x + bounds.cols.saturating_sub(cols) / 2;
    let y = bounds.y + bounds.rows.saturating_sub(rows) / 2;
    Rect { x, y, cols, rows }
}

fn split_rect(bounds: Rect, axis: SplitAxis, ratio: f32) -> (Rect, Rect) {
    match axis {
        SplitAxis::Horizontal => {
            if bounds.cols <= 1 {
                return (bounds, bounds);
            }
            let first_cols =
                ((bounds.cols as f32 * ratio).round() as u16).clamp(1, bounds.cols - 1);
            let second_cols = bounds.cols - first_cols;
            (
                Rect {
                    x: bounds.x,
                    y: bounds.y,
                    cols: first_cols,
                    rows: bounds.rows,
                },
                Rect {
                    x: bounds.x + first_cols,
                    y: bounds.y,
                    cols: second_cols,
                    rows: bounds.rows,
                },
            )
        }
        SplitAxis::Vertical => {
            if bounds.rows <= 1 {
                return (bounds, bounds);
            }
            let first_rows =
                ((bounds.rows as f32 * ratio).round() as u16).clamp(1, bounds.rows - 1);
            let second_rows = bounds.rows - first_rows;
            (
                Rect {
                    x: bounds.x,
                    y: bounds.y,
                    cols: bounds.cols,
                    rows: first_rows,
                },
                Rect {
                    x: bounds.x,
                    y: bounds.y + first_rows,
                    cols: bounds.cols,
                    rows: second_rows,
                },
            )
        }
    }
}

fn overlap(a0: u16, a1: u16, b0: u16, b1: u16) -> u32 {
    let start = a0.max(b0);
    let end = a1.min(b1);
    end.saturating_sub(start) as u32
}

fn dist_center(a0: u16, alen: u16, b0: u16, blen: u16) -> u32 {
    let ca = a0 as i32 * 2 + alen as i32;
    let cb = b0 as i32 * 2 + blen as i32;
    ca.abs_diff(cb)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workmux_three_pane_layout_geometry_and_navigation() {
        // Matches user's workmux layout:
        //   Pane 1 (nvim) left 50%
        //   Pane 2 (agent) top-right 50%
        //   Pane 3 (shell) bottom-right 50%
        let mut tree = SplitNode::leaf(PaneId(1));
        assert!(tree.split(PaneId(1), PaneId(2), SplitAxis::Horizontal, 0.5));
        assert!(tree.split(PaneId(2), PaneId(3), SplitAxis::Vertical, 0.5));

        let bounds = Rect {
            x: 0,
            y: 0,
            cols: 120,
            rows: 40,
        };
        let rects = tree.compute_rects(bounds);
        assert_eq!(
            rects,
            vec![
                (
                    PaneId(1),
                    Rect {
                        x: 0,
                        y: 0,
                        cols: 60,
                        rows: 40
                    }
                ),
                (
                    PaneId(2),
                    Rect {
                        x: 60,
                        y: 0,
                        cols: 60,
                        rows: 20
                    }
                ),
                (
                    PaneId(3),
                    Rect {
                        x: 60,
                        y: 20,
                        cols: 60,
                        rows: 20
                    }
                ),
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
        assert_eq!(resized[0].1.cols, 72);
        assert_eq!(resized[1].1.cols, 48);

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
        assert_eq!(after[1].1.rows, 40);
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

        let bounds = Rect {
            x: 0,
            y: 0,
            cols: 90,
            rows: 40,
        };
        assert!(tree.equalize());
        let rects = tree.compute_rects(bounds);
        let cols: Vec<u16> = rects.iter().map(|(_, r)| r.cols).collect();
        let rows: Vec<u16> = rects.iter().map(|(_, r)| r.rows).collect();
        // Three equal columns; the cross-axis subtree counts as one column.
        assert_eq!(cols, vec![30, 30, 30, 30]);
        assert_eq!(rows, vec![40, 40, 20, 20]);

        // Already balanced: nothing changes.
        assert!(!tree.equalize());
        assert!(!SplitNode::leaf(PaneId(9)).equalize());
    }

    #[test]
    fn centered_popup_is_clamped_and_centered() {
        let bounds = Rect {
            x: 0,
            y: 0,
            cols: 100,
            rows: 40,
        };
        let popup = centered_popup_rect(bounds, 80, 70);
        assert_eq!(
            popup,
            Rect {
                x: 10,
                y: 6,
                cols: 80,
                rows: 28
            }
        );
    }
}
