//! JSON formatting for `iskra --json` CLI output, backed by `serde_json`.

use iskra_proto::{
    AttentionItem, LayoutSnapshot, PaneId, PaneOverview, PanePlacement, QuestionId, SessionId,
    SessionInfo, SessionOverview, TabId, TabInfo, TabOverview, WireAgentSession, WireAgentStatus,
    WireEvent, WireEventKind, WireHumanAnswer, WireHumanQuestion, WireInboxSnapshot,
    WireMailDelivery, WireMailMessage, WireTurnMeta, WireUiPromptResult,
};
use serde_json::{Map, Value, json};

fn agent_session_val(s: Option<&WireAgentSession>) -> Value {
    match s {
        Some(s) => json!({
            "app": s.app,
            "id": s.id,
            "transcript": s.transcript,
            "cwd": s.cwd,
        }),
        None => Value::Null,
    }
}

fn turn_meta_val(t: &WireTurnMeta) -> Value {
    json!({
        "app": t.app,
        "prompt": t.prompt,
        "bytes": t.bytes,
        "lines": t.lines,
        "truncated": t.truncated,
        "finished_at_ms": t.finished_at_ms,
    })
}

/// What `split`, `new-tab`, `popup` and `layout-apply` opened.
pub fn created(session: SessionId, tab: TabId, pane: PaneId) -> String {
    json!({ "session": session.0, "tab": tab.0, "pane": pane.0 }).to_string()
}

/// `iskra focus --json`: where the focus is, and whether it moved.
pub fn focused(moved: bool, pane: PaneId) -> String {
    json!({ "moved": moved, "pane": pane.0 }).to_string()
}

/// `iskra wait --json`: the panes in a state that was waited for, and those that exited.
pub fn wait_result(matched: &[(PaneId, WireAgentStatus)], gone: &[PaneId]) -> String {
    let matched: Vec<Value> = matched
        .iter()
        .map(|(pane, st)| {
            json!({
                "pane": pane.0,
                "state": st.display_state(),
                "status": agent_status_val(Some(st)),
            })
        })
        .collect();
    let gone: Vec<u64> = gone.iter().map(|p| p.0).collect();
    json!({ "matched": matched, "gone": gone }).to_string()
}

/// `iskra wait --screen-contains --json`; a screen that never matches is an error.
pub fn screen_matched(pane: PaneId) -> String {
    json!({ "pane": pane.0, "matched": true }).to_string()
}

/// `iskra capture --json`: the screen, or the output of the last command.
pub fn captured(pane: PaneId, text: &str) -> String {
    json!({ "pane": pane.0, "text": text }).to_string()
}

/// `iskra capture --last-turn --json`: the turn's metadata plus its text.
pub fn turn(pane: PaneId, meta: Option<&WireTurnMeta>, text: &str) -> String {
    json!({
        "pane": pane.0,
        "turn": meta.map(turn_meta_val),
        "text": text,
    })
    .to_string()
}

fn agent_status_val(st: Option<&WireAgentStatus>) -> Value {
    match st {
        Some(a) => json!({
            "id": a.id,
            "state": a.state.as_str(),
            "kind": a.kind.map(|k| k.as_str()),
            "progress": a.progress,
            "app": a.app,
            "title": a.title,
            "message": a.message,
            "updated_at_ms": a.updated_at_ms,
            "state_since_ms": a.state_since_ms,
            "quiet_since_ms": a.quiet_since_ms,
        }),
        None => Value::Null,
    }
}

fn attention_val(items: &[AttentionItem]) -> Value {
    Value::Array(
        items
            .iter()
            .map(|it| {
                json!({
                    "session": it.session.0,
                    "session_name": it.session_name,
                    "tab": it.tab.0,
                    "tab_slot": it.tab_slot,
                    "tab_name": it.tab_name,
                    "pane": it.pane.0,
                    "status": agent_status_val(Some(&it.status)),
                })
            })
            .collect(),
    )
}

pub fn attention(items: &[AttentionItem]) -> String {
    attention_val(items).to_string()
}

pub fn sessions(list: &[SessionInfo]) -> String {
    Value::Array(
        list.iter()
            .map(|s| {
                json!({
                    "id": s.id.0,
                    "name": s.name,
                    "active_tab": s.active_tab.0,
                    "focused_pane": s.focused_pane.0,
                    "tab_count": s.tab_count,
                    "pane_count": s.pane_count,
                    "cols": s.cols,
                    "rows": s.rows,
                    "attached_clients": s.attached_clients,
                    "title": s.title,
                })
            })
            .collect(),
    )
    .to_string()
}

