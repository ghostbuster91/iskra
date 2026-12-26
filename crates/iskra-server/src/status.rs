//! Per-pane hierarchical Program Status Protocol (`OSC 7501`) record store.
//!
//! Tracks root (`""`) and `/`-delimited child records (`"build/test"`), implements whole-record
//! replacement, recursive `clear`, ancestor `app` inheritance, and priority-based aggregation.

use std::collections::BTreeMap;

use iskra_proto::{WireAgentState, WireAgentStatus, WireBlockedKind};

/// Maximum concurrent `OSC 7501` status records stored per pane. Prevents untrusted terminal
/// output with unique `id=` keys from growing per-pane memory and scan times without bound.
pub const MAX_RECORDS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
struct StoredRecord {
    state: WireAgentState,
    kind: Option<WireBlockedKind>,
    progress: Option<u8>,
    app: Option<String>,
    title: Option<String>,
    message: String,
    updated_at_ms: u64,
    /// When the record entered `state`; kept across re-reports of the same state, except
    /// `waiting`: each of its reports is a prompt of its own.
    state_since_ms: u64,
}

#[derive(Debug, Default, Clone)]
pub struct ProgramStatusStore {
    /// Key `""` is the root record; non-empty keys are `/`-separated hierarchical IDs.
    records: BTreeMap<String, StoredRecord>,
    /// When the latest report (any record, including a clear) arrived.
    last_report_ms: u64,
    /// Set by [`Self::mark_stalled`] while the pane is `working`; any report clears it.
    quiet_since_ms: Option<u64>,
}

impl ProgramStatusStore {
    /// Apply a status report or a clear command (`state == None`).
    ///
    /// - Whole-record replacement: any omitted field is dropped for the addressed record,
    ///   except `state_since_ms`, which survives while the state stays the same. A `waiting`
    ///   report always gets a new one: two prompts can look alike, and an answer to the first
    ///   must not reach the second.
    /// - `clear` on root (`id == None`) clears every record in the pane.
    /// - `clear` on `id == Some(prefix)` clears `prefix` and all descendants `prefix/...`.
    #[allow(clippy::too_many_arguments)]
    pub fn apply(
        &mut self,
        id: Option<String>,
        state: Option<WireAgentState>,
        kind: Option<WireBlockedKind>,
        progress: Option<u8>,
        app: Option<String>,
        title: Option<String>,
        message: String,
        updated_at_ms: u64,
    ) {
        let key = id.unwrap_or_default();
        // Two reports in one millisecond are still one after the other: `wait` asks for what is
        // newer than the report it has seen.
        let updated_at_ms = updated_at_ms.max(self.last_report_ms.saturating_add(1));
        self.last_report_ms = updated_at_ms;
        self.quiet_since_ms = None;
        let Some(state) = state else {
            if key.is_empty() {
                self.records.clear();
            } else {
                let child_prefix = format!("{key}/");
                self.records
                    .retain(|k, _| k != &key && !k.starts_with(&child_prefix));
            }
            return;
        };

        let kind = if state == WireAgentState::Waiting {
            kind
        } else {
            None
        };
        let progress = if matches!(state, WireAgentState::Working | WireAgentState::Waiting) {
            progress.map(|p| p.min(100))
        } else {
            None
        };

        if !self.records.contains_key(&key) && self.records.len() >= MAX_RECORDS {
            // Evict the oldest non-root record so child-id spam cannot displace the root `app`.
            let victim = self
                .records
                .iter()
                .filter(|(k, _)| !k.is_empty())
                .min_by_key(|(_, rec)| rec.updated_at_ms)
                .map(|(k, _)| k.clone())
                .or_else(|| {
                    self.records
                        .iter()
                        .min_by_key(|(_, rec)| rec.updated_at_ms)
                        .map(|(k, _)| k.clone())
                });
            if let Some(victim) = victim {
                self.records.remove(&victim);
            }
        }
        let state_since_ms = match self.records.get(&key) {
            Some(prev) if state == WireAgentState::Waiting => {
                updated_at_ms.max(prev.state_since_ms.saturating_add(1))
            }
            Some(prev) if prev.state == state => prev.state_since_ms,
            _ => updated_at_ms,
        };
        self.records.insert(
            key,
            StoredRecord {
                state,
                kind,
                progress,
                app,
                title,
                message,
                updated_at_ms,
                state_since_ms,
            },
        );
    }

    fn resolve_app(&self, key: &str) -> Option<String> {
        if let Some(app) = self.records.get(key).and_then(|r| r.app.as_ref()) {
            return Some(app.clone());
        }
        let mut cur = key;
        while let Some((parent, _)) = cur.rsplit_once('/') {
            if let Some(app) = self.records.get(parent).and_then(|r| r.app.as_ref()) {
                return Some(app.clone());
            }
            cur = parent;
        }
        if !key.is_empty() {
            return self.records.get("").and_then(|r| r.app.as_ref()).cloned();
        }
        None
    }

