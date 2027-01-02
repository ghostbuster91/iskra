//! Shared wire protocol types between `iskra-server`, `iskra-gui`, and `iskra-cli`.
//!
//! Core invariant: PTY bytes are parsed ONCE inside `iskra-server` by `libghostty-vt`.
//! Clients exchange structured input/control messages and dirty `RenderState` row diffs.

// A panic in the daemon ends every session at once, so code it links never unwraps or panics
// (ADR-0017). Tests may; `clippy.toml` allows it there.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable,
    clippy::print_stderr
)]

pub mod daemons;
pub mod debug;
pub mod framing;
pub mod logs;
pub mod pane_caps;
pub mod peer;
pub mod process;
pub mod remote;
pub mod rows_blob;
pub mod spawn;

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Wire protocol version. Bump on any change to the encoding of `ClientMsg`/`ServerMsg` (outside
/// the frozen prefix described on [`ClientMsg`]); the socket filename embeds it.
pub const PROTOCOL_VERSION: u32 = 80;

/// Reason a program is in the `Waiting`/`blocked` state (OSC 7501 `kind=` parameter).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WireBlockedKind {
    Permission,
    Question,
    Auth,
}

impl WireBlockedKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Permission => "permission",
            Self::Question => "question",
            Self::Auth => "auth",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "permission" => Some(Self::Permission),
            "question" => Some(Self::Question),
            "auth" => Some(Self::Auth),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash, Serialize, Deserialize)]
pub enum WireAgentState {
    #[default]
    Idle,
    Working,
    Waiting,
    Done,
    Error,
}

impl WireAgentState {
    /// Priority used when summarizing multiple panes inside a tab (`Waiting > Error > Working > Done > Idle`).
    pub const fn priority(self) -> u8 {
        match self {
            Self::Idle => 0,
            Self::Done => 1,
            Self::Working => 2,
            Self::Error => 3,
            Self::Waiting => 4,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Waiting => "waiting",
            Self::Done => "done",
            Self::Error => "error",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "idle" | "clear" | "none" | "reset" => Some(Self::Idle),
            "working" | "busy" | "running" | "active" => Some(Self::Working),
            "waiting" | "input" | "blocked" | "needs_input" | "prompt" => Some(Self::Waiting),
            "done" | "finished" | "complete" | "completed" | "ok" => Some(Self::Done),
            "error" | "err" | "failed" | "fail" => Some(Self::Error),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireAgentStatus {
    pub state: WireAgentState,
    /// Blocking reason (`permission` / `question` / `auth`) when `state == Waiting` (`blocked`).
    pub kind: Option<WireBlockedKind>,
    /// Optional completion percentage `0..=100` when `state` is `Working` or `Waiting`.
    pub progress: Option<u8>,
    /// Stable application identifier (`app=`), including inherited ancestor `app`.
    pub app: Option<String>,
    /// Optional single-line status title (`title=`).
    pub title: Option<String>,
    /// Single-line status message (`msg=`).
    pub message: String,
    /// Hierarchical OSC 7501 record ID (`None` for the root record).
    pub id: Option<String>,
    /// Unix timestamp in milliseconds when the status was last updated.
    pub updated_at_ms: u64,
    /// Unix timestamp in milliseconds when the record entered its current `state`.
    ///
    /// Unlike `updated_at_ms`, re-reporting the same state (e.g. a new `msg=`) keeps it. Not for
    /// `waiting`: each report of that is a prompt of its own.
    pub state_since_ms: u64,
    /// Set on a `working` pane that sent no status report for `[agents] stall_after`: the Unix
    /// timestamp in milliseconds of its last report, the moment it went quiet. Set only on a
    /// pane's effective status; the next report clears it.
    pub quiet_since_ms: Option<u64>,
}

impl WireAgentStatus {
    pub fn simple(state: WireAgentState, message: impl Into<String>, updated_at_ms: u64) -> Self {
        Self {
            state,
            kind: None,
            progress: None,
            app: None,
            title: None,
            message: message.into(),
            id: None,
            updated_at_ms,
            state_since_ms: updated_at_ms,
            quiet_since_ms: None,
        }
    }

    /// Whether this is a `working` status that has gone quiet for `[agents] stall_after`.
    pub const fn is_stalled(&self) -> bool {
        self.quiet_since_ms.is_some()
    }

    /// The state as shown to people and scripts: `stalled` for a stalled `working` status.
    pub const fn display_state(&self) -> &'static str {
        if self.is_stalled() {
            "stalled"
        } else {
            self.state.as_str()
        }
    }

    /// Unix timestamp in milliseconds from which elapsed time is measured: when a stalled agent
    /// went quiet, or otherwise when the record entered its current `state`.
    pub const fn age_since_ms(&self) -> u64 {
        match self.quiet_since_ms {
            Some(t) => t,
            None => self.state_since_ms,
        }
    }

    /// Urgency in the attention queue (`0` = most urgent): `waiting > error > stalled > done`.
    /// `None` when the status needs no user (`idle`, or `working` that hasn't stalled).
    pub const fn attention_rank(&self) -> Option<u8> {
        match self.state {
            WireAgentState::Waiting => Some(0),
            WireAgentState::Error => Some(1),
            WireAgentState::Working if self.is_stalled() => Some(2),
            WireAgentState::Done => Some(3),
            WireAgentState::Working | WireAgentState::Idle => None,
        }
    }
}

/// The agent conversation a pane runs, as reported by the agent's own hooks
/// (`iskra set-agent-session`). Opaque to the server: it is stored and shown, never interpreted.
/// The CLI uses it to fork, resume, review or hand off that conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireAgentSession {
    /// Agent identifier, same vocabulary as the OSC 7501 `app` (e.g. `claude-code`, `codex`).
    pub app: String,
    /// The agent's own session/conversation id.
    pub id: String,
    /// Path of the agent's transcript file, when the agent reports one.
    pub transcript: Option<String>,
    /// Working directory the agent reported for the session.
    pub cwd: Option<String>,
}

/// A step in the life of the conversation in a pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireAgentReport {
    /// It runs now, in place of the one before.
    Started(WireAgentSession),
    /// The user ended the one with this id, or whichever there is. Nothing happens when the pane
    /// already runs another.
    Ended { id: Option<String> },
}

impl WireAgentSession {
    pub const MAX_ID_LEN: usize = 128;
    pub const MAX_APP_LEN: usize = 32;
    pub const MAX_PATH_LEN: usize = 4096;

    /// Whether `id` is safe to pass as a command-line argument or filename component:
    /// `[A-Za-z0-9._-]{1,128}`, not starting with `-`, and not `.` or `..`.
    pub fn is_valid_id(id: &str) -> bool {
        !id.is_empty()
            && id.len() <= Self::MAX_ID_LEN
            && !id.starts_with('-')
            && id != "."
            && id != ".."
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    }

    /// Validate every field; the server rejects (never truncates) an invalid record.
    pub fn validate(&self) -> Result<(), String> {
        if !Self::is_valid_id(&self.id) {
            return Err(format!(
                "invalid agent session id `{}`",
                truncate_for_error(&self.id, 64)
            ));
        }
        let app_ok = !self.app.is_empty()
            && self.app.len() <= Self::MAX_APP_LEN
            && !self.app.starts_with('-')
            && self
                .app
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        if !app_ok {
            return Err(format!(
                "invalid agent app `{}`",
                truncate_for_error(&self.app, 64)
            ));
        }
        for (name, path) in [("transcript", &self.transcript), ("cwd", &self.cwd)] {
            if let Some(p) = path
                && (p.is_empty()
                    || p.len() > Self::MAX_PATH_LEN
                    || p.bytes().any(|b| b < 0x20 || b == 0x7f))
            {
                return Err(format!("invalid agent session {name} path"));
            }
        }
        Ok(())
    }
}

/// Truncate an untrusted string for inclusion in diagnostic error messages.
pub fn truncate_for_error(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &s[..end])
}

/// The variables iskra sets in every pane's environment, which a request's `env` cannot give.
pub const PANE_ENV_RESERVED: [&str; 4] =
    ["ISKRA_SOCKET", "ISKRA_SESSION", "ISKRA_TAB", "ISKRA_PANE"];
/// Most variables one request may add to a pane's environment.
pub const MAX_PANE_ENV: usize = 256;

/// Check the `env` of a request that starts a pane (see [`WireRequest`]).
pub fn check_pane_env(env: &[(String, String)]) -> Result<(), String> {
    if env.len() > MAX_PANE_ENV {
        return Err(format!(
            "too many environment variables ({}; at most {MAX_PANE_ENV})",
            env.len()
        ));
    }
    for (name, value) in env {
        let shown = truncate_for_error(name, 64);
        if name.is_empty() || name.contains(['=', '\0']) {
            return Err(format!(
                "invalid environment variable name `{shown}` (empty, or has `=` or NUL)"
            ));
        }
        if value.contains('\0') {
            return Err(format!("environment variable `{shown}` holds a NUL byte"));
        }
        if PANE_ENV_RESERVED.contains(&name.as_str()) {
            return Err(format!("`{shown}` is set by iskra and cannot be given"));
        }
    }
    Ok(())
}

/// Metadata of a completed agent turn (Agent Turn Protocol, `OSC 7502`, or `iskra set-turn`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireTurnMeta {
    /// Agent that produced the reply (`claude-code`, `codex`, ...), when known.
    pub app: Option<String>,
    /// One-line preview of the prompt that started the turn (display only).
    pub prompt: Option<String>,
    /// Size of the reply text in bytes.
    pub bytes: u64,
    /// Number of lines in the reply text.
    pub lines: u32,
    /// The reply was longer than the per-turn cap and was cut.
    pub truncated: bool,
    pub finished_at_ms: u64,
}

/// Which blocks `ClientMsg::QueryCommandOutput` considers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum WireBlockSource {
    /// Whichever is closest: an OSC 133 command output or an agent turn.
    #[default]
    Any,
    /// OSC 133 command output only.
    Command,
    /// Agent turns only.
    Turn,
}

/// One step of an agent turn reported over IPC (`iskra set-turn`), the side channel for agents
/// that do not emit `OSC 7502` themselves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireTurnOp {
    /// A turn starts; the server marks the pane's cursor row as the turn start.
    Begin {
        app: Option<String>,
        prompt: Option<String>,
    },
    /// The turn is complete with reply `text` (capped at 1 MiB by the server).
    End { app: Option<String>, text: String },
    /// Discard the open turn.
    Abort,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TabId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PaneId(pub u64);

/// Server-assigned identifier for a queued human question (`iskra ask-human`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct QuestionId(pub u64);

/// Server-assigned identifier for a server-side agent mailbox message (`iskra mail`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MailId(pub u64);

/// Server-assigned identifier for an in-flight pane RPC call (`iskra pane call`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PaneRpcId(pub u64);

/// One structured state entry stored on a pane (`iskra pane set-state` / `iskra pane state`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WirePaneStateEntry {
    pub key: String,
    /// Validated RFC 8259 JSON value text.
    pub value_json: String,
    /// Unix epoch timestamp in milliseconds when this key was last updated.
    pub updated_at_ms: u64,
}

/// One named RPC method registered on a pane by its process or a sidecar client (`iskra pane serve`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WirePaneMethod {
    pub name: String,
    /// Optional short description shown to agents and users (`iskra pane caps`).
    pub description: Option<String>,
    /// Optional validated RFC 8259 JSON describing expected parameters.
    pub params_schema: Option<String>,
}

/// Snapshot of a pane's structured state and registered RPC methods (`WireRequest::GetPaneCaps`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WirePaneCaps {
    pub pane: PaneId,
    pub state: Vec<WirePaneStateEntry>,
    pub methods: Vec<WirePaneMethod>,
}

/// Result of a proxied pane RPC method call (`iskra pane call`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WirePaneRpcResult {
    /// The provider succeeded and returned a validated RFC 8259 JSON value.
    Ok { result_json: String },
    /// The provider returned a structured error.
    Error { code: String, message: String },
}

/// A question queued in the server's Inbox waiting for a human answer (`iskra ask-human`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireHumanQuestion {
    pub id: QuestionId,
    /// Originating pane when called inside iskra (`$ISKRA_PANE`).
    pub pane: Option<PaneId>,
    pub session: Option<SessionId>,
    pub session_name: Option<String>,
    pub tab_name: Option<String>,
    /// Agent identifier (inherited from pane status when available, or explicit `--app`).
    pub app: Option<String>,
    pub title: Option<String>,
    pub question: String,
    /// Fixed answer choices; empty means free-text only.
    pub options: Vec<WirePickOption>,
    /// Allow a typed custom answer even when `options` is non-empty.
    pub allow_custom: bool,
    pub created_at_ms: u64,
}

/// Resolution of a queued [`WireHumanQuestion`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireHumanAnswer {
    Answered {
        value: String,
        /// 0-based index into [`WireHumanQuestion::options`], if a fixed option was picked.
        option_index: Option<usize>,
        /// `true` only when answered by an attached interactive GUI client (human provenance).
        verified: bool,
    },
    Dismissed {
        reason: String,
    },
}

/// Kind of server-side agent mailbox message (`iskra mail`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WireMailKind {
    /// One-way message / notification.
    Message,
    /// Request expecting a `Reply` referencing this message's `MailId` (`iskra mail ask`).
    Question,
    /// Answer to an earlier message (`reply_to = Some(id)`).
    Reply,
}

impl WireMailKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Message => "message",
            Self::Question => "question",
            Self::Reply => "reply",
        }
    }
}

/// PTY delivery state for a mailbox message targeting an agent pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireMailDelivery {
    /// Stored in mailbox; queued for safe PTY delivery once the target pane leaves `waiting`.
    Pending,
    /// Safely delivered to the target pane's PTY.
    Delivered,
    /// Stored in the mailbox only (no PTY delivery requested or addressed to human/inbox).
    MailboxOnly,
    /// Not typed into the target pane, and it will not be: `pane_exited`, `no_agent` (nothing there
    /// that reads messages), `bracketed_paste_disabled` or `dismissed`. It stays readable in the
    /// mailbox.
    Failed { reason: String },
}

impl WireMailDelivery {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Delivered => "delivered",
            Self::MailboxOnly => "mailbox_only",
            Self::Failed { .. } => "failed",
        }
    }
}

/// A message stored in `iskra-server`'s agent mailbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireMailMessage {
    pub id: MailId,
    pub kind: WireMailKind,
    pub from_pane: Option<PaneId>,
    pub from_app: Option<String>,
    pub from_label: String,
    /// `true` only when sent by an attached interactive GUI client (human provenance).
    pub from_human: bool,
    /// `Some(pane)` for an agent pane target; `None` for human/inbox mail.
    pub to_pane: Option<PaneId>,
    pub to_session_name: Option<String>,
    pub to_tab_name: Option<String>,
    pub subject: Option<String>,
    pub body: String,
    pub reply_to: Option<MailId>,
    pub delivery: WireMailDelivery,
    pub read: bool,
    pub dismissed: bool,
    pub created_at_ms: u64,
}

/// Snapshot of everything waiting in the server's Inbox: attention agents, queued human
/// questions, and active (non-dismissed) mailbox messages.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireInboxSnapshot {
    pub attention: Vec<AttentionItem>,
    pub questions: Vec<WireHumanQuestion>,
    pub mail: Vec<WireMailMessage>,
}

/// Chosen by the client for a [`ClientMsg::Request`]; the server echoes it on the
/// [`ServerMsg::Reply`] carrying the answer (ADR-0018).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RequestId(pub u64);

/// Split axis matching `workmux` / `tmux` conventions:
/// - `Horizontal` splits left/right (`tmux split-window -h`)
/// - `Vertical` splits top/bottom (`tmux split-window -v`)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SplitAxis {
    Horizontal,
    Vertical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

/// Sub-pixel steps per pixel in [`WireViewport`] cell sizes: font advances are fractional.
pub const SUBPIXELS: u32 = 64;

/// Pixel rectangle in a session's layout space (see [`WireViewport`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PxRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// The pixel space the server lays a session out in: the tiled area of the client that sized it
/// last (ADR-0013). Splits divide this area in pixels; a pane's grid is what fits in its area
/// after `padding_px` on every side, so its text never runs up against a neighbour's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireViewport {
    pub width_px: u32,
    pub height_px: u32,
    /// Cell width in 1/[`SUBPIXELS`] px.
    pub cell_width: u32,
    /// Cell height in 1/[`SUBPIXELS`] px.
    pub cell_height: u32,
    /// Space between a pane's edge and its grid, on every side.
    pub padding_px: u32,
}

