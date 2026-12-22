//! Minimal zero-dependency RFC 8259 JSON formatting helpers for `iskra --json` CLI output.

use iskra_proto::{
    AttentionItem, LayoutSnapshot, PaneId, PaneOverview, PanePlacement, SessionInfo,
    SessionOverview, TabInfo, TabOverview, WireAgentSession, WireAgentStatus, WireEvent,
    WireEventKind, WireHumanAnswer, WireHumanQuestion, WireInboxSnapshot, WireMailMessage,
    WireTurnMeta, WireUiPromptResult,
};

pub fn escape_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn opt_str(v: Option<&str>) -> String {
    match v {
        Some(s) => escape_str(s),
        None => "null".to_string(),
    }
}

pub fn agent_session(s: Option<&WireAgentSession>) -> String {
    match s {
        Some(s) => format!(
            "{{\"app\":{},\"id\":{},\"transcript\":{},\"cwd\":{}}}",
            escape_str(&s.app),
            escape_str(&s.id),
            opt_str(s.transcript.as_deref()),
            opt_str(s.cwd.as_deref()),
        ),
        None => "null".to_string(),
    }
}

pub fn turn_meta(t: &WireTurnMeta) -> String {
    format!(
        "{{\"app\":{},\"prompt\":{},\"bytes\":{},\"lines\":{},\"truncated\":{},\"finished_at_ms\":{}}}",
        opt_str(t.app.as_deref()),
        opt_str(t.prompt.as_deref()),
        t.bytes,
        t.lines,
        t.truncated,
        t.finished_at_ms
    )
}

/// `iskra capture --last-turn --json`: the turn's metadata plus its text.
pub fn turn(pane: PaneId, meta: Option<&WireTurnMeta>, text: &str) -> String {
    format!(
        "{{\"pane\":{},\"turn\":{},\"text\":{}}}",
        pane.0,
        meta.map_or_else(|| "null".to_string(), turn_meta),
        escape_str(text)
    )
}

pub fn agent_status(st: Option<&WireAgentStatus>) -> String {
    match st {
        Some(a) => {
            let progress = match a.progress {
                Some(p) => p.to_string(),
                None => "null".to_string(),
            };
            format!(
                "{{\"id\":{},\"state\":{},\"kind\":{},\"progress\":{},\"app\":{},\"title\":{},\"message\":{},\"updated_at_ms\":{},\"state_since_ms\":{},\"quiet_since_ms\":{}}}",
                opt_str(a.id.as_deref()),
                escape_str(a.state.as_str()),
                opt_str(a.kind.map(|k| k.as_str())),
                progress,
                opt_str(a.app.as_deref()),
                opt_str(a.title.as_deref()),
                escape_str(&a.message),
                a.updated_at_ms,
                a.state_since_ms,
                opt_u64(a.quiet_since_ms)
            )
        }
        None => "null".to_string(),
    }
}

pub fn attention(items: &[AttentionItem]) -> String {
    let rows: Vec<String> = items
        .iter()
        .map(|it| {
            format!(
                "{{\"session\":{},\"session_name\":{},\"tab\":{},\"tab_slot\":{},\"tab_name\":{},\"pane\":{},\"status\":{}}}",
                it.session.0,
                escape_str(&it.session_name),
                it.tab.0,
                it.tab_slot,
                escape_str(&it.tab_name),
                it.pane.0,
                agent_status(Some(&it.status)),
            )
        })
        .collect();
    format!("[{}]", rows.join(","))
}

pub fn sessions(list: &[SessionInfo]) -> String {
    let items: Vec<String> = list
        .iter()
        .map(|s| {
            format!(
                "{{\"id\":{},\"name\":{},\"active_tab\":{},\"focused_pane\":{},\"tab_count\":{},\"pane_count\":{},\"cols\":{},\"rows\":{},\"attached_clients\":{},\"title\":{}}}",
                s.id.0,
                escape_str(&s.name),
                s.active_tab.0,
                s.focused_pane.0,
                s.tab_count,
                s.pane_count,
                s.cols,
                s.rows,
                s.attached_clients,
                escape_str(&s.title),
            )
        })
        .collect();
    format!("[{}]", items.join(","))
}