    /// The command that reported here has ended: it neither works nor asks any more, and is not
    /// there to be talked to. What it finished with stays. Returns whether anything changed.
    pub fn command_ended(&mut self) -> bool {
        let before = self.records.len();
        self.records
            .retain(|_, r| !matches!(r.state, WireAgentState::Working | WireAgentState::Waiting));
        let mut changed = self.records.len() != before;
        for record in self.records.values_mut() {
            changed |= record.app.take().is_some();
        }
        if changed {
            self.quiet_since_ms = None;
        }
        changed
    }

    /// Forget every record. Returns whether there was one.
    pub fn clear(&mut self) -> bool {
        let had = !self.records.is_empty();
        self.records.clear();
        self.quiet_since_ms = None;
        had
    }

    /// Whether [`Self::mark_stalled`] fired since the latest report.
    pub fn is_stalled(&self) -> bool {
        self.quiet_since_ms.is_some()
    }

    /// Declare the pane stalled (shown on the effective status while it is `working`). The stall
    /// counts from the latest report, the moment the pane went quiet.
    pub fn mark_stalled(&mut self) {
        self.quiet_since_ms = Some(self.last_report_ms);
    }

    /// Undo [`Self::mark_stalled`] without a report (the stall threshold changed).
    pub fn clear_stall(&mut self) {
        self.quiet_since_ms = None;
    }

    /// The aggregated pane state, without materializing the record.
    pub fn effective_state(&self) -> Option<WireAgentState> {
        self.effective_record().map(|(_, rec)| rec.state)
    }

    fn materialize(&self, key: &str, rec: &StoredRecord) -> WireAgentStatus {
        WireAgentStatus {
            state: rec.state,
            kind: rec.kind,
            progress: rec.progress,
            app: self.resolve_app(key),
            title: rec.title.clone(),
            message: rec.message.clone(),
            id: (!key.is_empty()).then(|| key.to_string()),
            updated_at_ms: rec.updated_at_ms,
            state_since_ms: rec.state_since_ms,
            quiet_since_ms: None,
        }
    }

    /// Whether any record names an `app`, i.e. the pane runs a reported agent.
    pub fn has_app(&self) -> bool {
        self.records.values().any(|r| r.app.is_some())
    }

    /// Return the materialized record for `id` (`None` for the root record), if present.
    pub fn status_for(&self, id: Option<&str>) -> Option<WireAgentStatus> {
        let key = id.unwrap_or("");
        self.records.get(key).map(|rec| self.materialize(key, rec))
    }

    /// Return all active records in deterministic key order with inherited `app` resolved.
    pub fn all_statuses(&self) -> Vec<WireAgentStatus> {
        self.records
            .iter()
            .map(|(k, rec)| self.materialize(k, rec))
            .collect()
    }

    /// Aggregate all active records into the single highest-priority pane status.
    ///
    /// Priority order: `Waiting (blocked) > Error > Working > Done > Idle`,
    /// breaking ties by latest `updated_at_ms`.
    pub fn effective_status(&self) -> Option<WireAgentStatus> {
        let (key, rec) = self.effective_record()?;
        let mut status = self.materialize(key, rec);
        if status.state == WireAgentState::Idle
            && status.message.is_empty()
            && status.title.is_none()
            && status.app.is_none()
            && status.id.is_none()
        {
            return None;
        }
        if status.state == WireAgentState::Working {
            status.quiet_since_ms = self.quiet_since_ms;
        }
        Some(status)
    }

