//! Opening a path or address the window was asked to open (ADR-0031): Shift+click on a path,
//! hint `OPEN`, Ctrl+click on a link, and `iskra.open(...)` in Lua all start an [`OpenFlow`]
//! here, routed through `[open]` exactly as `iskra open` routes it.
//!
//! A flow belongs to the server the target was shown on (ADR-0029). It asks that server for its
//! overview (pane directories, RPC methods, where the popup is), for the file a path names
//! (`LocatePath`, which says whether it is a directory), then carries out the matched rule's
//! action one request at a time. A Lua opener runs as a task of the config's Lua state; what it
//! decides continues the flow.

use std::time::Duration;

use iskra_config::CommandTarget;
use iskra_config::open::{
    Builtin, OpenAction, ParsedTarget, Placement, RPC_TIMEOUT_MS, ResolvedTarget, RpcScope,
    SpawnSite, TargetKind, desktop_address, expand_open_argv, find_rpc_pane, pane_cwd,
    parse_open_target, popup_is_open, rpc_params_json, session_of, spawn_request,
};
use iskra_lua::{
    ActionContext, MAX_WAITING_ACTIONS, OpenReport, OpenRequest, OpenerContext, OpenerOutcome,
    TaskId,
};
use iskra_proto::{
    PaneId, SessionOverview, SplitAxis, WireOpenOutcome, WirePaneRpcResult, WireReply, WireRequest,
};

use super::{AppCore, PendingRequest};
use crate::platform::PlatformEffect;
use crate::servers::ServerId;

/// How deep `iskra.open` may call itself from the openers it runs.
const MAX_OPEN_DEPTH: u32 = 4;

/// What started an open, and where.
#[derive(Debug, Clone)]
pub struct OpenStart {
    pub raw: String,
    /// The pane the target was shown in or opened from: relative paths resolve against its
    /// directory, rules match its directory (`when_cwd`), a split splits it.
    pub source: PaneId,
    /// The pane `use = "cd"` types `cd` into (a hint's origin); `source` otherwise.
    pub cd_pane: PaneId,
    pub line: Option<u32>,
    pub col: Option<u32>,
    /// What the caller says over the rule's placement (`iskra.open`'s `in`, `focus`).
    pub over: Placement,
    /// Use the rule of this name.
    pub rule: Option<String>,
    /// The Lua run waiting for the result (`iskra.open`).
    pub waiter: Option<TaskId>,
    pub depth: u32,
}

impl OpenStart {
    /// Open `raw`, shown in `source`, with what the rules say.
    pub fn new(raw: String, source: PaneId) -> Self {
        Self {
            raw,
            source,
            cd_pane: source,
            line: None,
            col: None,
            over: Placement::default(),
            rule: None,
            waiter: None,
            depth: 0,
        }
    }
}

/// An open on its way.
#[derive(Debug, Clone)]
pub struct OpenFlow {
    pub server: ServerId,
    pub start: OpenStart,
    pub sessions: Vec<SessionOverview>,
    pub target: Option<ResolvedTarget>,
    /// The rule being carried out (its index), `None` for a default.
    pub rule: Option<usize>,
    /// The matched rule's label captured at routing time (safe across config reloads).
    pub rule_label: Option<String>,
    /// The action being carried out: an `rpc` rule's fallback is taken from it.
    pub action: Option<OpenAction>,
}

/// Which answer an open waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenStep {
    Overview,
    Locate,
    /// A new pane, for the action named.
    Spawn(&'static str),
    /// A pane serving `open` for `use = "editor"`; the Neovim probe comes next.
    EditorRpc(PaneId),
    /// A Neovim of the tab for `use = "editor"`; a new `[editor]` pane comes next.
    EditorNvim,
    /// `cd` at the prompt; a new shell there comes next.
    Cd,
    /// An `rpc` rule's call; its fallback comes next.
    Rpc(PaneId),
}

impl AppCore {
    /// Open `start.raw`, shown on the shown server.
    pub(super) fn open_shown(&mut self, start: OpenStart) {
        let server = self.servers.shown;
        self.start_open(server, start);
    }