impl WireViewport {
    const MAX_EXTENT_PX: u32 = 1 << 20;
    const MAX_CELL_PX: u32 = 1024;
    const MAX_PADDING_PX: u32 = 1024;

    /// Exactly `cols`×`rows` cells of `cell_w`×`cell_h` px, no padding: for sessions sized by
    /// something other than a window (CLI, tests, benchmarks).
    pub fn for_grid(cols: u16, rows: u16, cell_w: u32, cell_h: u32) -> Self {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let cell_w = cell_w.clamp(1, Self::MAX_CELL_PX);
        let cell_h = cell_h.clamp(1, Self::MAX_CELL_PX);
        Self {
            width_px: u32::from(cols)
                .saturating_mul(cell_w)
                .min(Self::MAX_EXTENT_PX),
            height_px: u32::from(rows)
                .saturating_mul(cell_h)
                .min(Self::MAX_EXTENT_PX),
            cell_width: cell_w * SUBPIXELS,
            cell_height: cell_h * SUBPIXELS,
            padding_px: 0,
        }
    }

    /// Clamp values off the wire so no later arithmetic can divide by zero or overflow.
    pub fn sanitized(self) -> Self {
        let max_cell = Self::MAX_CELL_PX * SUBPIXELS;
        Self {
            width_px: self.width_px.clamp(1, Self::MAX_EXTENT_PX),
            height_px: self.height_px.clamp(1, Self::MAX_EXTENT_PX),
            cell_width: self.cell_width.clamp(SUBPIXELS, max_cell),
            cell_height: self.cell_height.clamp(SUBPIXELS, max_cell),
            padding_px: self.padding_px.min(Self::MAX_PADDING_PX),
        }
    }

    /// The whole tiled area.
    pub fn bounds(&self) -> PxRect {
        PxRect {
            x: 0,
            y: 0,
            w: self.width_px,
            h: self.height_px,
        }
    }

    /// Columns and rows that fit in `area` after padding (at least 1×1).
    pub fn grid(&self, area: PxRect) -> (u16, u16) {
        let fit = |extent: u32, cell: u32| {
            let inner = u64::from(extent.saturating_sub(self.padding_px.saturating_mul(2)));
            let n = inner * u64::from(SUBPIXELS) / u64::from(cell.max(1));
            n.clamp(1, u64::from(u16::MAX)) as u16
        };
        (fit(area.w, self.cell_width), fit(area.h, self.cell_height))
    }

    /// Cell size rounded to whole pixels, for `TIOCSWINSZ` and the terminal's pixel queries.
    pub fn cell_px(&self) -> (u32, u32) {
        let round = |v: u32| (v.saturating_add(SUBPIXELS / 2) / SUBPIXELS).max(1);
        (round(self.cell_width), round(self.cell_height))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanePlacement {
    pub pane: PaneId,
    /// The pane's share of the layout, padding included; split neighbours share an edge.
    pub area: PxRect,
    /// Grid size; the grid starts `WireViewport::padding_px` inside `area`.
    pub cols: u16,
    pub rows: u16,
    pub focused: bool,
    pub floating: bool,
    pub title: String,
    pub cwd: Option<String>,
    pub process: Option<String>,
    pub agent: Option<WireAgentStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabInfo {
    pub id: TabId,
    pub index: usize,
    pub name: String,
    pub active: bool,
    pub zoomed: bool,
    pub pane_count: u16,
    pub active_pane: PaneId,
    pub agent: Option<WireAgentStatus>,
}

/// Complete layout snapshot for the attached session's visible viewport.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayoutSnapshot {
    pub session: SessionId,
    pub session_name: String,
    /// Optional root working directory of the session (ADR-0025).
    pub session_cwd: Option<String>,
    /// The space `panes[].area` is in.
    pub viewport: WireViewport,
    pub tabs: Vec<TabInfo>,
    pub active_tab: TabId,
    pub focused_pane: PaneId,
    pub zoomed: bool,
    /// Visible tiled panes on `active_tab`, followed by the floating popup pane if open.
    pub panes: Vec<PanePlacement>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneOverview {
    pub id: PaneId,
    pub title: String,
    pub cwd: Option<String>,
    pub process: Option<String>,
    pub focused: bool,
    pub floating: bool,
    pub agent: Option<WireAgentStatus>,
    /// All active OSC 7501 status records for this pane (with inherited `app` resolved).
    pub statuses: Vec<WireAgentStatus>,
    /// The agent conversation running in this pane, if its hooks reported one.
    pub agent_session: Option<WireAgentSession>,
    /// Sorted keys of structured JSON state currently stored on this pane (`iskra pane state`).
    pub state_keys: Vec<String>,
    /// Sorted names of RPC methods currently registered on this pane (`iskra pane call`).
    pub rpc_methods: Vec<String>,
}

/// What [`WireRequest::OpenInEditor`] did with its location.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireOpenOutcome {
    /// The Neovim in this pane opened the file.
    Editor(PaneId),
    /// A directory: `cd` to it was typed at this pane's shell prompt.
    ChangedDir(PaneId),
    /// A directory, but the pane to `cd` is not at a shell prompt (a program has the terminal,
    /// or the pane was started with a command), so nothing was typed.
    ShellBusy,
    /// Nothing took it: no Neovim in the tab, or the path could not be resolved.
    NotOpened,
}

/// One pane in the same tab that may be running an editor (returned by `ClientMsg::FindEditor`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireEditorCandidate {
    pub pane: PaneId,
    pub fg_pgid: i32,
    pub child_pid: i32,
}

/// One pane whose agent needs the user (`waiting`, `error`, or `done`), as listed by
/// `ClientMsg::QueryAttention`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttentionItem {
    pub session: SessionId,
    pub session_name: String,
    pub tab: TabId,
    pub tab_slot: usize,
    pub tab_name: String,
    pub pane: PaneId,
    pub status: WireAgentStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabOverview {
    pub id: TabId,
    pub index: usize,
    pub name: String,
    pub active: bool,
    pub zoomed: bool,
    pub active_pane: PaneId,
    pub agent: Option<WireAgentStatus>,
    pub panes: Vec<PaneOverview>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionOverview {
    pub id: SessionId,
    pub name: String,
    /// Optional root working directory of the session (ADR-0025).
    pub cwd: Option<String>,
    pub active_tab: TabId,
    pub focused_pane: PaneId,
    pub cols: u16,
    pub rows: u16,
    pub attached_clients: u32,
    /// Created with `NewSession { hidden: true }` (test harness): left out of the GUI sidebar,
    /// attention queue, session switcher and notifications.
    pub hidden: bool,
    /// Shown by the most recently used window: the focused one, else the one focused last. True
    /// for at most one session, and for none while no window shows any. `@focused` outside an
    /// iskra pane means this session.
    pub last_used: bool,
    pub tabs: Vec<TabOverview>,
    pub floating: Option<PaneOverview>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WireRgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireTheme {
    pub foreground: WireRgb,
    pub background: WireRgb,
    pub cursor: WireRgb,
    pub ansi_16: [WireRgb; 16],
}

/// `[graphics]` of a config: Kitty graphics protocol settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireGraphicsConfig {
    pub enabled: bool,
    pub storage_limit_mb: u64,
    pub allow_file: bool,
    pub allow_temp_file: bool,
    pub allow_shared_mem: bool,
}

/// Where new tabs start when no explicit `cwd` is given (`[terminal] new_tab_cwd`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireNewTabCwd {
    /// Use the session's root directory when set, otherwise the focused pane's cwd, or the main
    /// checkout of its repository when that is in a linked git worktree.
    #[default]
    Session,
    /// Always inherit the focused pane's cwd (falling back to the session's root directory).
    Pane,
    /// Always start in `$HOME` (or the daemon's cwd if `$HOME` is unset).
    Home,
}

/// How [`ClientMsg::SetSessionCwd`] / [`WireRequest::SetSessionCwd`] updates a session's root
/// working directory (ADR-0025).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireSessionCwd {
    /// Set the session root to an explicit absolute path.
    Set(String),
    /// Pin the given pane's (or the session's focused pane's) live working directory.
    FromPane(Option<PaneId>),
    /// Clear the session's root directory.
    Clear,
}

/// The settings of a config the daemon applies, sent by a client that read the config itself
/// (a `config.lua`, which the daemon never runs; ADR-0022).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireServerConfig {
    /// Colors for every pane and for terminal color queries; `None` leaves them as they are.
    pub theme: Option<WireTheme>,
    pub scrollback_lines: u64,
    /// The shell new panes run; `None` is the user's login shell.
    pub shell: Option<String>,
    /// `[terminal] shell_integration`: load iskra's integration into the shells of new panes.
    pub shell_integration: bool,
    /// `[terminal] restore_sessions`: save the sessions, and open them again at the next start.
    pub restore_sessions: bool,
    pub new_tab_cwd: WireNewTabCwd,
    /// `[terminal] renumber_tabs`: closing a tab renumbers the ones left to `1..=N`.
    pub renumber_tabs: bool,
    pub graphics: WireGraphicsConfig,
    /// `[agents] stall_after`; `None` turns stall detection off.
    pub stall_after_ms: Option<u64>,
    /// `[history]`: whether commands are recorded, and the patterns of those that are not.
    pub history_enabled: bool,
    pub history_ignore: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireUnderline {
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireCellWidth {
    Narrow,
    Wide,
    SpacerTail,
    SpacerHead,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireCursorStyle {
    Bar,
    Block,
    Underline,
    BlockHollow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireCursor {
    pub x: u16,
    pub y: u16,
    pub visible: bool,
    pub style: WireCursorStyle,
    pub color: WireRgb,
}

/// Bitfield constants for packed cell attributes (`WireCell::flags` and `WireCellRun::Span::flags`).
pub const WIRE_FLAG_HAS_EXPLICIT_BG: u16 = 1 << 0;
pub const WIRE_FLAG_BOLD: u16 = 1 << 1;
pub const WIRE_FLAG_ITALIC: u16 = 1 << 2;
pub const WIRE_FLAG_FAINT: u16 = 1 << 3;
pub const WIRE_FLAG_INVISIBLE: u16 = 1 << 4;
pub const WIRE_FLAG_STRIKETHROUGH: u16 = 1 << 5;
pub const WIRE_FLAG_HAS_HYPERLINK: u16 = 1 << 6;
pub const WIRE_FLAG_UNDERLINE_SHIFT: u16 = 7;
pub const WIRE_FLAG_UNDERLINE_MASK: u16 = 0b111 << WIRE_FLAG_UNDERLINE_SHIFT;
/// On a row's first cell: the row goes on from the one above, which soft-wrapped onto it. Bits
/// `10..=11` stay free: a cell's width has them in `iskra_vt::Cell::flags`.
pub const WIRE_FLAG_WRAP_CONTINUATION: u16 = 1 << 12;
/// The underline has the color of the last `LineColor` of the row (see [`rows_blob`]).
pub const WIRE_FLAG_HAS_LINE_COLOR: u16 = 1 << 13;

#[inline]
#[allow(clippy::too_many_arguments)]
pub fn pack_cell_flags(
    has_explicit_bg: bool,
    bold: bool,
    italic: bool,
    faint: bool,
    invisible: bool,
    strikethrough: bool,
    has_hyperlink: bool,
    underline: WireUnderline,
) -> u16 {
    let ul = match underline {
        WireUnderline::None => 0u16,
        WireUnderline::Single => 1,
        WireUnderline::Double => 2,
        WireUnderline::Curly => 3,
        WireUnderline::Dotted => 4,
        WireUnderline::Dashed => 5,
    };
    (u16::from(has_explicit_bg) * WIRE_FLAG_HAS_EXPLICIT_BG)
        | (u16::from(bold) * WIRE_FLAG_BOLD)
        | (u16::from(italic) * WIRE_FLAG_ITALIC)
        | (u16::from(faint) * WIRE_FLAG_FAINT)
        | (u16::from(invisible) * WIRE_FLAG_INVISIBLE)
        | (u16::from(strikethrough) * WIRE_FLAG_STRIKETHROUGH)
        | (u16::from(has_hyperlink) * WIRE_FLAG_HAS_HYPERLINK)
        | (ul << WIRE_FLAG_UNDERLINE_SHIFT)
}

#[inline]
pub fn unpack_underline(flags: u16) -> WireUnderline {
    match (flags & WIRE_FLAG_UNDERLINE_MASK) >> WIRE_FLAG_UNDERLINE_SHIFT {
        1 => WireUnderline::Single,
        2 => WireUnderline::Double,
        3 => WireUnderline::Curly,
        4 => WireUnderline::Dotted,
        5 => WireUnderline::Dashed,
        _ => WireUnderline::None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireCell {
    pub text: String,
    pub fg: WireRgb,
    pub bg: Option<WireRgb>,
    pub flags: u16,
    pub width: WireCellWidth,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireProgressState {
    Remove,
    Set,
    Error,
    Indeterminate,
    Pause,
}

impl WireProgressState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Remove => "remove",
            Self::Set => "set",
            Self::Error => "error",
            Self::Indeterminate => "indeterminate",
            Self::Pause => "pause",
        }
    }
}

/// Structured server lifecycle / terminal event pushed to event subscribers (`iskra events`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireEvent {
    /// Monotonic server-wide sequence number starting at 1.
    pub seq: u64,
    /// Unix epoch timestamp in milliseconds when the event was emitted.
    pub timestamp_ms: u64,
    /// Associated session ID (`None` for server-wide events such as `config.reloaded`).
    pub session: Option<SessionId>,
    /// Associated session name (`None` for server-wide events).
    pub session_name: Option<String>,
    /// The associated session is hidden (see `SessionOverview::hidden`).
    pub session_hidden: bool,
    pub kind: WireEventKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireEventKind {
    SessionCreated {
        cwd: Option<String>,
    },
    SessionClosed,
    ClientAttached {
        attached_clients: u32,
    },
    ClientDetached {
        attached_clients: u32,
    },
    TabCreated {
        tab: TabId,
        slot: usize,
        name: String,
        pane: PaneId,
    },
    TabClosed {
        tab: TabId,
        slot: usize,
        name: String,
    },
    TabSelected {
        tab: TabId,
        slot: usize,
        name: String,
    },
    TabRenamed {
        tab: TabId,
        slot: usize,
        name: String,
        custom: bool,
    },
    TabMoved {
        tab: TabId,
        old_slot: usize,
        new_slot: usize,
    },
    PaneCreated {
        tab: Option<TabId>,
        pane: PaneId,
        floating: bool,
        cwd: Option<String>,
    },
    PaneExited {
        tab: Option<TabId>,
        pane: PaneId,
        floating: bool,
        exit_code: Option<i32>,
        signal: Option<i32>,
    },
    PaneFocused {
        tab: Option<TabId>,
        pane: PaneId,
        previous_pane: Option<PaneId>,
        floating: bool,
    },
    LayoutChanged {
        tab: TabId,
        zoomed: bool,
        pane_count: u16,
    },
    PaneTitleChanged {
        tab: Option<TabId>,
        pane: PaneId,
        title: String,
    },
    PanePwdChanged {
        tab: Option<TabId>,
        pane: PaneId,
        cwd: Option<String>,
    },
    PaneBell {
        tab: Option<TabId>,
        pane: PaneId,
    },
    PaneNotification {
        tab: Option<TabId>,
        pane: PaneId,
        title: String,
        body: String,
    },
    PaneProgress {
        tab: Option<TabId>,
        pane: PaneId,
        state: WireProgressState,
        progress: Option<u8>,
    },
    PaneCommandFinished {
        tab: Option<TabId>,
        pane: PaneId,
        exit_code: Option<i32>,
        /// How long the command ran, when the shell marked its start (`OSC 133;C`).
        duration_ms: Option<u64>,
    },
    ProgramStatusChanged {
        tab: Option<TabId>,
        pane: PaneId,
        record_id: Option<String>,
        cleared: bool,
        status: Option<Box<WireAgentStatus>>,
        effective: Option<Box<WireAgentStatus>>,
    },
    /// A `working` pane sent no status report for `[agents] stall_after`. `status` is its
    /// effective status with `quiet_since_ms` set; the next report clears it (`status.changed`).
    ProgramStatusStalled {
        tab: Option<TabId>,
        pane: PaneId,
        status: Box<WireAgentStatus>,
    },
    ConfigReloaded,
    /// A pane's agent session record was set, replaced or cleared (`session: None`).
    AgentSessionChanged {
        tab: Option<TabId>,
        pane: PaneId,
        session: Option<Box<WireAgentSession>>,
    },
    /// An agent completed a turn (`OSC 7502` end or `iskra set-turn --end`); read the reply
    /// with `iskra capture --last-turn`.
    AgentTurnFinished {
        tab: Option<TabId>,
        pane: PaneId,
        turn: Box<WireTurnMeta>,
    },
    /// A question was queued in the Inbox (`iskra ask-human`).
    HumanQuestionAdded {
        pane: Option<PaneId>,
        id: QuestionId,
        title: Option<String>,
        question: String,
    },
    /// A queued Inbox question was answered or dismissed.
    HumanQuestionResolved {
        pane: Option<PaneId>,
        id: QuestionId,
        answered: bool,
        verified: bool,
    },
    /// A message was stored in the server-side agent mailbox (`iskra mail`).
    MailSent {
        id: MailId,
        kind: WireMailKind,
        from_pane: Option<PaneId>,
        to_pane: Option<PaneId>,
        from_human: bool,
        delivery: WireMailDelivery,
    },
    /// A previously queued mailbox message was safely delivered to its target pane's PTY.
    MailDelivered {
        id: MailId,
        to_pane: PaneId,
    },
    /// A mailbox message was marked read or dismissed.
    MailUpdated {
        id: MailId,
        read: bool,
        dismissed: bool,
    },
    /// A pane's structured JSON state was updated (`iskra pane set-state` / `clear-state`).
    PaneStateChanged {
        tab: Option<TabId>,
        pane: PaneId,
        changed: Vec<String>,
        removed: Vec<String>,
    },
    /// A pane's registered RPC methods changed (`iskra pane serve` / provider disconnect).
    PaneCapabilitiesChanged {
        tab: Option<TabId>,
        pane: PaneId,
        methods: Vec<String>,
    },
}

impl WireEventKind {
    pub const ALL_NAMES: &'static [&'static str] = &[
        "session.created",
        "session.closed",
        "client.attached",
        "client.detached",
        "tab.created",
        "tab.closed",
        "tab.selected",
        "tab.renamed",
        "tab.moved",
        "pane.created",
        "pane.exited",
        "pane.focused",
        "layout.changed",
        "pane.title_changed",
        "pane.pwd_changed",
        "pane.bell",
        "pane.notification",
        "pane.progress",
        "pane.command_finished",
        "pane.state_changed",
        "pane.capabilities_changed",
        "status.changed",
        "status.stalled",
        "config.reloaded",
        "agent.session_changed",
        "agent.turn_finished",
        "inbox.question_added",
        "inbox.question_resolved",
        "mail.sent",
        "mail.delivered",
        "mail.updated",
    ];

    pub const ALL_CATEGORIES: &'static [&'static str] = &[
        "session", "client", "tab", "pane", "layout", "status", "config", "agent", "inbox", "mail",
    ];

    pub const fn event_name(&self) -> &'static str {
        match self {
            Self::SessionCreated { .. } => "session.created",
            Self::SessionClosed => "session.closed",
            Self::ClientAttached { .. } => "client.attached",
            Self::ClientDetached { .. } => "client.detached",
            Self::TabCreated { .. } => "tab.created",
            Self::TabClosed { .. } => "tab.closed",
            Self::TabSelected { .. } => "tab.selected",
            Self::TabRenamed { .. } => "tab.renamed",
            Self::TabMoved { .. } => "tab.moved",
            Self::PaneCreated { .. } => "pane.created",
            Self::PaneExited { .. } => "pane.exited",
            Self::PaneFocused { .. } => "pane.focused",
            Self::LayoutChanged { .. } => "layout.changed",
            Self::PaneTitleChanged { .. } => "pane.title_changed",
            Self::PanePwdChanged { .. } => "pane.pwd_changed",
            Self::PaneBell { .. } => "pane.bell",
            Self::PaneNotification { .. } => "pane.notification",
            Self::PaneProgress { .. } => "pane.progress",
            Self::PaneCommandFinished { .. } => "pane.command_finished",
            Self::ProgramStatusChanged { .. } => "status.changed",
            Self::ProgramStatusStalled { .. } => "status.stalled",
            Self::ConfigReloaded => "config.reloaded",
            Self::AgentSessionChanged { .. } => "agent.session_changed",
            Self::AgentTurnFinished { .. } => "agent.turn_finished",
            Self::HumanQuestionAdded { .. } => "inbox.question_added",
            Self::HumanQuestionResolved { .. } => "inbox.question_resolved",
            Self::MailSent { .. } => "mail.sent",
            Self::MailDelivered { .. } => "mail.delivered",
            Self::MailUpdated { .. } => "mail.updated",
            Self::PaneStateChanged { .. } => "pane.state_changed",
            Self::PaneCapabilitiesChanged { .. } => "pane.capabilities_changed",
        }
    }

    /// Normalize and validate an event filter token (exact event name, `"*"`, category prefix like
    /// `"pane"` or `"pane.*"`).
    pub fn normalize_filter(raw: &str) -> Option<String> {
        let trimmed = raw.trim().to_ascii_lowercase();
        if trimmed.is_empty() {
            return None;
        }
        if trimmed == "*" || trimmed == "all" {
            return Some("*".to_string());
        }
        if Self::ALL_NAMES.contains(&trimmed.as_str()) {
            return Some(trimmed);
        }
        let cat = trimmed
            .strip_suffix(".*")
            .or_else(|| trimmed.strip_suffix('.'))
            .unwrap_or(&trimmed);
        if Self::ALL_CATEGORIES.contains(&cat) {
            return Some(cat.to_string());
        }
        None
    }

    /// Return whether `event_name` matches a normalized filter (`"*"`, exact name, or category).
    pub fn matches_filter(event_name: &str, normalized_filter: &str) -> bool {
        if normalized_filter == "*" || event_name == normalized_filter {
            return true;
        }
        event_name
            .strip_prefix(normalized_filter)
            .is_some_and(|rest| rest.starts_with('.'))
    }
}