fn tab_info(t: &TabInfo) -> String {
    format!(
        "{{\"id\":{},\"index\":{},\"name\":{},\"active\":{},\"zoomed\":{},\"pane_count\":{},\"active_pane\":{},\"agent\":{}}}",
        t.id.0,
        t.index,
        escape_str(&t.name),
        t.active,
        t.zoomed,
        t.pane_count,
        t.active_pane.0,
        agent_status(t.agent.as_ref()),
    )
}

fn pane_placement(p: &PanePlacement) -> String {
    format!(
        "{{\"id\":{},\"area\":{{\"x\":{},\"y\":{},\"w\":{},\"h\":{}}},\"cols\":{},\"rows\":{},\"focused\":{},\"floating\":{},\"title\":{},\"cwd\":{},\"process\":{},\"agent\":{}}}",
        p.pane.0,
        p.area.x,
        p.area.y,
        p.area.w,
        p.area.h,
        p.cols,
        p.rows,
        p.focused,
        p.floating,
        escape_str(&p.title),
        opt_str(p.cwd.as_deref()),
        opt_str(p.process.as_deref()),
        agent_status(p.agent.as_ref()),
    )
}

pub fn layout(l: &LayoutSnapshot) -> String {
    let tabs: Vec<String> = l.tabs.iter().map(tab_info).collect();
    let panes: Vec<String> = l.panes.iter().map(pane_placement).collect();
    let vp = &l.viewport;
    let (total_cols, total_rows) = vp.grid(vp.bounds());
    format!(
        "{{\"session\":{},\"session_name\":{},\"session_cwd\":{},\"total_cols\":{},\"total_rows\":{},\"viewport\":{{\"width_px\":{},\"height_px\":{},\"padding_px\":{}}},\"active_tab\":{},\"focused_pane\":{},\"zoomed\":{},\"tabs\":[{}],\"panes\":[{}]}}",
        l.session.0,
        escape_str(&l.session_name),
        opt_str(l.session_cwd.as_deref()),
        total_cols,
        total_rows,
        vp.width_px,
        vp.height_px,
        vp.padding_px,
        l.active_tab.0,
        l.focused_pane.0,
        l.zoomed,
        tabs.join(","),
        panes.join(","),
    )
}

fn pane_overview(p: &PaneOverview) -> String {
    let statuses: Vec<String> = p.statuses.iter().map(|s| agent_status(Some(s))).collect();
    let state_keys: Vec<String> = p.state_keys.iter().map(|k| escape_str(k)).collect();
    let rpc_methods: Vec<String> = p.rpc_methods.iter().map(|m| escape_str(m)).collect();
    format!(
        "{{\"id\":{},\"title\":{},\"cwd\":{},\"process\":{},\"focused\":{},\"floating\":{},\"agent\":{},\"statuses\":[{}],\"agent_session\":{},\"state_keys\":[{}],\"rpc_methods\":[{}]}}",
        p.id.0,
        escape_str(&p.title),
        opt_str(p.cwd.as_deref()),
        opt_str(p.process.as_deref()),
        p.focused,
        p.floating,
        agent_status(p.agent.as_ref()),
        statuses.join(","),
        agent_session(p.agent_session.as_ref()),
        state_keys.join(","),
        rpc_methods.join(","),
    )
}

fn tab_overview(t: &TabOverview) -> String {
    let panes: Vec<String> = t.panes.iter().map(pane_overview).collect();
    format!(
        "{{\"id\":{},\"index\":{},\"name\":{},\"active\":{},\"zoomed\":{},\"active_pane\":{},\"agent\":{},\"panes\":[{}]}}",
        t.id.0,
        t.index,
        escape_str(&t.name),
        t.active,
        t.zoomed,
        t.active_pane.0,
        agent_status(t.agent.as_ref()),
        panes.join(","),
    )
}