    /// Open `start.raw`, shown on `server`.
    pub(super) fn start_open(&mut self, server: ServerId, start: OpenStart) {
        let id = self.next_open_flow;
        self.next_open_flow += 1;
        self.open_flows.insert(
            id,
            OpenFlow {
                server,
                start,
                sessions: Vec::new(),
                target: None,
                rule: None,
                rule_label: None,
                action: None,
            },
        );
        if let Some(flow) = self.open_flows.get(&id)
            && flow.start.depth >= MAX_OPEN_DEPTH
        {
            let msg = format!("iskra.open is nested more than {MAX_OPEN_DEPTH} deep");
            return self.open_failed(id, msg);
        }
        self.request_on(
            server,
            WireRequest::GetOverview,
            PendingRequest::Open(id, OpenStep::Overview),
        );
    }

    /// `iskra.open(...)` from a Lua run of `server`.
    pub(super) fn lua_open(&mut self, task: TaskId, server: ServerId, req: OpenRequest) {
        let source = req.pane.or_else(|| {
            (server == self.servers.shown)
                .then_some(self.focused_pane)
                .flatten()
        });
        let Some(source) = source else {
            let reply = WireReply::Error {
                message: "no pane to open it from; pass `pane`".to_string(),
            };
            return self.resume_lua(task, iskra_lua::Resume::Reply(reply));
        };
        let depth = self.open_task_depth.get(&task).copied().unwrap_or(0) + 1;
        self.start_open(
            server,
            OpenStart {
                raw: req.target,
                source,
                cd_pane: source,
                line: req.line,
                col: req.col,
                over: Placement {
                    target: req.placement,
                    focus: req.focus,
                    ..Placement::default()
                },
                rule: req.rule,
                waiter: Some(task),
                depth,
            },
        );
    }

    /// The server answered a request of open `id`.
    pub(super) fn open_reply(&mut self, id: u64, step: OpenStep, reply: WireReply) {
        if !self.open_flows.contains_key(&id) {
            return;
        }
        match (step, reply) {
            (OpenStep::Overview, WireReply::Overview(sessions)) => self.open_overview(id, sessions),
            (
                OpenStep::Locate,
                WireReply::Located {
                    path,
                    line,
                    col,
                    is_dir,
                },
            ) => {
                let Some(flow) = self.open_flows.get_mut(&id) else {
                    return;
                };
                let line = flow.start.line.unwrap_or(line);
                let col = flow.start.col.unwrap_or(col);
                flow.target = Some(ResolvedTarget::path(
                    &flow.start.raw,
                    &path,
                    is_dir,
                    line,
                    col,
                ));
                self.open_route(id);
            }
            (OpenStep::Spawn(action), WireReply::PaneCreated { pane, .. }) => {
                self.open_done(id, action, Some(pane));
            }
            (OpenStep::EditorRpc(pane), WireReply::PaneRpcResult(WirePaneRpcResult::Ok { .. })) => {
                self.open_reused(id, "editor", pane, "Opened in editor");
            }
            (OpenStep::EditorRpc(_), _) => self.open_editor_nvim(id),
            (OpenStep::EditorNvim, WireReply::OpenResult(WireOpenOutcome::Editor(pane))) => {
                self.open_reused(id, "editor", pane, "Opened in Neovim");
            }
            (OpenStep::EditorNvim, _) => self.open_spawn_editor(id),
            (OpenStep::Cd, WireReply::OpenResult(WireOpenOutcome::ChangedDir(pane))) => {
                self.open_toast(id, "Changed directory");
                self.open_done(id, "cd", Some(pane));
            }
            (OpenStep::Cd, _) => self.open_spawn_shell(id),
            (OpenStep::Rpc(pane), WireReply::PaneRpcResult(WirePaneRpcResult::Ok { .. })) => {
                self.open_reused(id, "rpc", pane, "Opened");
            }
            (OpenStep::Rpc(_), reply) => {
                let fallback = match self.open_flows.get(&id).and_then(|f| f.action.clone()) {
                    Some(OpenAction::Rpc { fallback, .. }) => fallback,
                    _ => None,
                };
                match fallback {
                    Some(f) => self.open_carry_out(id, *f),
                    None => {
                        let message = match reply {
                            WireReply::PaneRpcResult(WirePaneRpcResult::Error {
                                code,
                                message,
                            }) => {
                                format!("{code}: {message}")
                            }
                            WireReply::Error { message } => message,
                            other => format!("unexpected answer {other:?}"),
                        };
                        self.open_failed(id, message);
                    }
                }
            }
            (_, WireReply::Error { message }) => self.open_failed(id, message),
            (step, other) => {
                self.open_failed(id, format!("unexpected answer {other:?} to {step:?}"))
            }
        }
    }