fn tab_info_val(t: &TabInfo) -> Value {
    json!({
        "id": t.id.0,
        "index": t.index,
        "name": t.name,
        "active": t.active,
        "zoomed": t.zoomed,
        "pane_count": t.pane_count,
        "active_pane": t.active_pane.0,
        "agent": agent_status_val(t.agent.as_ref()),
    })
}

fn pane_placement_val(p: &PanePlacement) -> Value {
    json!({
        "id": p.pane.0,
        "area": { "x": p.area.x, "y": p.area.y, "w": p.area.w, "h": p.area.h },
        "cols": p.cols,
        "rows": p.rows,
        "focused": p.focused,
        "floating": p.floating,
        "title": p.title,
        "cwd": p.cwd,
        "process": p.process,
        "agent": agent_status_val(p.agent.as_ref()),
    })
}

pub fn layout(l: &LayoutSnapshot) -> String {
    let vp = &l.viewport;
    let (total_cols, total_rows) = vp.grid(vp.bounds());
    json!({
        "session": l.session.0,
        "session_name": l.session_name,
        "session_cwd": l.session_cwd,
        "total_cols": total_cols,
        "total_rows": total_rows,
        "viewport": {
            "width_px": vp.width_px,
            "height_px": vp.height_px,
            "padding_px": vp.padding_px,
        },
        "active_tab": l.active_tab.0,
        "focused_pane": l.focused_pane.0,
        "zoomed": l.zoomed,
        "tabs": l.tabs.iter().map(tab_info_val).collect::<Vec<_>>(),
        "panes": l.panes.iter().map(pane_placement_val).collect::<Vec<_>>(),
    })
    .to_string()
}

fn pane_overview_val(p: &PaneOverview) -> Value {
    json!({
        "id": p.id.0,
        "title": p.title,
        "cwd": p.cwd,
        "process": p.process,
        "focused": p.focused,
        "floating": p.floating,
        "agent": agent_status_val(p.agent.as_ref()),
        "statuses": p.statuses.iter().map(|s| agent_status_val(Some(s))).collect::<Vec<_>>(),
        "agent_session": agent_session_val(p.agent_session.as_ref()),
        "state_keys": p.state_keys,
        "rpc_methods": p.rpc_methods,
    })
}

fn tab_overview_val(t: &TabOverview) -> Value {
    json!({
        "id": t.id.0,
        "index": t.index,
        "name": t.name,
        "active": t.active,
        "zoomed": t.zoomed,
        "active_pane": t.active_pane.0,
        "agent": agent_status_val(t.agent.as_ref()),
        "panes": t.panes.iter().map(pane_overview_val).collect::<Vec<_>>(),
    })
}

pub fn overview(sessions: &[SessionOverview]) -> String {
    Value::Array(
        sessions
            .iter()
            .map(|s| {
                json!({
                    "id": s.id.0,
                    "name": s.name,
                    "cwd": s.cwd,
                    "active_tab": s.active_tab.0,
                    "focused_pane": s.focused_pane.0,
                    "cols": s.cols,
                    "rows": s.rows,
                    "attached_clients": s.attached_clients,
                    "hidden": s.hidden,
                    "tabs": s.tabs.iter().map(tab_overview_val).collect::<Vec<_>>(),
                    "floating": s.floating.as_ref().map(pane_overview_val),
                })
            })
            .collect(),
    )
    .to_string()
}