pub fn overview(sessions: &[SessionOverview]) -> String {
    let items: Vec<String> = sessions
        .iter()
        .map(|s| {
            let tabs: Vec<String> = s.tabs.iter().map(tab_overview).collect();
            let fl = s
                .floating
                .as_ref()
                .map(pane_overview)
                .unwrap_or_else(|| "null".to_string());
            format!(
                "{{\"id\":{},\"name\":{},\"cwd\":{},\"active_tab\":{},\"focused_pane\":{},\"cols\":{},\"rows\":{},\"attached_clients\":{},\"hidden\":{},\"tabs\":[{}],\"floating\":{}}}",
                s.id.0,
                escape_str(&s.name),
                opt_str(s.cwd.as_deref()),
                s.active_tab.0,
                s.focused_pane.0,
                s.cols,
                s.rows,
                s.attached_clients,
                s.hidden,
                tabs.join(","),
                fl,
            )
        })
        .collect();
    format!("[{}]", items.join(","))
}

fn opt_u64(v: Option<u64>) -> String {
    match v {
        Some(n) => n.to_string(),
        None => "null".to_string(),
    }
}

fn opt_i32(v: Option<i32>) -> String {
    match v {
        Some(n) => n.to_string(),
        None => "null".to_string(),
    }
}

fn opt_u8(v: Option<u8>) -> String {
    match v {
        Some(n) => n.to_string(),
        None => "null".to_string(),
    }
}