    /// A request of open `id` could not be sent.
    pub(super) fn open_unsent(&mut self, id: u64, err: String) {
        self.open_failed(id, err);
    }

    fn open_overview(&mut self, id: u64, sessions: Vec<SessionOverview>) {
        let Some(flow) = self.open_flows.get_mut(&id) else {
            return;
        };
        flow.sessions = sessions;
        let server = flow.server;
        let source = flow.start.source;
        match parse_open_target(&flow.start.raw) {
            Err(e) => self.open_failed(id, e),
            Ok(ParsedTarget::PaneLink(pane)) => {
                let sessions = std::mem::take(&mut flow.sessions);
                let has_waiter = flow.start.waiter.is_some();
                let pane = PaneId(pane);
                match self.follow_pane_link(server, pane, &sessions) {
                    Ok(()) => self.open_done(id, "focus", Some(pane)),
                    Err(msg) if has_waiter => self.open_failed(id, msg),
                    Err(msg) => {
                        self.open_flows.remove(&id);
                        self.show_toast("Link not opened", msg, Duration::from_millis(2600));
                        self.request_redraw();
                    }
                }
            }
            Ok(ParsedTarget::Uri { uri, scheme }) => {
                flow.target = Some(ResolvedTarget::uri(&uri, &scheme));
                self.open_route(id);
            }
            Ok(ParsedTarget::Path { path, line, col }) => {
                let location = match (line, col) {
                    (0, _) => path,
                    (l, 0) => format!("{path}:{l}"),
                    (l, c) => format!("{path}:{l}:{c}"),
                };
                self.request_on(
                    server,
                    WireRequest::LocatePath {
                        pane: source,
                        location,
                    },
                    PendingRequest::Open(id, OpenStep::Locate),
                );
            }
        }
    }

    /// Route the flow's target from the start, or the rule it names.
    fn open_route(&mut self, id: u64) {
        let Some(flow) = self.open_flows.get(&id) else {
            return;
        };
        let open = &self.config.open;
        let (rule, rule_label, action) = match &flow.start.rule {
            Some(name) => match open.rule_named(name) {
                Some(i) => (
                    Some(i),
                    Some(open.rules[i].label(i)),
                    open.rules[i].action.clone(),
                ),
                None => {
                    let msg = format!("no `[[open.rules]]` entry is named `{name}`");
                    return self.open_failed(id, msg);
                }
            },
            None => return self.open_route_from(id, 0),
        };
        if let Some(flow) = self.open_flows.get_mut(&id) {
            flow.rule = rule;
            flow.rule_label = rule_label;
        }
        self.open_carry_out(id, action);
    }

    /// Route the flow's target from rule `from` on: after a Lua opener declined.
    fn open_route_from(&mut self, id: u64, from: usize) {
        let Some(flow) = self.open_flows.get_mut(&id) else {
            return;
        };
        let Some(target) = flow.target.as_ref() else {
            return;
        };
        let cwd = pane_cwd(&flow.sessions, flow.start.source);
        let route = self.config.open.route(target, cwd.as_deref(), from);
        flow.rule = route.rule;
        flow.rule_label = route
            .rule
            .and_then(|i| self.config.open.rules.get(i).map(|r| r.label(i)));
        let action = route.action.clone();
        self.open_carry_out(id, action);
    }

