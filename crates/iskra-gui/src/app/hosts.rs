//! The servers of one window (ADR-0029): talking to each, losing and regaining them, and moving
//! the window between them. A session of one server is on screen at a time; the sidebar, the
//! attention queue and the Inbox cover them all.

use std::collections::HashSet;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::time::{Duration, Instant};

use iskra_lua::Resume;
use iskra_proto::{
    AttentionItem, ClientMsg, HostRequestId, PROTOCOL_VERSION, PaneId, RequestId, ServerMsg,
    WireHostOp, WireImageEncoding, WireMailDelivery, WireReply, WireRequest, WireViewport,
};

use super::{
    ATTENTION_WAIT, AppCore, AttentionCollect, PendingRequest, PendingSwitch,
    compute_event_filters, server_config_msg,
};
use crate::agent_cli::CliRunner;
use crate::client::ServerClient;
use crate::inbox::InboxInputMode;
use crate::palette::ModalOrigin;
use crate::platform::PlatformEffect;
use crate::servers::{LinkState, ServerId, TunnelError, TunnelReady, retry_delay};
use crate::sidebar::ServerSessions;

/// Whether a message is about the session on screen, or is taken from any server the window
/// talks to (ADR-0029, point 12).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// Dropped unless it came from the shown server.
    Shown,
    /// Handled whichever server sent it.
    Any,
}

/// Sorts every message. Every variant is listed, with no catch-all, so a new one has to choose.
pub fn delivery(msg: &ServerMsg) -> Delivery {
    use Delivery::{Any, Shown};
    match msg {
        ServerMsg::Welcome { .. }
        | ServerMsg::Inventory(_)
        | ServerMsg::Error { .. }
        | ServerMsg::Ok
        | ServerMsg::OverviewUpdate(_)
        | ServerMsg::Event(_)
        | ServerMsg::AttentionQueue(_)
        | ServerMsg::Reply { .. }
        | ServerMsg::CapturedText { .. }
        | ServerMsg::SendRefused { .. }
        | ServerMsg::CommandFinished { .. }
        | ServerMsg::HostRequest { .. }
        | ServerMsg::AgentNotices { .. }
        // Answered whichever server asks: the asker waits for it.
        | ServerMsg::OpenAsk { .. }
        | ServerMsg::Attached { .. } => Any,
        ServerMsg::LayoutUpdate(_)
        | ServerMsg::FrameUpdate(_)
        | ServerMsg::ImageData(_)
        | ServerMsg::ImageDrop { .. }
        | ServerMsg::Sessions(_)
        | ServerMsg::PaneCreated { .. }
        | ServerMsg::FocusMoved { .. }
        | ServerMsg::FocusEdge { .. }
        | ServerMsg::PaneNotes { .. }
        | ServerMsg::WaitResult { .. }
        | ServerMsg::EditorCandidates { .. }
        | ServerMsg::ClipboardSet { .. }
        | ServerMsg::DesktopNotification { .. }
        | ServerMsg::ProgressReport { .. }
        | ServerMsg::Bell { .. }
        | ServerMsg::HyperlinkUri { .. }
        | ServerMsg::SearchResults { .. }
        | ServerMsg::ExtractedText { .. }
        | ServerMsg::CommandOutputRange { .. }
        | ServerMsg::SessionClosed { .. }
        | ServerMsg::WatchEnded { .. }
        | ServerMsg::ConfigReloaded
        | ServerMsg::UiPromptRequest { .. }
        | ServerMsg::UiPromptCancel { .. }
        | ServerMsg::UiPromptResponse { .. }
        | ServerMsg::HumanQuestionAnswered { .. }
        | ServerMsg::MailReply { .. }
        | ServerMsg::PaneRpcRequest { .. }
        | ServerMsg::PaneRpcCancel { .. }
        | ServerMsg::PaneRpcEnded { .. } => Shown,
    }
}

/// `iskra connect-host` / `disconnect-host` waiting for the window to do it.
#[derive(Debug, Clone, Copy)]
pub struct WaitingHostRequest {
    id: HostRequestId,
    server: ServerId,
    op: WireHostOp,
    /// It came while an attempt to reach the host was under way. The command may have logged in
    /// since that attempt started, so its failure says nothing yet: one more is made.
    mid_attempt: bool,
}

impl AppCore {
    // ---- Talking to servers ----------------------------------------------------------------

    /// Send `msg` to the shown server. A server that is not connected takes nothing: input to
    /// a lost server goes nowhere, never to another one.
    pub(super) fn send(&mut self, msg: &ClientMsg) {
        let shown = self.servers.shown;
        self.send_to(shown, msg);
    }

    /// Send `msg` to `server`; `false` when it is not connected.
    pub(super) fn send_to(&mut self, server: ServerId, msg: &ClientMsg) -> bool {
        self.servers
            .client_mut(server)
            .is_some_and(|c| c.send(msg).is_ok())
    }

    /// The host of the shown server, when it is not on this machine: in the window title, and
    /// where local files and context files cannot reach.
    pub fn shown_host(&self) -> Option<&str> {
        self.servers.shown().and_then(|s| s.host.as_deref())
    }

    /// The connection of `server` the platform watches (`PlatformEffect::WatchServer`).
    pub fn server_fd(&self, server: ServerId) -> Option<RawFd> {
        self.servers
            .get(server)?
            .client
            .as_ref()
            .map(|c| c.as_fd().as_raw_fd())
    }

    /// How `iskra` CLI work for `server` runs, while `server` is connected.
    pub fn runner(&self, server: ServerId) -> Option<&CliRunner> {
        self.servers
            .get(server)
            .filter(|s| s.is_up())?
            .runner
            .as_ref()
    }

    /// Send a request to `server` whose answer nobody waits for.
    pub(super) fn request_unanswered(&mut self, server: ServerId, request: WireRequest) {
        let id = self.new_request_id(server);
        self.send_to(server, &ClientMsg::Request { id, request });
    }