    fn effective_record(&self) -> Option<(&str, &StoredRecord)> {
        let mut best: Option<(&str, &StoredRecord)> = None;
        for (k, rec) in &self.records {
            let replace = match best {
                None => true,
                Some((_, cur)) => {
                    rec.state.priority() > cur.state.priority()
                        || (rec.state.priority() == cur.state.priority()
                            && rec.updated_at_ms >= cur.updated_at_ms)
                }
            };
            if replace {
                best = Some((k.as_str(), rec));
            }
        }
        best
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inherits_app_from_nearest_ancestor_and_aggregates_by_priority() {
        let mut store = ProgramStatusStore::default();
        store.apply(
            None,
            Some(WireAgentState::Idle),
            None,
            None,
            Some("claude-code".to_string()),
            None,
            String::new(),
            10,
        );
        store.apply(
            Some("build".to_string()),
            Some(WireAgentState::Working),
            None,
            Some(50),
            None,
            Some("Build".to_string()),
            "compiling".to_string(),
            20,
        );
        store.apply(
            Some("build/tool".to_string()),
            Some(WireAgentState::Waiting),
            Some(WireBlockedKind::Permission),
            None,
            None,
            None,
            "approve bash".to_string(),
            30,
        );

        let eff = store.effective_status().expect("effective status");
        assert_eq!(eff.state, WireAgentState::Waiting);
        assert_eq!(eff.kind, Some(WireBlockedKind::Permission));
        assert_eq!(eff.app.as_deref(), Some("claude-code"));
        assert_eq!(eff.id.as_deref(), Some("build/tool"));
        assert_eq!(eff.message, "approve bash");

        // Clearing `build` removes both `build` and `build/tool`, leaving root `claude-code`.
        store.apply(
            Some("build".to_string()),
            None,
            None,
            None,
            None,
            None,
            String::new(),
            40,
        );
        assert_eq!(store.all_statuses().len(), 1);
        let eff2 = store.effective_status().expect("root idle with app");
        assert_eq!(eff2.state, WireAgentState::Idle);
        assert_eq!(eff2.app.as_deref(), Some("claude-code"));

        // Clearing root removes everything.
        store.apply(None, None, None, None, None, None, String::new(), 50);
        assert!(store.all_statuses().is_empty());
        assert_eq!(store.effective_status(), None);
    }

    #[test]
    fn whole_record_replacement_clears_omitted_fields() {
        let mut store = ProgramStatusStore::default();
        store.apply(
            Some("job".to_string()),
            Some(WireAgentState::Waiting),
            Some(WireBlockedKind::Auth),
            Some(75),
            Some("terraform".to_string()),
            Some("Login".to_string()),
            "SSO required".to_string(),
            100,
        );
        store.apply(
            Some("job".to_string()),
            Some(WireAgentState::Done),
            None,
            None,
            None,
            None,
            String::new(),
            200,
        );
        let eff = store.effective_status().expect("done record");
        assert_eq!(eff.state, WireAgentState::Done);
        assert_eq!(eff.kind, None);
        assert_eq!(eff.progress, None);
        assert_eq!(eff.app, None);
        assert_eq!(eff.title, None);
        assert_eq!(eff.message, "");
    }

    #[test]
    fn state_since_survives_same_state_reports_and_resets_on_change() {
        let mut store = ProgramStatusStore::default();
        let report = |store: &mut ProgramStatusStore, state, msg: &str, at| {
            store.apply(
                None,
                Some(state),
                None,
                None,
                None,
                None,
                msg.to_string(),
                at,
            );
        };
        report(&mut store, WireAgentState::Working, "reading", 100);
        report(&mut store, WireAgentState::Working, "editing", 200);
        let eff = store.effective_status().expect("working");
        assert_eq!((eff.updated_at_ms, eff.state_since_ms), (200, 100));

        report(&mut store, WireAgentState::Waiting, "approve", 300);
        let eff = store.effective_status().expect("waiting");
        assert_eq!(eff.state_since_ms, 300);

        // Clearing and re-reporting starts a fresh interval.
        store.apply(None, None, None, None, None, None, String::new(), 400);
        report(&mut store, WireAgentState::Waiting, "approve", 500);
        assert_eq!(
            store.effective_status().expect("waiting").state_since_ms,
            500
        );
    }

    #[test]
    fn the_end_of_a_command_leaves_only_what_it_finished_with() {
        let mut store = ProgramStatusStore::default();
        let mut report = |id: &str, state| {
            store.apply(
                Some(id.to_string()),
                Some(state),
                None,
                None,
                Some("claude-code".to_string()),
                None,
                String::new(),
                1,
            );
        };
        report("a", WireAgentState::Working);
        report("b", WireAgentState::Waiting);
        report("c", WireAgentState::Done);
        assert!(store.command_ended());
        assert_eq!(store.effective_state(), Some(WireAgentState::Done));
        assert_eq!(store.all_statuses().len(), 1);
        assert!(!store.has_app(), "nobody is there to be talked to");
        assert!(!store.command_ended());
        assert!(store.clear() && !store.clear());
    }

    #[test]
    fn every_waiting_report_is_a_prompt_of_its_own() {
        let mut store = ProgramStatusStore::default();
        let mut ask = |at| {
            store.apply(
                None,
                Some(WireAgentState::Waiting),
                Some(WireBlockedKind::Permission),
                None,
                Some("claude-code".to_string()),
                None,
                "needs approval".to_string(),
                at,
            );
            store.effective_status().expect("waiting").state_since_ms
        };
        let (first, second, same_ms) = (ask(100), ask(200), ask(200));
        assert!(first < second && second < same_ms);
    }

    #[test]
    fn caps_record_count_and_preserves_root_app() {
        let mut store = ProgramStatusStore::default();
        store.apply(
            None,
            Some(WireAgentState::Working),
            None,
            None,
            Some("claude-code".to_string()),
            None,
            String::new(),
            1,
        );
        for i in 0..(MAX_RECORDS * 2) {
            store.apply(
                Some(format!("child/{i}")),
                Some(WireAgentState::Working),
                None,
                None,
                None,
                None,
                String::new(),
                10 + i as u64,
            );
        }
        assert_eq!(store.all_statuses().len(), MAX_RECORDS);
        assert!(store.has_app());
        assert_eq!(
            store.status_for(None).and_then(|s| s.app).as_deref(),
            Some("claude-code")
        );
    }
}