pub fn event(ev: &WireEvent) -> String {
    let base = format!(
        "\"seq\":{},\"timestamp_ms\":{},\"type\":{},\"session\":{},\"session_name\":{}",
        ev.seq,
        ev.timestamp_ms,
        escape_str(ev.kind.event_name()),
        opt_u64(ev.session.map(|s| s.0)),
        opt_str(ev.session_name.as_deref()),
    ) + if ev.session_hidden {
        ",\"session_hidden\":true"
    } else {
        ""
    };
    let extra = match &ev.kind {
        WireEventKind::SessionCreated { cwd } => {
            if let Some(dir) = cwd {
                format!(",\"cwd\":{}", escape_str(dir))
            } else {
                String::new()
            }
        }
        WireEventKind::SessionClosed | WireEventKind::ConfigReloaded => String::new(),
        WireEventKind::ClientAttached { attached_clients }
        | WireEventKind::ClientDetached { attached_clients } => {
            format!(",\"attached_clients\":{attached_clients}")
        }
        WireEventKind::TabCreated {
            tab,
            slot,
            name,
            pane,
        } => format!(
            ",\"tab\":{},\"slot\":{slot},\"name\":{},\"pane\":{}",
            tab.0,
            escape_str(name),
            pane.0
        ),
        WireEventKind::TabClosed { tab, slot, name }
        | WireEventKind::TabSelected { tab, slot, name } => format!(
            ",\"tab\":{},\"slot\":{slot},\"name\":{}",
            tab.0,
            escape_str(name)
        ),
        WireEventKind::TabRenamed {
            tab,
            slot,
            name,
            custom,
        } => format!(
            ",\"tab\":{},\"slot\":{slot},\"name\":{},\"custom\":{custom}",
            tab.0,
            escape_str(name)
        ),
        WireEventKind::TabMoved {
            tab,
            old_slot,
            new_slot,
        } => format!(
            ",\"tab\":{},\"old_slot\":{old_slot},\"new_slot\":{new_slot}",
            tab.0
        ),
        WireEventKind::PaneCreated {
            tab,
            pane,
            floating,
            cwd,
        } => format!(
            ",\"tab\":{},\"pane\":{},\"floating\":{floating},\"cwd\":{}",
            opt_u64(tab.map(|t| t.0)),
            pane.0,
            opt_str(cwd.as_deref())
        ),
        WireEventKind::PaneExited {
            tab,
            pane,
            floating,
            exit_code,
            signal,
        } => format!(
            ",\"tab\":{},\"pane\":{},\"floating\":{floating},\"exit_code\":{},\"signal\":{}",
            opt_u64(tab.map(|t| t.0)),
            pane.0,
            opt_i32(*exit_code),
            opt_i32(*signal)
        ),
        WireEventKind::PaneFocused {
            tab,
            pane,
            previous_pane,
            floating,
        } => format!(
            ",\"tab\":{},\"pane\":{},\"previous_pane\":{},\"floating\":{floating}",
            opt_u64(tab.map(|t| t.0)),
            pane.0,
            opt_u64(previous_pane.map(|p| p.0))
        ),
        WireEventKind::LayoutChanged {
            tab,
            zoomed,
            pane_count,
        } => format!(
            ",\"tab\":{},\"zoomed\":{zoomed},\"pane_count\":{pane_count}",
            tab.0
        ),
        WireEventKind::PaneTitleChanged { tab, pane, title } => format!(
            ",\"tab\":{},\"pane\":{},\"title\":{}",
            opt_u64(tab.map(|t| t.0)),
            pane.0,
            escape_str(title)
        ),
        WireEventKind::PanePwdChanged { tab, pane, cwd } => format!(
            ",\"tab\":{},\"pane\":{},\"cwd\":{}",
            opt_u64(tab.map(|t| t.0)),
            pane.0,
            opt_str(cwd.as_deref())
        ),
        WireEventKind::PaneBell { tab, pane } => {
            format!(",\"tab\":{},\"pane\":{}", opt_u64(tab.map(|t| t.0)), pane.0)
        }
        WireEventKind::PaneNotification {
            tab,
            pane,
            title,
            body,
        } => format!(
            ",\"tab\":{},\"pane\":{},\"title\":{},\"body\":{}",
            opt_u64(tab.map(|t| t.0)),
            pane.0,
            escape_str(title),
            escape_str(body)
        ),
        WireEventKind::PaneProgress {
            tab,
            pane,
            state,
            progress,
        } => format!(
            ",\"tab\":{},\"pane\":{},\"state\":{},\"progress\":{}",
            opt_u64(tab.map(|t| t.0)),
            pane.0,
            escape_str(state.as_str()),
            opt_u8(*progress)
        ),
        WireEventKind::PaneCommandFinished {
            tab,
            pane,
            exit_code,
            duration_ms,
        } => format!(
            ",\"tab\":{},\"pane\":{},\"exit_code\":{},\"duration_ms\":{}",
            opt_u64(tab.map(|t| t.0)),
            pane.0,
            opt_i32(*exit_code),
            opt_u64(*duration_ms)
        ),
        WireEventKind::ProgramStatusChanged {
            tab,
            pane,
            record_id,
            cleared,
            status,
            effective,
        } => format!(
            ",\"tab\":{},\"pane\":{},\"record_id\":{},\"cleared\":{cleared},\"status\":{},\"effective\":{}",
            opt_u64(tab.map(|t| t.0)),
            pane.0,
            opt_str(record_id.as_deref()),
            agent_status(status.as_deref()),
            agent_status(effective.as_deref())
        ),
        WireEventKind::ProgramStatusStalled { tab, pane, status } => format!(
            ",\"tab\":{},\"pane\":{},\"status\":{}",
            opt_u64(tab.map(|t| t.0)),
            pane.0,
            agent_status(Some(status))
        ),
        WireEventKind::AgentSessionChanged { tab, pane, session } => format!(
            ",\"tab\":{},\"pane\":{},\"session\":{}",
            opt_u64(tab.map(|t| t.0)),
            pane.0,
            agent_session(session.as_deref())
        ),
        WireEventKind::AgentTurnFinished { tab, pane, turn } => format!(
            ",\"tab\":{},\"pane\":{},\"turn\":{}",
            opt_u64(tab.map(|t| t.0)),
            pane.0,
            turn_meta(turn)
        ),
        WireEventKind::HumanQuestionAdded {
            pane,
            id,
            title,
            question,
        } => format!(
            ",\"pane\":{},\"id\":{},\"title\":{},\"question\":{}",
            opt_u64(pane.map(|p| p.0)),
            id.0,
            opt_str(title.as_deref()),
            escape_str(question)
        ),
        WireEventKind::HumanQuestionResolved {
            pane,
            id,
            answered,
            verified,
        } => format!(
            ",\"pane\":{},\"id\":{},\"answered\":{answered},\"verified\":{verified}",
            opt_u64(pane.map(|p| p.0)),
            id.0
        ),
        WireEventKind::MailSent {
            id,
            kind,
            from_pane,
            to_pane,
            from_human,
            delivery,
        } => format!(
            ",\"id\":{},\"kind\":{},\"from_pane\":{},\"to_pane\":{},\"from_human\":{from_human},\"delivery\":{}",
            id.0,
            escape_str(kind.as_str()),
            opt_u64(from_pane.map(|p| p.0)),
            opt_u64(to_pane.map(|p| p.0)),
            escape_str(delivery.as_str())
        ),
        WireEventKind::MailDelivered { id, to_pane } => {
            format!(",\"id\":{},\"to_pane\":{}", id.0, to_pane.0)
        }
        WireEventKind::MailUpdated {
            id,
            read,
            dismissed,
        } => format!(",\"id\":{},\"read\":{read},\"dismissed\":{dismissed}", id.0),
        WireEventKind::PaneStateChanged {
            tab,
            pane,
            changed,
            removed,
        } => {
            let changed_j: Vec<String> = changed.iter().map(|k| escape_str(k)).collect();
            let removed_j: Vec<String> = removed.iter().map(|k| escape_str(k)).collect();
            format!(
                ",\"tab\":{},\"pane\":{},\"changed\":[{}],\"removed\":[{}]",
                opt_u64(tab.map(|t| t.0)),
                pane.0,
                changed_j.join(","),
                removed_j.join(","),
            )
        }
        WireEventKind::PaneCapabilitiesChanged { tab, pane, methods } => {
            let methods_j: Vec<String> = methods.iter().map(|m| escape_str(m)).collect();
            format!(
                ",\"tab\":{},\"pane\":{},\"methods\":[{}]",
                opt_u64(tab.map(|t| t.0)),
                pane.0,
                methods_j.join(","),
            )
        }
    };
    format!("{{{base}{extra}}}")
}