pub fn event(ev: &WireEvent) -> String {
    let mut obj = Map::new();
    obj.insert("seq".into(), json!(ev.seq));
    obj.insert("timestamp_ms".into(), json!(ev.timestamp_ms));
    obj.insert("type".into(), json!(ev.kind.event_name()));
    obj.insert("session".into(), json!(ev.session.map(|s| s.0)));
    obj.insert("session_name".into(), json!(ev.session_name));
    if ev.session_hidden {
        obj.insert("session_hidden".into(), json!(true));
    }

    let extra = match &ev.kind {
        WireEventKind::SessionCreated { cwd } => match cwd {
            Some(dir) => json!({ "cwd": dir }),
            None => json!({}),
        },
        WireEventKind::SessionClosed | WireEventKind::ConfigReloaded => json!({}),
        WireEventKind::ClientAttached { attached_clients }
        | WireEventKind::ClientDetached { attached_clients } => {
            json!({ "attached_clients": attached_clients })
        }
        WireEventKind::TabCreated {
            tab,
            slot,
            name,
            pane,
        } => json!({
            "tab": tab.0,
            "slot": slot,
            "name": name,
            "pane": pane.0,
        }),
        WireEventKind::TabClosed { tab, slot, name }
        | WireEventKind::TabSelected { tab, slot, name } => json!({
            "tab": tab.0,
            "slot": slot,
            "name": name,
        }),
        WireEventKind::TabRenamed {
            tab,
            slot,
            name,
            custom,
        } => json!({
            "tab": tab.0,
            "slot": slot,
            "name": name,
            "custom": custom,
        }),
        WireEventKind::TabMoved {
            tab,
            old_slot,
            new_slot,
        } => json!({
            "tab": tab.0,
            "old_slot": old_slot,
            "new_slot": new_slot,
        }),
        WireEventKind::PaneCreated {
            tab,
            pane,
            floating,
            cwd,
        } => json!({
            "tab": tab.map(|t| t.0),
            "pane": pane.0,
            "floating": floating,
            "cwd": cwd,
        }),
        WireEventKind::PaneExited {
            tab,
            pane,
            floating,
            exit_code,
            signal,
        } => json!({
            "tab": tab.map(|t| t.0),
            "pane": pane.0,
            "floating": floating,
            "exit_code": exit_code,
            "signal": signal,
        }),
        WireEventKind::PaneFocused {
            tab,
            pane,
            previous_pane,
            floating,
        } => json!({
            "tab": tab.map(|t| t.0),
            "pane": pane.0,
            "previous_pane": previous_pane.map(|p| p.0),
            "floating": floating,
        }),
        WireEventKind::LayoutChanged {
            tab,
            zoomed,
            pane_count,
        } => json!({
            "tab": tab.0,
            "zoomed": zoomed,
            "pane_count": pane_count,
        }),
        WireEventKind::PaneTitleChanged { tab, pane, title } => json!({
            "tab": tab.map(|t| t.0),
            "pane": pane.0,
            "title": title,
        }),
        WireEventKind::PanePwdChanged { tab, pane, cwd } => json!({
            "tab": tab.map(|t| t.0),
            "pane": pane.0,
            "cwd": cwd,
        }),
        WireEventKind::PaneBell { tab, pane } => json!({
            "tab": tab.map(|t| t.0),
            "pane": pane.0,
        }),
        WireEventKind::PaneNotification {
            tab,
            pane,
            title,
            body,
        } => json!({
            "tab": tab.map(|t| t.0),
            "pane": pane.0,
            "title": title,
            "body": body,
        }),
        WireEventKind::PaneProgress {
            tab,
            pane,
            state,
            progress,
        } => json!({
            "tab": tab.map(|t| t.0),
            "pane": pane.0,
            "state": state.as_str(),
            "progress": progress,
        }),
        WireEventKind::PaneCommandFinished {
            tab,
            pane,
            exit_code,
            duration_ms,
        } => json!({
            "tab": tab.map(|t| t.0),
            "pane": pane.0,
            "exit_code": exit_code,
            "duration_ms": duration_ms,
        }),
        WireEventKind::ProgramStatusChanged {
            tab,
            pane,
            record_id,
            cleared,
            status,
            effective,
        } => json!({
            "tab": tab.map(|t| t.0),
            "pane": pane.0,
            "record_id": record_id,
            "cleared": cleared,
            "status": agent_status_val(status.as_deref()),
            "effective": agent_status_val(effective.as_deref()),
        }),
        WireEventKind::ProgramStatusStalled { tab, pane, status } => json!({
            "tab": tab.map(|t| t.0),
            "pane": pane.0,
            "status": agent_status_val(Some(status)),
        }),
        WireEventKind::AgentSessionChanged { tab, pane, session } => json!({
            "tab": tab.map(|t| t.0),
            "pane": pane.0,
            "agent_session": agent_session_val(session.as_deref()),
        }),
        WireEventKind::AgentTurnFinished { tab, pane, turn } => json!({
            "tab": tab.map(|t| t.0),
            "pane": pane.0,
            "turn": turn_meta_val(turn),
        }),
        WireEventKind::HumanQuestionAdded {
            pane,
            id,
            title,
            question,
        } => json!({
            "pane": pane.map(|p| p.0),
            "id": id.0,
            "title": title,
            "question": question,
        }),
        WireEventKind::HumanQuestionResolved {
            pane,
            id,
            answered,
            verified,
        } => json!({
            "pane": pane.map(|p| p.0),
            "id": id.0,
            "answered": answered,
            "verified": verified,
        }),
        WireEventKind::MailSent {
            id,
            kind,
            from_pane,
            to_pane,
            from_human,
            delivery,
        } => json!({
            "id": id.0,
            "kind": kind.as_str(),
            "from_pane": from_pane.map(|p| p.0),
            "to_pane": to_pane.map(|p| p.0),
            "from_human": from_human,
            "delivery": delivery.as_str(),
        }),
        WireEventKind::MailDelivered { id, to_pane } => json!({
            "id": id.0,
            "to_pane": to_pane.0,
        }),
        WireEventKind::MailUpdated {
            id,
            read,
            dismissed,
        } => json!({
            "id": id.0,
            "read": read,
            "dismissed": dismissed,
        }),
        WireEventKind::PaneStateChanged {
            tab,
            pane,
            changed,
            removed,
        } => json!({
            "tab": tab.map(|t| t.0),
            "pane": pane.0,
            "changed": changed,
            "removed": removed,
        }),
        WireEventKind::PaneCapabilitiesChanged { tab, pane, methods } => json!({
            "tab": tab.map(|t| t.0),
            "pane": pane.0,
            "methods": methods,
        }),
    };
    if let Value::Object(fields) = extra {
        for (name, value) in fields {
            let common = obj.insert(name, value);
            debug_assert!(common.is_none(), "{}: a field twice", ev.kind.event_name());
        }
    }
    Value::Object(obj).to_string()
}