/// Compact run-length and style-span encoded cell element within a `WireFrameUpdate` row.
///
/// Style-span grouping is inspired by `btmux` (<https://github.com/btmux-dev/btmux>) and
/// `@wterm/dom`'s contiguous styled-span rendering: adjacent narrow single-codepoint cells
/// sharing identical attributes travel in a single string header instead of per-cell structs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireCellRun {
    /// `count` consecutive plain blank cells (no text, default fg, optional explicit bg).
    Blank { count: u16, bg: Option<WireRgb> },
    /// A single narrow single-scalar cell (zero heap allocation on encode and decode).
    Char {
        ch: char,
        fg: WireRgb,
        bg: Option<WireRgb>,
        flags: u16,
    },
    /// Two or more contiguous narrow single-scalar cells sharing identical `fg`, `bg`, and `flags`.
    Span {
        text: String,
        fg: WireRgb,
        bg: Option<WireRgb>,
        flags: u16,
    },
    /// A single wide, spacer, or multi-codepoint grapheme cell.
    Cell(WireCell),
}

/// Scrollbar geometry for a pane's active screen (all units in physical rows).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireScrollbar {
    pub total: u64,
    pub offset: u64,
    pub len: u64,
}

/// A single scrollback search match in absolute screen coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireSearchMatch {
    pub row: u64,
    pub start_col: u16,
    pub end_col: u16,
}

/// Range selection geometry for `ClientMsg::ExtractRange`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireSelectionMode {
    Char,
    Line,
    Block,
}

/// The longest text one `ClientMsg::Paste` can bring.
pub const MAX_PASTE_BYTES: usize = 16 * 1024 * 1024;

/// The largest grid a pane's terminal can have.
pub const MAX_TERM_COLS: u16 = 1024;
pub const MAX_TERM_ROWS: u16 = 512;

/// Incremental or full viewport update emitted by `iskra-server`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireFrameUpdate {
    /// Monotonic per-client frame sequence number for 1-in-flight pacing (`ClientMsg::FrameAck`).
    pub seq: u64,
    pub pane: PaneId,
    pub cols: u16,
    pub rows: u16,
    pub default_fg: WireRgb,
    pub default_bg: WireRgb,
    pub cursor: Option<WireCursor>,
    pub scrollbar: WireScrollbar,
    pub kitty_flags: u8,
    pub mouse_tracking: bool,
    pub title: Option<String>,
    /// When `true`, `dirty_rows` contains every row `0..rows` (e.g. attach/resize/full dirty).
    /// When `false`, only rows marked dirty by `libghostty-vt` are present.
    pub full: bool,
    /// `(dst, src)` whole-row copies from the client's previous state for this pane, applied in
    /// order and in place **before** `rows_blob`. The server orders them so in-place application
    /// is correct (one scroll delta per update). Used to ship scrolled rows without re-encoding
    /// them; always empty when `full` is `true`.
    pub row_copies: Vec<(u16, u16)>,
    /// Number of dirty rows encoded inside `rows_blob`.
    pub dirty_row_count: u16,
    /// Flat binary stream of dirty rows (see [`crate::rows_blob`]), serialized as a single byte
    /// string (`memcpy`) to eliminate per-row `Vec`/`String` allocations across server and GUI.
    #[serde(with = "serde_byte_buf")]
    pub rows_blob: Vec<u8>,
    /// Kitty graphics placements visible in this pane's viewport.
    /// `None` = unchanged since the previous update; `Some(vec![])` = clear all.
    /// Always `Some` when `full` is `true`. Every referenced image is delivered via
    /// `ServerMsg::ImageData` before the update that first references it.
    pub placements: Option<Vec<WirePlacement>>,
    /// When the shell commands visible in this pane's viewport ran, newest first, as far as the
    /// shell marks them (`OSC 133`). `None` and `Some(vec![])` as for `placements`.
    pub command_times: Option<Vec<WireCommandTime>>,
    /// How far the rows of the client's own scrolled view have moved since the last update for it:
    /// negative when rows above them were dropped. Absolute rows the client remembers (a cursor, a
    /// selection) have moved as far. `0` for a client that follows the pane.
    pub rows_moved: i64,
}

/// When a shell command ran, for the row its prompt starts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireCommandTime {
    /// Viewport row.
    pub row: u16,
    /// Rows from there to the end of what was typed, as they were when the command started.
    pub rows: u16,
    /// Rows of it above the viewport: `row` is then the viewport's first. Such a command is only
    /// sent when it failed, for its mark.
    pub above: u16,
    /// Unix time in milliseconds, on the server's clock.
    pub started_ms: u64,
    pub outcome: WireCommandOutcome,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireCommandOutcome {
    Running,
    Finished {
        duration_ms: u64,
        exit_code: Option<i32>,
    },
    /// The shell came back to a prompt without saying how the command ended.
    Unknown,
}

fn is_failure(exit_code: i32) -> bool {
    const INTERRUPTED: i32 = 128 + 2;
    const SUSPENDED: i32 = 128 + 20;
    ![0, INTERRUPTED, SUSPENDED].contains(&exit_code)
}

impl WireCommandOutcome {
    /// Whether the command failed: it ended with an exit code other than 0, and not because the
    /// user pressed Ctrl+C or Ctrl+Z.
    pub fn failed(self) -> bool {
        matches!(self, Self::Finished { exit_code: Some(code), .. } if is_failure(code))
    }
}

/// What a jump through a pane's history stops at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireJumpStop {
    /// OSC 133 prompts and agent turn starts.
    Prompt,
    /// Commands that failed ([`WireCommandOutcome::failed`]).
    FailedCommand,
}

/// Maximum pixel payload bytes carried by a single `ServerMsg::ImageData` chunk.
pub const IMAGE_CHUNK_BYTES: usize = 4 * 1024 * 1024;

/// Kitty z-layer of a placement relative to the cell grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WireImageLayer {
    /// Below non-default cell backgrounds (`z < i32::MIN / 2`).
    BelowBg,
    /// Above cell backgrounds, below text (`i32::MIN / 2 <= z < 0`).
    BelowText,
    /// Above text (`z >= 0`).
    AboveText,
}

/// One visible Kitty graphics placement with server-resolved geometry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WirePlacement {
    pub image_id: u32,
    pub placement_id: u32,
    /// Image generation this placement was resolved against (matches `WireImageChunk::generation`).
    pub image_generation: u64,
    pub z: i32,
    pub layer: WireImageLayer,
    /// Viewport-relative top-left cell (row may be negative when partially scrolled off).
    pub col: i32,
    pub row: i32,
    /// Pixel offset inside the top-left cell.
    pub x_offset: u32,
    pub y_offset: u32,
    /// Rendered size in (server-side cell-metric) pixels.
    pub pixel_width: u32,
    pub pixel_height: u32,
    /// Source rectangle in image pixels.
    pub source_x: u32,
    pub source_y: u32,
    pub source_width: u32,
    pub source_height: u32,
}

/// Pixel format of decoded image data (never PNG; see [`WireImageEncoding`] for compression).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WireImageFormat {
    Rgb,
    Rgba,
    Gray,
    GrayAlpha,
}

impl WireImageFormat {
    pub const fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Rgb => 3,
            Self::Rgba => 4,
            Self::Gray => 1,
            Self::GrayAlpha => 2,
        }
    }
}

/// How the `bytes` of a [`WireImageChunk`] hold its pixels. A client asks for an encoding with
/// `ClientMsg::SetImageEncoding` (ADR-0028); the server may still send any chunk `Raw`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WireImageEncoding {
    /// The pixels themselves.
    #[default]
    Raw,
    /// One zstd frame that decompresses to the chunk's pixels.
    Zstd,
}

/// A chunk of one image's decoded pixels. Chunks for a given `(pane, image_id, generation)`
/// arrive in order with increasing `offset`; the image is complete when `offset` plus the
/// chunk's pixel length (`bytes` once decoded, at most [`IMAGE_CHUNK_BYTES`]) reaches
/// `total_len`. `offset` and `total_len` count pixel bytes, whatever the encoding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireImageChunk {
    pub pane: PaneId,
    pub image_id: u32,
    pub generation: u64,
    pub width: u32,
    pub height: u32,
    pub format: WireImageFormat,
    pub encoding: WireImageEncoding,
    pub total_len: u32,
    pub offset: u32,
    #[serde(with = "serde_byte_buf")]
    pub bytes: Vec<u8>,
}

/// Borrowed zero-copy serialization twin of [`WireImageChunk`], encoding identically to
/// `ServerMsg::ImageData(WireImageChunk)` without copying up to 4 MiB of pixels into a `Vec<u8>`.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct WireImageChunkRef<'a> {
    pub pane: PaneId,
    pub image_id: u32,
    pub generation: u64,
    pub width: u32,
    pub height: u32,
    pub format: WireImageFormat,
    pub encoding: WireImageEncoding,
    pub total_len: u32,
    pub offset: u32,
    #[serde(serialize_with = "serde_byte_buf::serialize")]
    pub bytes: &'a [u8],
}

/// Serializes identically to `ServerMsg::ImageData(WireImageChunk)` from a borrowed pixel slice.
pub struct ServerMsgImageDataRef<'a>(pub WireImageChunkRef<'a>);

impl Serialize for ServerMsgImageDataRef<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Variant index 7 == `ServerMsg::ImageData` (verified by unit test).
        serializer.serialize_newtype_variant("ServerMsg", 7, "ImageData", &self.0)
    }
}

/// Serialize `Vec<u8>` as a single byte string (memcpy) instead of a per-element sequence.
mod serde_byte_buf {
    use std::fmt;

    use serde::de::{self, SeqAccess, Visitor};
    use serde::{Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(bytes)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        struct BytesVisitor;
        impl<'de> Visitor<'de> for BytesVisitor {
            type Value = Vec<u8>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a byte string")
            }
            fn visit_bytes<E: de::Error>(self, v: &[u8]) -> Result<Vec<u8>, E> {
                Ok(v.to_vec())
            }
            fn visit_byte_buf<E: de::Error>(self, v: Vec<u8>) -> Result<Vec<u8>, E> {
                Ok(v)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<u8>, A::Error> {
                let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0));
                while let Some(b) = seq.next_element()? {
                    out.push(b);
                }
                Ok(out)
            }
        }
        d.deserialize_byte_buf(BytesVisitor)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireKeyAction {
    Release,
    Press,
    Repeat,
}