pub fn human_question(q: &WireHumanQuestion) -> String {
    let opts: Vec<String> = q
        .options
        .iter()
        .map(|o| {
            format!(
                "{{\"value\":{},\"label\":{},\"detail\":{}}}",
                escape_str(&o.value),
                escape_str(&o.label),
                opt_str(o.detail.as_deref())
            )
        })
        .collect();
    format!(
        "{{\"id\":{},\"pane\":{},\"session\":{},\"session_name\":{},\"tab_name\":{},\"app\":{},\"title\":{},\"question\":{},\"options\":[{}],\"allow_custom\":{},\"created_at_ms\":{}}}",
        q.id.0,
        opt_u64(q.pane.map(|p| p.0)),
        opt_u64(q.session.map(|s| s.0)),
        opt_str(q.session_name.as_deref()),
        opt_str(q.tab_name.as_deref()),
        opt_str(q.app.as_deref()),
        opt_str(q.title.as_deref()),
        escape_str(&q.question),
        opts.join(","),
        q.allow_custom,
        q.created_at_ms
    )
}

pub fn human_answer(id: iskra_proto::QuestionId, answer: &WireHumanAnswer) -> String {
    match answer {
        WireHumanAnswer::Answered {
            value,
            option_index,
            verified,
        } => format!(
            "{{\"status\":\"answered\",\"id\":{},\"value\":{},\"option_index\":{},\"verified\":{verified}}}",
            id.0,
            escape_str(value),
            option_index
                .map(|i| i.to_string())
                .unwrap_or_else(|| "null".to_string())
        ),
        WireHumanAnswer::Dismissed { reason } => format!(
            "{{\"status\":\"dismissed\",\"id\":{},\"reason\":{}}}",
            id.0,
            escape_str(reason)
        ),
    }
}

pub fn mail_message(m: &WireMailMessage) -> String {
    let delivery_reason = match &m.delivery {
        iskra_proto::WireMailDelivery::Failed { reason } => Some(reason.as_str()),
        _ => None,
    };
    format!(
        "{{\"id\":{},\"kind\":{},\"from_pane\":{},\"from_app\":{},\"from_label\":{},\"from_human\":{},\"to_pane\":{},\"to_session_name\":{},\"to_tab_name\":{},\"subject\":{},\"body\":{},\"reply_to\":{},\"delivery\":{},\"delivery_error\":{},\"read\":{},\"dismissed\":{},\"created_at_ms\":{}}}",
        m.id.0,
        escape_str(m.kind.as_str()),
        opt_u64(m.from_pane.map(|p| p.0)),
        opt_str(m.from_app.as_deref()),
        escape_str(&m.from_label),
        m.from_human,
        opt_u64(m.to_pane.map(|p| p.0)),
        opt_str(m.to_session_name.as_deref()),
        opt_str(m.to_tab_name.as_deref()),
        opt_str(m.subject.as_deref()),
        escape_str(&m.body),
        opt_u64(m.reply_to.map(|r| r.0)),
        escape_str(m.delivery.as_str()),
        opt_str(delivery_reason),
        m.read,
        m.dismissed,
        m.created_at_ms
    )
}