    fn open_carry_out(&mut self, id: u64, action: OpenAction) {
        let Some(flow) = self.open_flows.get_mut(&id) else {
            return;
        };
        flow.action = Some(action.clone());
        let Some(t) = flow.target.clone() else {
            return;
        };
        let (server, source) = (flow.server, flow.start.source);
        match action {
            OpenAction::Run { argv, placement } => {
                let argv = expand_open_argv(&argv, &t, Some(source.0));
                let placement = placement.overlaid(&flow.start.over);
                let fallback = CommandTarget::Split(SplitAxis::Horizontal);
                self.open_spawn(id, "run", Some(argv), &placement, fallback);
            }
            OpenAction::Use { builtin, placement } => {
                let placement = placement.overlaid(&flow.start.over);
                self.open_builtin(id, builtin, placement);
            }
            OpenAction::Rpc { method, scope, .. } => {
                match find_rpc_pane(&flow.sessions, source, &method, scope) {
                    Some(pane) => self.request_on(
                        server,
                        WireRequest::CallPaneMethod {
                            pane,
                            method,
                            params_json: rpc_params_json(&t),
                            timeout_ms: Some(RPC_TIMEOUT_MS),
                        },
                        PendingRequest::Open(id, OpenStep::Rpc(pane)),
                    ),
                    None => self.open_reply(
                        id,
                        OpenStep::Rpc(PaneId(0)),
                        WireReply::Error {
                            message: format!("no pane here serves the `{method}` method"),
                        },
                    ),
                }
            }
            OpenAction::Lua(name) => {
                if flow.start.depth >= MAX_OPEN_DEPTH {
                    let msg = format!("iskra.open is nested more than {MAX_OPEN_DEPTH} deep");
                    return self.open_failed(id, msg);
                }
                let ctx = OpenerContext {
                    action: ActionContext::of_pane(&flow.sessions, source),
                    focus: flow.start.over.focus.unwrap_or(true),
                    has_window: true,
                };
                let depth = flow.start.depth;
                let task = TaskId(self.next_lua_task);
                let step = match self.lua.as_mut() {
                    Some(lua) if lua.waiting() >= MAX_WAITING_ACTIONS => {
                        return self.open_failed(
                            id,
                            format!(
                                "{MAX_WAITING_ACTIONS} Lua runs are still waiting; `{name}` not started"
                            ),
                        );
                    }
                    Some(lua) => lua.start_opener(task, &name, &t, &ctx),
                    None => {
                        return self.open_failed(id, format!("no Lua opener is named `{name}`"));
                    }
                };
                self.next_lua_task += 1;
                self.lua_task_server.insert(task, server);
                self.open_lua_tasks.insert(task, id);
                self.open_task_depth.insert(task, depth);
                self.lua_step(task, step);
            }
        }
    }

    fn open_builtin(&mut self, id: u64, builtin: Builtin, placement: Placement) {
        let Some(flow) = self.open_flows.get(&id) else {
            return;
        };
        let Some(t) = flow.target.clone() else {
            return;
        };
        let (server, source, cd_pane) = (flow.server, flow.start.source, flow.start.cd_pane);
        if let Some(flow) = self.open_flows.get_mut(&id) {
            // A placement given by the caller asks the editor for a new pane.
            let new_pane = flow.start.over.target.is_some();
            flow.action = Some(OpenAction::Use {
                builtin: if builtin == Builtin::Editor && new_pane {
                    Builtin::EditorSpawn
                } else {
                    builtin
                },
                placement,
            });
        }
        match builtin {
            Builtin::Editor
                if self
                    .open_flows
                    .get(&id)
                    .is_some_and(|f| f.start.over.target.is_none()) =>
            {
                let found = self
                    .open_flows
                    .get(&id)
                    .and_then(|f| find_rpc_pane(&f.sessions, source, "open", RpcScope::Tab));
                match found {
                    Some(pane) => self.request_on(
                        server,
                        WireRequest::CallPaneMethod {
                            pane,
                            method: "open".to_string(),
                            params_json: rpc_params_json(&t),
                            timeout_ms: Some(RPC_TIMEOUT_MS),
                        },
                        PendingRequest::Open(id, OpenStep::EditorRpc(pane)),
                    ),
                    None => self.open_editor_nvim(id),
                }
            }
            Builtin::Editor | Builtin::EditorSpawn => self.open_spawn_editor(id),
            Builtin::Cd => {
                if t.kind == TargetKind::Uri {
                    return self.open_failed(id, format!("cannot cd to an address: {}", t.uri));
                }
                self.request_on(
                    server,
                    WireRequest::OpenInEditor {
                        pane: source,
                        path: t.dir.clone(),
                        line: 0,
                        col: 0,
                        cd_pane,
                    },
                    PendingRequest::Open(id, OpenStep::Cd),
                );
            }
            Builtin::Desktop => {
                // The desktop is this machine's: a file of another host is not there.
                let remote = self.servers.get(server).and_then(|s| s.host.clone());
                if t.kind != TargetKind::Uri
                    && let Some(host) = remote
                {
                    let msg = format!("{} is a file of {host}, not of this desktop", t.path);
                    return self.open_failed(id, msg);
                }
                match desktop_address(&t) {
                    Ok(address) => {
                        self.effects.push(PlatformEffect::OpenUrl(address));
                        self.open_toast(id, "Opened URL");
                        self.open_done(id, "desktop", None);
                    }
                    Err(e) => self.open_failed(id, e),
                }
            }
            Builtin::Yank => {
                let text = match t.kind {
                    TargetKind::Uri => t.uri.clone(),
                    TargetKind::File | TargetKind::Dir => t.location(),
                };
                self.finish_yank(text, true);
                self.open_done(id, "yank", None);
            }
        }
    }

