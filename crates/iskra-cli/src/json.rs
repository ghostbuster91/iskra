//! Minimal zero-dependency RFC 8259 JSON formatting helpers for `iskra --json` CLI output.

use iskra_proto::{
    LayoutSnapshot, PaneOverview, PanePlacement, SessionInfo, SessionOverview, TabInfo,
    TabOverview, WireAgentStatus,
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

pub fn agent_status(st: Option<&WireAgentStatus>) -> String {
    match st {
        Some(a) => {
            let progress = match a.progress {
                Some(p) => p.to_string(),
                None => "null".to_string(),
            };
            format!(
                "{{\"id\":{},\"state\":{},\"kind\":{},\"progress\":{},\"app\":{},\"title\":{},\"message\":{},\"updated_at_ms\":{}}}",
                opt_str(a.id.as_deref()),
                escape_str(a.state.as_str()),
                opt_str(a.kind.map(|k| k.as_str())),
                progress,
                opt_str(a.app.as_deref()),
                opt_str(a.title.as_deref()),
                escape_str(&a.message),
                a.updated_at_ms
            )
        }
        None => "null".to_string(),
    }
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
        "{{\"id\":{},\"rect\":{{\"x\":{},\"y\":{},\"cols\":{},\"rows\":{}}},\"focused\":{},\"floating\":{},\"title\":{},\"cwd\":{},\"process\":{},\"agent\":{}}}",
        p.pane.0,
        p.rect.x,
        p.rect.y,
        p.rect.cols,
        p.rect.rows,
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
    format!(
        "{{\"session\":{},\"session_name\":{},\"total_cols\":{},\"total_rows\":{},\"active_tab\":{},\"focused_pane\":{},\"zoomed\":{},\"tabs\":[{}],\"panes\":[{}]}}",
        l.session.0,
        escape_str(&l.session_name),
        l.total_cols,
        l.total_rows,
        l.active_tab.0,
        l.focused_pane.0,
        l.zoomed,
        tabs.join(","),
        panes.join(","),
    )
}

fn pane_overview(p: &PaneOverview) -> String {
    let statuses: Vec<String> = p.statuses.iter().map(|s| agent_status(Some(s))).collect();
    format!(
        "{{\"id\":{},\"title\":{},\"cwd\":{},\"process\":{},\"focused\":{},\"floating\":{},\"agent\":{},\"statuses\":[{}]}}",
        p.id.0,
        escape_str(&p.title),
        opt_str(p.cwd.as_deref()),
        opt_str(p.process.as_deref()),
        p.focused,
        p.floating,
        agent_status(p.agent.as_ref()),
        statuses.join(","),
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
                "{{\"id\":{},\"name\":{},\"active_tab\":{},\"focused_pane\":{},\"cols\":{},\"rows\":{},\"attached_clients\":{},\"tabs\":[{}],\"floating\":{}}}",
                s.id.0,
                escape_str(&s.name),
                s.active_tab.0,
                s.focused_pane.0,
                s.cols,
                s.rows,
                s.attached_clients,
                tabs.join(","),
                fl,
            )
        })
        .collect();
    format!("[{}]", items.join(","))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_json_strings_cleanly() {
        assert_eq!(
            escape_str("hi \"world\"\n\\"),
            "\"hi \\\"world\\\"\\n\\\\\""
        );
    }
}