pub fn mail_list(list: &[WireMailMessage]) -> String {
    let rows: Vec<String> = list.iter().map(mail_message).collect();
    format!("[{}]", rows.join(","))
}

pub fn inbox_snapshot(snap: &WireInboxSnapshot) -> String {
    let qs: Vec<String> = snap.questions.iter().map(human_question).collect();
    format!(
        "{{\"attention\":{},\"questions\":[{}],\"mail\":{}}}",
        attention(&snap.attention),
        qs.join(","),
        mail_list(&snap.mail)
    )
}

pub fn ui_prompt_result(result: &WireUiPromptResult, is_input: bool) -> String {
    match result {
        WireUiPromptResult::Submitted { values, indices } => {
            if is_input {
                let value = values.first().map(String::as_str).unwrap_or("");
                format!(
                    "{{\"status\":\"submitted\",\"value\":{}}}",
                    escape_str(value)
                )
            } else {
                let first_val = opt_str(values.first().map(String::as_str));
                let first_idx = indices
                    .first()
                    .map(|i| i.to_string())
                    .unwrap_or_else(|| "null".to_string());
                let vals_json: Vec<String> = values.iter().map(|v| escape_str(v)).collect();
                let idxs_json: Vec<String> = indices.iter().map(|i| i.to_string()).collect();
                format!(
                    "{{\"status\":\"submitted\",\"value\":{first_val},\"values\":[{}],\"index\":{first_idx},\"indices\":[{}]}}",
                    vals_json.join(","),
                    idxs_json.join(","),
                )
            }
        }
        WireUiPromptResult::Cancelled { reason } => {
            format!(
                "{{\"status\":\"cancelled\",\"reason\":{}}}",
                escape_str(reason)
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iskra_proto::{PaneId, SessionId, TabId};

    #[test]
    fn escapes_json_strings_cleanly() {
        assert_eq!(
            escape_str("hi \"world\"\n\\"),
            "\"hi \\\"world\\\"\\n\\\\\""
        );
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
            event(&ev),
            "{\"seq\":7,\"timestamp_ms\":1700000000000,\"type\":\"pane.exited\",\"session\":1,\"session_name\":\"main\",\"tab\":2,\"pane\":5,\"floating\":false,\"exit_code\":0,\"signal\":null}"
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
            event(&cmd_ev),
            "{\"seq\":8,\"timestamp_ms\":1700000000123,\"type\":\"pane.command_finished\",\"session\":1,\"session_name\":\"main\",\"tab\":2,\"pane\":5,\"exit_code\":127,\"duration_ms\":2500}"
        );
    }

    #[test]
    fn formats_ui_prompt_results_cleanly() {
        let inp = WireUiPromptResult::Submitted {
            values: vec!["feat/ui".to_string()],
            indices: Vec::new(),
        };
        assert_eq!(
            ui_prompt_result(&inp, true),
            "{\"status\":\"submitted\",\"value\":\"feat/ui\"}"
        );
        let pick = WireUiPromptResult::Submitted {
            values: vec!["a".to_string(), "b".to_string()],
            indices: vec![0, 2],
        };
        assert_eq!(
            ui_prompt_result(&pick, false),
            "{\"status\":\"submitted\",\"value\":\"a\",\"values\":[\"a\",\"b\"],\"index\":0,\"indices\":[0,2]}"
        );
        let cancel = WireUiPromptResult::Cancelled {
            reason: "escape".to_string(),
        };
        assert_eq!(
            ui_prompt_result(&cancel, false),
            "{\"status\":\"cancelled\",\"reason\":\"escape\"}"
        );
    }
}
