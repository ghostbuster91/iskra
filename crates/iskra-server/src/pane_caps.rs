//! Server-side structured pane state and named RPC method registry (`iskra pane`).
//!
//! `iskra-server` runs zero plugin code: it only stores bounded, validated RFC 8259 JSON state
//! per pane and proxies request/reply RPC calls between callers and external provider clients
//! connected over IPC.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

use iskra_proto::pane_caps::{
    MAX_CLIENT_METHODS, MAX_METHOD_DESC_BYTES, MAX_METHOD_SCHEMA_BYTES, MAX_PANE_METHODS,
    MAX_PANE_STATE_KEYS, MAX_PANE_STATE_TOTAL_BYTES, MAX_PANE_STATE_VALUE_BYTES,
    MAX_RPC_ERROR_CODE_BYTES, MAX_RPC_ERROR_MESSAGE_BYTES, MAX_RPC_PAYLOAD_BYTES,
    validate_cap_name, validate_trimmed,
};
use iskra_proto::{
    PaneId, PaneRpcId, RequestId, WirePaneCaps, WirePaneMethod, WirePaneRpcResult,
    WirePaneStateEntry, truncate_for_error,
};

/// Maximum concurrent in-flight proxied RPC calls across the daemon.
pub const MAX_PENDING_RPCS: usize = 256;
/// Maximum concurrent in-flight proxied RPC calls queued for one provider connection.
pub const MAX_PENDING_RPCS_PER_PROVIDER: usize = 64;

#[derive(Debug, Clone)]
struct StoredStateEntry {
    value_json: String,
    updated_at_ms: u64,
}

#[derive(Debug, Clone)]
struct RegisteredMethod {
    owner: u64,
    spec: WirePaneMethod,
}

#[derive(Debug, Clone)]
struct PendingPaneRpc {
    rpc_id: PaneRpcId,
    caller_id: u64,
    caller_request_id: RequestId,
    provider_id: u64,
    pane: PaneId,
    method: String,
}

/// Outcome of [`PaneCapsStore::set_state`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateUpdate {
    pub changed: Vec<String>,
    pub removed: Vec<String>,
    /// `true` when the pane's set of state keys changed (for `PaneOverview::state_keys`).
    pub keys_changed: bool,
}

/// Outcome of [`PaneCapsStore::unregister_methods`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnregisterOutcome {
    pub changed: bool,
    pub methods: Vec<String>,
    pub failed_calls: Vec<(u64, RequestId, String)>,
}

/// Outcome of [`PaneCapsStore::start_call`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartedCall {
    pub rpc_id: PaneRpcId,
    pub provider_id: u64,
    pub method: String,
    pub params_json: String,
}

/// Outcome of [`PaneCapsStore::finish_call`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinishedCall {
    pub caller_id: u64,
    pub caller_request_id: RequestId,
    pub result: WirePaneRpcResult,
}

/// Cleanup items returned by [`PaneCapsStore::remove_client`].
#[derive(Debug, Default)]
pub struct ClientDisconnectCleanup {
    /// Providers whose in-flight calls lost their caller (`ServerMsg::PaneRpcCancel`).
    pub cancelled_for_providers: Vec<(u64, PaneRpcId)>,
    /// Callers whose in-flight calls lost their provider (`WireReply::Error`).
    pub failed_for_callers: Vec<(u64, RequestId)>,
    /// Panes whose registered method list changed, paired with their remaining sorted methods.
    pub affected_panes: Vec<(PaneId, Vec<String>)>,
}

/// Cleanup items returned by [`PaneCapsStore::remove_pane`].
#[derive(Debug, Default)]
pub struct PaneExitCleanup {
    /// Callers waiting on RPCs to the exited pane (`WireReply::Error`).
    pub failed_for_callers: Vec<(u64, RequestId)>,
    /// Provider clients that owned methods on the exited pane (`ServerMsg::PaneRpcEnded`).
    pub ended_providers: Vec<u64>,
}

#[derive(Debug)]
pub struct PaneCapsStore {
    next_rpc_id: u64,
    state: HashMap<PaneId, BTreeMap<String, StoredStateEntry>>,
    methods: HashMap<PaneId, BTreeMap<String, RegisteredMethod>>,
    pending: Vec<PendingPaneRpc>,
}