    /// `use = "editor"`, after no pane served `open`: a Neovim of the tab, for a file.
    fn open_editor_nvim(&mut self, id: u64) {
        let Some(flow) = self.open_flows.get(&id) else {
            return;
        };
        match flow.target.as_ref() {
            Some(t) if t.kind == TargetKind::File => {
                let (server, source) = (flow.server, flow.start.source);
                let (path, line, col) = (t.path.clone(), t.line, t.col);
                self.request_on(
                    server,
                    WireRequest::OpenInEditor {
                        pane: source,
                        path,
                        line,
                        col,
                        cd_pane: source,
                    },
                    PendingRequest::Open(id, OpenStep::EditorNvim),
                );
            }
            _ => self.open_spawn_editor(id),
        }
    }

    fn open_spawn_editor(&mut self, id: u64) {
        let Some(flow) = self.open_flows.get(&id) else {
            return;
        };
        let Some(t) = flow.target.as_ref() else {
            return;
        };
        let editor = &self.config.editor;
        let argv = editor.command_for(&t.path, t.line, t.col);
        let placement = match &flow.action {
            Some(OpenAction::Use { placement, .. }) => placement.clone(),
            _ => flow.start.over.clone(),
        };
        let fallback = editor.target;
        self.open_spawn(id, "editor", Some(argv), &placement, fallback);
    }

    /// `use = "cd"` with no prompt to type at: a new shell in the directory.
    fn open_spawn_shell(&mut self, id: u64) {
        let Some(flow) = self.open_flows.get(&id) else {
            return;
        };
        let Some(dir) = flow.target.as_ref().map(|t| t.dir.clone()) else {
            return;
        };
        let placement = match &flow.action {
            Some(OpenAction::Use { placement, .. }) => placement.clone(),
            _ => flow.start.over.clone(),
        };
        let placement = Placement {
            cwd: Some(dir),
            ..placement
        };
        self.open_spawn(
            id,
            "cd",
            None,
            &placement,
            CommandTarget::Split(SplitAxis::Horizontal),
        );
    }

    /// Start `argv` (the shell when `None`) in a new pane, as `placement` says.
    fn open_spawn(
        &mut self,
        id: u64,
        action: &'static str,
        argv: Option<Vec<String>>,
        placement: &Placement,
        fallback: CommandTarget,
    ) {
        let Some(flow) = self.open_flows.get(&id) else {
            return;
        };
        let Some(t) = flow.target.as_ref() else {
            return;
        };
        let site = SpawnSite::of(&flow.sessions, Some(flow.start.source));
        // A new popup takes the place of the one that is open, and the program in it ends: it
        // may be the editor itself, with changes not saved. `replace_popup = false` refuses.
        if placement.target.unwrap_or(fallback) == CommandTarget::Popup
            && !self.config.open.replace_popup
            && popup_is_open(&flow.sessions, &site)
        {
            return self.open_failed(id, "close the popup first".to_string());
        }
        let mut request = spawn_request(
            argv.clone().unwrap_or_default(),
            placement,
            fallback,
            t,
            &site,
        );
        if argv.is_none() {
            match &mut request {
                WireRequest::OpenPopup { command, .. }
                | WireRequest::SplitPane { command, .. }
                | WireRequest::NewTab { command, .. } => *command = None,
                _ => {}
            }
        }
        let server = flow.server;
        self.request_on(
            server,
            request,
            PendingRequest::Open(id, OpenStep::Spawn(action)),
        );
    }