/// Structured platform key event sent from GUI → Server so `iskra-server` runs
/// `libghostty-vt`'s `KeyEncoder` against the focused pane's live Kitty keyboard stack.
/// The key behind a pane focus/resize request, offered to the pane first (ADR-0020): when the
/// pane's foreground program is one of `programs` (e.g. `nvim`), the server writes `key` to the
/// pane instead of moving focus or resizing, like tmux's `is_vim` bindings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WirePassthrough {
    pub key: WireKeyEvent,
    /// Program names matched against the foreground process name (`/proc/<pid>/comm`).
    pub programs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireKeyEvent {
    pub action: WireKeyAction,
    /// `GhosttyKey` discriminant (`i32`).
    pub key: i32,
    pub mods: u16,
    pub consumed_mods: u16,
    pub composing: bool,
    pub utf8: Option<String>,
    pub unshifted_codepoint: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireMouseAction {
    Press,
    Release,
    Motion,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireMouseButton {
    Left,
    Right,
    Middle,
    WheelUp,
    WheelDown,
    WheelLeft,
    WheelRight,
}

/// Pane-local mouse event forwarded from GUI → Server for `libghostty-vt` mouse encoding.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WireMouseEvent {
    pub action: WireMouseAction,
    pub button: Option<WireMouseButton>,
    pub mods: u16,
    pub x_px: f32,
    pub y_px: f32,
    pub any_button_pressed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: SessionId,
    pub name: String,
    pub active_tab: TabId,
    pub focused_pane: PaneId,
    pub tab_count: u16,
    pub pane_count: u16,
    pub cols: u16,
    pub rows: u16,
    pub attached_clients: u32,
    pub title: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct UiPromptId(pub u64);

/// A `ServerMsg::HostRequest` its window has yet to answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HostRequestId(pub u64);

/// A `ServerMsg::OpenAsk` its window has yet to answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OpenAskId(pub u64);

/// A path or address `iskra open` asks a window to route by the window's own `[open]` rules
/// (ADR-0039). The asker has found what a path names on the server's machine; the window matches
/// the rule and carries it out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireOpenAsk {
    /// The pane it is opened from. The window asked is one that shows this pane's session.
    pub pane: PaneId,
    /// The text that was asked to be opened: an address, or what named the file.
    pub raw: String,
    /// The file or directory `raw` names; `None` for an address.
    pub file: Option<WireOpenFile>,
    /// Said over the rule's placement (`--right`, `--down`, `--tab`, `--popup`).
    pub place: Option<WireOpenPlace>,
    /// The share the split pane keeps, in thousandths (`--ratio`).
    pub ratio_permille: Option<u16>,
    /// A popup's size, in percent of the window (`--width`, `--height`).
    pub width: Option<u8>,
    pub height: Option<u8>,
    /// Whether the pane opened or reused gets the focus (`-b`); the rule decides when `None`.
    pub focus: Option<bool>,
    /// Use the rule of this name.
    pub rule: Option<String>,
    /// Say what would be done and do nothing.
    pub dry_run: bool,
    /// The popup an earlier target of the same command opened: a rule that would open another
    /// in its place fails.
    pub keep_popup: Option<PaneId>,
    /// The editor an earlier target of the same command started. A file for the editor goes to
    /// it; while it is not up, the answer is [`WireOpenAnswer::EditorStarting`].
    pub editor: Option<PaneId>,
}

/// A file or directory of the server's machine, for [`WireOpenAsk`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireOpenFile {
    /// Absolute.
    pub path: String,
    pub is_dir: bool,
    /// 1-based, 0 for none.
    pub line: u32,
    pub col: u32,
}

/// Where a new pane goes, for [`WireOpenAsk`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireOpenPlace {
    Split(SplitAxis),
    Tab,
    Popup,
}

/// What opening a target came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireOpenAction {
    /// A rule's command in a new pane.
    Run,
    /// The editor: a pane serving `open`, a Neovim of the tab, or `[editor]` in a new pane.
    Editor,
    /// A method of a pane was called.
    Rpc,
    /// Handed to the desktop.
    Desktop,
    /// `cd` at a prompt, or a new shell in the directory.
    Cd,
    /// Copied.
    Yank,
    /// A Lua opener opened it itself.
    Lua,
    /// A pane link: its pane got the focus.
    Focus,
}

impl WireOpenAction {
    /// The name `iskra open --json` and `iskra.open` report.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Run => "run",
            Self::Editor => "editor",
            Self::Rpc => "rpc",
            Self::Desktop => "desktop",
            Self::Cd => "cd",
            Self::Yank => "yank",
            Self::Lua => "lua",
            Self::Focus => "focus",
        }
    }
}

/// What a window did with a [`WireOpenAsk`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireOpenDone {
    /// The rule that took it; `None` for a default.
    pub rule: Option<String>,
    pub action: WireOpenAction,
    /// Where the new pane went.
    pub placement: Option<WireOpenPlace>,
    /// The pane started or reused.
    pub pane: Option<PaneId>,
    /// What was started.
    pub argv: Vec<String>,
    /// An existing pane took it.
    pub reused: bool,
}

/// How a [`WireOpenAsk`] ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireOpenAnswer {
    /// Opened, or for a dry run what would be.
    Done(WireOpenDone),
    /// Not opened, and why.
    Failed(String),
    /// No window shows the pane's session, or the one asked moved on first or did not take the
    /// ask in time. Nothing was opened: the asker routes the target itself, by the rules of its
    /// own machine.
    NoWindow,
    /// It goes to the editor [`WireOpenAsk::editor`] names, which does not take files yet.
    /// Nothing was opened: the asker waits for that editor, and asks again without it if it
    /// never comes up.
    EditorStarting {
        /// The rule that sent it to the editor.
        rule: Option<String>,
        focus: bool,
    },
}

/// Single selectable option inside `WireUiPromptKind::Pick`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WirePickOption {
    /// Value returned on stdout / JSON when selected (defaults to `label`).
    pub value: String,
    /// Primary display label rendered in the picker row.
    pub label: String,
    /// Optional secondary detail / description / shortcut badge rendered muted.
    pub detail: Option<String>,
}

/// Scriptable native GPU UI prompt specification (`iskra input` / `iskra pick`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireUiPromptKind {
    /// Free-text input modal (`rex.ui.input` equivalent).
    Input {
        title: String,
        placeholder: Option<String>,
        initial_value: String,
        confirm_label: Option<String>,
        password: bool,
        /// Keep the prompt open when confirmed blank, instead of submitting that.
        required: bool,
    },
    /// Fuzzy searchable choice picker modal (`rex.ui.pick` equivalent).
    Pick {
        title: String,
        placeholder: Option<String>,
        initial_query: String,
        options: Vec<WirePickOption>,
        allow_custom: bool,
        multi: bool,
    },
    /// Search of the command history (ADR-0038), asked for by the shell of `pane`. The value
    /// submitted is the command to put on its line.
    History {
        pane: PaneId,
        /// The one `pane` is in.
        session: String,
        /// The shell's directory, and the project it is in.
        dir: String,
        project: Option<String>,
        /// What is on the line.
        words: String,
    },
}

/// Outcome of a native GPU UI prompt returned from GUI -> Server -> CLI caller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireUiPromptResult {
    Submitted {
        /// Selected or typed value(s) (1 item for `Input` or single-select `Pick`).
        values: Vec<String>,
        /// Original 0-based indices into `options` (empty for `Input` or custom entries).
        indices: Vec<usize>,
    },
    Cancelled {
        /// Machine-readable reason (e.g. `"escape"`, `"closed"`, `"client_disconnected"`).
        reason: String,
    },
}