impl Default for PaneCapsStore {
    fn default() -> Self {
        Self {
            next_rpc_id: 1,
            state: HashMap::new(),
            methods: HashMap::new(),
            pending: Vec::new(),
        }
    }
}

impl PaneCapsStore {
    /// Fast-path check for overview building: empty vec with zero heap allocation when unset.
    pub fn state_keys(&self, pane: PaneId) -> Vec<String> {
        self.state
            .get(&pane)
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Fast-path check for overview building: empty vec with zero heap allocation when unset.
    pub fn method_names(&self, pane: PaneId) -> Vec<String> {
        self.methods
            .get(&pane)
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Snapshot structured state (filtered to `state_keys` if non-empty) and registered methods.
    pub fn get_caps(&self, pane: PaneId, state_keys: &[String]) -> WirePaneCaps {
        let state = match self.state.get(&pane) {
            Some(map) if state_keys.is_empty() => map
                .iter()
                .map(|(k, v)| WirePaneStateEntry {
                    key: k.clone(),
                    value_json: v.value_json.clone(),
                    updated_at_ms: v.updated_at_ms,
                })
                .collect(),
            Some(map) => {
                let wanted: BTreeSet<&str> = state_keys.iter().map(String::as_str).collect();
                wanted
                    .into_iter()
                    .filter_map(|k| {
                        map.get(k).map(|v| WirePaneStateEntry {
                            key: k.to_string(),
                            value_json: v.value_json.clone(),
                            updated_at_ms: v.updated_at_ms,
                        })
                    })
                    .collect()
            }
            None => Vec::new(),
        };
        let methods = self
            .methods
            .get(&pane)
            .map(|map| map.values().map(|m| m.spec.clone()).collect())
            .unwrap_or_default();
        WirePaneCaps {
            pane,
            state,
            methods,
        }
    }

    /// Atomically merge, delete, or replace structured JSON state keys on `pane`.
    pub fn set_state(
        &mut self,
        pane: PaneId,
        entries: Vec<(String, Option<String>)>,
        replace: bool,
        now_ms: u64,
    ) -> Result<StateUpdate, String> {
        let mut validated: Vec<(String, Option<String>)> = Vec::with_capacity(entries.len());
        for (key, value) in entries {
            validate_cap_name("state key", &key)?;
            let value = match value {
                Some(raw) => {
                    if raw.len() > MAX_PANE_STATE_VALUE_BYTES {
                        return Err(format!(
                            "state value for `{key}` exceeds maximum of {MAX_PANE_STATE_VALUE_BYTES} bytes"
                        ));
                    }
                    let trimmed = validate_trimmed(&raw)
                        .map_err(|e| format!("invalid JSON for state key `{key}`: {e}"))?;
                    Some(trimmed.to_string())
                }
                None => None,
            };
            validated.push((key, value));
        }

        let existing = self.state.get(&pane);
        let mut next: BTreeMap<String, StoredStateEntry> = if replace {
            BTreeMap::new()
        } else {
            existing.cloned().unwrap_or_default()
        };

        for (key, value) in validated {
            match value {
                Some(value_json) => {
                    next.insert(
                        key,
                        StoredStateEntry {
                            value_json,
                            updated_at_ms: now_ms,
                        },
                    );
                }
                None => {
                    next.remove(&key);
                }
            }
        }

        if next.len() > MAX_PANE_STATE_KEYS {
            return Err(format!(
                "pane state exceeds maximum of {MAX_PANE_STATE_KEYS} keys"
            ));
        }
        let total_bytes: usize = next
            .iter()
            .map(|(k, v)| k.len().saturating_add(v.value_json.len()))
            .sum();
        if total_bytes > MAX_PANE_STATE_TOTAL_BYTES {
            return Err(format!(
                "pane state exceeds maximum of {MAX_PANE_STATE_TOTAL_BYTES} total bytes"
            ));
        }

        let mut changed = Vec::new();
        let mut removed = Vec::new();
        let mut keys_changed = false;

        if let Some(old_map) = existing {
            for k in old_map.keys() {
                if !next.contains_key(k) {
                    removed.push(k.clone());
                    keys_changed = true;
                }
            }
            for (k, v) in &next {
                match old_map.get(k) {
                    None => {
                        changed.push(k.clone());
                        keys_changed = true;
                    }
                    Some(prev) if prev.value_json != v.value_json => {
                        changed.push(k.clone());
                    }
                    Some(_) => {}
                }
            }
        } else {
            for k in next.keys() {
                changed.push(k.clone());
                keys_changed = true;
            }
        }

        if next.is_empty() {
            self.state.remove(&pane);
        } else {
            self.state.insert(pane, next);
        }

        Ok(StateUpdate {
            changed,
            removed,
            keys_changed,
        })
    }

    /// Register one or more named RPC methods on `pane` owned by `client_id`.
    pub fn register_methods(
        &mut self,
        client_id: u64,
        pane: PaneId,
        methods: Vec<WirePaneMethod>,
    ) -> Result<Vec<String>, String> {
        if methods.is_empty() {
            return Err("at least one RPC method must be registered".to_string());
        }

        let mut seen = BTreeSet::new();
        let mut validated = Vec::with_capacity(methods.len());
        for m in methods {
            validate_cap_name("method name", &m.name)?;
            if !seen.insert(m.name.clone()) {
                return Err(format!("duplicate method `{}` in registration", m.name));
            }
            let description = match m.description {
                Some(raw) => {
                    let trimmed = raw.trim();
                    if trimmed.is_empty() {
                        None
                    } else if trimmed.len() > MAX_METHOD_DESC_BYTES {
                        return Err(format!(
                            "description for method `{}` exceeds maximum of {MAX_METHOD_DESC_BYTES} bytes",
                            m.name
                        ));
                    } else if trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
                        return Err(format!(
                            "description for method `{}` cannot contain control characters",
                            m.name
                        ));
                    } else {
                        Some(trimmed.to_string())
                    }
                }
                None => None,
            };
            let params_schema = match m.params_schema {
                Some(raw) => {
                    if raw.len() > MAX_METHOD_SCHEMA_BYTES {
                        return Err(format!(
                            "params_schema for method `{}` exceeds maximum of {MAX_METHOD_SCHEMA_BYTES} bytes",
                            m.name
                        ));
                    }
                    let trimmed = validate_trimmed(&raw).map_err(|e| {
                        format!("invalid params_schema JSON for method `{}`: {e}", m.name)
                    })?;
                    Some(trimmed.to_string())
                }
                None => None,
            };
            validated.push(WirePaneMethod {
                name: m.name,
                description,
                params_schema,
            });
        }

        let existing_pane = self.methods.get(&pane);
        let mut added_to_pane = 0usize;
        let mut added_to_client = 0usize;
        for m in &validated {
            match existing_pane.and_then(|map| map.get(&m.name)) {
                Some(existing) if existing.owner != client_id => {
                    return Err(format!(
                        "method `{}` is already registered on pane {}",
                        m.name, pane.0
                    ));
                }
                Some(_) => {}
                None => {
                    added_to_pane += 1;
                    added_to_client += 1;
                }
            }
        }

        let current_pane_count = existing_pane.map_or(0, BTreeMap::len);
        if current_pane_count.saturating_add(added_to_pane) > MAX_PANE_METHODS {
            return Err(format!(
                "pane {} exceeds maximum of {MAX_PANE_METHODS} registered methods",
                pane.0
            ));
        }

        let current_client_count: usize = self
            .methods
            .values()
            .flat_map(|map| map.values())
            .filter(|m| m.owner == client_id)
            .count();
        if current_client_count.saturating_add(added_to_client) > MAX_CLIENT_METHODS {
            return Err(format!(
                "client exceeds maximum of {MAX_CLIENT_METHODS} registered methods"
            ));
        }

        let map = self.methods.entry(pane).or_default();
        for spec in validated {
            let name = spec.name.clone();
            map.insert(
                name,
                RegisteredMethod {
                    owner: client_id,
                    spec,
                },
            );
        }
        Ok(map.keys().cloned().collect())
    }

    /// Unregister methods owned by `client_id` on `pane` (all of them when `names` is empty).
    pub fn unregister_methods(
        &mut self,
        client_id: u64,
        pane: PaneId,
        names: &[String],
    ) -> Result<UnregisterOutcome, String> {
        for name in names {
            validate_cap_name("method name", name)?;
        }
        let mut removed_names = BTreeSet::new();
        if let Some(map) = self.methods.get_mut(&pane) {
            if names.is_empty() {
                let owned: Vec<String> = map
                    .iter()
                    .filter(|(_, v)| v.owner == client_id)
                    .map(|(k, _)| k.clone())
                    .collect();
                for name in owned {
                    map.remove(&name);
                    removed_names.insert(name);
                }
            } else {
                for name in names {
                    if map.get(name).is_some_and(|v| v.owner == client_id) {
                        map.remove(name);
                        removed_names.insert(name.clone());
                    }
                }
            }
            if map.is_empty() {
                self.methods.remove(&pane);
            }
        }

        let mut failed_calls = Vec::new();
        if !removed_names.is_empty() {
            let mut idx = 0;
            while idx < self.pending.len() {
                let p = &self.pending[idx];
                if p.pane == pane && p.provider_id == client_id && removed_names.contains(&p.method)
                {
                    let call = self.pending.remove(idx);
                    failed_calls.push((
                        call.caller_id,
                        call.caller_request_id,
                        format!("method `{}` was unregistered", call.method),
                    ));
                } else {
                    idx += 1;
                }
            }
        }

        let methods = self.method_names(pane);
        Ok(UnregisterOutcome {
            changed: !removed_names.is_empty(),
            methods,
            failed_calls,
        })
    }

    /// Queue a proxied RPC call targeting `(pane, method)`.
    pub fn start_call(
        &mut self,
        caller_id: u64,
        caller_request_id: RequestId,
        pane: PaneId,
        method: String,
        params_json: String,
    ) -> Result<StartedCall, String> {
        validate_cap_name("method name", &method)?;
        if params_json.len() > MAX_RPC_PAYLOAD_BYTES {
            return Err(format!(
                "RPC params exceed maximum of {MAX_RPC_PAYLOAD_BYTES} bytes"
            ));
        }
        let params_trimmed =
            validate_trimmed(&params_json).map_err(|e| format!("invalid RPC params JSON: {e}"))?;
        let params_json = params_trimmed.to_string();

        if self.pending.len() >= MAX_PENDING_RPCS {
            return Err(format!(
                "too many in-flight pane RPC calls (max {MAX_PENDING_RPCS})"
            ));
        }

        let Some(provider_id) = self
            .methods
            .get(&pane)
            .and_then(|map| map.get(&method))
            .map(|m| m.owner)
        else {
            return Err(format!(
                "method `{method}` is not registered on pane {}",
                pane.0
            ));
        };

        let provider_in_flight = self
            .pending
            .iter()
            .filter(|p| p.provider_id == provider_id)
            .count();
        if provider_in_flight >= MAX_PENDING_RPCS_PER_PROVIDER {
            return Err(format!(
                "RPC provider for pane {} is busy (max {MAX_PENDING_RPCS_PER_PROVIDER} concurrent calls)",
                pane.0
            ));
        }

        let rpc_id = PaneRpcId(self.next_rpc_id);
        self.next_rpc_id = self.next_rpc_id.wrapping_add(1).max(1);
        self.pending.push(PendingPaneRpc {
            rpc_id,
            caller_id,
            caller_request_id,
            provider_id,
            pane,
            method: method.clone(),
        });
        Ok(StartedCall {
            rpc_id,
            provider_id,
            method,
            params_json,
        })
    }

    /// End a call that got no answer in `after`. Returns its provider, who may still be at it, and
    /// what to tell the caller; `None` when it has been answered.
    pub fn expire_call(
        &mut self,
        rpc_id: PaneRpcId,
        after: Duration,
    ) -> Option<(u64, FinishedCall)> {
        let pos = self.pending.iter().position(|p| p.rpc_id == rpc_id)?;
        let call = self.pending.remove(pos);
        let result = WirePaneRpcResult::Error {
            code: "timeout".to_string(),
            message: format!(
                "pane {} did not answer `{}` in {} s",
                call.pane.0,
                call.method,
                after.as_secs_f64()
            ),
        };
        Some((
            call.provider_id,
            FinishedCall {
                caller_id: call.caller_id,
                caller_request_id: call.caller_request_id,
                result,
            },
        ))
    }

    /// Resolve an in-flight RPC call from its registered provider.
    pub fn finish_call(
        &mut self,
        provider_id: u64,
        rpc_id: PaneRpcId,
        result: WirePaneRpcResult,
    ) -> Option<FinishedCall> {
        let pos = self
            .pending
            .iter()
            .position(|p| p.rpc_id == rpc_id && p.provider_id == provider_id)?;
        let pending = self.pending.remove(pos);
        let sanitized = match result {
            WirePaneRpcResult::Ok { result_json } => {
                if result_json.len() > MAX_RPC_PAYLOAD_BYTES {
                    WirePaneRpcResult::Error {
                        code: "response_too_large".to_string(),
                        message: format!(
                            "provider response exceeds maximum of {MAX_RPC_PAYLOAD_BYTES} bytes"
                        ),
                    }
                } else {
                    match validate_trimmed(&result_json) {
                        Ok(trimmed) => WirePaneRpcResult::Ok {
                            result_json: trimmed.to_string(),
                        },
                        Err(e) => WirePaneRpcResult::Error {
                            code: "invalid_response".to_string(),
                            message: format!("provider returned invalid JSON: {e}"),
                        },
                    }
                }
            }
            WirePaneRpcResult::Error { code, message } => {
                let code = code.trim();
                let code = if code.is_empty() {
                    "handler_error".to_string()
                } else {
                    truncate_for_error(code, MAX_RPC_ERROR_CODE_BYTES)
                };
                let message = truncate_for_error(message.trim(), MAX_RPC_ERROR_MESSAGE_BYTES);
                WirePaneRpcResult::Error { code, message }
            }
        };
        Some(FinishedCall {
            caller_id: pending.caller_id,
            caller_request_id: pending.caller_request_id,
            result: sanitized,
        })
    }

    /// Clean up all methods and in-flight calls associated with a disconnected client.
    pub fn remove_client(&mut self, client_id: u64) -> ClientDisconnectCleanup {
        let mut out = ClientDisconnectCleanup::default();

        let mut idx = 0;
        while idx < self.pending.len() {
            let p = &self.pending[idx];
            if p.caller_id == client_id && p.provider_id == client_id {
                self.pending.remove(idx);
            } else if p.caller_id == client_id {
                let call = self.pending.remove(idx);
                out.cancelled_for_providers
                    .push((call.provider_id, call.rpc_id));
            } else if p.provider_id == client_id {
                let call = self.pending.remove(idx);
                out.failed_for_callers
                    .push((call.caller_id, call.caller_request_id));
            } else {
                idx += 1;
            }
        }

        let mut empty_panes = Vec::new();
        for (&pane, map) in &mut self.methods {
            let before = map.len();
            map.retain(|_, v| v.owner != client_id);
            if map.len() != before {
                let remaining: Vec<String> = map.keys().cloned().collect();
                out.affected_panes.push((pane, remaining));
                if map.is_empty() {
                    empty_panes.push(pane);
                }
            }
        }
        for pane in empty_panes {
            self.methods.remove(&pane);
        }

        out
    }

    /// Clean up all state, methods, and in-flight calls for an exited pane.
    pub fn remove_pane(&mut self, pane: PaneId) -> PaneExitCleanup {
        let mut out = PaneExitCleanup::default();
        self.state.remove(&pane);
        if let Some(map) = self.methods.remove(&pane) {
            let mut providers = BTreeSet::new();
            for m in map.values() {
                providers.insert(m.owner);
            }
            out.ended_providers = providers.into_iter().collect();
        }
        let mut idx = 0;
        while idx < self.pending.len() {
            if self.pending[idx].pane == pane {
                let call = self.pending.remove(idx);
                out.failed_for_callers
                    .push((call.caller_id, call.caller_request_id));
            } else {
                idx += 1;
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn method(name: &str) -> WirePaneMethod {
        WirePaneMethod {
            name: name.to_string(),
            description: Some(format!("Method {name}")),
            params_schema: None,
        }
    }

    #[test]
    fn state_merge_delete_replace_and_limits() {
        let mut store = PaneCapsStore::default();
        let pane = PaneId(1);

        let upd = store
            .set_state(
                pane,
                vec![
                    ("selected_file".into(), Some("\"/src/main.rs\"".into())),
                    ("line".into(), Some("42".into())),
                ],
                false,
                100,
            )
            .unwrap();
        assert_eq!(upd.changed, vec!["line", "selected_file"]);
        assert!(upd.removed.is_empty());
        assert!(upd.keys_changed);

        // Identical write produces no change.
        let noop = store
            .set_state(pane, vec![("line".into(), Some("42".into()))], false, 200)
            .unwrap();
        assert!(noop.changed.is_empty());
        assert!(noop.removed.is_empty());
        assert!(!noop.keys_changed);

        // Invalid JSON leaves existing state untouched (atomic).
        assert!(
            store
                .set_state(
                    pane,
                    vec![
                        ("line".into(), Some("99".into())),
                        ("bad".into(), Some("{nope".into())),
                    ],
                    false,
                    300
                )
                .is_err()
        );
        let caps = store.get_caps(pane, &["line".into()]);
        assert_eq!(caps.state.len(), 1);
        assert_eq!(caps.state[0].value_json, "42");

        // Replace swaps the whole map.
        let rep = store
            .set_state(
                pane,
                vec![("cwd".into(), Some("\"/tmp\"".into()))],
                true,
                400,
            )
            .unwrap();
        assert_eq!(rep.changed, vec!["cwd"]);
        assert_eq!(rep.removed, vec!["line", "selected_file"]);
        assert_eq!(store.state_keys(pane), vec!["cwd"]);

        // Key limit enforced.
        let too_many: Vec<_> = (0..=MAX_PANE_STATE_KEYS)
            .map(|i| (format!("k{i}"), Some("1".into())))
            .collect();
        assert!(store.set_state(pane, too_many, true, 500).is_err());
        assert_eq!(store.state_keys(pane), vec!["cwd"]);
    }

    #[test]
    fn rpc_lifecycle_collision_disconnect_and_pane_exit() {
        let mut store = PaneCapsStore::default();
        let pane = PaneId(7);

        let names = store
            .register_methods(10, pane, vec![method("open"), method("selected_file")])
            .unwrap();
        assert_eq!(names, vec!["open", "selected_file"]);

        // Different client cannot hijack an owned method.
        assert!(
            store
                .register_methods(11, pane, vec![method("open")])
                .is_err()
        );

        // Start a call and finish it.
        let started = store
            .start_call(
                20,
                RequestId(1),
                pane,
                "open".into(),
                r#"{"path":"/a.rs"}"#.into(),
            )
            .unwrap();
        assert_eq!(started.provider_id, 10);

        let finished = store
            .finish_call(
                10,
                started.rpc_id,
                WirePaneRpcResult::Ok {
                    result_json: " true ".into(),
                },
            )
            .unwrap();
        assert_eq!(finished.caller_id, 20);
        assert_eq!(
            finished.result,
            WirePaneRpcResult::Ok {
                result_json: "true".into()
            }
        );

        // Caller disconnect cancels in-flight RPC on provider.
        let started2 = store
            .start_call(21, RequestId(2), pane, "open".into(), "{}".into())
            .unwrap();
        let dc_caller = store.remove_client(21);
        assert_eq!(
            dc_caller.cancelled_for_providers,
            vec![(10, started2.rpc_id)]
        );
        assert!(dc_caller.affected_panes.is_empty());

        // Provider disconnect fails in-flight RPC on caller and unregisters methods.
        let _started3 = store
            .start_call(22, RequestId(3), pane, "open".into(), "{}".into())
            .unwrap();
        let dc_prov = store.remove_client(10);
        assert_eq!(dc_prov.failed_for_callers, vec![(22, RequestId(3))]);
        assert_eq!(dc_prov.affected_panes, vec![(pane, Vec::new())]);
        assert!(store.method_names(pane).is_empty());

        // Pane exit cleans up state, methods, and pending calls.
        store
            .set_state(pane, vec![("k".into(), Some("1".into()))], false, 1)
            .unwrap();
        store
            .register_methods(30, pane, vec![method("ping")])
            .unwrap();
        let _ = store
            .start_call(31, RequestId(9), pane, "ping".into(), "null".into())
            .unwrap();
        let exited = store.remove_pane(pane);
        assert_eq!(exited.ended_providers, vec![30]);
        assert_eq!(exited.failed_for_callers, vec![(31, RequestId(9))]);
        assert!(store.state_keys(pane).is_empty());
        assert!(store.method_names(pane).is_empty());
    }
}
