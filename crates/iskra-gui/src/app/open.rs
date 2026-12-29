//! Opening a path or address the window was asked to open (ADR-0031): Shift+click on a path,
//! hint `OPEN`, Ctrl+click on a link, and `iskra.open(...)` in Lua all start an [`OpenFlow`]
//! here, routed through `[open]` exactly as `iskra open` routes it.
//!
//! A flow belongs to the server the target was shown on (ADR-0029). It asks that server for its
//! overview (pane directories, RPC methods, where the popup is), for the file a path names
//! (`LocatePath`, which says whether it is a directory), then carries out the matched rule's
//! action one request at a time. A Lua opener runs as a task of the config's Lua state; what it
//! decides continues the flow.
//!
//! `iskra open` in a pane asks the window that shows the pane's session to do the same with a
//! target it has resolved ([`AskedOpen`], ADR-0039), so a program opens things by the rules of
//! the person looking at it, also when it runs on another host. Such a flow answers the asker
//! instead of showing toasts, and never moves the window to another session.

use std::time::Duration;

use iskra_config::CommandTarget;
use iskra_config::open::{
    Builtin, MAX_TARGET_BYTES, OpenAction, OpenSource, ParsedTarget, Placement, RPC_TIMEOUT_MS,
    ResolvedTarget, RpcScope, SpawnSite, TargetKind, desktop_address, expand_open_argv,
    find_rpc_pane, pane_cwd, parse_open_target, popup_is_open, rpc_params_json, session_of,
    spawn_request,
};
use iskra_lua::{
    ActionContext, MAX_WAITING_ACTIONS, OpenReport, OpenRequest, OpenerContext, OpenerOutcome,
    TaskId,
};
use iskra_proto::{
    ClientMsg, OpenAskId, PaneId, SessionOverview, SplitAxis, WireOpenAction, WireOpenAnswer,
    WireOpenAsk, WireOpenDone, WireOpenFile, WireOpenOutcome, WirePaneRpcResult, WireReply,
    WireRequest,
};

use super::{AppCore, PendingRequest};
use crate::links::URL_OPENER;
use crate::platform::PlatformEffect;
use crate::servers::ServerId;

/// How deep `iskra.open` may call itself from the openers it runs.
const MAX_OPEN_DEPTH: u32 = 4;

/// What started an open, and where.
#[derive(Debug, Clone)]
pub struct OpenStart {
    pub raw: String,
    /// The pane the target was shown in or opened from: relative paths resolve against its
    /// directory, rules match its directory and host (`source`), a split splits it.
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
    /// `iskra open` asked for it and waits for the answer.
    pub asked: Option<AskedOpen>,
    /// A program wants it opened, not the user at the window.
    pub program: Option<ProgramOpen>,
}

/// An open a program asked for: `iskra open` in a pane (ADR-0039), and what an opener of such
/// an open opens in turn with `iskra.open`. It reaches the desktop and the clipboard only while
/// its session is on screen, and never takes the window to another session.
#[derive(Debug, Clone, Copy)]
pub struct ProgramOpen {
    /// The popup an earlier target of the same command is in: not to be replaced.
    pub keep_popup: Option<PaneId>,
}

/// What `iskra open` in a pane asked this window to route by its rules (ADR-0039).
#[derive(Debug, Clone)]
pub struct AskedOpen {
    pub id: OpenAskId,
    /// The file or directory the target names, as the asker found it on the server's machine.
    pub file: Option<WireOpenFile>,
    /// Answer with what would be done, and do nothing.
    pub dry_run: bool,
    /// The editor an earlier target of the same command started: files for the editor go to it.
    pub editor: Option<PaneId>,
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
            asked: None,
            program: None,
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
    /// Where the new pane went, what was started in it, and whether an existing pane took the
    /// target instead: what `iskra open` reports.
    pub placement: Option<CommandTarget>,
    pub argv: Vec<String>,
    pub reused: bool,
}