    /// An existing pane took the target: focus it unless told not to.
    fn open_reused(&mut self, id: u64, action: &'static str, pane: PaneId, title: &str) {
        let Some(flow) = self.open_flows.get(&id) else {
            return;
        };
        let rule_focus = match &flow.action {
            Some(OpenAction::Use { placement, .. }) => placement.focus,
            Some(OpenAction::Rpc { focus, .. }) => *focus,
            _ => None,
        };
        let focus = flow.start.over.focus.or(rule_focus).unwrap_or(true);
        let server = flow.server;
        let session = session_of(&flow.sessions, pane).map(str::to_string);
        self.open_toast(id, title);
        self.open_done(id, action, Some(pane));
        if focus && let Some(session) = session {
            self.focus_pane_on(server, &session, pane);
        }
    }

    /// Say `title` with the target, unless a Lua run asked (it says what it wants itself).
    fn open_toast(&mut self, id: u64, title: &str) {
        let Some(flow) = self.open_flows.get(&id) else {
            return;
        };
        if flow.start.waiter.is_some() {
            return;
        }
        let shown = flow
            .target
            .as_ref()
            .map_or(flow.start.raw.as_str(), |t| t.raw.as_str());
        let preview: String = shown.chars().take(48).collect();
        self.show_toast(title, preview, Duration::from_millis(1400));
    }

    /// A Lua opener of open `id` decided.
    pub(super) fn opener_decided(&mut self, task: TaskId, outcome: Result<OpenerOutcome, String>) {
        self.open_task_depth.remove(&task);
        let Some(id) = self.open_lua_tasks.remove(&task) else {
            return;
        };
        let rule = self.open_flows.get(&id).and_then(|f| f.rule);
        match outcome {
            Err(e) => self.open_failed(id, e),
            Ok(OpenerOutcome::Pass) => match rule {
                Some(i) => self.open_route_from(id, i + 1),
                None => self.open_failed(id, "the Lua opener declined and no rule follows".into()),
            },
            Ok(OpenerOutcome::Handled(pane)) => self.open_done(id, "lua", pane),
            Ok(OpenerOutcome::Route(action)) => {
                if matches!(action, OpenAction::Lua(_))
                    && let Some(flow) = self.open_flows.get_mut(&id)
                {
                    flow.start.depth += 1;
                }
                self.open_carry_out(id, action);
            }
        }
    }

    fn open_done(&mut self, id: u64, action: &'static str, pane: Option<PaneId>) {
        let Some(flow) = self.open_flows.remove(&id) else {
            return;
        };
        if let Some(task) = flow.start.waiter {
            let report = OpenReport {
                rule: flow.rule_label,
                action: action.to_string(),
                pane,
            };
            self.resume_lua(task, iskra_lua::Resume::Opened(report));
        }
        self.request_redraw();
    }

    pub(super) fn open_failed(&mut self, id: u64, message: String) {
        let Some(flow) = self.open_flows.remove(&id) else {
            return;
        };
        match flow.start.waiter {
            Some(task) => {
                let reply = WireReply::Error { message };
                self.resume_lua(task, iskra_lua::Resume::Reply(reply));
            }
            None => {
                let preview: String = flow.start.raw.chars().take(48).collect();
                self.show_toast(
                    "Not opened",
                    format!("{preview}: {message}"),
                    Duration::from_millis(2600),
                );
            }
        }
        self.request_redraw();
    }

    /// Opens of `server` end with it: nothing they ask will be answered.
    pub(super) fn drop_server_opens(&mut self, server: ServerId) {
        let ids: Vec<u64> = self
            .open_flows
            .iter()
            .filter(|(_, f)| f.server == server)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.open_failed(id, "its host is gone".to_string());
        }
    }
}