    /// `server`'s connection is readable: handle everything it sent. Returns `false` once the
    /// connection is finished, so the platform stops watching it. The home server's ending ends
    /// the window (`exit`); another's is a lost server, tried again later.
    pub fn read_server(&mut self, server: ServerId) -> bool {
        let ipc_t0 = self.debug_render.then(Instant::now);
        self.incoming.clear();
        let Some(client) = self.servers.client_mut(server) else {
            return false;
        };
        match client.read_messages(&mut self.incoming) {
            Ok(eof) => {
                let mut msgs = std::mem::take(&mut self.incoming);
                let count = msgs.len();
                for msg in msgs.drain(..) {
                    // Only an error can close the connection it came on (a refused version);
                    // what follows it is then not read. Frames take no lookup here.
                    let error = matches!(msg, ServerMsg::Error { .. });
                    self.handle_server_msg(server, msg);
                    if error && self.servers.get(server).is_none_or(|s| s.client.is_none()) {
                        break;
                    }
                }
                self.incoming = msgs;
                if let Some(t0) = ipc_t0 {
                    self.last_ipc_ms += t0.elapsed().as_secs_f64() * 1000.0;
                    self.last_ipc_msgs += count;
                }
                if eof {
                    self.connection_ended(server, None);
                    return false;
                }
                self.servers.get(server).is_some_and(|s| s.client.is_some())
            }
            // A daemon that dies with our frames unread resets the connection instead of
            // closing it, so this is how a crash usually arrives.
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::ConnectionReset
                        | io::ErrorKind::BrokenPipe
                        | io::ErrorKind::UnexpectedEof
                ) =>
            {
                self.connection_ended(server, Some(&err));
                false
            }
            Err(err) => {
                let socket = self
                    .servers
                    .get(server)
                    .and_then(|s| s.socket.clone())
                    .unwrap_or_default();
                eprintln!(
                    "iskra-gui: IPC error on {}: {err} (protocol mismatch with running iskra-server?)",
                    socket.display()
                );
                if server == ServerId::HOME {
                    self.exit_error = true;
                    self.exit = true;
                } else {
                    self.server_lost(server, err.to_string());
                }
                false
            }
        }
    }

    /// Write what is queued for `server` now that its socket is writable. `false` once the
    /// connection is finished.
    pub fn flush_server(&mut self, server: ServerId) -> bool {
        let Some(client) = self.servers.client_mut(server) else {
            return false;
        };
        if !client.has_pending_writes() {
            return true;
        }
        match client.flush() {
            Ok(()) => true,
            Err(err) => {
                self.server_write_failed(server, &err);
                false
            }
        }
    }

    /// Write what is queued for `server` now; a failure surfaces at the loop's next flush.
    pub(super) fn flush_now(&mut self, server: ServerId) {
        if let Some(client) = self.servers.client_mut(server) {
            let _ = client.flush();
        }
    }

    /// Write what is queued for every server, once per loop iteration.
    pub fn flush_servers(&mut self) {
        for id in self.servers.ids() {
            let failed = match self.servers.client_mut(id) {
                Some(client) => client.flush().err(),
                None => None,
            };
            if let Some(err) = failed {
                self.server_write_failed(id, &err);
            }
        }
    }

    /// Writing to `server` failed, which ends its connection like a failed read does.
    pub fn server_write_failed(&mut self, server: ServerId, err: &io::Error) {
        self.connection_ended(server, Some(err));
    }

    fn connection_ended(&mut self, server: ServerId, err: Option<&io::Error>) {
        if server != ServerId::HOME {
            let reason = match err {
                Some(e) => format!("lost ({e})"),
                None => "lost".to_string(),
            };
            self.server_lost(server, reason);
            return;
        }
        if !self.detach_requested && !self.exit {
            let socket = self
                .servers
                .home()
                .and_then(|s| s.socket.clone())
                .unwrap_or_default();
            self.report_server_gone(&socket, err);
            self.exit_error = true;
        }
        self.exit = true;
    }

    // ---- Hosts -------------------------------------------------------------------------------

    /// `[remote] hosts` are connected by a window whose home is this machine; one started by
    /// `iskra remote <host>` has that host alone, unless asked for more (ADR-0029, point 17).
    pub(super) fn uses_config_hosts(&self) -> bool {
        self.servers.home().is_some_and(|h| h.host.is_none())
    }

    /// Add `host` to the window's servers and start reaching it.
    pub(super) fn add_host(&mut self, host: String, from_config: bool) -> ServerId {
        let id = self.servers.add(host.clone(), from_config);
        self.effects
            .push(PlatformEffect::OpenTunnel { server: id, host });
        self.sync_sidebar_overview();
        id
    }

    /// `connect_host`: show `host`'s sessions too, unless the window has it already.
    pub fn connect_host(&mut self, host: &str) {
        let host = host.trim();
        if host.is_empty() || host.starts_with('-') {
            self.show_toast("Connect host", "not a host", Duration::from_secs(2));
            return;
        }
        if let Some(id) = self.servers.find_host(host) {
            let down = self
                .servers
                .get(id)
                .is_some_and(|s| matches!(s.state, LinkState::Down { .. }));
            if down {
                self.reconnect_now(id);
            } else {
                let body = format!("{host} is already in this window");
                self.show_toast("Connect host", body, Duration::from_secs(2));
            }
            return;
        }
        self.add_host(host.to_string(), false);
        self.show_toast("Connecting", host.to_string(), Duration::from_millis(1600));
    }

    /// `disconnect_host`: stop showing `server`. The shown one is left for the home server
    /// first, and dropped once the window shows that (ADR-0029, point 8).
    pub fn disconnect_host(&mut self, server: ServerId) {
        if server == ServerId::HOME {
            self.show_toast(
                "Disconnect host",
                "this window's own server stays",
                Duration::from_secs(2),
            );
            return;
        }
        if server != self.servers.shown {
            self.remove_server(server);
            return;
        }
        self.pending_disconnect = Some(server);
        let home = self.servers.home();
        // Its sessions are known only while the sidebar has been asking: without them the last
        // one shown is tried, and `main` if that is gone.
        let known: Vec<&str> = home
            .map(|h| h.overview.iter().map(|s| s.name.as_str()).collect())
            .unwrap_or_default();
        let last = home.and_then(|h| h.last_session.clone());
        let (session, create) = match last {
            Some(name) if known.is_empty() || known.contains(&name.as_str()) => (name, false),
            _ => match known.first() {
                Some(name) => (name.to_string(), false),
                None => ("main".to_string(), true),
            },
        };
        self.show_session_on(ServerId::HOME, session, create, None, None);
    }

    /// `iskra connect-host` / `disconnect-host` asked, through the home server, for what
    /// `connect_host` / `disconnect_host` do. The answer goes back once the host is connected or
    /// gone. Taken only from a home server on this machine: a program on another host must not
    /// make this window run `ssh` (ADR-0029, point 17).
    pub(super) fn host_requested(
        &mut self,
        from: ServerId,
        id: HostRequestId,
        host: &str,
        op: WireHostOp,
    ) {
        let host = host.trim();
        if from != ServerId::HOME || !self.uses_config_hosts() {
            let error = "this window takes hosts from its own machine only".to_string();
            self.host_request_done(from, id, Some(error));
            return;
        }
        if op == WireHostOp::Connect {
            let state = self
                .servers
                .find_host(host)
                .and_then(|s| self.servers.get(s))
                .map(|s| (s.id, s.welcomed, s.state.clone()));
            match state {
                Some((srv, true, LinkState::Up)) if self.pending_disconnect != Some(srv) => {
                    self.host_request_done(from, id, None);
                    return;
                }
                Some((_, _, LinkState::Up | LinkState::Connecting)) => {}
                Some((_, _, LinkState::Down { .. })) | None => self.connect_host(host),
            }
            let Some(server) = self.servers.find_host(host) else {
                self.host_request_done(from, id, Some(format!("`{host}` is not a host")));
                return;
            };
            self.host_requests.push(WaitingHostRequest {
                id,
                server,
                op,
                mid_attempt: matches!(state, Some((_, _, LinkState::Connecting))),
            });
            return;
        }
        let Some(server) = self.servers.find_host(host) else {
            self.host_request_done(from, id, Some(format!("{host} is not in this window")));
            return;
        };
        self.host_requests.push(WaitingHostRequest {
            id,
            server,
            op,
            mid_attempt: false,
        });
        self.disconnect_host(server);
    }

    fn host_request_done(&mut self, to: ServerId, id: HostRequestId, error: Option<String>) {
        self.send_to(to, &ClientMsg::HostRequestDone { id, error });
    }

    /// Answer the requests to `op` `server` that were waiting for this.
    pub(super) fn answer_host_requests(
        &mut self,
        server: ServerId,
        op: WireHostOp,
        error: Option<&str>,
    ) {
        let done: Vec<HostRequestId> = self
            .host_requests
            .extract_if(.., |r| r.server == server && r.op == op)
            .map(|r| r.id)
            .collect();
        for id in done {
            self.host_request_done(ServerId::HOME, id, error.map(str::to_string));
        }
    }

    /// Forget `server`: close its connection and everything the window kept about it.
    pub(super) fn remove_server(&mut self, server: ServerId) {
        let Some(gone) = self.servers.remove(server) else {
            return;
        };
        if gone.client.is_some() {
            self.effects.push(PlatformEffect::UnwatchServer(server));
        }
        drop(gone);
        self.forget_server_state(server);
        self.themes.forget_server(server);
        // Kept while it is only lost, so "last pane" still leads back once it answers again.
        self.focus_history.forget_server(server);
        if self.pending_disconnect == Some(server) {
            self.pending_disconnect = None;
        }
        self.sync_sidebar_overview();
        self.apply_inbox_parts();
        self.answer_host_requests(server, WireHostOp::Disconnect, None);
        self.answer_host_requests(server, WireHostOp::Connect, Some("it was disconnected"));
    }

    /// What the window kept about `server`'s panes and runs, when its connection goes.
    fn forget_server_state(&mut self, server: ServerId) {
        if self
            .pending_switch
            .as_ref()
            .is_some_and(|p| p.server == server)
        {
            self.pending_switch = None;
            if self.pending_disconnect != Some(server) {
                self.cancel_pending_disconnect("the host to show in its place was lost");
            }
            // It may have come back while the window waited to leave it.
            self.reattach_shown_if_ready();
        }
        self.agent_seen.retain(|(s, _), _| *s != server);
        self.close_agent_notices(|n| n.server == server);
        if self.project_list_pending == Some(server) {
            self.project_list_pending = None;
        }
        self.project_known_sessions.remove(&server);
        if matches!(
            self.modal.as_ref().map(|m| &m.origin),
            Some(
                ModalOrigin::ConfirmClose { server: s, .. }
                    | ModalOrigin::CloseSession { server: s, .. }
                    | ModalOrigin::OpenProject { server: s, .. }
            ) if *s == server
        ) {
            self.modal = None;
            self.request_redraw();
        }
        // What the shown server asked for: its answer has nowhere to go.
        if server == self.servers.shown
            && matches!(
                self.modal.as_ref().map(|m| &m.origin),
                Some(ModalOrigin::Remote(_))
            )
        {
            self.modal = None;
            self.request_redraw();
        }
        if self.preview_captured.is_some_and(|((s, _), _)| s == server) {
            self.preview_captured = None;
        }
        if let Some(c) = self.attention_collect.as_mut() {
            c.waiting.retain(|&s| s != server);
            if c.waiting.is_empty() {
                self.finish_attention_jump();
            }
        }
        // Runs of Lua actions that belong to it end: nothing they ask will be answered.
        let tasks: Vec<_> = self
            .lua_task_server
            .iter()
            .filter(|(_, s)| **s == server)
            .map(|(t, _)| *t)
            .collect();
        for task in tasks {
            self.lua_task_server.remove(&task);
            let waiting: Vec<RequestId> = self
                .pending_requests
                .iter()
                .filter(|(_, r)| **r == PendingRequest::Lua(task))
                .map(|(id, _)| *id)
                .collect();
            for id in waiting {
                self.pending_requests.remove(&id);
                self.resume_lua(
                    task,
                    Resume::Reply(WireReply::Error {
                        message: "its host is gone".to_string(),
                    }),
                );
            }
        }
        self.drop_server_opens(server);
        let shown = self.servers.shown;
        self.pending_requests.retain(|_, r| match r {
            PendingRequest::AgentSend {
                server: s, notes, ..
            } if *s == server => {
                if *s == shown
                    && let Some(n) = notes
                {
                    self.notes_sending.remove(&n.source);
                }
                false
            }
            PendingRequest::QueryInbox(s)
            | PendingRequest::InboxAction(s, _)
            | PendingRequest::Close(s, _)
            | PendingRequest::SwitchSession(s)
            | PendingRequest::SwitchShown(s)
            | PendingRequest::SpawnCommand(s)
            | PendingRequest::SetSessionCwd(s)
            | PendingRequest::SearchHistory(s, _)
            | PendingRequest::DeleteFromHistory(s, _)
            | PendingRequest::HistorySplit { server: s, .. } => *s != server,
            PendingRequest::Open(id, _) => self.open_flows.contains_key(id),
            _ => true,
        });
        // A search does not wait for it.
        self.ask_history();
        self.request_redraw();
    }

    /// `iskra remote <host> --detach --batch` finished for `server`: connect to its forward, or
    /// say why not and try again later (or stop retrying on a protocol mismatch).
    pub fn tunnel_opened(&mut self, server: ServerId, result: Result<TunnelReady, TunnelError>) {
        let Some(srv) = self.servers.get(server) else {
            // Disconnected meanwhile. A batch master ends by itself once idle.
            return;
        };
        if srv.client.is_some() {
            return;
        }
        let ready = match result {
            Ok(ready) => ready,
            Err(TunnelError::ProtocolMismatch(reason)) => {
                return self.server_refused(server, reason);
            }
            Err(TunnelError::Unreachable(reason)) => return self.reach_failed(server, reason),
        };
        let client = match ServerClient::connect(&ready.socket) {
            Ok(c) => c,
            Err(e) => {
                let reason = format!("cannot connect to {}: {e}", ready.socket.display());
                return self.reach_failed(server, reason);
            }
        };
        self.install_connection(server, client, ready);
    }

    /// Start talking to `server` on its new connection.
    fn install_connection(&mut self, server: ServerId, client: ServerClient, ready: TunnelReady) {
        let filters = self.event_filters_for(server);
        let wanted = self.overview_subscribed;
        let Some(srv) = self.servers.get_mut(server) else {
            return;
        };
        srv.client = Some(client);
        srv.socket = Some(ready.socket);
        srv.runner = Some(CliRunner::Remote(ready.target));
        srv.state = LinkState::Up;
        srv.attempts = 0;
        srv.event_filters = filters.clone();
        srv.overview_subscribed = wanted;
        srv.agent_notices = true;
        let refresh = self.reported_refresh_mhz;
        self.send_to(
            server,
            &ClientMsg::Hello {
                protocol_version: PROTOCOL_VERSION,
            },
        );
        self.send_to(server, &ClientMsg::IdentifyWindow);
        let focused = self.focused;
        self.send_to(server, &ClientMsg::WindowFocus { focused });
        // Another host's pixels cross a network: compressed before the first frame brings any
        // (ADR-0028).
        self.send_to(
            server,
            &ClientMsg::SetImageEncoding {
                encoding: WireImageEncoding::Zstd,
            },
        );
        if refresh != 0 {
            self.send_to(
                server,
                &ClientMsg::DisplayRefresh {
                    millihertz: refresh,
                },
            );
        }
        self.send_to(
            server,
            &ClientMsg::SubscribeEvents {
                enabled: true,
                session: None,
                filters,
            },
        );
        if wanted {
            self.send_to(server, &ClientMsg::SubscribeOverview { enabled: true });
        } else if self.focus_history.knows(server) {
            // Some of its panes may have closed meanwhile.
            self.send_to(server, &ClientMsg::GetOverview);
        }
        self.effects.push(PlatformEffect::WatchServer(server));
        self.refresh_inbox_on(server);
        // The shown server came back: show the session it showed unless the user already asked
        // to move somewhere else (in which case we only reattach if that switch is refused).
        if server == self.servers.shown {
            if self
                .servers
                .get(server)
                .and_then(|s| s.last_session.as_ref())
                .is_none()
            {
                let label = self
                    .servers
                    .get(server)
                    .map_or_else(String::new, |s| s.label().to_string());
                self.shown_notice = Some(format!("{label} has no sessions"));
                self.request_redraw();
            } else {
                self.reattach_shown_if_ready();
            }
        }
        self.sync_sidebar_overview();
    }

    /// When the shown server is connected again while showing a notice and no other switch is in
    /// flight, ask it for the session it last showed.
    pub(super) fn reattach_shown_if_ready(&mut self) {
        if self.shown_notice.is_none() || self.pending_switch.is_some() {
            return;
        }
        let server = self.servers.shown;
        let Some((up, label, Some(session))) = self
            .servers
            .get(server)
            .map(|s| (s.is_up(), s.label().to_string(), s.last_session.clone()))
        else {
            return;
        };
        if !up {
            return;
        }
        self.configure_server(server);
        self.shown_notice = Some(format!("{label}: reconnected, asking for {session}…"));
        let viewport = self.viewport();
        self.send_switch_request(server, session, false, None, viewport);
        self.request_redraw();
    }

    /// Reaching `server` failed with `reason`: try again after a while. The first failure is
    /// said in a toast; later ones only in the sidebar.
    fn reach_failed(&mut self, server: ServerId, reason: String) {
        let Some(srv) = self.servers.get_mut(server) else {
            return;
        };
        srv.attempts += 1;
        let first = srv.attempts == 1;
        let label = srv.label().to_string();
        srv.state = LinkState::Down {
            reason: reason.clone(),
            retry_at: Some(Instant::now() + retry_delay(srv.attempts)),
        };
        let mut again = false;
        for r in &mut self.host_requests {
            if r.server == server {
                again |= std::mem::take(&mut r.mid_attempt);
            }
        }
        if again {
            self.reconnect_now(server);
            return;
        }
        self.answer_host_requests(server, WireHostOp::Connect, Some(&reason));
        if first {
            self.show_toast(
                format!("Cannot reach {label}"),
                reason,
                Duration::from_secs(5),
            );
        }
        self.sync_sidebar_overview();
    }

    /// `server`'s connection ended. Its sessions keep running on its host; the window tries to
    /// reach it again. When it is the one shown, the window keeps its last frames, dimmed, and
    /// takes no input for it meanwhile (ADR-0029, point 8).
    pub(super) fn server_lost(&mut self, server: ServerId, reason: String) {
        let Some(srv) = self.servers.get_mut(server) else {
            return;
        };
        if srv.client.take().is_some() {
            self.effects.push(PlatformEffect::UnwatchServer(server));
        }
        srv.forget_session_state();
        srv.configured = false;
        srv.attempts += 1;
        let label = srv.label().to_string();
        srv.state = LinkState::Down {
            reason: reason.clone(),
            retry_at: Some(Instant::now() + retry_delay(srv.attempts)),
        };
        // The window may have said already that it was sent.
        let unanswered = self.pending_requests.values().any(|r| match r {
            PendingRequest::AgentSend { server: s, .. } | PendingRequest::InboxAction(s, _) => {
                *s == server
            }
            _ => false,
        });
        self.forget_server_state(server);
        self.answer_host_requests(server, WireHostOp::Connect, Some(&reason));
        if server == self.servers.shown {
            self.shown_notice = Some(format!("{label} is gone · reconnecting…"));
            self.request_redraw();
        }
        self.show_toast(
            format!("Lost {label}"),
            if unanswered {
                "What you sent last may not have arrived. Its sessions keep running there; \
                 reconnecting."
            } else {
                "Its sessions keep running there; reconnecting."
            },
            Duration::from_secs(if unanswered { 8 } else { 4 }),
        );
        self.sync_sidebar_overview();
        self.apply_inbox_parts();
    }

    /// A server that answered our `Hello` with an error speaks another protocol version: it is
    /// listed with the reason and left alone (ADR-0029, point 21).
    pub(super) fn server_refused(&mut self, server: ServerId, message: String) {
        let Some(srv) = self.servers.get_mut(server) else {
            return;
        };
        if srv.client.take().is_some() {
            self.effects.push(PlatformEffect::UnwatchServer(server));
        }
        srv.forget_session_state();
        srv.configured = false;
        let label = srv.label().to_string();
        srv.state = LinkState::Down {
            reason: message.clone(),
            retry_at: None,
        };
        self.forget_server_state(server);
        if server == self.servers.shown {
            self.shown_notice = Some(format!("{label}: {message}"));
            self.request_redraw();
        }
        self.answer_host_requests(server, WireHostOp::Connect, Some(&message));
        self.show_toast(
            format!("{label} refused this window"),
            message,
            Duration::from_secs(6),
        );
        self.sync_sidebar_overview();
        self.apply_inbox_parts();
    }

    /// Try `server` again now instead of at its next retry.
    pub(super) fn reconnect_now(&mut self, server: ServerId) {
        let Some(srv) = self.servers.get_mut(server) else {
            return;
        };
        if srv.client.is_some() || srv.state == LinkState::Connecting {
            return;
        }
        let Some(host) = srv.host.clone() else {
            return;
        };
        srv.state = LinkState::Connecting;
        self.effects
            .push(PlatformEffect::OpenTunnel { server, host });
        self.sync_sidebar_overview();
    }

    /// Start the retries that are due.
    pub(super) fn retry_servers(&mut self, now: Instant) {
        let due: Vec<ServerId> = self
            .servers
            .iter()
            .filter(|s| matches!(s.state, LinkState::Down { retry_at: Some(at), .. } if at <= now))
            .map(|s| s.id)
            .collect();
        for id in due {
            self.reconnect_now(id);
        }
        if self
            .attention_collect
            .as_ref()
            .is_some_and(|c| now >= c.deadline)
        {
            self.finish_attention_jump();
        }
    }

    /// When the loop has to wake for a retry or a slow attention queue.
    pub(super) fn next_server_deadline(&self) -> Option<Instant> {
        let retry = self
            .servers
            .iter()
            .filter_map(|s| match s.state {
                LinkState::Down { retry_at, .. } => retry_at,
                _ => None,
            })
            .min();
        let attention = self.attention_collect.as_ref().map(|c| c.deadline);
        match (retry, attention) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// After a config reload: connect the hosts `[remote] hosts` gained, and drop the ones it
    /// lost (hosts added with `connect_host` stay).
    pub(super) fn sync_config_hosts(&mut self) {
        if !self.uses_config_hosts() {
            return;
        }
        let wanted = self.config.remote.hosts.clone();
        let dropped: Vec<ServerId> = self
            .servers
            .iter()
            .filter(|s| s.from_config && s.host.as_ref().is_some_and(|h| !wanted.contains(h)))
            .map(|s| s.id)
            .collect();
        for id in dropped {
            self.disconnect_host(id);
        }
        for host in wanted {
            match self.servers.find_host(&host) {
                Some(id) => {
                    if let Some(s) = self.servers.get_mut(id) {
                        s.from_config = true;
                    }
                }
                None => {
                    self.add_host(host, true);
                }
            }
        }
    }

    /// Give `server` this window's config the first time the window shows it: a remote daemon
    /// reads its own config on its host, so it gets the theme alone (ADR-0029, point 3).
    pub(super) fn configure_server(&mut self, server: ServerId) {
        let Some(srv) = self.servers.get_mut(server) else {
            return;
        };
        if srv.configured {
            return;
        }
        srv.configured = true;
        let remote = srv.host.is_some();
        self.themes.extend_global_to(server);
        let theme = self.themes.global(&self.config.theme, server);
        if let Some(msg) = server_config_msg(&self.config, Some(theme), remote) {
            self.send_to(server, &msg);
        }
        // A server that comes back may be a new process, which knows of none.
        let sessions: Vec<ClientMsg> = self
            .themes
            .sessions_of(server)
            .map(|(session, theme)| ClientMsg::SetTheme {
                session: Some(session.to_string()),
                theme: Some(theme.to_wire()),
            })
            .collect();
        for msg in sessions {
            self.send_to(server, &msg);
        }
    }

    /// The event filters for `server`'s connection: the baseline everywhere, and the ones
    /// `iskra.on` handlers want only on the shown server.
    pub(super) fn event_filters_for(&self, server: ServerId) -> Vec<String> {
        if server == self.servers.shown {
            compute_event_filters(self.lua.as_ref())
        } else {
            compute_event_filters(None)
        }
    }

    /// Subscribe each server to the events it is wanted for, where that changed.
    pub(super) fn sync_event_subscriptions(&mut self) {
        for id in self.servers.up() {
            let desired = self.event_filters_for(id);
            let changed = self
                .servers
                .get(id)
                .is_some_and(|s| s.event_filters != desired);
            if changed {
                if let Some(s) = self.servers.get_mut(id) {
                    s.event_filters = desired.clone();
                }
                self.send_to(
                    id,
                    &ClientMsg::SubscribeEvents {
                        enabled: true,
                        session: None,
                        filters: desired,
                    },
                );
            }
        }
    }

    // ---- Moving the window between servers -----------------------------------------------------

    /// Show `session` of `server`. On the shown server this is a session switch. On another the
    /// window asks that server first, with `focus` focused there before it answers, and moves
    /// only on its `Attached`; until then keys still go where they went (ADR-0029, point 7).
    /// `create` makes the session when it is missing; going to one that exists never does.
    pub fn show_session_on(
        &mut self,
        server: ServerId,
        session: String,
        create: bool,
        cwd: Option<String>,
        focus: Option<PaneId>,
    ) {
        if server == self.servers.shown && self.shown_notice.is_none() {
            self.cancel_pending_switch();
            if let Some(pane) = focus {
                self.send_focus_pane(pane);
            }
            self.switch_shown_server(session, create, cwd);
            return;
        }
        let viewport = self.viewport();
        let Some(target) = self.servers.get(server) else {
            return;
        };
        if !target.is_up() {
            let body = format!(
                "{} is {}",
                target.label(),
                target
                    .status()
                    .unwrap_or_else(|| "not connected".to_string())
            );
            self.show_toast("Not connected", body, Duration::from_secs(3));
            return;
        }
        if self
            .pending_switch
            .as_ref()
            .is_some_and(|p| p.server != server)
        {
            self.leave_pending_switch();
        }
        self.configure_server(server);
        if let Some(pane) = focus {
            // As a request, so a pane that is gone answers in its reply, not as a bare error
            // that would read as the switch refused.
            self.request_unanswered(server, WireRequest::FocusPane { pane });
        }
        self.send_switch_request(server, session, create, cwd, viewport);
    }

    /// Show another session of the server on screen. As a request, so that a refusal is told apart
    /// from other errors and shown.
    pub(super) fn switch_shown_server(
        &mut self,
        session: String,
        create: bool,
        cwd: Option<String>,
    ) {
        let server = self.servers.shown;
        let request = WireRequest::SwitchSession {
            session,
            create_if_missing: create,
            cwd,
            viewport: self.viewport(),
        };
        self.request_on(server, request, PendingRequest::SwitchShown(server));
    }

    /// Send a request-correlated `WireRequest::SwitchSession` to `server` and record it as
    /// `pending_switch`, so only its own `Reply` can complete or refuse the switch.
    fn send_switch_request(
        &mut self,
        server: ServerId,
        session: String,
        create: bool,
        cwd: Option<String>,
        viewport: WireViewport,
    ) {
        let id = self.new_request_id(server);
        let sent = self.send_to(
            server,
            &ClientMsg::Request {
                id,
                request: WireRequest::SwitchSession {
                    session: session.clone(),
                    create_if_missing: create,
                    cwd,
                    viewport,
                },
            },
        );
        if !sent {
            self.cancel_pending_disconnect("its host is not connected");
            return;
        }
        self.pending_switch = Some(PendingSwitch {
            id,
            server,
            session,
            create,
        });
        self.pending_requests
            .insert(id, PendingRequest::SwitchSession(server));
    }

    /// Handle the reply to a [`WireRequest::SwitchSession`] sent to `server`.
    pub(super) fn finish_switch_reply(
        &mut self,
        id: RequestId,
        server: ServerId,
        reply: WireReply,
    ) {
        if !self.pending_switch.as_ref().is_some_and(|p| p.id == id) {
            // Superseded by a newer switch or cancelled: ignore its reply. If it succeeded on
            // another server we are no longer moving to, its `Attached` will send `Leave`.
            return;
        }
        let Some(pending) = self.pending_switch.take() else {
            return;
        };
        match reply {
            WireReply::Ok => {
                // `ServerMsg::Attached`, notes, layout and frames follow immediately on `server`.
                self.complete_switch(server);
            }
            WireReply::Error { message } => {
                // Leaving a host for home, whose last session is gone: home's `main`.
                if server == ServerId::HOME && self.pending_disconnect.is_some() && !pending.create
                {
                    self.show_session_on(ServerId::HOME, "main".to_string(), true, None, None);
                    return;
                }
                self.cancel_pending_disconnect(&message);
                let label = self
                    .servers
                    .get(server)
                    .map_or_else(String::new, |s| s.label().to_string());
                if server == self.servers.shown && self.shown_notice.is_some() {
                    // The shown server came back without the session it showed.
                    if let Some(s) = self.servers.get_mut(server) {
                        s.forget_last_session();
                    }
                    self.reset_shown_state();
                    self.shown_notice = Some(format!("{label}: {} is gone", pending.session));
                } else {
                    if server != self.servers.shown {
                        // A superseded earlier switch to `server` may have attached it before
                        // this one was refused; ensure it does not stay attached.
                        self.send_to(server, &ClientMsg::Leave);
                    }
                    let body = format!("{label}: {message}");
                    self.show_toast("Not switched", body, Duration::from_secs(4));
                    self.reattach_shown_if_ready();
                }
            }
            _ => {
                self.cancel_pending_disconnect("unexpected reply to switch");
            }
        }
    }

    /// Give up a switch to another server without cancelling a pending disconnect (used when
    /// replacing it with a switch to a third server, which will still leave the shown one).
    fn leave_pending_switch(&mut self) {
        if let Some(p) = self.pending_switch.take()
            && p.server != self.servers.shown
        {
            self.send_to(p.server, &ClientMsg::Leave);
        }
    }

    /// Give up a switch still waiting for its answer because the user chose to stay on the shown
    /// server. A server other than the shown one is told to `Leave`, which it reads after the
    /// switch, so the window is attached there for a moment at most; any pending disconnect of
    /// the shown server is also cancelled so waiting `disconnect-host` commands do not hang.
    pub(super) fn cancel_pending_switch(&mut self) {
        self.leave_pending_switch();
        self.cancel_pending_disconnect("cancelled by a session switch");
    }

    /// Abandon a pending disconnect whose leave did not happen: answer waiting `disconnect-host`
    /// requests with `reason`, and release any `connect-host` that was waiting to see whether the
    /// host survived.
    pub(super) fn cancel_pending_disconnect(&mut self, reason: &str) {
        let Some(kept) = self.pending_disconnect.take() else {
            return;
        };
        self.answer_host_requests(kept, WireHostOp::Disconnect, Some(reason));
        let up = self
            .servers
            .get(kept)
            .is_some_and(|s| s.welcomed && s.state == LinkState::Up);
        if up {
            self.answer_host_requests(kept, WireHostOp::Connect, None);
        }
    }

    /// `server` answered the pending switch with `Attached`: it is the shown server from now
    /// on. The server the window came from is told to stop sending (`Leave`); what the window
    /// kept of its session goes.
    pub(super) fn complete_switch(&mut self, server: ServerId) {
        let old = self.servers.shown;
        if self
            .pending_switch
            .as_ref()
            .is_some_and(|p| p.server == server)
        {
            self.pending_switch = None;
        }
        if old != server {
            // A Copy Mode hold is the old server's: let go of it there, or the pane stays held
            // for this window when it comes back.
            for pane in std::mem::take(&mut self.held_views) {
                self.send_to(old, &ClientMsg::HoldView { pane, hold: false });
            }
            self.send_to(old, &ClientMsg::Leave);
            self.servers.shown = server;
            self.sidebar.shown = server;
            self.sync_event_subscriptions();
        }
        self.shown_notice = None;
        self.reset_shown_state();
        self.refresh_theme();
        // Attaching marks the window focused on that server, whatever it is.
        let focused = self.focused;
        self.send_to(server, &ClientMsg::WindowFocus { focused });
        if let Some(gone) = self.pending_disconnect
            && gone == old
            && old != server
        {
            self.remove_server(old);
        }
        self.request_redraw();
    }

    /// Drop everything about the session on screen: frames, layout, pane state, and modals
    /// and requests about its panes. Requests that finish anywhere (pastes to agents, the
    /// Inbox, Lua runs, closes) stay.
    pub(super) fn reset_shown_state(&mut self) {
        self.layout = None;
        self.frames.clear();
        self.pane_scrollbars.clear();
        self.pane_mouse_tracking.clear();
        self.pane_kitty_flags.clear();
        self.pane_placements.clear();
        self.pane_command_times.clear();
        self.images.clear();
        self.reply_notes.clear();
        self.notes_sending.clear();
        self.pending_note = None;
        self.pane_progress.clear();
        self.attention_tabs.clear();
        self.copy_mode = None;
        // Its pane is gone from view: nothing to let go of on the server shown now.
        self.held_views.clear();
        self.copy_mode_focus_pending = None;
        self.mouse_drag = None;
        self.mouse_captured_pane = None;
        self.pointer_buttons_down = 0;
        self.rename_tab = None;
        self.pane_pick = None;
        self.hovered_link = None;
        self.last_link_query = None;
        self.pending_hyperlink = None;
        self.yank_highlight = None;
        self.agent_send = None;
        self.pending_focus_moves.clear();
        self.resync_requested = false;
        self.pending_frame_ack = None;
        self.last_title.clear();
        self.focused_pane = None;
        self.text.prune_panes(&HashSet::new());
        self.pending_requests.retain(|_, r| {
            matches!(
                r,
                PendingRequest::AgentSend { .. }
                    | PendingRequest::Lua(_)
                    | PendingRequest::QueryInbox(_)
                    | PendingRequest::InboxAction(..)
                    | PendingRequest::Close(..)
                    | PendingRequest::SwitchSession(_)
                    | PendingRequest::SwitchShown(_)
                    | PendingRequest::Open(..)
            )
        });
        let about_old_panes = matches!(
            self.modal.as_ref().map(|m| &m.origin),
            Some(
                ModalOrigin::RenameTab(_)
                    | ModalOrigin::ReplyNote
                    | ModalOrigin::ReviewNotes(_)
                    | ModalOrigin::OutputHistory { .. }
                    | ModalOrigin::SendToAgent
                    | ModalOrigin::Remote(_)
            )
        );
        if about_old_panes {
            // A prompt of the old server was cancelled by it on `Leave`.
            self.modal = None;
        }
        self.modal_aside = None;
        self.held_prompts.clear();
        self.request_redraw();
    }

    // ---- What covers every server --------------------------------------------------------------

    /// Hand the sidebar every server's sessions, the window's own first.
    pub(super) fn sync_sidebar_overview(&mut self) {
        let parts = self
            .servers
            .iter()
            .map(|srv| ServerSessions {
                server: srv.id,
                host: srv.prefix().map(str::to_string),
                label: srv.label().to_string(),
                status: if srv.id == ServerId::HOME {
                    None
                } else {
                    srv.status()
                },
                sessions: srv.overview.clone(),
            })
            .collect();
        self.sidebar.shown = self.servers.shown;
        self.sidebar.set_overview(parts, &self.session_name);
        self.request_redraw();
    }

    /// Ask `server` for its part of the Inbox, unless an answer is on its way.
    pub(super) fn refresh_inbox_on(&mut self, server: ServerId) {
        let Some(srv) = self.servers.get_mut(server) else {
            return;
        };
        if !srv.is_up() || srv.inbox_pending {
            return;
        }
        srv.inbox_pending = true;
        self.request_on(
            server,
            WireRequest::QueryInbox,
            PendingRequest::QueryInbox(server),
        );
    }

    /// Show the merge of every server's part of the Inbox, and the badge for all of them.
    pub(super) fn apply_inbox_parts(&mut self) {
        let badge: usize = self
            .servers
            .iter()
            .filter_map(|s| s.inbox.as_ref())
            .map(|snap| {
                let unread = snap
                    .mail
                    .iter()
                    .filter(|m| !m.read || matches!(m.delivery, WireMailDelivery::Pending))
                    .count();
                snap.questions.len() + unread
            })
            .sum();
        let badge_changed = badge != self.inbox_badge_count;
        self.inbox_badge_count = badge;
        if let Some(inbox) = self.inbox.as_mut() {
            let answering = matches!(
                inbox.mode,
                InboxInputMode::AnswerText { .. } | InboxInputMode::ReplyMail { .. }
            );
            let still_there = inbox.apply_snapshots(
                self.servers
                    .iter()
                    .filter_map(|s| Some((s.id, s.prefix(), s.inbox.as_ref()?))),
            );
            if answering && !still_there {
                self.show_toast(
                    "Answer not sent",
                    "what you were answering is gone",
                    Duration::from_millis(2600),
                );
            }
            self.refresh_reply_preview(false);
            self.request_redraw();
        } else if badge_changed {
            self.request_redraw();
        }
    }

    /// `Ctrl+b a`: ask every connected server for its attention queue, and go on once they have
    /// all answered or [`ATTENTION_WAIT`] has passed.
    pub(super) fn start_attention_jump(&mut self) {
        let up = self.servers.up();
        for &id in &up {
            self.send_to(id, &ClientMsg::QueryAttention);
        }
        self.attention_collect = Some(AttentionCollect {
            waiting: up,
            deadline: Instant::now() + ATTENTION_WAIT,
        });
    }

    /// `server` sent its attention queue.
    pub(super) fn on_attention_queue(&mut self, server: ServerId, items: Vec<AttentionItem>) {
        if let Some(s) = self.servers.get_mut(server) {
            s.attention = Some(items);
        }
        let done = self.attention_collect.as_mut().is_some_and(|c| {
            c.waiting.retain(|&s| s != server);
            c.waiting.is_empty()
        });
        if done {
            self.finish_attention_jump();
        }
    }

    /// Jump with every connected server's queue merged in the order each server keeps its own;
    /// a server that has not answered yet counts with its last one.
    fn finish_attention_jump(&mut self) {
        self.attention_collect = None;
        let mut items: Vec<(ServerId, AttentionItem)> = self
            .servers
            .iter()
            .filter(|s| s.is_up())
            .flat_map(|s| {
                s.attention
                    .iter()
                    .flatten()
                    .map(move |it| (s.id, it.clone()))
            })
            .collect();
        items.sort_by_key(|(server, it)| {
            (
                it.status.attention_rank(),
                it.status.age_since_ms(),
                *server,
                it.session.0,
                it.pane.0,
            )
        });
        self.jump_to_attention(&items);
    }

    /// Where a typed new session goes, and its name: `host:name` names another host as its
    /// sessions are labelled, anything else is the host on screen.
    pub(super) fn new_session_target(&self, typed: &str) -> (ServerId, String) {
        let typed = typed.trim();
        let hosts = self
            .servers
            .iter()
            .filter_map(|srv| Some((srv.id, srv.prefix()?)));
        match crate::sidebar::split_host_prefix(typed, hosts) {
            Some((server, name)) => (server, name.trim().to_string()),
            None => (self.servers.shown, typed.to_string()),
        }
    }

    /// A row's label for `session` of `server`: `host:session` off the home server.
    pub(super) fn session_label(&self, server: ServerId, session: &str) -> String {
        self.servers.session_label(server, session)
    }
}