fn human_question_val(q: &WireHumanQuestion) -> Value {
    json!({
        "id": q.id.0,
        "pane": q.pane.map(|p| p.0),
        "session": q.session.map(|s| s.0),
        "session_name": q.session_name,
        "tab_name": q.tab_name,
        "app": q.app,
        "title": q.title,
        "question": q.question,
        "options": q.options.iter().map(|o| json!({
            "value": o.value,
            "label": o.label,
            "detail": o.detail,
        })).collect::<Vec<_>>(),
        "allow_custom": q.allow_custom,
        "created_at_ms": q.created_at_ms,
    })
}

pub fn human_answer(id: QuestionId, answer: &WireHumanAnswer) -> String {
    match answer {
        WireHumanAnswer::Answered {
            value,
            option_index,
            verified,
        } => json!({
            "status": "answered",
            "id": id.0,
            "value": value,
            "option_index": option_index,
            "verified": verified,
        }),
        WireHumanAnswer::Dismissed { reason } => json!({
            "status": "dismissed",
            "id": id.0,
            "reason": reason,
        }),
    }
    .to_string()
}

pub fn mail_message_val(m: &WireMailMessage) -> Value {
    let delivery_error = match &m.delivery {
        WireMailDelivery::Failed { reason } => Some(reason.as_str()),
        _ => None,
    };
    json!({
        "id": m.id.0,
        "kind": m.kind.as_str(),
        "from_pane": m.from_pane.map(|p| p.0),
        "from_app": m.from_app,
        "from_label": m.from_label,
        "from_human": m.from_human,
        "to_pane": m.to_pane.map(|p| p.0),
        "to_session_name": m.to_session_name,
        "to_tab_name": m.to_tab_name,
        "subject": m.subject,
        "body": m.body,
        "reply_to": m.reply_to.map(|r| r.0),
        "delivery": m.delivery.as_str(),
        "delivery_error": delivery_error,
        "read": m.read,
        "dismissed": m.dismissed,
        "created_at_ms": m.created_at_ms,
    })
}

pub fn mail_message(m: &WireMailMessage) -> String {
    mail_message_val(m).to_string()
}

pub fn mail_list(list: &[WireMailMessage]) -> String {
    Value::Array(list.iter().map(mail_message_val).collect()).to_string()
}