/// Requests from a client.
///
/// **Frozen prefix.** `postcard` encodes a variant as its index, so the first variants here and in
/// [`ServerMsg`] keep their position and fields forever: they are how a client of any version
/// talks to a daemon of any other version (`daemons`, ADR-0016). `Hello` has been variant 0 with a
/// single `u32` since v1; `Inventory` is frozen from v31 ([`daemons::INVENTORY_SINCE`]). Add new
/// variants after them; `stable_wire_prefix_never_changes` pins the bytes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ClientMsg {
    // --- frozen: index 0 ---
    Hello {
        protocol_version: u32,
    },
    // --- frozen: index 1 ---
    /// What a daemon holds, answered with `ServerMsg::Inventory` by any v31+ daemon whatever the
    /// client's version, with or without `Hello` first.
    Inventory,
    // --- end of frozen prefix ---
    /// Attach to an existing named session, or create it if missing.
    Attach {
        session: Option<String>,
        viewport: WireViewport,
    },
    Detach,
    /// Resize the attached session's total viewport (recomputes split tree rects).
    ResizeViewport {
        viewport: WireViewport,
    },
    KeyInput {
        pane: PaneId,
        event: WireKeyEvent,
    },
    MouseInput {
        pane: PaneId,
        event: WireMouseEvent,
    },
    /// Outer GUI window focus gained/lost (routed to the session's currently focused pane).
    WindowFocus {
        focused: bool,
    },
    Paste {
        pane: PaneId,
        text: String,
    },
    Scroll {
        pane: PaneId,
        delta: isize,
    },
    ScrollTop {
        pane: PaneId,
    },
    ScrollBottom {
        pane: PaneId,
    },
    /// Scroll viewport so absolute screen `row` is at the top of the viewport.
    ScrollToRow {
        pane: PaneId,
        row: u64,
    },
    /// Scroll to the prompt of a command by its [`WireRunOutput::run`]. The view stays where it is
    /// if that row is gone.
    ScrollToRun {
        pane: PaneId,
        run: String,
    },
    /// Search the pane's full scrollback + active screen for `query`.
    /// `case_sensitive: None` selects smart-case.
    SearchScrollback {
        pane: PaneId,
        query: String,
        case_sensitive: Option<bool>,
        /// Absolute `(row, col)` the search starts from. When there are more matches than one
        /// answer holds, the ones around it are sent.
        around: (u64, u16),
    },
    /// Extract plain text from an arbitrary absolute screen-coordinate range (for cross-scrollback copy).
    ExtractRange {
        pane: PaneId,
        start_row: u64,
        start_col: u16,
        end_row: u64,
        end_col: u16,
        mode: WireSelectionMode,
    },
    /// Jump viewport to previous (`delta < 0`) or next (`delta > 0`) `stop`.
    JumpTo {
        pane: PaneId,
        stop: WireJumpStop,
        delta: isize,
    },
    /// Locate (and optionally extract) an OSC 133 command's output range or an agent turn.
    ///
    /// - `at_row: None`: targets the most recent non-empty command output / completed turn.
    /// - `at_row: Some(row)`: targets the block enclosing `row`: the command output after the
    ///   nearest prompt above it, or the turn whose start mark is the nearest anchor above it
    ///   (falling back to the preceding block when that one is still empty or in progress).
    /// - `yank: true`: also extracts and returns the plain text in `ServerMsg::CommandOutputRange`.
    ///   For a turn this is the reply the agent reported, not screen text.
    QueryCommandOutput {
        pane: PaneId,
        at_row: Option<u64>,
        yank: bool,
        source: WireBlockSource,
    },
    /// Query the OSC 8 hyperlink URI at a 0-based viewport `(row, col)` cell.
    QueryHyperlink {
        pane: PaneId,
        row: u16,
        col: u16,
        /// When `true`, client intends to open the URL (a click with the link modifier held); when `false`, hover preview.
        open: bool,
    },
    /// Acknowledge rendering of a `WireFrameUpdate { seq, .. }` for 1-in-flight backpressure pacing.
    FrameAck {
        seq: u64,
    },
    /// Request fresh full frames for every pane the client views: the visible panes of its
    /// attached session and the panes it watches (used when a partial update with `row_copies`
    /// arrives for a pane not currently in the client's cache).
    RequestResync,

    // ---- Multiplexer control plane ----
    ListSessions,
    KillSession {
        target: String,
    },
    GetLayout {
        session: Option<String>,
    },
    /// Create a client-less session running `command` (default shell when empty). Replies
    /// `PaneCreated`, or `Error` when a session with that name exists.
    ///
    /// - `pinned: true`: `cols`×`rows` is fixed; attaching or resizing GUIs don't change it
    ///   (only `ResizeSession` does).
    /// - `hidden: true`: see `SessionOverview::hidden`.
    NewSession {
        name: String,
        cols: u16,
        rows: u16,
        cwd: Option<String>,
        command: Vec<String>,
        pinned: bool,
        hidden: bool,
    },
    NewTab {
        session: Option<String>,
        name: Option<String>,
        cwd: Option<String>,
        command: Option<Vec<String>>,
        focus: bool,
    },
    SelectTab {
        session: Option<String>,
        /// 1-based tab index (`1..=N`).
        index: usize,
        create_if_missing: bool,
    },
    RenameTab {
        tab: TabId,
        name: String,
    },
    SplitPane {
        session: Option<String>,
        pane: Option<PaneId>,
        axis: SplitAxis,
        /// Fraction `[0.1..=0.9]` allocated to the *existing* pane (`0.5` = equal split).
        ratio: f32,
        cwd: Option<String>,
        command: Option<Vec<String>>,
        focus: bool,
    },
    ClosePane {
        session: Option<String>,
        pane: Option<PaneId>,
    },
    ToggleZoom {
        session: Option<String>,
    },
    FocusDirection {
        session: Option<String>,
        dir: Direction,
        /// Hand the key to the focused pane instead when its program wants it.
        passthrough: Option<WirePassthrough>,
    },
    FocusPane {
        pane: PaneId,
    },
    ResizePane {
        session: Option<String>,
        pane: Option<PaneId>,
        dir: Direction,
        /// Fractional ratio adjustment (e.g. `0.05`).
        delta: f32,
        /// Hand the key to the pane instead when its program wants it.
        passthrough: Option<WirePassthrough>,
    },
    OpenPopup {
        session: Option<String>,
        width_pct: u8,
        height_pct: u8,
        cwd: Option<String>,
        command: Option<Vec<String>>,
    },
    ClosePopup {
        session: Option<String>,
    },
    /// Switch an attached client live to another session (creating it if `create_if_missing`).
    SwitchSession {
        session: String,
        create_if_missing: bool,
        /// Optional root working directory when creating a new session (ADR-0025).
        cwd: Option<String>,
        viewport: WireViewport,
    },
    /// Query full overview of all sessions, tabs, panes, CWDs, processes, and agent statuses.
    GetOverview,
    /// Enable/disable live server pushes of `ServerMsg::OverviewUpdate` (used by sidebar / switcher).
    SubscribeOverview {
        enabled: bool,
    },
    /// Subscribe or unsubscribe to structured real-time server events (`ServerMsg::Event`).
    ///
    /// - `session`: optional session name or numeric ID filter (`None` = all sessions + server events).
    /// - `filters`: event type names or category prefixes (e.g. `"pane.exited"`, `"status"`, `"tab.*"`).
    ///   Empty `filters` subscribes to all event types.
    SubscribeEvents {
        enabled: bool,
        session: Option<String>,
        filters: Vec<String>,
    },
    /// Report or clear (`state: None`) a program/agent status record for a pane.
    SetAgentStatus {
        pane: PaneId,
        id: Option<String>,
        state: Option<WireAgentState>,
        kind: Option<WireBlockedKind>,
        progress: Option<u8>,
        app: Option<String>,
        title: Option<String>,
        message: String,
    },
    /// Event-driven wait until target pane(s) reach one of `states`, or stall when `stalled`
    /// (or vanish).
    WaitForStatus {
        targets: Vec<PaneId>,
        states: Vec<WireAgentState>,
        /// Also match a `working` pane once it is stalled (`WireAgentStatus::quiet_since_ms`).
        stalled: bool,
        any: bool,
        /// Match one of `states` only if it was reported after this time (`updated_at_ms`), so
        /// that the state a pane is in already does not count.
        newer_than_ms: Option<u64>,
    },
    CloseTab {
        session: Option<String>,
        tab: Option<TabId>,
    },
    SelectTabById {
        session: Option<String>,
        tab: TabId,
    },
    MoveTab {
        session: Option<String>,
        tab: TabId,
        new_slot: usize,
    },
    SwapPane {
        session: Option<String>,
        pane: Option<PaneId>,
        dir: Direction,
    },
    /// Swap the tree positions of two panes in the same tab (any tab, not just the active one).
    /// Focus stays on the same pane id, so the focused pane follows its content.
    SwapPanes {
        a: PaneId,
        b: PaneId,
    },
    /// Rebalance every split ratio in a tab so sibling panes share space equally.
    /// `tab: None` = the session's active tab.
    EqualizePanes {
        session: Option<String>,
        tab: Option<TabId>,
    },
    /// List panes whose agent needs attention, most urgent first
    /// (`waiting`, then `error`, then stalled `working`, then `done`; oldest `state_since_ms` first
    /// within each).
    QueryAttention,
    /// Query same-tab candidate panes and source-pane cwd metadata so the CLI can discover and
    /// talk to a running Neovim directly without touching the server's event loop with `/proc`
    /// scans or editor socket I/O. Replies `EditorCandidates` (or `Error` if `pane` is unknown).
    FindEditor {
        pane: PaneId,
    },
    /// Encode and write a key to `pane` only while its agent is `waiting`
    /// (answering a permission prompt from the sidebar or a desktop notification).
    /// Replies `Ok`, `SendRefused`, or `Error`.
    ReplyToWaiting {
        pane: PaneId,
        event: WireKeyEvent,
        /// When set, refuse with `"agent_prompt_changed"` if the waiting status's
        /// `state_since_ms` no longer matches (prevents answering a newer prompt).
        expected_state_since_ms: Option<u64>,
        /// When set, refuse with `"agent_prompt_changed"` unless the waiting status's `kind`
        /// matches (e.g. `Permission` for notification Approve actions).
        expected_kind: Option<WireBlockedKind>,
    },
    SendText {
        pane: PaneId,
        text: String,
        /// When `true`, refuse sending if the pane's agent status is `Waiting`.
        refuse_if_waiting: bool,
        /// When `true`, deliver as a paste: wrapped in bracketed-paste markers if the pane enabled
        /// DEC 2004 (one atomic paste for TUIs), with the same sanitizing as `Paste`.
        bracketed: bool,
        /// When `true`, refuse with `SendRefused { reason: "bracketed_paste_disabled" }` if the
        /// pane does not currently have DEC 2004 enabled (prevents raw multi-line execution).
        require_bracketed: bool,
        /// When `true`, refuse with `SendRefused { reason: "no_agent" }` unless an agent runs in the
        /// pane. A shell the agent has quit to has DEC 2004 enabled as well, and would run the text.
        require_agent: bool,
    },
    CapturePane {
        pane: PaneId,
        /// When `Some(n)`, return the last `n` lines from scrollback + active screen;
        /// when `None`, return the current visible viewport.
        lines: Option<usize>,
    },
    /// Apply a new terminal color theme live across all panes on the server (`session: None`), or
    /// only to one session (`session: Some(name_or_id)`). `theme: None` clears a session override
    /// (or all session overrides when `session: None`) back to the daemon's default theme.
    SetTheme {
        session: Option<String>,
        theme: Option<WireTheme>,
    },
    /// Reload server configuration from disk and broadcast `ConfigReloaded` to attached clients.
    ReloadConfig,
    /// Request an interactive native GPU UI prompt (`input` / `pick`) on an attached GUI client.
    RequestUiPrompt {
        session: Option<String>,
        prompt: WireUiPromptKind,
    },
    /// Reply from an attached GUI client resolving a prior `ServerMsg::UiPromptRequest`.
    RespondUiPrompt {
        id: UiPromptId,
        result: WireUiPromptResult,
    },
    /// Refresh rate (millihertz) of the fastest output the client's window is on; `0` = unknown.
    /// The server paces unprompted (non-input) frames for this client's session to it.
    DisplayRefresh {
        millihertz: u32,
    },
    /// Report the agent conversation a pane runs (`iskra set-agent-session`). Replies `Ok`, or
    /// `Error` for an unknown pane, an invalid record, or an agent that is not the pane's.
    SetAgentSession {
        pane: PaneId,
        report: WireAgentReport,
        /// The agent's process. It must have the pane's terminal. Without one the report is
        /// refused while an agent that named itself runs, and is not kept for a restart
        /// (ADR-0037).
        owner: Option<u32>,
    },
    /// Report an agent turn step for a pane (`iskra set-turn`). Replies `Ok`, or `Error` for an
    /// unknown pane or invalid `app`.
    SetTurn {
        pane: PaneId,
        op: WireTurnOp,
    },
    /// Start (`enabled: true`) or stop receiving `pane`'s `FrameUpdate`s, whether or not the
    /// client is attached and wherever the pane sits in its session's layout (ADR-0015).
    ///
    /// Replies `Ok`, or `Error` when starting a watch on an unknown pane. Starting is followed
    /// by a full frame, so repeating it resyncs that one pane. The pane keeps the size its
    /// layout gave it (`cols`/`rows` of each update). The server ends the watch with
    /// `ServerMsg::WatchEnded` when the pane exits.
    WatchPane {
        pane: PaneId,
        enabled: bool,
    },
    /// Set a session's viewport without attaching to it (ADR-0015). Unlike `ResizeViewport`,
    /// this also resizes a pinned session, which stays pinned. Replies `Ok` or `Error`.
    ResizeSession {
        /// Session name or numeric id.
        session: String,
        viewport: WireViewport,
    },
    /// A request whose answer comes back as one `ServerMsg::Reply { id, reply }`, so a client with
    /// many requests in flight on one connection knows which one it answers (ADR-0018).
    Request {
        id: RequestId,
        request: WireRequest,
    },
    /// Apply a config's daemon settings (ADR-0022): what `ReloadConfig` does with the daemon's
    /// own config file, from a config the client read. With `announce`, the daemon then also
    /// tells the clients showing panes `ConfigReloaded` and emits `config.reloaded`, as
    /// `ReloadConfig` does. Replies `Ok`.
    ApplyServerConfig {
        config: WireServerConfig,
        announce: bool,
    },
    /// Set, pin from a pane, or clear a session's root working directory (ADR-0025). Replies `Ok` or `Error`.
    SetSessionCwd {
        session: Option<String>,
        cwd: WireSessionCwd,
    },
    /// Queue a question in the server's Inbox (`iskra ask-human`) and wait until answered or
    /// dismissed. Disconnecting removes the pending question. Replies `HumanQuestionAnswered`.
    AskHuman {
        pane: Option<PaneId>,
        app: Option<String>,
        title: Option<String>,
        question: String,
        options: Vec<WirePickOption>,
        allow_custom: bool,
    },
    /// Wait until a `WireMailKind::Reply` arrives referencing `id`, or the target pane exits.
    /// Replies `MailReply` (or `Error` if `id` is unknown).
    WaitMailReply {
        id: MailId,
    },
    /// How this client wants Kitty image pixels sent from now on (ADR-0028). A GUI attached
    /// through `iskra remote` asks for `Zstd`; every client starts with `Raw`, which costs the
    /// daemon nothing. No reply.
    SetImageEncoding {
        encoding: WireImageEncoding,
    },
    /// Hold this client's view of `pane` where it is (ADR-0027), as copy mode does while it is
    /// open: output arriving in the pane no longer moves the rows the client is shown, even at
    /// the bottom. Scrolling moves a held view as usual, and to the bottom it stays held there.
    /// Releasing the hold makes the client follow the pane again if the view is at the bottom
    /// or was left there; a view scrolled into history stays where it is. No reply.
    HoldView {
        pane: PaneId,
        hold: bool,
    },
    /// This connection is a window with a person at it (ADR-0029), attached or not: the daemon
    /// stamps the Inbox answers and mail it sends as the human's. `Attach` and `SwitchSession`
    /// imply it. No reply.
    IdentifyWindow,
    /// Stop showing the attached session and keep the connection (ADR-0029): what `Detach` does,
    /// except that subscriptions, watches and scrolled views stay and the connection stays open.
    /// The client is sent pane notes again on its next attach. Replies `Ok`.
    Leave,
    /// This window adds and drops hosts when `iskra connect-host` / `disconnect-host` ask
    /// (ADR-0029): the daemon may send it `ServerMsg::HostRequest`. Sent by a window whose own
    /// server is on its machine, and to that server alone, so no other host can make a window
    /// run `ssh`. No reply.
    TakeHostRequests,
    /// Ask the most recently used window that sent `TakeHostRequests` to add `host` to the hosts
    /// it shows sessions of, or to drop it. The daemon only passes it on. Replies `Ok` once the
    /// window did it, or `Error` saying why not.
    RequestHost {
        host: String,
        op: WireHostOp,
    },
    /// A window's answer to `ServerMsg::HostRequest`: done, or why not. No reply.
    HostRequestDone {
        id: HostRequestId,
        error: Option<String>,
    },
    /// A pane RPC provider's answer to `ServerMsg::PaneRpcRequest`. No reply.
    RespondPaneRpc {
        id: PaneRpcId,
        result: WirePaneRpcResult,
    },
    /// This client no longer has the Kitty images it was sent (a GPU reset took its textures):
    /// send them again. No reply.
    ResendImages,
    /// Press keys in the pane one after the other, by their tmux names (`Enter`, `C-c`, `M-Up`).
    /// Anything that names no key is typed as text. Answered with [`ServerMsg::Ok`].
    SendKeys {
        pane: PaneId,
        keys: Vec<String>,
    },
    /// The wheel moved `lines` over a pane whose program does not track the mouse: scroll the
    /// view, or press the arrow keys for a full-screen program, which has no history to show
    /// (DEC mode 1007).
    Wheel {
        pane: PaneId,
        lines: isize,
    },
    /// A window's answer to `ServerMsg::OpenAsk` (ADR-0039). No reply.
    AnswerOpenAsk {
        id: OpenAskId,
        answer: WireOpenAnswer,
    },
    /// Move `pane` to a new position in its tab's split tree (collapsing its old split and
    /// re-inserting it beside another pane or along an outer edge of the tab).
    MovePane {
        pane: PaneId,
        place: WirePanePlace,
    },
}

/// Where [`ClientMsg::MovePane`] places `pane` in its tab's split tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WirePanePlace {
    /// Split `target` so `pane` sits on `side` of it (`Left`/`Up` = first, `Right`/`Down` = second).
    Beside { target: PaneId, side: Direction },
    /// Wrap the whole tab's remaining tree so `pane` spans the full `side` edge of the tab.
    Edge { side: Direction },
}

/// What `iskra connect-host` / `disconnect-host` ask a window to do with a host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireHostOp {
    Connect,
    Disconnect,
}

/// Requests that can be sent with a [`RequestId`] via [`ClientMsg::Request`] (ADR-0018).
///
/// Non-recursive by construction (unlike wrapping `Box<ClientMsg>`), so unsupported requests are
/// unrepresentable on the wire and nested `Request` frames cannot overflow the daemon's stack
/// during `postcard` deserialization.
///
/// The multiplexer verbs here (`NewSession` … `GetOverview`) do what the `ClientMsg` of the same
/// name does, answered as one reply: a client running scripts (`config.lua` actions) has many in
/// flight among frames and layouts and pairs each answer with its request. Those that start a
/// pane also take `env`, set in its program's environment: names are not empty and hold no `=`
/// or NUL, values hold no NUL, and the `ISKRA_*` variables iskra sets itself cannot be given.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum WireRequest {
    ExtractRange {
        pane: PaneId,
        start_row: u64,
        start_col: u16,
        end_row: u64,
        end_col: u16,
        mode: WireSelectionMode,
    },
    SendText {
        pane: PaneId,
        text: String,
        refuse_if_waiting: bool,
        bracketed: bool,
        require_bracketed: bool,
        require_agent: bool,
    },
    /// List the pane's commands that printed something (OSC 133) and its completed agent turns,
    /// newest first. Answered with [`WireReply::CommandOutputs`].
    ListCommandOutputs { pane: PaneId },
    /// The whole output or reply of entry `index` of the listing `list`. Answered with
    /// [`WireReply::ExtractedText`], or `Error` when the pane was listed again since, a command's
    /// output has left scrollback or the pane was resized, or a reply is no longer kept.
    ExtractCommandOutput { pane: PaneId, list: u64, index: u32 },
    /// The row of the `delta`-th `stop` above (`delta < 0`) or below `from_row`, or the furthest
    /// one there is. Nothing scrolls. Answered with [`WireReply::StopRow`].
    FindStop {
        pane: PaneId,
        stop: WireJumpStop,
        from_row: u64,
        delta: isize,
    },
    /// Add a note to the pane. Answered with `Ok`, after the [`ServerMsg::PaneNotes`] that
    /// includes it.
    AddNote {
        pane: PaneId,
        quote: String,
        note: String,
    },
    /// Drop these notes from the pane; ids it doesn't have are ignored. Answered as `AddNote`.
    DropNotes { pane: PaneId, ids: Vec<u64> },
    /// A client-less session, as [`ClientMsg::NewSession`]. Answered with
    /// [`WireReply::PaneCreated`].
    NewSession {
        name: String,
        cols: u16,
        rows: u16,
        /// The session's root, which its new tabs open in (ADR-0025).
        cwd: Option<String>,
        /// Where the first pane starts when that is not the root.
        start_cwd: Option<String>,
        command: Vec<String>,
        env: Vec<(String, String)>,
        pinned: bool,
        hidden: bool,
    },
    /// As [`ClientMsg::NewTab`]. Answered with [`WireReply::PaneCreated`].
    NewTab {
        session: Option<String>,
        name: Option<String>,
        cwd: Option<String>,
        command: Option<Vec<String>>,
        env: Vec<(String, String)>,
        focus: bool,
    },
    /// Answered with `Ok`.
    RenameTab { tab: TabId, name: String },
    /// Close a tab and every pane in it (`tab: None`: the session's active tab). Answered with
    /// `Ok`. With `if_idle`, a tab where a program is running stays open and the answer is
    /// [`WireReply::CloseBlocked`].
    CloseTab {
        session: Option<String>,
        tab: Option<TabId>,
        if_idle: bool,
    },
    /// As [`ClientMsg::SplitPane`]. Answered with [`WireReply::PaneCreated`].
    SplitPane {
        session: Option<String>,
        pane: Option<PaneId>,
        axis: SplitAxis,
        ratio: f32,
        cwd: Option<String>,
        command: Option<Vec<String>>,
        env: Vec<(String, String)>,
        focus: bool,
    },
    /// Answered with `Ok`. With `if_idle`, a pane where a program is running stays open and the
    /// answer is [`WireReply::CloseBlocked`].
    ClosePane {
        session: Option<String>,
        pane: Option<PaneId>,
        if_idle: bool,
    },
    /// Focus `pane`, selecting its tab. Answered with `Ok`.
    FocusPane { pane: PaneId },
    /// As [`ClientMsg::OpenPopup`]. Answered with [`WireReply::PaneCreated`].
    OpenPopup {
        session: Option<String>,
        width_pct: u8,
        height_pct: u8,
        cwd: Option<String>,
        command: Option<Vec<String>>,
        env: Vec<(String, String)>,
    },
    /// Answered with `Ok`, also when no popup is open.
    ClosePopup { session: Option<String> },
    /// As [`ClientMsg::CapturePane`]. Answered with [`WireReply::CapturedText`].
    CapturePane { pane: PaneId, lines: Option<usize> },
    /// Answered with [`WireReply::Overview`].
    GetOverview,
    /// As [`ClientMsg::SetTheme`]. Answered with `Ok` or `Error`.
    SetTheme {
        session: Option<String>,
        theme: Option<WireTheme>,
    },
    /// As [`ClientMsg::SetSessionCwd`]. Answered with `Ok` or `Error`.
    SetSessionCwd {
        session: Option<String>,
        cwd: WireSessionCwd,
    },
    /// Snapshot of the server's Inbox (attention agents, queued questions, active mail).
    /// Answered with [`WireReply::Inbox`].
    QueryInbox,
    /// Answer a queued [`WireHumanQuestion`]. `verified` is set by the server from client provenance.
    /// Answered with `Ok` or `Error`.
    AnswerHumanQuestion {
        id: QuestionId,
        value: String,
        option_index: Option<usize>,
    },
    /// Dismiss a queued [`WireHumanQuestion`]. Answered with `Ok` or `Error`.
    DismissHumanQuestion { id: QuestionId, reason: String },
    /// Store a message in the server-side agent mailbox and (when `deliver_to_pty` is true and
    /// `to_pane` is `Some`) safely paste it into the target pane when not `waiting` (or queue
    /// delivery until it leaves `waiting`). Without a `to_pane` it is for the user, a reply too.
    /// Answered with [`WireReply::MailSent`].
    SendMail {
        from_pane: Option<PaneId>,
        from_app: Option<String>,
        to_pane: Option<PaneId>,
        kind: WireMailKind,
        subject: Option<String>,
        body: String,
        reply_to: Option<MailId>,
        deliver_to_pty: bool,
    },
    /// List stored mailbox messages, optionally filtered by target pane and unread/dismissed state.
    /// Answered with [`WireReply::MailList`].
    ListMail {
        pane: Option<PaneId>,
        unread_only: bool,
        include_dismissed: bool,
    },
    /// Read one mailbox message by id (optionally marking it read). Answered with
    /// [`WireReply::MailMessage`] or `Error`.
    ReadMail { id: MailId, mark_read: bool },
    /// Mark a mailbox message dismissed (hides it from the Inbox) and read. Answered with `Ok` or `Error`.
    DismissMail { id: MailId },
    /// Find the file `location` (`path[:line[:col]]`, relative to `pane`'s cwd) names on the
    /// server's machine: the one of that whole name, if there is one. Answered with [`WireReply::Located`], or `Error` when there is none.
    LocatePath { pane: PaneId, location: String },
    /// Open `path`, relative to `pane`'s cwd, on the server's machine, at `line` and `col`
    /// (1-based, 0 for none).
    /// A file goes to a Neovim already running in `pane`'s tab (only that tab). A directory is
    /// entered by typing `cd` at `cd_pane`'s shell prompt. Answered with
    /// [`WireReply::OpenResult`].
    OpenInEditor {
        pane: PaneId,
        path: String,
        line: u32,
        col: u32,
        cd_pane: PaneId,
    },
    /// Attach this client to `session`, creating it only when `create_if_missing` is true
    /// (ADR-0029, point 7). Answered with `Ok` (immediately followed by `ServerMsg::Attached`,
    /// notes, layout and frames) or `Error` under this request's [`RequestId`], so another
    /// message's error cannot be taken for a refused switch.
    SwitchSession {
        session: String,
        create_if_missing: bool,
        cwd: Option<String>,
        viewport: WireViewport,
    },
    /// Set, merge, delete (`None` value), or atomically replace (`replace: true`) structured JSON
    /// state keys on `pane`. Answered with `Ok` or `Error`.
    SetPaneState {
        pane: PaneId,
        entries: Vec<(String, Option<String>)>,
        replace: bool,
    },
    /// Query structured JSON state (all keys when `state_keys` is empty) and registered RPC
    /// methods on `pane`. Answered with [`WireReply::PaneCaps`] or `Error`.
    GetPaneCaps {
        pane: PaneId,
        state_keys: Vec<String>,
    },
    /// Register named RPC methods on `pane`, owned by this client connection until unregistered,
    /// disconnected, or `pane` exits. Answered with `Ok` or `Error`.
    RegisterPaneMethods {
        pane: PaneId,
        methods: Vec<WirePaneMethod>,
    },
    /// Unregister RPC methods owned by this client on `pane` (all of them when `names` is empty).
    /// Answered with `Ok` or `Error`.
    UnregisterPaneMethods { pane: PaneId, names: Vec<String> },
    /// Invoke a named RPC method registered on `pane` with validated RFC 8259 JSON `params_json`.
    /// Proxied by the daemon to the method's provider; answered with [`WireReply::PaneRpcResult`]
    /// or `Error`. A provider that does not answer in `timeout_ms` is told that the call is over,
    /// and the caller gets the error `timeout`.
    CallPaneMethod {
        pane: PaneId,
        method: String,
        params_json: String,
        timeout_ms: Option<u32>,
    },
    /// The conversation `pane` had before the daemon was started again, for `iskra resume`. It is
    /// given out once. Answered with [`WireReply::AgentSession`] or `Error`.
    TakeRestoredAgentSession { pane: PaneId },
    /// Find commands in the history the daemon keeps (ADR-0038). Answered with
    /// [`WireReply::History`] or `Error`.
    SearchHistory(WireHistoryQuery),
    /// Take over a `.zsh_history` or the database of zsh-histdb at this absolute path. Answered
    /// with [`WireReply::HistoryImported`] or `Error`.
    ImportHistory { path: String },
    /// Delete every run of exactly this command. Answered with [`WireReply::HistoryDeleted`] or
    /// `Error`.
    DeleteFromHistory { text: String },
    /// Have the window that shows the session of [`WireOpenAsk::pane`] route a target by its own
    /// `[open]` rules (ADR-0039): the one used last of those that show it. The daemon only
    /// passes it on, as `ServerMsg::OpenAsk`. Answered with [`WireReply::Opened`], which is
    /// [`WireOpenAnswer::NoWindow`] at once when no window shows that session, and when the
    /// window asked does not take the ask ([`WireRequest::TakeOpenAsk`]) within
    /// [`OPEN_ASK_TAKEN_WITHIN_MS`], or `Error`.
    OpenInWindow(WireOpenAsk),
    /// A window takes the `ServerMsg::OpenAsk` it was sent, before it does anything about it.
    /// Answered with [`WireReply::Overview`] while the asker still waits: the window routes the
    /// target then, and the asker waits for its answer however long it takes. Answered with
    /// `Error` once the asker is gone or was told there is no window: the window does nothing.
    TakeOpenAsk { id: OpenAskId },
}