/// Which answer an open waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenStep {
    Overview,
    Locate,
    /// A new pane, for the action named.
    Spawn(WireOpenAction),
    /// A pane serving `open` for `use = "editor"`; the Neovim probe comes next.
    EditorRpc(PaneId),
    /// A Neovim of the tab for `use = "editor"`; a new `[editor]` pane comes next.
    EditorNvim,
    /// `cd` at the prompt; a new shell there comes next.
    Cd,
    /// An `rpc` rule's call; its fallback comes next.
    Rpc(PaneId),
}

impl OpenFlow {
    /// Whether the session the target was opened from is `session` of `server`: the one on
    /// screen, for the caller.
    fn shown_in(&self, server: ServerId, session: &str) -> bool {
        self.server == server && session_of(&self.sessions, self.start.source) == Some(session)
    }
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
                placement: None,
                argv: Vec::new(),
                reused: false,
            },
        );
        if let Some(flow) = self.open_flows.get(&id)
            && flow.start.depth >= MAX_OPEN_DEPTH
        {
            let msg = format!("iskra.open is nested more than {MAX_OPEN_DEPTH} deep");
            return self.open_failed(id, msg);
        }
        // An open that was asked for is taken first: the answer is the overview while the asker
        // still waits, and nothing is opened for one that gave up.
        let first = match self
            .open_flows
            .get(&id)
            .and_then(|f| f.start.asked.as_ref())
        {
            Some(asked) => WireRequest::TakeOpenAsk { id: asked.id },
            None => WireRequest::GetOverview,
        };
        self.request_on(server, first, PendingRequest::Open(id, OpenStep::Overview));
    }

    /// `iskra.open(...)` from a Lua run of `server`. With no `pane` it opens from the pane the
    /// run is about: an opener's from where its own target was opened, which need not have the
    /// focus (`iskra open` in a pane beside the one the user types in), any other run's from
    /// the focused pane.
    pub(super) fn lua_open(&mut self, task: TaskId, server: ServerId, req: OpenRequest) {
        let opener = self
            .open_lua_tasks
            .get(&task)
            .and_then(|id| self.open_flows.get(id));
        // What an opener opens for a program is the program's as well.
        let program = opener.and_then(|f| f.start.program);
        let opener = opener.map(|f| (f.start.source, f.start.cd_pane));
        let focused = || {
            (server == self.servers.shown)
                .then_some(self.focused_pane)
                .flatten()
        };
        let from = match req.pane {
            Some(pane) => Some((pane, pane)),
            None => opener.or_else(|| focused().map(|pane| (pane, pane))),
        };
        let Some((source, cd_pane)) = from else {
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
                cd_pane,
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
                asked: None,
                program,
            },
        );
    }

    /// `iskra open` in a pane of `from` asks this window to route a target by its `[open]` rules
    /// and to answer (ADR-0039). Only the server on screen is listened to: the window says it
    /// shows nothing of any other, and the asker then routes the target itself.
    ///
    /// The ask comes from a program in a pane, on a machine that may be another one: what it
    /// names is checked as a clicked target is before any rule sees it.
    pub(super) fn open_asked(&mut self, from: ServerId, id: OpenAskId, ask: WireOpenAsk) {
        if from != self.servers.shown {
            return self.answer_open_ask(from, id, WireOpenAnswer::NoWindow);
        }
        let named = match (parse_open_target(&ask.raw), &ask.file) {
            (Err(e), _) => Err(e),
            (Ok(ParsedTarget::Uri { .. }), None) => Ok(()),
            (Ok(ParsedTarget::Path { .. }), Some(file)) => check_asked_path(&file.path),
            (Ok(ParsedTarget::PaneLink(_)), _) => Err("a pane link is not routed".to_string()),
            (Ok(ParsedTarget::Uri { .. }), Some(_)) => Err("an address names no file".to_string()),
            (Ok(ParsedTarget::Path { .. }), None) => Err("the path was not resolved".to_string()),
        };
        if let Err(e) = named {
            return self.answer_open_ask(from, id, WireOpenAnswer::Failed(e));
        }
        let over = Placement::of_ask(&ask);
        self.start_open(
            from,
            OpenStart {
                raw: ask.raw,
                source: ask.pane,
                cd_pane: ask.pane,
                line: None,
                col: None,
                over,
                rule: ask.rule,
                waiter: None,
                depth: 0,
                asked: Some(AskedOpen {
                    id,
                    file: ask.file,
                    dry_run: ask.dry_run,
                    editor: ask.editor,
                }),
                program: Some(ProgramOpen {
                    keep_popup: ask.keep_popup,
                }),
            },
        );
    }

    fn answer_open_ask(&mut self, server: ServerId, id: OpenAskId, answer: WireOpenAnswer) {
        self.send_to(server, &ClientMsg::AnswerOpenAsk { id, answer });
    }

    /// End open `id`, which `iskra open` asked for, with `answer`.
    fn open_answered(&mut self, id: u64, answer: WireOpenAnswer) {
        let Some(flow) = self.open_flows.remove(&id) else {
            return;
        };
        if let Some(asked) = flow.start.asked {
            self.answer_open_ask(flow.server, asked.id, answer);
        }
        self.request_redraw();
    }

    /// The server answered a request of open `id`.
    pub(super) fn open_reply(&mut self, id: u64, step: OpenStep, reply: WireReply) {
        if !self.open_flows.contains_key(&id) {
            return;
        }
        match (step, reply) {
            (OpenStep::Overview, WireReply::Overview(sessions)) => self.open_overview(id, sessions),
            // The asker gave up before the window took the ask, and has routed the target
            // itself or is gone: there is nobody to answer.
            (OpenStep::Overview, WireReply::Error { .. })
                if self
                    .open_flows
                    .get(&id)
                    .is_some_and(|f| f.start.asked.is_some()) =>
            {
                self.open_flows.remove(&id);
            }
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
                self.open_reused(id, WireOpenAction::Editor, pane, "Opened in editor");
            }
            (OpenStep::EditorRpc(_), _) => self.open_editor_nvim(id),
            (OpenStep::EditorNvim, WireReply::OpenResult(WireOpenOutcome::Editor(pane))) => {
                self.open_reused(id, WireOpenAction::Editor, pane, "Opened in Neovim");
            }
            (OpenStep::EditorNvim, _) => match self.open_awaited_editor(id) {
                Some(starting) => self.open_answered(id, starting),
                None => self.open_spawn_editor(id),
            },
            (OpenStep::Cd, WireReply::OpenResult(WireOpenOutcome::ChangedDir(pane))) => {
                self.open_toast(id, "Changed directory");
                if let Some(flow) = self.open_flows.get_mut(&id) {
                    flow.reused = true;
                }
                self.open_done(id, WireOpenAction::Cd, Some(pane));
            }
            (OpenStep::Cd, _) => self.open_spawn_shell(id),
            (OpenStep::Rpc(pane), WireReply::PaneRpcResult(WirePaneRpcResult::Ok { .. })) => {
                self.open_reused(id, WireOpenAction::Rpc, pane, "Opened");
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
        if let Some(asked) = &flow.start.asked {
            // The window may have gone to another session since the server picked it.
            if !flow.shown_in(self.servers.shown, &self.session_name) {
                return self.open_answered(id, WireOpenAnswer::NoWindow);
            }
            if let Some(file) = &asked.file {
                flow.target = Some(ResolvedTarget::path(
                    &flow.start.raw,
                    &file.path,
                    file.is_dir,
                    file.line,
                    file.col,
                ));
                return self.open_route(id);
            }
        }
        match parse_open_target(&flow.start.raw) {
            Err(e) => self.open_failed(id, e),
            // A link to a pane takes the window there: not for a program.
            Ok(ParsedTarget::PaneLink(_)) if flow.start.program.is_some() => {
                self.open_failed(id, "a pane link is not routed".to_string());
            }
            Ok(ParsedTarget::PaneLink(pane)) => {
                let sessions = std::mem::take(&mut flow.sessions);
                let has_waiter = flow.start.waiter.is_some();
                let pane = PaneId(pane);
                match self.follow_pane_link(server, pane, &sessions) {
                    Ok(()) => self.open_done(id, WireOpenAction::Focus, Some(pane)),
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
        let source = OpenSource {
            cwd: cwd.as_deref(),
            host: self
                .servers
                .get(flow.server)
                .and_then(|s| s.host.as_deref()),
        };
        let route = self.config.open.route(target, source, from);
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
        if flow.start.asked.as_ref().is_some_and(|a| a.dry_run) {
            let host = self.servers.get(server).and_then(|s| s.host.as_deref());
            let answer = match dry_run(&self.config, flow, &t, host, &action) {
                Ok(done) => WireOpenAnswer::Done(done),
                Err(e) => WireOpenAnswer::Failed(e),
            };
            return self.open_answered(id, answer);
        }
        match action {
            OpenAction::Run { argv, placement } => {
                let argv = expand_open_argv(&argv, &t, Some(source.0));
                let placement = placement.overlaid(&flow.start.over);
                let fallback = CommandTarget::Split(SplitAxis::Horizontal);
                self.open_spawn(id, WireOpenAction::Run, Some(argv), &placement, fallback);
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
                    host: self.servers.get(flow.server).and_then(|s| s.host.clone()),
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
        // The desktop and the clipboard are the user's own. A program reaches them only while
        // its session is on screen (ADR-0039), and the window may have left since the ask came:
        // an `rpc` rule waited for its pane, or a Lua opener for the user.
        if matches!(builtin, Builtin::Desktop | Builtin::Yank)
            && let Some(flow) = self.open_flows.get(&id)
            && flow.start.program.is_some()
            && !flow.shown_in(self.servers.shown, &self.session_name)
        {
            let what = match builtin {
                Builtin::Desktop => "opened on the desktop",
                _ => "copied",
            };
            let msg = format!("not {what}: the window went to another session meanwhile");
            return self.open_failed(id, msg);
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
                        if let Some(flow) = self.open_flows.get_mut(&id) {
                            flow.argv = vec![URL_OPENER.to_string(), address.clone()];
                        }
                        self.effects.push(PlatformEffect::OpenUrl(address));
                        self.open_toast(id, "Opened URL");
                        self.open_done(id, WireOpenAction::Desktop, None);
                    }
                    Err(e) => self.open_failed(id, e),
                }
            }
            Builtin::Yank => {
                let text = match t.kind {
                    TargetKind::Uri => t.uri.clone(),
                    TargetKind::File | TargetKind::Dir => t.location(),
                };
                // A program asked: whoever is selecting text goes on selecting. The toast stays,
                // since nothing else on screen says that the clipboard changed.
                let program = self
                    .open_flows
                    .get(&id)
                    .is_some_and(|f| f.start.program.is_some());
                self.finish_yank(text, !program);
                self.open_done(id, WireOpenAction::Yank, None);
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
                let asked_editor = flow.start.asked.as_ref().and_then(|a| a.editor);
                self.request_on(
                    server,
                    WireRequest::OpenInEditor {
                        pane: asked_editor.unwrap_or(source),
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

    /// The answer for a file that goes to the editor an earlier target of the same `iskra open`
    /// started, which does not take files yet: the asker waits for it. `None` when no such
    /// editor was named.
    fn open_awaited_editor(&self, id: u64) -> Option<WireOpenAnswer> {
        let flow = self.open_flows.get(&id)?;
        flow.start.asked.as_ref()?.editor?;
        let rule_focus = match &flow.action {
            Some(OpenAction::Use { placement, .. }) => placement.focus,
            _ => None,
        };
        Some(WireOpenAnswer::EditorStarting {
            rule: flow.rule_label.clone(),
            focus: flow.start.over.focus.or(rule_focus).unwrap_or(true),
        })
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
        self.open_spawn(id, WireOpenAction::Editor, Some(argv), &placement, fallback);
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
            WireOpenAction::Cd,
            None,
            &placement,
            CommandTarget::Split(SplitAxis::Horizontal),
        );
    }

    /// Start `argv` (the shell when `None`) in a new pane, as `placement` says.
    fn open_spawn(
        &mut self,
        id: u64,
        action: WireOpenAction,
        argv: Option<Vec<String>>,
        placement: &Placement,
        fallback: CommandTarget,
    ) {
        let Some(flow) = self.open_flows.get_mut(&id) else {
            return;
        };
        let Some(t) = flow.target.as_ref() else {
            return;
        };
        let site = SpawnSite::of(&flow.sessions, Some(flow.start.source));
        let where_to = placement.target.unwrap_or(fallback);
        if where_to == CommandTarget::Popup {
            let kept = flow.start.program.and_then(|p| p.keep_popup);
            let shown = |s: &SessionOverview| s.floating.as_ref().map(|p| p.id) == kept;
            if kept.is_some() && flow.sessions.iter().any(shown) {
                let msg = "the popup shows an earlier one of these targets and opening another \
                           would close it; pick another placement (--right, --down, --tab)";
                return self.open_failed(id, msg.to_string());
            }
            // A new popup takes the place of the one that is open, and the program in it ends:
            // it may be the editor itself, with changes not saved. `replace_popup = false`
            // refuses.
            if !self.config.open.replace_popup && popup_is_open(&flow.sessions, &site) {
                return self.open_failed(id, "close the popup first".to_string());
            }
        }
        flow.placement = Some(where_to);
        flow.argv = argv.clone().unwrap_or_default();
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
    fn open_reused(&mut self, id: u64, action: WireOpenAction, pane: PaneId, title: &str) {
        let Some(flow) = self.open_flows.get_mut(&id) else {
            return;
        };
        flow.reused = true;
        let program = flow.start.program.is_some();
        let rule_focus = match &flow.action {
            Some(OpenAction::Use { placement, .. }) => placement.focus,
            Some(OpenAction::Rpc { focus, .. }) => *focus,
            _ => None,
        };
        let focus = flow.start.over.focus.or(rule_focus).unwrap_or(true);
        let server = flow.server;
        let session = session_of(&flow.sessions, pane).map(str::to_string);
        if program {
            // What a program asked for does not take the window to another session, and ends
            // nothing the user is doing in this one (a selection, a switch on its way): the
            // server is told of the focus, as `iskra open` told it before the window routed
            // for it. Under a popup, which keeps the focus, the tab below turns to the pane.
            // The focus goes out before the answer, so the asker finds it moved.
            let on_screen =
                server == self.servers.shown && session.as_deref() == Some(&*self.session_name);
            if focus && on_screen {
                self.send_focus_pane(pane);
            }
            return self.open_done(id, action, Some(pane));
        }
        self.open_toast(id, title);
        self.open_done(id, action, Some(pane));
        if let Some(session) = session.filter(|_| focus) {
            self.focus_pane_on(server, &session, pane);
        }
    }

    /// Say `title` with the target, unless a Lua run or `iskra open` asked (they say what they
    /// want themselves).
    fn open_toast(&mut self, id: u64, title: &str) {
        let Some(flow) = self.open_flows.get(&id) else {
            return;
        };
        if flow.start.waiter.is_some() || flow.start.asked.is_some() {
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
            Ok(OpenerOutcome::Handled(pane)) => self.open_done(id, WireOpenAction::Lua, pane),
            Ok(OpenerOutcome::Route(action)) => self.open_carry_out(id, action),
        }
    }

    fn open_done(&mut self, id: u64, action: WireOpenAction, pane: Option<PaneId>) {
        let Some(flow) = self.open_flows.remove(&id) else {
            return;
        };
        if let Some(asked) = flow.start.asked {
            let done = WireOpenDone {
                rule: flow.rule_label,
                action,
                placement: flow.placement.map(Into::into),
                pane,
                argv: flow.argv,
                reused: flow.reused,
            };
            self.answer_open_ask(flow.server, asked.id, WireOpenAnswer::Done(done));
        } else if let Some(task) = flow.start.waiter {
            let report = OpenReport {
                rule: flow.rule_label,
                action: action.as_str().to_string(),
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
        if let Some(asked) = flow.start.asked {
            self.answer_open_ask(flow.server, asked.id, WireOpenAnswer::Failed(message));
            return self.request_redraw();
        }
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

/// Whether `path`, which `iskra open` says a target names, is one a rule may see: absolute, of a
/// sane length and with no control characters, as a clicked path is after the server found it.
fn check_asked_path(path: &str) -> Result<(), String> {
    if !path.starts_with('/') {
        return Err("the path is not absolute".to_string());
    }
    if path.len() > MAX_TARGET_BYTES {
        return Err(format!("target is longer than {MAX_TARGET_BYTES} bytes"));
    }
    if path.chars().any(char::is_control) {
        return Err("target has control characters in it".to_string());
    }
    Ok(())
}

/// What `action` would do with `t` in `flow`, for `iskra open --dry-run`: the rule, the pane an
/// `open` or `rpc` method would reach, or where a new pane would go and what it would run. As in
/// the CLI's own dry run, no Neovim is looked for and no Lua opener runs.
fn dry_run(
    config: &iskra_config::Config,
    flow: &OpenFlow,
    t: &ResolvedTarget,
    host: Option<&str>,
    action: &OpenAction,
) -> Result<WireOpenDone, String> {
    let source = flow.start.source;
    let over = &flow.start.over;
    let done = |action, placement: Option<CommandTarget>, argv| WireOpenDone {
        rule: flow.rule_label.clone(),
        action,
        placement: placement.map(Into::into),
        pane: None,
        argv,
        reused: false,
    };
    let reached = |action, pane| WireOpenDone {
        pane: Some(pane),
        reused: true,
        ..done(action, None, Vec::new())
    };
    let side = CommandTarget::Split(SplitAxis::Horizontal);
    let editor = |placement: &Placement| {
        let where_to = placement
            .overlaid(over)
            .target
            .unwrap_or(config.editor.target);
        let argv = config.editor.command_for(&t.path, t.line, t.col);
        done(WireOpenAction::Editor, Some(where_to), argv)
    };
    match action {
        OpenAction::Run { argv, placement } => {
            let where_to = placement.overlaid(over).target.unwrap_or(side);
            let argv = expand_open_argv(argv, t, Some(source.0));
            Ok(done(WireOpenAction::Run, Some(where_to), argv))
        }
        OpenAction::Use { builtin, placement } => match builtin {
            Builtin::Editor if over.target.is_none() => {
                match find_rpc_pane(&flow.sessions, source, "open", RpcScope::Tab) {
                    Some(pane) => Ok(reached(WireOpenAction::Editor, pane)),
                    None => Ok(editor(placement)),
                }
            }
            Builtin::Editor | Builtin::EditorSpawn => Ok(editor(placement)),
            Builtin::Cd if t.kind == TargetKind::Uri => {
                Err(format!("cannot cd to an address: {}", t.uri))
            }
            Builtin::Cd => {
                let where_to = placement.overlaid(over).target.unwrap_or(side);
                Ok(done(WireOpenAction::Cd, Some(where_to), Vec::new()))
            }
            Builtin::Desktop => {
                if t.kind != TargetKind::Uri
                    && let Some(host) = host
                {
                    return Err(format!(
                        "{} is a file of {host}, not of this desktop",
                        t.path
                    ));
                }
                let argv = vec![URL_OPENER.to_string(), desktop_address(t)?];
                Ok(done(WireOpenAction::Desktop, None, argv))
            }
            Builtin::Yank => Ok(done(WireOpenAction::Yank, None, Vec::new())),
        },
        OpenAction::Rpc {
            method,
            scope,
            fallback,
            ..
        } => match find_rpc_pane(&flow.sessions, source, method, *scope) {
            Some(pane) => Ok(reached(WireOpenAction::Rpc, pane)),
            None => match fallback {
                Some(f) => dry_run(config, flow, t, host, f),
                None => Err(format!("no pane here serves the `{method}` method")),
            },
        },
        OpenAction::Lua(opener) => Ok(done(WireOpenAction::Lua, None, vec![opener.clone()])),
    }
}