pub fn inbox_snapshot(snap: &WireInboxSnapshot) -> String {
    json!({
        "attention": attention_val(&snap.attention),
        "questions": snap.questions.iter().map(human_question_val).collect::<Vec<_>>(),
        "mail": snap.mail.iter().map(mail_message_val).collect::<Vec<_>>(),
    })
    .to_string()
}

pub fn ui_prompt_result(result: &WireUiPromptResult, is_input: bool) -> String {
    match result {
        WireUiPromptResult::Submitted { values, indices } => {
            if is_input {
                json!({
                    "status": "submitted",
                    "value": values.first().map(String::as_str).unwrap_or(""),
                })
            } else {
                json!({
                    "status": "submitted",
                    "value": values.first().map(String::as_str),
                    "values": values,
                    "index": indices.first().copied(),
                    "indices": indices,
                })
            }
        }
        WireUiPromptResult::Cancelled { reason } => json!({
            "status": "cancelled",
            "reason": reason,
        }),
    }
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use iskra_proto::{PaneId, SessionId, TabId};

    #[test]
    fn a_changed_conversation_leaves_the_session_id_of_the_event() {
        let ev = WireEvent {
            seq: 1,
            timestamp_ms: 2,
            session: Some(SessionId(3)),
            session_name: Some("main".to_string()),
            session_hidden: false,
            kind: WireEventKind::AgentSessionChanged {
                tab: None,
                pane: PaneId(5),
                session: None,
            },
        };
        let json: Value = serde_json::from_str(&event(&ev)).unwrap();
        assert_eq!(json["session"], 3);
        assert_eq!(json.get("agent_session"), Some(&Value::Null));
    }

    #[test]
    fn formats_event_ndjson_cleanly() {
        let ev = WireEvent {
            seq: 7,
            timestamp_ms: 1_700_000_000_000,
            session: Some(SessionId(1)),
            session_name: Some("main".to_string()),
            session_hidden: false,
            kind: WireEventKind::PaneExited {
                tab: Some(TabId(2)),
                pane: PaneId(5),
                floating: false,
                exit_code: Some(0),
                signal: None,
            },
        };
        assert_eq!(
            serde_json::from_str::<Value>(&event(&ev)).unwrap(),
            json!({
                "seq": 7,
                "timestamp_ms": 1_700_000_000_000u64,
                "type": "pane.exited",
                "session": 1,
                "session_name": "main",
                "tab": 2,
                "pane": 5,
                "floating": false,
                "exit_code": 0,
                "signal": null
            })
        );

        let cmd_ev = WireEvent {
            seq: 8,
            timestamp_ms: 1_700_000_000_123,
            session: Some(SessionId(1)),
            session_name: Some("main".to_string()),
            session_hidden: false,
            kind: WireEventKind::PaneCommandFinished {
                tab: Some(TabId(2)),
                pane: PaneId(5),
                exit_code: Some(127),
                duration_ms: Some(2500),
            },
        };
        assert_eq!(
            serde_json::from_str::<Value>(&event(&cmd_ev)).unwrap(),
            json!({
                "seq": 8,
                "timestamp_ms": 1_700_000_000_123u64,
                "type": "pane.command_finished",
                "session": 1,
                "session_name": "main",
                "tab": 2,
                "pane": 5,
                "exit_code": 127,
                "duration_ms": 2500
            })
        );
    }

    #[test]
    fn formats_ui_prompt_results_cleanly() {
        let inp = WireUiPromptResult::Submitted {
            values: vec!["feat/ui".to_string()],
            indices: Vec::new(),
        };
        assert_eq!(
            serde_json::from_str::<Value>(&ui_prompt_result(&inp, true)).unwrap(),
            json!({ "status": "submitted", "value": "feat/ui" })
        );
        let pick = WireUiPromptResult::Submitted {
            values: vec!["a".to_string(), "b".to_string()],
            indices: vec![0, 2],
        };
        assert_eq!(
            serde_json::from_str::<Value>(&ui_prompt_result(&pick, false)).unwrap(),
            json!({
                "status": "submitted",
                "value": "a",
                "values": ["a", "b"],
                "index": 0,
                "indices": [0, 2]
            })
        );
        let cancel = WireUiPromptResult::Cancelled {
            reason: "escape".to_string(),
        };
        assert_eq!(
            serde_json::from_str::<Value>(&ui_prompt_result(&cancel, false)).unwrap(),
            json!({ "status": "cancelled", "reason": "escape" })
        );
    }
}
