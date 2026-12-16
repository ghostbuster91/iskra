//! "Swap with…" pane picker (`Ctrl+b S`): labels every tiled pane of the active tab so a single
//! key press (or click) picks the pane to swap the focused one with.
//!
//! Pure state over a `LayoutSnapshot`; the GUI renders the labels and sends
//! `ClientMsg::SwapPanes` for the pick. The server owns the tree, so the picker never mutates
//! layout itself.

use iskra_proto::{LayoutSnapshot, PaneId, TabId};

/// Home row first, then the rows above and below (same feel as flash labels).
const LABELS: &str = "asdfghjklqwertyuiopzxcvbnm";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanePick {
    pub tab: TabId,
    /// The pane being moved (stays focused after the swap).
    pub source: PaneId,
    /// Swap candidates with their labels, in reading order (top-to-bottom, left-to-right).
    pub targets: Vec<(PaneId, char)>,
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
        })
    }

    /// Re-derive labels after a `LayoutUpdate`; `None` means the pick no longer applies
    /// (tab switched, floating popup opened, source closed, zoomed, or only one pane left)
    /// and should be cancelled.
    pub fn refreshed(&self, layout: &LayoutSnapshot) -> Option<Self> {
        if layout.active_tab != self.tab || layout.panes.iter().any(|p| p.floating) {
            return None;
        }
        Self::new(layout, self.source).ok()
    }

    pub fn label_for(&self, pane: PaneId) -> Option<char> {
        self.targets
            .iter()
            .find(|(p, _)| *p == pane)
            .map(|(_, l)| *l)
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

    /// Whether `pane` is a valid click target.
    pub fn is_target(&self, pane: PaneId) -> bool {
        self.label_for(pane).is_some()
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
        assert!(!pick.is_target(PaneId(9)));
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
        let mut other_tab = layout(two, false);
        other_tab.active_tab = TabId(2);
        assert_eq!(pick.refreshed(&other_tab), None);
        let gone = layout(vec![placement(2, 0, 0, false)], false);
        assert_eq!(pick.refreshed(&gone), None);
    }
}