/// How long a window has to take a `ServerMsg::OpenAsk` ([`WireRequest::TakeOpenAsk`]) before
/// its asker is told that no window is there: a window that is attached but does not read, as
/// one on a suspended machine, would keep `iskra open` waiting until its connection breaks.
pub const OPEN_ASK_TAKEN_WITHIN_MS: u64 = 2000;

/// Which commands of the history to look at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireHistoryScope {
    Everything,
    /// The project this directory is in, all worktrees of its repository. The directory itself
    /// when it is in none.
    ProjectOf(String),
    /// A directory and what is below it.
    Dir(String),
    Session(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireHistoryQuery {
    /// Words that all have to match, as in the command palette.
    pub words: String,
    pub scope: WireHistoryScope,
    /// Only runs that failed.
    pub failed: bool,
    /// Every run by itself, not one entry for each command.
    pub every_run: bool,
    pub limit: u32,
}

/// A command in the history. What is `None` is not known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireHistoryEntry {
    pub text: String,
    /// The name of the machine it ran on.
    pub host: String,
    pub dir: Option<String>,
    pub project: Option<String>,
    pub session: Option<String>,
    /// Milliseconds since 1970.
    pub started_ms: Option<i64>,
    pub duration_ms: Option<i64>,
    pub exit: Option<i32>,
    /// How many of the runs looked at were of this command. The rest is about the latest one.
    pub runs: u32,
    /// Comparable with those of other daemons.
    pub score: i32,
    /// Where the output of that run still is.
    pub output: Option<WireRunOutput>,
}

impl WireHistoryEntry {
    /// The command on one line, with nothing in it a terminal would act on.
    pub fn one_line(&self) -> String {
        visible(&self.text).collect()
    }

    /// Whether the run failed, as [`WireCommandOutcome::failed`] says.
    pub fn failed(&self) -> bool {
        self.exit.is_some_and(is_failure)
    }

    /// How long ago the run started, as `3h`, or `now`.
    pub fn age(&self, now_ms: i64) -> Option<String> {
        let ago = now_ms.saturating_sub(self.started_ms?);
        Some(if ago < 1000 {
            "now".to_string()
        } else {
            in_one_unit(ago)
        })
    }

    /// How long it took, as `850ms`.
    pub fn took(&self) -> Option<String> {
        self.duration_ms.map(in_one_unit)
    }
}

/// `text` with its control characters escaped.
pub fn visible(text: &str) -> impl Iterator<Item = char> {
    text.chars().flat_map(|c| {
        let escaped = c.is_control().then(|| c.escape_default());
        let plain = (!c.is_control()).then_some(c);
        escaped.into_iter().flatten().chain(plain)
    })
}

/// `850ms`, `12s`, `5m`, `3h`, `40d`.
fn in_one_unit(ms: i64) -> String {
    // Another daemon can send any number.
    let ms = ms.max(0);
    let seconds = ms / 1000;
    match seconds {
        0 => format!("{ms}ms"),
        1..60 => format!("{seconds}s"),
        60..3600 => format!("{}m", seconds / 60),
        3600..86_400 => format!("{}h", seconds / 3600),
        _ => format!("{}d", seconds / 86_400),
    }
}

/// The output of a run of a command, in the scrollback of a pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireRunOutput {
    /// The session the pane is in now.
    pub session: String,
    pub pane: PaneId,
    /// The run, for [`ClientMsg::ScrollToRun`].
    pub run: String,
}

/// What became of the runs of an imported history.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireHistoryImport {
    pub added: u64,
    /// Were there, and got the directory and the outcome they did not have.
    pub completed: u64,
    /// Were there already.
    pub known: u64,
    /// Not taken, as they would not have been recorded (`[history] ignore`).
    pub ignored: u64,
    /// Of another host, or not UTF-8.
    pub unusable: u64,
}

/// A note the user took on a pane's text, kept by the server with the pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireNote {
    /// Given by the server and never reused, so a send or a review drops exactly the notes it
    /// showed, even when the list changed in between.
    pub id: u64,
    /// The quoted text.
    pub quote: String,
    /// What the user wrote about it.
    pub note: String,
}

/// One entry of a [`WireReply::CommandOutputs`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WirePastOutput {
    Command {
        /// The command as typed, on one line.
        command: String,
        /// The last line it printed.
        last_line: String,
        /// Screen rows its output takes.
        rows: u32,
    },
    /// The reply of a completed agent turn.
    AgentReply {
        app: Option<String>,
        /// One-line preview of the prompt it answers.
        prompt: Option<String>,
        /// The reply's first line with text, cut when long.
        first_line: String,
        /// Lines in the whole reply.
        lines: u32,
    },
}

/// Answer to a [`ClientMsg::Request`], carried by [`ServerMsg::Reply`] (ADR-0018).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireReply {
    Ok,
    Error {
        message: String,
    },
    SendRefused {
        pane: PaneId,
        reason: String,
    },
    ExtractedText {
        pane: PaneId,
        text: String,
    },
    CommandOutputs {
        pane: PaneId,
        /// Names this listing in [`WireRequest::ExtractCommandOutput`].
        list: u64,
        outputs: Vec<WirePastOutput>,
    },
    /// Absolute screen row, `None` when there is no such stop that way.
    StopRow {
        pane: PaneId,
        row: Option<u64>,
    },
    /// The pane a `NewSession`, `NewTab`, `SplitPane` or `OpenPopup` started.
    PaneCreated {
        session: SessionId,
        tab: TabId,
        pane: PaneId,
    },
    CapturedText {
        pane: PaneId,
        text: String,
    },
    Overview(Vec<SessionOverview>),
    Inbox(WireInboxSnapshot),
    MailSent(WireMailMessage),
    MailList(Vec<WireMailMessage>),
    MailMessage(WireMailMessage),
    /// Nothing was closed: these programs are running in what an `if_idle` close named, one
    /// name per busy pane.
    CloseBlocked {
        running: Vec<String>,
    },
    /// An existing file or directory, by its absolute path, and the 1-based position the location
    /// gave (0 where it gave none).
    Located {
        path: String,
        line: u32,
        col: u32,
        is_dir: bool,
    },
    /// Answer to [`WireRequest::OpenInEditor`].
    OpenResult(WireOpenOutcome),
    /// Answer to [`WireRequest::GetPaneCaps`].
    PaneCaps(WirePaneCaps),
    /// Answer to [`WireRequest::CallPaneMethod`].
    PaneRpcResult(WirePaneRpcResult),
    /// Answer to [`WireRequest::TakeRestoredAgentSession`].
    AgentSession(Option<WireAgentSession>),
    /// Answer to [`WireRequest::SearchHistory`], best first.
    History {
        found: Vec<WireHistoryEntry>,
        /// More were asked for and found, which do not fit in one answer.
        cut: bool,
    },
    /// Answer to [`WireRequest::ImportHistory`].
    HistoryImported(WireHistoryImport),
    /// Answer to [`WireRequest::DeleteFromHistory`].
    HistoryDeleted {
        runs: u32,
        /// False while another daemon keeps the deleted text on the disk. It is tried again.
        erased: bool,
    },
    /// Answer to [`WireRequest::OpenInWindow`].
    Opened(WireOpenAnswer),
}

impl WireReply {
    /// Convert a reply into the equivalent bare [`ServerMsg`] for unwrapped requests.
    pub fn into_server_msg(self) -> ServerMsg {
        match self {
            Self::Ok => ServerMsg::Ok,
            Self::Error { message } => ServerMsg::Error { message },
            Self::SendRefused { pane, reason } => ServerMsg::SendRefused { pane, reason },
            Self::ExtractedText { pane, text } => ServerMsg::ExtractedText { pane, text },
            Self::PaneCreated { session, tab, pane } => {
                ServerMsg::PaneCreated { session, tab, pane }
            }
            Self::CapturedText { pane, text } => ServerMsg::CapturedText { pane, text },
            Self::Overview(overview) => ServerMsg::OverviewUpdate(overview),
            // Only a wrapped request asks for these.
            Self::CommandOutputs { .. }
            | Self::StopRow { .. }
            | Self::Inbox(_)
            | Self::MailSent(_)
            | Self::MailList(_)
            | Self::MailMessage(_)
            | Self::CloseBlocked { .. }
            | Self::Located { .. }
            | Self::OpenResult(_)
            | Self::PaneCaps(_)
            | Self::PaneRpcResult(_)
            | Self::AgentSession(_)
            | Self::History { .. }
            | Self::HistoryImported(_)
            | Self::HistoryDeleted { .. }
            | Self::Opened(_) => ServerMsg::Error {
                message: "this answer is only sent in a reply".to_string(),
            },
        }
    }
}

/// Messages from the server. The first three variants are frozen; see [`ClientMsg`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerMsg {
    // --- frozen: index 0 ---
    Welcome {
        protocol_version: u32,
    },
    // --- frozen: index 1 ---
    Inventory(Inventory),
    // --- frozen: index 2 ---
    /// Also the reply to a `Hello` with another protocol version, so from v31 a mismatched client
    /// reads a readable reason instead of a misdecoded frame.
    Error {
        message: String,
    },
    // --- end of frozen prefix ---
    Attached {
        session: SessionId,
        session_name: String,
        session_cwd: Option<String>,
        tab: TabId,
        pane: PaneId,
    },
    LayoutUpdate(LayoutSnapshot),
    OverviewUpdate(Vec<SessionOverview>),
    FrameUpdate(WireFrameUpdate),
    /// Kitty graphics pixel data; always sent before the `FrameUpdate` that references it.
    ImageData(WireImageChunk),
    /// The server no longer references this image; clients may free its texture.
    ImageDrop {
        pane: PaneId,
        image_id: u32,
    },
    Sessions(Vec<SessionInfo>),
    PaneCreated {
        session: SessionId,
        tab: TabId,
        pane: PaneId,
    },
    FocusMoved {
        moved: bool,
        pane: PaneId,
        /// The request's passthrough key went to `pane` instead; focus was not moved.
        forwarded: bool,
    },
    /// Sent to the window used last on a session when someone else (`iskra focus`, which Neovim
    /// runs at its last split) asked to move focus in `dir` and no pane is there, so the window
    /// can focus its own chrome on that side.
    FocusEdge {
        dir: Direction,
    },
    /// Every note on `pane`, oldest first: sent to each window when they change, and for the panes
    /// that have any when a window attaches.
    PaneNotes {
        pane: PaneId,
        notes: Vec<WireNote>,
    },
    CapturedText {
        pane: PaneId,
        text: String,
    },
    WaitResult {
        matched: Vec<(PaneId, WireAgentStatus)>,
        gone: Vec<PaneId>,
    },
    SendRefused {
        pane: PaneId,
        reason: String,
    },
    /// Response to `ClientMsg::FindEditor`: source pane cwd metadata and same-tab pane candidates.
    EditorCandidates {
        source_osc7_cwd: Option<String>,
        source_fg_pgid: Option<i32>,
        source_child_pid: i32,
        candidates: Vec<WireEditorCandidate>,
    },
    /// Response to `ClientMsg::QueryAttention`.
    AttentionQueue(Vec<AttentionItem>),
    /// OSC 52 / OSC 1337 clipboard write forwarded to the session's most recently used attached
    /// client only (never to passive watchers).
    ClipboardSet {
        pane: PaneId,
        text: String,
    },
    /// OSC 9 / OSC 777 desktop notification forwarded to the session's most recently used attached
    /// client and the pane's watchers.
    DesktopNotification {
        pane: PaneId,
        /// `None` for a popup.
        tab: Option<TabId>,
        title: String,
        body: String,
    },
    /// OSC 9;4 progress indicator forwarded to the session's attached clients and the pane's
    /// watchers.
    ProgressReport {
        pane: PaneId,
        state: WireProgressState,
        progress: Option<u8>,
    },
    /// Terminal BEL (`0x07`) notification forwarded to the session's attached clients and the
    /// pane's watchers.
    Bell {
        pane: PaneId,
        /// `None` for a popup.
        tab: Option<TabId>,
    },
    /// Response to `ClientMsg::QueryHyperlink`.
    HyperlinkUri {
        pane: PaneId,
        row: u16,
        col: u16,
        uri: Option<String>,
        open: bool,
    },
    /// Response to `ClientMsg::SearchScrollback`.
    SearchResults {
        pane: PaneId,
        query: String,
        matches: Vec<WireSearchMatch>,
        truncated: bool,
    },
    /// Response to `ClientMsg::ExtractRange`.
    ExtractedText {
        pane: PaneId,
        text: String,
    },
    /// Response to `ClientMsg::QueryCommandOutput`.
    CommandOutputRange {
        pane: PaneId,
        /// Inclusive absolute screen row range `(start_row, end_row)` of the block on screen, if
        /// known (a turn reported without marks has text but no range).
        range: Option<(u64, u64)>,
        /// Extracted plain text when requested with `yank: true`.
        text: Option<String>,
        /// Set when the block is an agent turn rather than OSC 133 command output.
        turn: Option<WireTurnMeta>,
    },
    SessionClosed {
        session: SessionId,
    },
    /// The pane a client watched (`ClientMsg::WatchPane`) exited; the watch is over.
    WatchEnded {
        pane: PaneId,
    },
    /// Broadcast to attached and watching clients when configuration is reloaded via IPC
    /// (`ReloadConfig`).
    ConfigReloaded,
    /// Real-time structured event pushed to clients subscribed via `ClientMsg::SubscribeEvents`.
    Event(Box<WireEvent>),
    /// Native GPU UI prompt dispatched from server -> attached GUI client.
    UiPromptRequest {
        id: UiPromptId,
        prompt: WireUiPromptKind,
    },
    /// Cancel an active UI prompt on the GUI (e.g. caller disconnected or timed out).
    UiPromptCancel {
        id: UiPromptId,
    },
    /// Completed UI prompt response delivered from server -> requesting CLI/control client.
    UiPromptResponse {
        id: UiPromptId,
        result: WireUiPromptResult,
    },
    Ok,
    /// The answer to `ClientMsg::Request { id, .. }` (ADR-0018).
    Reply {
        id: RequestId,
        reply: WireReply,
    },
    /// Resolution of a prior `ClientMsg::AskHuman`.
    HumanQuestionAnswered {
        id: QuestionId,
        answer: WireHumanAnswer,
    },
    /// Resolution of a prior `ClientMsg::WaitMailReply`.
    MailReply {
        id: MailId,
        reply: Option<WireMailMessage>,
        gone: bool,
    },
    /// A shell command in `pane` finished (`OSC 133;D`) after running for `duration_ms`, sent
    /// to the clients attached to its session, or to the window used last when there are none.
    /// Only for commands whose start the shell marked (`OSC 133;C`).
    CommandFinished {
        pane: PaneId,
        tab: Option<TabId>,
        exit_code: Option<i32>,
        duration_ms: u64,
        /// What was typed, if the history records it (ADR-0038). Also missing when the command
        /// was so quick that the shell's report of it was not here before its end, and without
        /// `notify`.
        command: Option<String>,
        /// Tell the user. The others only mark the tab: of several windows, the one used last
        /// does the talking.
        notify: bool,
    },
    /// A `ClientMsg::RequestHost` for this window to carry out and answer with
    /// `ClientMsg::HostRequestDone`.
    HostRequest {
        id: HostRequestId,
        host: String,
        op: WireHostOp,
    },
    /// Proxied pane RPC call forwarded from server -> registered provider client.
    /// The provider answers with `ClientMsg::RespondPaneRpc`.
    PaneRpcRequest {
        id: PaneRpcId,
        pane: PaneId,
        method: String,
        params_json: String,
    },
    /// Cancel an in-flight `PaneRpcRequest` (e.g. caller disconnected before a reply arrived).
    PaneRpcCancel {
        id: PaneRpcId,
    },
    /// Sent to providers that had RPC methods registered on `pane` when `pane` exited.
    PaneRpcEnded {
        pane: PaneId,
    },
    /// Whether this window raises the desktop notifications about agents and their questions, sent
    /// when that changes. Of the windows subscribed to events it is the one used last; a window
    /// raises them until it is told otherwise.
    AgentNotices {
        here: bool,
    },
    /// A `WireRequest::OpenInWindow` for this window to route by its `[open]` rules and answer
    /// with `ClientMsg::AnswerOpenAsk` (ADR-0039).
    OpenAsk {
        id: OpenAskId,
        ask: WireOpenAsk,
    },
}

/// Answer to `ClientMsg::Inventory`: enough to tell what an old daemon holds before stopping it.
///
/// Frozen like the variants that carry it: never add, remove or reorder fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inventory {
    pub protocol_version: u32,
    pub sessions: Vec<InventorySession>,
}

/// One session in an [`Inventory`]. Frozen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InventorySession {
    pub name: String,
    pub tabs: u32,
    /// Live panes, the floating popup included.
    pub panes: u32,
    pub attached_clients: u32,
}

/// Resolve the default Unix socket path for `iskra-server`.
///
/// The filename includes `PROTOCOL_VERSION` so a newer client/CLI never
/// collides with a still-running daemon from an older wire protocol version.
pub fn default_socket_path() -> PathBuf {
    if let Ok(path) = std::env::var("ISKRA_SOCKET")
        && !path.is_empty()
    {
        return PathBuf::from(path);
    }
    default_socket_dir().join(daemons::socket_file_name(PROTOCOL_VERSION))
}

/// The socket for a program that starts the server when it is not running: as
/// [`default_socket_path`], but a pane's `$ISKRA_SOCKET` that belongs to a daemon of another
/// version, which this program cannot talk to, gives way to this version's own.
pub fn own_socket_path() -> PathBuf {
    let path = default_socket_path();
    let dir = default_socket_dir();
    if is_other_version_in(&path, &dir) {
        dir.join(daemons::socket_file_name(PROTOCOL_VERSION))
    } else {
        path
    }
}

fn is_other_version_in(socket: &Path, dir: &Path) -> bool {
    socket.parent() == Some(dir)
        && socket
            .file_name()
            .and_then(|name| daemons::parse_socket_file_name(name.to_str()?))
            .is_some_and(|version| version != PROTOCOL_VERSION)
}

/// Directory holding every version's `server-v{N}.sock`; ignores `ISKRA_SOCKET`.
pub fn default_socket_dir() -> PathBuf {
    if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR")
        && !runtime_dir.is_empty()
    {
        return PathBuf::from(runtime_dir).join("iskra");
    }
    fallback_tmp_socket_dir()
}

fn fallback_tmp_socket_dir() -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(meta) = std::fs::metadata("/proc/self") {
            return PathBuf::from("/tmp").join(format!("iskra-{}", meta.uid()));
        }
    }
    let user = std::env::var("USER")
        .ok()
        .map(|u| {
            u.chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
                .collect::<String>()
        })
        .filter(|u| !u.is_empty() && u != "." && u != "..")
        .unwrap_or_else(|| "user".to_string());
    PathBuf::from("/tmp").join(format!("iskra-{user}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framing::{FrameReader, encode_frame};

    /// The frozen prefix of `ClientMsg`/`ServerMsg` is how clients and daemons of different
    /// versions still talk (ADR-0016). These bytes must never change; a failure here means a
    /// frozen variant moved or changed shape.
    #[test]
    fn a_pane_of_an_older_daemon_starts_this_version_beside_it() {
        let dir = Path::new("/run/user/1000/iskra");
        let other = |name: &str| is_other_version_in(&dir.join(name), dir);
        assert!(other("server-v28.sock"));
        assert!(!other(&daemons::socket_file_name(PROTOCOL_VERSION)));
        assert!(!other("my.sock"));
        // A server somebody put elsewhere is meant.
        assert!(!is_other_version_in(
            Path::new("/tmp/t/server-v28.sock"),
            dir
        ));
    }

    #[test]
    fn stable_wire_prefix_never_changes() {
        fn bytes<T: serde::Serialize>(msg: &T) -> Vec<u8> {
            postcard::to_stdvec(msg).unwrap()
        }
        assert_eq!(
            bytes(&ClientMsg::Hello {
                protocol_version: 300
            }),
            [0, 0xac, 0x02]
        );
        assert_eq!(bytes(&ClientMsg::Inventory), [1]);
        assert_eq!(
            bytes(&ServerMsg::Welcome {
                protocol_version: 300
            }),
            [0, 0xac, 0x02]
        );
        assert_eq!(
            bytes(&ServerMsg::Inventory(Inventory {
                protocol_version: 29,
                sessions: vec![InventorySession {
                    name: "ab".to_string(),
                    tabs: 2,
                    panes: 3,
                    attached_clients: 1,
                }],
            })),
            [1, 29, 1, 2, b'a', b'b', 2, 3, 1]
        );
        assert_eq!(
            bytes(&ServerMsg::Error {
                message: "x".to_string()
            }),
            [2, 1, b'x']
        );
    }

    #[test]
    fn ids_are_comparable() {
        assert_eq!(PaneId(1), PaneId(1));
        assert_ne!(PaneId(1), PaneId(2));
        assert_eq!(TabId(3), TabId(3));
        assert_eq!(SessionId(0), SessionId(0));
    }

    #[test]
    fn roundtrips_partial_wire_frames() {
        let msg = ClientMsg::KeyInput {
            pane: PaneId(7),
            event: WireKeyEvent {
                action: WireKeyAction::Press,
                key: 59,
                mods: 1,
                consumed_mods: 0,
                composing: false,
                utf8: Some("ą".to_string()),
                unshifted_codepoint: 'a' as u32,
            },
        };
        let mut wire = Vec::new();
        encode_frame(&msg, &mut wire).unwrap();

        let mut reader = FrameReader::new();
        let mut slice1 = &wire[..3];
        reader.read_available(&mut slice1).unwrap();
        assert_eq!(reader.next_message::<ClientMsg>().unwrap(), None);

        let mut slice2 = &wire[3..];
        reader.read_available(&mut slice2).unwrap();
        assert_eq!(reader.next_message::<ClientMsg>().unwrap(), Some(msg));
        assert_eq!(reader.next_message::<ClientMsg>().unwrap(), None);
    }

    #[test]
    fn viewport_grid_fits_whole_cells_inside_the_padding() {
        // 9.6 × 19.2 px cells, 6 px padding.
        let vp = WireViewport {
            width_px: 1000,
            height_px: 500,
            cell_width: 614,
            cell_height: 1229,
            padding_px: 6,
        };
        // (1000 - 12) / 9.59375 = 102.98…; (500 - 12) / 19.203125 = 25.41…
        assert_eq!(vp.grid(vp.bounds()), (102, 25));
        let left = PxRect {
            x: 0,
            y: 0,
            w: 500,
            h: 500,
        };
        assert_eq!(vp.grid(left), (50, 25));
        // A pane smaller than its padding still gets one cell.
        assert_eq!(vp.grid(PxRect { w: 8, ..left }), (1, 25));
        assert_eq!(vp.cell_px(), (10, 19));

        let exact = WireViewport::for_grid(80, 24, 8, 16);
        assert_eq!(exact.grid(exact.bounds()), (80, 24));
        assert_eq!(exact.cell_px(), (8, 16));

        let hostile = WireViewport {
            width_px: 0,
            height_px: u32::MAX,
            cell_width: 0,
            cell_height: u32::MAX,
            padding_px: u32::MAX,
        }
        .sanitized();
        // 1 px wide; 2^20 px tall minus 2 × 1024 px padding, in 1024 px cells.
        assert_eq!(hostile.grid(hostile.bounds()), (1, 1022));
    }

    #[test]
    fn image_chunk_encodes_bytes_compactly_and_roundtrips() {
        let bytes: Vec<u8> = (0..=255u8).cycle().take(64 * 1024).collect();
        let msg = ServerMsg::ImageData(WireImageChunk {
            pane: PaneId(3),
            image_id: 42,
            generation: 99,
            width: 128,
            height: 128,
            format: WireImageFormat::Rgba,
            encoding: WireImageEncoding::Raw,
            total_len: 64 * 1024,
            offset: 0,
            bytes: bytes.clone(),
        });
        let mut wire = Vec::new();
        encode_frame(&msg, &mut wire).unwrap();
        // Length prefix + small header + raw bytes (no per-byte overhead).
        assert!(wire.len() < bytes.len() + 64, "wire len {}", wire.len());

        // Zero-copy borrowed twin must produce byte-for-byte identical framing.
        let mut wire_ref = Vec::new();
        encode_frame(
            &ServerMsgImageDataRef(WireImageChunkRef {
                pane: PaneId(3),
                image_id: 42,
                generation: 99,
                width: 128,
                height: 128,
                format: WireImageFormat::Rgba,
                encoding: WireImageEncoding::Raw,
                total_len: 64 * 1024,
                offset: 0,
                bytes: &bytes,
            }),
            &mut wire_ref,
        )
        .unwrap();
        assert_eq!(wire, wire_ref);

        let mut reader = FrameReader::new();
        let mut slice = &wire[..];
        reader.read_available(&mut slice).unwrap();
        assert_eq!(reader.next_message::<ServerMsg>().unwrap(), Some(msg));
    }

    #[test]
    fn frame_update_with_placements_roundtrips() {
        let placement = WirePlacement {
            image_id: 1,
            placement_id: 2,
            image_generation: 3,
            z: -1,
            layer: WireImageLayer::BelowText,
            col: 4,
            row: -2,
            x_offset: 1,
            y_offset: 2,
            pixel_width: 100,
            pixel_height: 50,
            source_x: 0,
            source_y: 0,
            source_width: 100,
            source_height: 50,
        };
        let msg = ServerMsg::FrameUpdate(WireFrameUpdate {
            seq: 1,
            pane: PaneId(1),
            cols: 80,
            rows: 24,
            default_fg: WireRgb { r: 1, g: 2, b: 3 },
            default_bg: WireRgb { r: 4, g: 5, b: 6 },
            cursor: None,
            scrollbar: WireScrollbar::default(),
            kitty_flags: 0,
            mouse_tracking: false,
            title: None,
            full: false,
            row_copies: vec![(0, 3), (1, 4)],
            dirty_row_count: 0,
            rows_blob: Vec::new(),
            placements: Some(vec![placement]),
            command_times: Some(vec![WireCommandTime {
                row: 3,
                rows: 2,
                above: 0,
                started_ms: 1_798_052_357_754,
                outcome: WireCommandOutcome::Finished {
                    duration_ms: 2300,
                    exit_code: Some(-1),
                },
            }]),
            rows_moved: -3,
        });
        let mut wire = Vec::new();
        encode_frame(&msg, &mut wire).unwrap();
        let mut reader = FrameReader::new();
        let mut slice = &wire[..];
        reader.read_available(&mut slice).unwrap();
        assert_eq!(reader.next_message::<ServerMsg>().unwrap(), Some(msg));
        assert_eq!(WireImageFormat::Rgb.bytes_per_pixel(), 3);
    }

    #[test]
    fn event_filter_normalization_and_matching() {
        assert_eq!(
            WireEventKind::normalize_filter("pane.exited").as_deref(),
            Some("pane.exited")
        );
        assert_eq!(
            WireEventKind::normalize_filter("pane.*").as_deref(),
            Some("pane")
        );
        assert_eq!(
            WireEventKind::normalize_filter("STATUS").as_deref(),
            Some("status")
        );
        assert_eq!(WireEventKind::normalize_filter("all").as_deref(), Some("*"));
        assert_eq!(WireEventKind::normalize_filter("pane.unknown"), None);

        assert!(WireEventKind::matches_filter("pane.exited", "pane"));
        assert!(WireEventKind::matches_filter("pane.exited", "pane.exited"));
        assert!(WireEventKind::matches_filter("pane.exited", "*"));
        assert!(!WireEventKind::matches_filter("tab.closed", "pane"));
        assert!(!WireEventKind::matches_filter(
            "pane.exited",
            "pane.created"
        ));
    }

    #[test]
    fn roundtrips_ui_prompt_wire_messages() {
        let req = ClientMsg::RequestUiPrompt {
            session: Some("main".to_string()),
            prompt: WireUiPromptKind::Pick {
                title: "Choose branch".to_string(),
                placeholder: Some("filter…".to_string()),
                initial_query: "feat".to_string(),
                options: vec![WirePickOption {
                    value: "feat/ui".to_string(),
                    label: "feat/ui".to_string(),
                    detail: Some("2m ago".to_string()),
                }],
                allow_custom: true,
                multi: false,
            },
        };
        let mut wire = Vec::new();
        encode_frame(&req, &mut wire).unwrap();
        let mut reader = FrameReader::new();
        let mut slice = wire.as_slice();
        reader.read_available(&mut slice).unwrap();
        assert_eq!(reader.next_message::<ClientMsg>().unwrap(), Some(req));

        let resp = ServerMsg::UiPromptResponse {
            id: UiPromptId(42),
            result: WireUiPromptResult::Submitted {
                values: vec!["feat/ui".to_string()],
                indices: vec![0],
            },
        };
        wire.clear();
        encode_frame(&resp, &mut wire).unwrap();
        let mut s2 = wire.as_slice();
        reader.read_available(&mut s2).unwrap();
        assert_eq!(reader.next_message::<ServerMsg>().unwrap(), Some(resp));
    }

    fn session(app: &str, id: &str) -> WireAgentSession {
        WireAgentSession {
            app: app.to_string(),
            id: id.to_string(),
            transcript: Some("/home/u/.claude/projects/-x/abc.jsonl".to_string()),
            cwd: Some("/home/u/x".to_string()),
        }
    }

    #[test]
    fn agent_session_validation() {
        assert!(
            session("claude-code", "e67d8f6c-c7a7-4796-81e3-0c3de76f2807")
                .validate()
                .is_ok()
        );
        assert!(session("codex", "rollout.v2_x").validate().is_ok());
        for bad_id in [
            "",
            ".",
            "..",
            "-rf",
            "a b",
            "a;b",
            "a/b",
            "$(x)",
            &"x".repeat(129),
        ] {
            assert!(session("codex", bad_id).validate().is_err(), "{bad_id:?}");
        }
        for bad_app in ["", "-codex", "claude code", &"a".repeat(33)] {
            assert!(session(bad_app, "abc").validate().is_err(), "{bad_app:?}");
        }
        let mut s = session("codex", "abc");
        s.cwd = Some(String::new());
        assert!(s.validate().is_err());
        s.cwd = Some("/tmp/bad\npath".to_string());
        assert!(s.validate().is_err());
        s.cwd = None;
        s.transcript = Some("a\0b".to_string());
        assert!(s.validate().is_err());
        s.transcript = None;
        assert!(s.validate().is_ok());

        // Oversized invalid fields are truncated in error messages.
        let huge = "x".repeat(500);
        let err = session("codex", &huge).validate().unwrap_err();
        assert!(err.len() < 120, "error message too long: {}", err.len());

        // FrameReader rejects oversized frame header on the first chunk.
        let mut bad_frame = ((framing::MAX_FRAME_LEN as u32) + 1).to_le_bytes().to_vec();
        bad_frame.extend_from_slice(&[0u8; 32]);
        let mut slice = bad_frame.as_slice();
        let mut reader = FrameReader::new();
        assert!(reader.read_available(&mut slice).is_err());

        // FrameReader handles valid pipelined bursts whose combined size exceeds MAX_FRAME_LEN
        // by pausing with ReadStatus::BufferFull so the caller drains frames first.
        let big = ClientMsg::SendText {
            pane: PaneId(1),
            text: "a".repeat(20 * 1024 * 1024),
            refuse_if_waiting: false,
            bracketed: false,
            require_bracketed: false,
            require_agent: false,
        };
        let mut wire = Vec::new();
        encode_frame(&big, &mut wire).unwrap();
        encode_frame(&big, &mut wire).unwrap();
        assert!(wire.len() > framing::MAX_FRAME_LEN + 4);
        let mut reader = FrameReader::new();
        let mut slice = wire.as_slice();
        let mut decoded = 0usize;
        loop {
            let status = reader.read_step(&mut slice).unwrap();
            while let Some(msg) = reader.next_message::<ClientMsg>().unwrap() {
                assert_eq!(msg, big);
                decoded += 1;
            }
            match status {
                framing::ReadStatus::BufferFull => continue,
                framing::ReadStatus::Eof | framing::ReadStatus::WouldBlock => break,
            }
        }
        assert_eq!(decoded, 2);
    }

    #[test]
    fn roundtrips_requests_and_their_replies() {
        let request = ClientMsg::Request {
            id: RequestId(41),
            request: WireRequest::ExtractRange {
                pane: PaneId(3),
                start_row: 10,
                start_col: 0,
                end_row: 12,
                end_col: 4,
                mode: WireSelectionMode::Line,
            },
        };
        let reply = ServerMsg::Reply {
            id: RequestId(41),
            reply: WireReply::SendRefused {
                pane: PaneId(3),
                reason: "agent_waiting".to_string(),
            },
        };
        let mut wire = Vec::new();
        encode_frame(&request, &mut wire).unwrap();
        let mut reader = FrameReader::new();
        let mut slice = wire.as_slice();
        reader.read_available(&mut slice).unwrap();
        assert_eq!(reader.next_message::<ClientMsg>().unwrap(), Some(request));
        let mut wire = Vec::new();
        encode_frame(&reply, &mut wire).unwrap();
        let mut reader = FrameReader::new();
        let mut slice = wire.as_slice();
        reader.read_available(&mut slice).unwrap();
        assert_eq!(reader.next_message::<ServerMsg>().unwrap(), Some(reply));
    }

    #[test]
    fn roundtrips_mux_requests_with_their_env_and_replies() {
        let env = vec![("REVIEW_PANE".to_string(), "7".to_string())];
        let requests = [
            WireRequest::NewTab {
                session: None,
                name: Some("work".to_string()),
                cwd: Some("/tmp".to_string()),
                command: Some(vec!["codex".to_string()]),
                env: env.clone(),
                focus: true,
            },
            WireRequest::SplitPane {
                session: None,
                pane: Some(PaneId(3)),
                axis: SplitAxis::Vertical,
                ratio: 0.6,
                cwd: None,
                command: None,
                env,
                focus: false,
            },
            WireRequest::CapturePane {
                pane: PaneId(3),
                lines: Some(20),
            },
            WireRequest::GetOverview,
        ];
        let replies = [
            WireReply::PaneCreated {
                session: SessionId(1),
                tab: TabId(2),
                pane: PaneId(3),
            },
            WireReply::CapturedText {
                pane: PaneId(3),
                text: "hello\n".to_string(),
            },
            WireReply::Overview(Vec::new()),
        ];
        let mut wire = Vec::new();
        for (i, request) in requests.iter().enumerate() {
            let msg = ClientMsg::Request {
                id: RequestId(i as u64),
                request: request.clone(),
            };
            encode_frame(&msg, &mut wire).unwrap();
        }
        for (i, reply) in replies.iter().enumerate() {
            let msg = ServerMsg::Reply {
                id: RequestId(i as u64),
                reply: reply.clone(),
            };
            encode_frame(&msg, &mut wire).unwrap();
        }
        let mut reader = FrameReader::new();
        let mut slice = wire.as_slice();
        reader.read_available(&mut slice).unwrap();
        for (i, request) in requests.into_iter().enumerate() {
            assert_eq!(
                reader.next_message::<ClientMsg>().unwrap(),
                Some(ClientMsg::Request {
                    id: RequestId(i as u64),
                    request
                })
            );
        }
        for (i, reply) in replies.into_iter().enumerate() {
            assert_eq!(
                reader.next_message::<ServerMsg>().unwrap(),
                Some(ServerMsg::Reply {
                    id: RequestId(i as u64),
                    reply
                })
            );
        }
    }

    #[test]
    fn pane_env_refuses_what_a_child_or_iskra_would_misread() {
        let env = |name: &str, value: &str| vec![(name.to_string(), value.to_string())];
        assert_eq!(check_pane_env(&env("REVIEW_PANE", "7")), Ok(()));
        assert_eq!(check_pane_env(&env("EMPTY", "")), Ok(()));
        for (name, value) in [("", "x"), ("A=B", "x"), ("A\0", "x"), ("A", "x\0y")] {
            assert!(
                check_pane_env(&env(name, value)).is_err(),
                "{name:?}={value:?}"
            );
        }
        for reserved in PANE_ENV_RESERVED {
            let err = check_pane_env(&env(reserved, "1")).unwrap_err();
            assert!(err.contains("set by iskra"), "{err}");
        }
        let many: Vec<(String, String)> = (0..=MAX_PANE_ENV)
            .map(|i| (format!("V{i}"), String::new()))
            .collect();
        assert!(check_pane_env(&many).is_err());
    }

    #[test]
    fn roundtrips_agent_session_wire_messages() {
        let msg = ClientMsg::SetAgentSession {
            pane: PaneId(7),
            report: WireAgentReport::Started(session("claude-code", "abc")),
            owner: Some(42),
        };
        let mut wire = Vec::new();
        encode_frame(&msg, &mut wire).unwrap();
        let mut reader = FrameReader::new();
        let mut slice = wire.as_slice();
        reader.read_available(&mut slice).unwrap();
        assert_eq!(reader.next_message::<ClientMsg>().unwrap(), Some(msg));
        assert_eq!(
            WireEventKind::normalize_filter("agent").as_deref(),
            Some("agent")
        );
        assert!(WireEventKind::matches_filter(
            "agent.session_changed",
            "agent"
        ));
    }

    #[test]
    fn roundtrips_inbox_and_mail_wire_messages() {
        let ask = ClientMsg::AskHuman {
            pane: Some(PaneId(5)),
            app: Some("claude-code".to_string()),
            title: Some("Deploy?".to_string()),
            question: "Push to staging?".to_string(),
            options: vec![
                WirePickOption {
                    value: "yes".to_string(),
                    label: "Yes".to_string(),
                    detail: None,
                },
                WirePickOption {
                    value: "no".to_string(),
                    label: "No".to_string(),
                    detail: None,
                },
            ],
            allow_custom: false,
        };
        let ans = ServerMsg::HumanQuestionAnswered {
            id: QuestionId(9),
            answer: WireHumanAnswer::Answered {
                value: "yes".to_string(),
                option_index: Some(0),
                verified: true,
            },
        };
        let send_mail = ClientMsg::Request {
            id: RequestId(77),
            request: WireRequest::SendMail {
                from_pane: Some(PaneId(2)),
                from_app: Some("claude-code".to_string()),
                to_pane: Some(PaneId(3)),
                kind: WireMailKind::Question,
                subject: Some("API shape".to_string()),
                body: "Should we return Result?".to_string(),
                reply_to: None,
                deliver_to_pty: true,
            },
        };
        let mut wire = Vec::new();
        encode_frame(&ask, &mut wire).unwrap();
        encode_frame(&send_mail, &mut wire).unwrap();
        let mut reader = FrameReader::new();
        let mut slice = wire.as_slice();
        reader.read_available(&mut slice).unwrap();
        assert_eq!(reader.next_message::<ClientMsg>().unwrap(), Some(ask));
        assert_eq!(reader.next_message::<ClientMsg>().unwrap(), Some(send_mail));

        let mut wire = Vec::new();
        encode_frame(&ans, &mut wire).unwrap();
        let mut reader = FrameReader::new();
        let mut slice = wire.as_slice();
        reader.read_available(&mut slice).unwrap();
        assert_eq!(reader.next_message::<ServerMsg>().unwrap(), Some(ans));

        assert_eq!(
            WireEventKind::normalize_filter("inbox").as_deref(),
            Some("inbox")
        );
        assert_eq!(
            WireEventKind::normalize_filter("mail").as_deref(),
            Some("mail")
        );
        assert!(WireEventKind::matches_filter(
            "inbox.question_added",
            "inbox"
        ));
        assert!(WireEventKind::matches_filter("mail.delivered", "mail"));
    }

    #[test]
    fn roundtrips_pane_caps_and_rpc_wire_messages() {
        let reg = ClientMsg::Request {
            id: RequestId(1),
            request: WireRequest::RegisterPaneMethods {
                pane: PaneId(4),
                methods: vec![WirePaneMethod {
                    name: "open".to_string(),
                    description: Some("Open file".to_string()),
                    params_schema: Some(r#"{"path":"string"}"#.to_string()),
                }],
            },
        };
        let call = ClientMsg::Request {
            id: RequestId(2),
            request: WireRequest::CallPaneMethod {
                pane: PaneId(4),
                method: "open".to_string(),
                params_json: r#"{"path":"/src/main.rs"}"#.to_string(),
                timeout_ms: None,
            },
        };
        let resp = ClientMsg::RespondPaneRpc {
            id: PaneRpcId(9),
            result: WirePaneRpcResult::Ok {
                result_json: r#"{"opened":true}"#.to_string(),
            },
        };
        let req_to_provider = ServerMsg::PaneRpcRequest {
            id: PaneRpcId(9),
            pane: PaneId(4),
            method: "open".to_string(),
            params_json: r#"{"path":"/src/main.rs"}"#.to_string(),
        };
        let reply_caps = ServerMsg::Reply {
            id: RequestId(3),
            reply: WireReply::PaneCaps(WirePaneCaps {
                pane: PaneId(4),
                state: vec![WirePaneStateEntry {
                    key: "selected_file".to_string(),
                    value_json: r#""/src/main.rs""#.to_string(),
                    updated_at_ms: 1_700_000_000_000,
                }],
                methods: vec![WirePaneMethod {
                    name: "open".to_string(),
                    description: Some("Open file".to_string()),
                    params_schema: None,
                }],
            }),
        };

        let mut wire = Vec::new();
        for m in [&reg, &call, &resp] {
            encode_frame(m, &mut wire).unwrap();
        }
        let mut reader = FrameReader::new();
        let mut slice = wire.as_slice();
        reader.read_available(&mut slice).unwrap();
        assert_eq!(reader.next_message::<ClientMsg>().unwrap(), Some(reg));
        assert_eq!(reader.next_message::<ClientMsg>().unwrap(), Some(call));
        assert_eq!(reader.next_message::<ClientMsg>().unwrap(), Some(resp));

        wire.clear();
        for m in [&req_to_provider, &reply_caps] {
            encode_frame(m, &mut wire).unwrap();
        }
        let mut slice = wire.as_slice();
        reader.read_available(&mut slice).unwrap();
        assert_eq!(
            reader.next_message::<ServerMsg>().unwrap(),
            Some(req_to_provider)
        );
        assert_eq!(
            reader.next_message::<ServerMsg>().unwrap(),
            Some(reply_caps)
        );

        assert_eq!(
            WireEventKind::normalize_filter("pane.state_changed").as_deref(),
            Some("pane.state_changed")
        );
        assert_eq!(
            WireEventKind::normalize_filter("pane.capabilities_changed").as_deref(),
            Some("pane.capabilities_changed")
        );
        assert!(WireEventKind::matches_filter("pane.state_changed", "pane"));
        assert!(WireEventKind::matches_filter(
            "pane.capabilities_changed",
            "pane"
        ));
    }

    #[test]
    fn roundtrips_move_pane_wire_messages() {
        let beside = ClientMsg::MovePane {
            pane: PaneId(3),
            place: WirePanePlace::Beside {
                target: PaneId(1),
                side: Direction::Down,
            },
        };
        let edge = ClientMsg::MovePane {
            pane: PaneId(2),
            place: WirePanePlace::Edge {
                side: Direction::Left,
            },
        };
        let mut wire = Vec::new();
        encode_frame(&beside, &mut wire).unwrap();
        encode_frame(&edge, &mut wire).unwrap();
        let mut reader = FrameReader::new();
        let mut slice = wire.as_slice();
        reader.read_available(&mut slice).unwrap();
        assert_eq!(reader.next_message::<ClientMsg>().unwrap(), Some(beside));
        assert_eq!(reader.next_message::<ClientMsg>().unwrap(), Some(edge));
    }
}
