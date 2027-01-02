//! The GUI's state and behaviour, independent of any window system.
//!
//! [`AppCore`] owns the connections to the `iskra-server`s the window shows sessions of (its own,
//! and those of other hosts, ADR-0029), the decoded frames, layout, chrome state and all input
//! handling. It is driven by plain data ([`KeyInput`], [`PointerInput`],
//! `ServerMsg`) and asks for anything outside itself (clipboard, window operations,
//! notifications, child processes) by queueing a [`PlatformEffect`]. The Wayland shell in the
//! binary feeds it events and carries those effects out.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use iskra_config::theme_file::{ThemeEntry, ThemeSource};
use iskra_config::{
    ApprovalKey, BUILTIN_THEME_NAMES, ChromeColors, ChromeOverrides, ClickModifier, CommandTarget,
    Config, ConfirmClose, MAX_FONT_SIZE_PT, MIN_FONT_SIZE_PT, ShaderConfig, ShaderScope,
    ThemePalette, config_files_in, current_config_in, split_shell_words,
};
use iskra_lua::{
    ActionContext, ConfigError, HostRequest, LoadedConfig, LocalEvent, LuaRuntime,
    MAX_WAITING_ACTIONS, PaneInfo, Resume, Step, TaskId, ThemeScope, WindowCommand,
};
use iskra_proto::{
    AttentionItem, ClientMsg, Direction, LayoutSnapshot, MAX_PASTE_BYTES, PROTOCOL_VERSION, PaneId,
    QuestionId, RequestId, ServerMsg, SessionOverview, SplitAxis, TabId, TabOverview,
    WireAgentState, WireAgentStatus, WireBlockSource, WireBlockedKind, WireCommandTime, WireEvent,
    WireEventKind, WireHostOp, WireImageEncoding, WireJumpStop, WireKeyAction, WireKeyEvent,
    WireMailKind, WireMouseAction, WireMouseButton, WireMouseEvent, WireNote, WirePanePlace,
    WirePassthrough, WirePlacement, WireProgressState, WireReply, WireRequest, WireScrollbar,
    WireTurnMeta, WireUiPromptResult, WireViewport,
};
use iskra_vt::{CELL_FLAG_HAS_EXPLICIT_BG, CursorStyle, Frame, Key, Rgb};

#[cfg(test)]
mod headless;
mod hosts;
mod open;
#[cfg(test)]
mod scenarios;

use crate::agent_cli::{AgentCliDone, AgentCliKind, AgentCliOutcome, CliRunner, LayoutApplied};
use crate::agent_send;
use crate::client::{ServerClient, apply_wire_update};
use crate::copymode::{CopyCommand, CopyMode, VisualSelection};
use crate::custom_shader::{self, CustomShader, ShaderCursor, ShaderScene, ShaderTarget};
use crate::flash::{self, FlashTarget, FlashView, HintAction, HintKind};
use crate::focus_history::FocusHistory;
use crate::history_search::{HistoryCommand, Question, SearchFrom};
use crate::images::ImageAssembler;
use crate::inbox::{InboxCommand, InboxEntry, InboxHitbox, InboxItem, InboxKey, InboxState};
use crate::input::{InputMods, KeyInput, PointerButton, PointerInput, PointerKind, ScrollSteps};
use crate::keys::{
    KeyDispatcher, KeyDisposition, LocalAction, WithSidebarFocus, config_action_to_local,
    is_modifier_key, to_wire_key_event, translate_mods,
};
use crate::links;
use crate::notes;
use crate::notify::{Notification, NotifierEvent, Urgency};
use crate::palette::{
    CloseTarget, ModalBounds, ModalHitbox, ModalKind, ModalOrigin, ModalOutcome, PaletteAction,
    UiModal,
};
use crate::pane_geom::{Area, PaneGeom, local_viewport};
use crate::pane_pick::{self, DropTarget, PanePick, PickUnavailable};
use crate::pasted::Pasted;
use crate::platform::{
    CursorIcon, LoopSender, PasteTarget, PlatformEffect, Scale, WindowInfo, WindowOp,
};
use crate::projects::{ProjectEntry, ProjectWorkerEvent};
use crate::renderer::{
    CURSOR_ALPHA_FOCUSED, CURSOR_ALPHA_UNFOCUSED, GpuRenderer, HoveredLink, SceneChrome,
    SceneHitboxes, TabHitbox, ThemeRemap, TitlebarScene, YankHighlight, cursor_cells, cursor_rect,
    cursor_text, tab_bar_height,
};
use crate::selection::SelectionMode;
use crate::servers::{ServerId, Servers};
use crate::sidebar::{
    SidebarCommand, SidebarHitbox, SidebarRow, SidebarState, SidebarTarget, preview_lines,
    tab_agent_pane,
};
use crate::text::TextEngine;
use crate::theme_layers::{ThemeLayers, ThemePreview};
use crate::time_marks::{FailureMark, TimeMark, failure_marks, time_marks};
use crate::titlebar::{
    DOUBLE_CLICK_MAX_DIST_LOGICAL, DOUBLE_CLICK_MS, DecorationHit, Decorations, ResizableEdges,
    ResizeEdge, TitlebarButton,
};
use crate::toasts::ToastLog;
use iskra_config::open::split_file_uri;

/// "Send to agent" request waiting on the server (see `AppCore::start_agent_send`).
pub struct PendingAgentSend {
    pub source: PaneId,
    /// Hint text, or the command output once `CommandOutputRange` arrives.
    pub text: Option<String>,
    /// Command output gets a header (or a context file); hint text is pasted as-is.
    pub is_output: bool,
    /// Set when the block turned out to be an agent turn (`OSC 7502`): the header says "Reply".
    pub turn: Option<WireTurnMeta>,
    pub source_cwd: Option<String>,
    /// Agents offered in the picker; non-empty while it's open.
    pub candidates: Vec<agent_send::AgentCandidate>,
    /// Set when sending notes taken on `source` (copy mode `C`): the ids of the notes in `text`.
    pub notes: Option<Vec<u64>>,
}

/// Notes riding on an agent paste: they leave `source` only when the server accepts it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotesSend {
    pub source: PaneId,
    pub ids: Vec<u64>,
}

/// What a `ClientMsg::ExtractRange` request is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtractFor {
    /// A yank; `true` exits copy mode afterwards.
    Yank(bool),
    /// The quote of a note.
    Note,
    /// Text to paste into this pane, which then gets focus (copy mode `p`).
    PasteBack(PaneId),
}

/// What a notification shows of the command that finished. A toast has room for this, the tab and
/// the time.
const MAX_COMMAND_CHARS: usize = 36;

/// What a `ClientMsg::Request` in flight is for; its `ServerMsg::Reply` finishes it (ADR-0018).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingRequest {
    /// Text selected on `pane`.
    Extract { pane: PaneId, purpose: ExtractFor },
    /// The past commands of `pane`, to pick one from.
    ListOutputs { pane: PaneId },
    /// The output of the command picked from that list.
    CopyOutput { pane: PaneId },
    /// Where copy mode's cursor goes on `pane`: `delta` stops away from row `from`, and from there
    /// on by the jumps in `then`.
    Jump {
        pane: PaneId,
        stop: WireJumpStop,
        from: u64,
        delta: isize,
        then: VecDeque<(WireJumpStop, isize)>,
    },
    /// A note typed for `pane`.
    AddNote { pane: PaneId },
    /// Notes dropped from a pane.
    DropNotes { pane: PaneId },
    /// A paste into an agent pane of `server`.
    AgentSend {
        server: ServerId,
        target: agent_send::AgentCandidate,
        notes: Option<NotesSend>,
    },
    /// A run of a Lua action waits for this answer (ADR-0023).
    Lua(TaskId),
    /// This server's part of the Inbox modal and the bottom-bar badge count.
    QueryInbox(ServerId),
    /// Mutation triggered from the Inbox modal (answer/dismiss question, mail reply/dismiss/read)
    /// on an item of this server.
    InboxAction(ServerId, &'static str),
    /// A close on this server that goes ahead only when nothing is running in its target.
    Close(ServerId, CloseTarget),
    /// A request-correlated switch to a session on this server (ADR-0029, point 7).
    SwitchSession(ServerId),
    /// A switch to another session of the server on screen, this one.
    SwitchShown(ServerId),
    /// A command started in a new pane (`[commands.*]`, `[editor]`, `Popup: Run Command…`).
    SpawnCommand(ServerId),
    /// Pinning the session's root directory to the focused pane's cwd (`LocalAction::SetSessionCwd`).
    SetSessionCwd(ServerId),
    /// Commands of this server's history, for the search that is open.
    SearchHistory(ServerId, Question),
    /// A command deleted from it there.
    DeleteFromHistory(ServerId, String),
    /// Whether the directory is still there that a split is to be opened in, from the search.
    HistorySplit {
        server: ServerId,
        pane: PaneId,
        text: String,
    },
    /// A step of the open with this id (ADR-0031, `open.rs`).
    Open(u64, open::OpenStep),
}

/// The window asked another server (or the shown one, after its connection came back) for a
/// session and waits for its reply before it shows that server (ADR-0029, point 7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingSwitch {
    pub id: RequestId,
    pub server: ServerId,
    pub session: String,
    pub create: bool,
}

/// `Ctrl+b a` asked every connected server for its attention queue; it goes on with the answers
/// it has, and each silent server's last known queue, at `deadline`.
#[derive(Debug, Clone)]
pub struct AttentionCollect {
    pub waiting: Vec<ServerId>,
    pub deadline: Instant,
}

/// How long `Ctrl+b a` waits for a slow server's attention queue before using its last one.
pub const ATTENTION_WAIT: Duration = Duration::from_millis(400);

/// What Lua actions changed about this window's look (`iskra.window.*`), over the config's; its
/// theme is in [`ThemeLayers`]. A config reload clears it.
#[derive(Debug, Default)]
pub struct WindowOverride {
    /// Laid over the config's `[theme.chrome]`.
    pub chrome: ChromeOverrides,
    /// The shader file in place of the config's (`Some(None)`: none).
    pub shader: Option<Option<String>>,
}

/// Something open in the window that takes every key ([`AppCore::keyboard_owner`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyboardOwner {
    Overlay,
    Modal,
    Inbox,
    RenameTab,
    PanePick,
    /// The session switcher, or a prompt in the docked sidebar.
    Sidebar,
}

/// How long a command ran, as a notification says it: `450ms`, `45s`, `2m 05s`, `1h 03m`.
pub fn duration_label(d: Duration) -> String {
    let secs = d.as_secs();
    if secs == 0 {
        let ms = d.as_millis();
        return if ms > 0 {
            format!("{ms}ms")
        } else {
            "0s".to_string()
        };
    }
    match (secs / 3600, secs / 60 % 60, secs % 60) {
        (0, 0, s) => format!("{s}s"),
        (0, m, s) => format!("{m}m {s:02}s"),
        (h, m, _) => format!("{h}h {m:02}m"),
    }
}

/// Summary and body for an agent notification, e.g. "claude-code wants permission" /
/// "Bash: rm -rf target" plus the session name.
pub fn agent_notification_text(st: &WireAgentStatus, session: &str) -> (String, String) {
    let who = st
        .app
        .as_deref()
        .filter(|a| !a.is_empty())
        .unwrap_or("Agent");
    let summary = match (st.state, st.kind) {
        (WireAgentState::Waiting, Some(WireBlockedKind::Permission)) => {
            format!("{who} wants permission")
        }
        (WireAgentState::Waiting, Some(WireBlockedKind::Question)) => {
            format!("{who} has a question")
        }
        (WireAgentState::Waiting, Some(WireBlockedKind::Auth)) => format!("{who} needs a login"),
        (WireAgentState::Waiting, None) => format!("{who} needs you"),
        (WireAgentState::Error, _) => format!("{who} failed"),
        (WireAgentState::Done, _) => format!("{who} is done"),
        (WireAgentState::Working | WireAgentState::Idle, _) => format!("{who} is working"),
    };
    let detail = match (st.title.as_deref(), st.message.as_str()) {
        (Some(t), m) if !t.is_empty() && !m.is_empty() => format!("{t}: {m}"),
        (Some(t), _) if !t.is_empty() => t.to_string(),
        (_, m) => m.to_string(),
    };
    let body = if detail.is_empty() {
        format!("session {session}")
    } else {
        format!("{detail}\nsession {session}")
    };
    (summary, body)
}

/// Key press for a single character, as the "Approve" button sends it.
pub fn char_key_event(ch: char) -> WireKeyEvent {
    let lower = ch.to_ascii_lowercase();
    let key = match lower {
        '0'..='9' => Key::Digit0 as i32 + (lower as i32 - '0' as i32),
        'a'..='z' => Key::KeyA as i32 + (lower as i32 - 'a' as i32),
        _ => Key::Unidentified as i32,
    };
    WireKeyEvent {
        action: WireKeyAction::Press,
        key,
        mods: 0,
        consumed_mods: 0,
        composing: false,
        utf8: Some(ch.to_string()),
        unshifted_codepoint: lower as u32,
    }
}

/// Key press for a configured `[agents.approvals]` key (`Char`, `Enter`, or `Escape`).
pub fn approval_key_event(key: ApprovalKey) -> WireKeyEvent {
    match key {
        ApprovalKey::Char(ch) => char_key_event(ch),
        ApprovalKey::Enter => WireKeyEvent {
            action: WireKeyAction::Press,
            key: Key::Enter as i32,
            mods: 0,
            consumed_mods: 0,
            composing: false,
            utf8: Some("\r".to_string()),
            unshifted_codepoint: '\r' as u32,
        },
        ApprovalKey::Escape => WireKeyEvent {
            action: WireKeyAction::Press,
            key: Key::Escape as i32,
            mods: 0,
            consumed_mods: 0,
            composing: false,
            utf8: Some("\x1b".to_string()),
            unshifted_codepoint: 0x1b,
        },
    }
}

/// Wall-clock milliseconds, comparable with the server's `state_since_ms` on the same host.
pub fn unix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

pub const FONT_ZOOM_STEP_PT: f32 = 1.0;
/// No key for this long means the user is not in the middle of a line.
const TYPING_PAUSE: Duration = Duration::from_millis(1000);

/// Columns one resize key press adds to or takes from the focused sidebar.
const SIDEBAR_RESIZE_STEP_COLS: i16 = 2;

/// A desktop notification shown for an agent, kept until clicked, closed, or stale.
#[derive(Debug, Clone)]
pub struct AgentNotice {
    pub server: ServerId,
    pub about: NoticeAbout,
}

#[derive(Debug, Clone)]
pub enum NoticeAbout {
    /// The state `pane`'s agent has been in since `since_ms`.
    State {
        pane: PaneId,
        session_name: String,
        since_ms: u64,
        approve_key: Option<ApprovalKey>,
    },
    /// A question in the Inbox (`iskra ask-human`).
    Question(QuestionId),
}

/// Notifications only fire for state changes this recent, so the first status event after
/// the GUI starts doesn't announce an agent that has been waiting for an hour. The age is taken
/// on the server's own clock (the event's time against the state's), so a machine whose clock is
/// off does not lose its notifications (ADR-0029, point 16).
pub const AGENT_NOTIFY_MAX_AGE_MS: u64 = 10_000;

/// An OSC 8 hyperlink that was picked, waiting for `ServerMsg::HyperlinkUri` to say what it links.
pub struct PendingHyperlink {
    /// The pane showing the link.
    pub pane: PaneId,
    pub row: u16,
    pub col: u16,
    pub purpose: HyperlinkFor,
}

/// What a [`PendingHyperlink`] was picked for.
pub enum HyperlinkFor {
    /// A hint: apply `action` to the URI, or to `fallback` if there is none.
    Hint {
        action: HintAction,
        fallback: String,
        /// The pane the hints were started from (see [`AppCore::apply_hint_text`]).
        origin: PaneId,
    },
    /// A click with `[mouse] path_modifier`: open what it links, as `[open]` says.
    Open,
}

/// A file path the left button went down on with `[mouse] path_modifier` held. It opens when the
/// button comes up on the same cell; a drag from it selects text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PressedPath {
    /// A path in the text (`path[:line[:col]]`).
    Shown(String),
    /// An OSC 8 hyperlink at this row and column, which may link a file.
    Linked { row: u16, col: u16 },
}

/// The path of a link to a file. The host it names is not looked at: programs put their own
/// machine's there (`ls --hyperlink`), which is where the server looks for the file.
fn linked_path(uri: &str) -> Option<String> {
    split_file_uri(uri).map(|(_, path)| path)
}

/// The other visible panes a window-wide flash or hint session labels besides `host`, in layout
/// order. None while a popup floats: it covers them and keeps the focus.
fn flash_peers<'a>(
    layout: Option<&LayoutSnapshot>,
    frames: &'a HashMap<PaneId, Frame>,
    host: PaneId,
) -> Vec<FlashView<'a>> {
    let Some(layout) = layout else {
        return Vec::new();
    };
    if layout.panes.iter().any(|p| p.floating) {
        return Vec::new();
    }
    layout
        .panes
        .iter()
        .filter(|p| p.pane != host)
        .filter_map(|p| Some(FlashView::at_cursor(p.pane, frames.get(&p.pane)?)))
        .collect()
}

pub enum ThemeWorkerEvent {
    Catalog(Vec<ThemeEntry>),
    Loaded {
        name: String,
        result: Result<ThemePalette, String>,
    },
}

pub struct AgentSendPrepared {
    /// The server shown when the send started: the paste goes there, also after a switch.
    pub server: ServerId,
    pub target: agent_send::AgentCandidate,
    pub result: Result<String, String>,
    pub notes: Option<NotesSend>,
}

pub fn builtin_theme_entries() -> Vec<ThemeEntry> {
    BUILTIN_THEME_NAMES
        .iter()
        .map(|&name| ThemeEntry {
            name: name.to_string(),
            source: ThemeSource::Builtin,
            path: None,
        })
        .collect()
}

pub const YANK_HIGHLIGHT_DURATION: Duration = Duration::from_millis(250);

pub struct Toast {
    pub title: String,
    pub body: String,
    pub expires_at: Instant,
}

#[derive(Debug, Clone, Copy)]
pub struct MouseDrag {
    pub pane: PaneId,
    /// Absolute `(abs_row, col)` where the left mouse button went down.
    pub anchor: (u64, u16),
    /// Selection mode (`Char` for click-drag, `Word` for double-click, `Line` for triple-click).
    pub mode: SelectionMode,
    /// `true` once a visual selection is active (immediately for double/triple-click,
    /// or upon moving to another cell during a single-click drag).
    pub active: bool,
    /// `true` for double/triple-click selections, which always exit Copy Mode on release.
    pub always_exit_on_release: bool,
}

/// Everything the GUI knows and does that is not a Wayland object: session state, chrome,
/// input handling and the server connection. It asks for platform work through `effects`.
pub struct AppCore {
    /// Last refresh rate sent via `ClientMsg::DisplayRefresh` (millihertz, 0 = unknown).
    pub reported_refresh_mhz: u32,
    /// Decorations, state and capabilities from the last configure.
    pub window_info: WindowInfo,
    /// Requests to the platform queued by the GUI logic; see `run_effects`.
    pub effects: Vec<PlatformEffect>,
    /// Current toplevel title, mirrored into the client-side title bar.
    pub window_title: String,
    pub titlebar_hover: Option<TitlebarButton>,
    pub titlebar_pressed: Option<TitlebarButton>,
    pub last_titlebar_click: Option<(Instant, f32, f32)>,
    pub config_path: PathBuf,
    /// The directory a reload looks for the config in again, or `None` when the user named the
    /// file.
    pub config_dir: Option<PathBuf>,
    /// The files the config was read from (a `config.lua` and the modules it requires), which
    /// the platform watches for changes: see `PlatformEffect::WatchConfigFiles`.
    pub config_files: Vec<PathBuf>,
    pub config: Config,
    /// The Lua state of a `config.lua` that registered actions, which runs them (ADR-0023).
    pub lua: Option<LuaRuntime>,
    /// Counts config reloads, each of which replaces `lua`: a run of an action belongs to the
    /// state it started in.
    pub lua_generation: u64,
    pub next_lua_task: u64,
    /// Runs of actions waiting for the answer to a prompt they opened; only one can be the
    /// open modal.
    pub lua_prompts: Vec<TaskId>,
    /// The ones among them that wait for the open modal to close.
    lua_prompt_queue: VecDeque<(TaskId, UiModal)>,
    /// A note being written when a prompt took its place.
    modal_aside: Option<UiModal>,
    /// Prompts of `iskra input`/`pick` that came while the user was typing. They open once the
    /// line is entered or the user pauses, so that the rest of it does not answer them.
    held_prompts: VecDeque<UiModal>,
    /// The key last pressed in the open modal, unless it closed it: its repeats are for the modal.
    modal_key: Option<Key>,
    /// When the user last typed a character of a line that is not entered yet.
    typed_at: Option<Instant>,
    /// Sliding 1-second window `(start, count)` bounding Lua event handler bursts.
    lua_event_burst: (Instant, u32),
    /// When the rate-limited `"Lua events busy"` toast was last shown.
    lua_event_busy_toast_at: Option<Instant>,
    pub window_override: WindowOverride,
    pub chrome_colors: ChromeColors,
    pub font_size_offset_pt: f32,
    pub renderer: Option<GpuRenderer>,
    /// The loaded `[shader]` (ADR-0019), with the uniforms of the last frame.
    pub custom_shader: Option<CustomShader>,
    /// `custom_shader` changed and the renderer has not been told yet.
    pub custom_shader_dirty: bool,
    /// The next frame of the shader's animation is to be drawn. Unlike `needs_redraw` it says
    /// that nothing else changed, so the last scene is drawn again with the clock moved on.
    pub shader_frame_pending: bool,
    /// The compositor asked for that frame sooner than `[shader] max_fps` allows: draw it then.
    pub shader_frame_due: Option<Instant>,
    pub text: TextEngine,
    /// The servers the window shows sessions of, and which one is on screen (ADR-0029). A bare
    /// `PaneId`, `TabId` or session name in `AppCore` is one of the shown server's.
    pub servers: Servers,
    /// A session on another server was asked for and its `Attached` has not come yet.
    pub pending_switch: Option<PendingSwitch>,
    /// The shown server is unreachable or has no session to show: what the window says over its
    /// last frames, which take no input meanwhile.
    pub shown_notice: Option<String>,
    /// The server `disconnect_host` was asked to drop while it was shown: it goes once the window
    /// shows another.
    pub pending_disconnect: Option<ServerId>,
    /// `iskra connect-host` / `disconnect-host` commands waiting for their answer.
    host_requests: Vec<hosts::WaitingHostRequest>,
    /// `Ctrl+b a` waiting for the servers' attention queues.
    pub attention_collect: Option<AttentionCollect>,
    /// The server each running Lua action belongs to: the one shown when it started
    /// (ADR-0029, point 15).
    lua_task_server: HashMap<TaskId, ServerId>,
    pub session_name: String,
    /// Optional root directory of the attached session (ADR-0025).
    pub session_cwd: Option<String>,
    /// See [`AppInit::server_log`].
    pub server_log: Option<PathBuf>,
    pub focused_pane: Option<PaneId>,
    pub layout: Option<LayoutSnapshot>,
    pub frames: HashMap<PaneId, Frame>,
    pub pane_scrollbars: HashMap<PaneId, WireScrollbar>,
    pub pane_mouse_tracking: HashMap<PaneId, bool>,
    pub pane_kitty_flags: HashMap<PaneId, u8>,
    /// Kitty graphics placements per visible pane (replaced whenever the server sends `Some`).
    pub pane_placements: HashMap<PaneId, Vec<WirePlacement>>,
    /// When the commands visible in each pane ran (replaced whenever the server sends `Some`).
    pub pane_command_times: HashMap<PaneId, Vec<WireCommandTime>>,
    /// Whether this window shows them (`[window] time_marks`, `toggle_time_marks`).
    pub show_time_marks: bool,
    /// Reassembles `ImageData` chunks; drained into GPU textures at draw time.
    pub images: ImageAssembler,
    pub fallback_frame: Frame,
    pub tab_hitboxes: Vec<TabHitbox>,
    pub sidebar_hitboxes: Vec<SidebarHitbox>,
    pub modal_rows: Vec<ModalHitbox>,
    pub modal_bounds: ModalBounds,
    pub inbox_rows: Vec<InboxHitbox>,
    pub inbox_bounds: ModalBounds,
    pub sidebar: SidebarState,
    pub modal: Option<UiModal>,
    /// Server whose `ListProjects` scan is currently awaited for `Ctrl+b O`.
    pub project_list_pending: Option<ServerId>,
    /// Last known session names reported by `iskra projects list --json`, per server.
    pub project_known_sessions: HashMap<ServerId, Vec<String>>,
    /// Unified Inbox modal (`Ctrl+b i`), when open.
    pub inbox: Option<InboxState>,
    /// Count of queued human questions + unread/pending mail shown in the bottom bar when > 0,
    /// over every server.
    pub inbox_badge_count: usize,
    /// The sidebar or switcher wants every server's `OverviewUpdate`s.
    pub overview_subscribed: bool,
    pub pending_focus_moves: VecDeque<bool>,
    pub last_title: String,
    pub mouse_drag: Option<MouseDrag>,
    pub copy_mode: Option<CopyMode>,
    /// The panes whose view the server was asked to hold (`ClientMsg::HoldView`): the one Copy
    /// Mode is in and the others with flash or hint labels, once [`Self::sync_held_view`] has
    /// caught up with them.
    pub held_views: Vec<PaneId>,
    /// The pane a flash or hint pick moved Copy Mode to while asking the server to focus it.
    /// Copy Mode on it survives layouts that still name the old focus.
    pub copy_mode_focus_pending: Option<PaneId>,
    /// Requests sent as `ClientMsg::Request`, by id, until their `ServerMsg::Reply` arrives.
    pub pending_requests: HashMap<RequestId, PendingRequest>,
    pub next_request_id: u32,
    /// Opens on their way, by id (ADR-0031).
    open_flows: HashMap<u64, open::OpenFlow>,
    next_open_flow: u64,
    /// The Lua openers running, with the open each decides.
    open_lua_tasks: HashMap<TaskId, u64>,
    /// How deep in `iskra.open` each opener runs, so one that opens what routes back to it ends.
    open_task_depth: HashMap<TaskId, u32>,
    /// Notes taken in copy mode, per pane whose text they quote (sent with copy mode `C`): a copy
    /// of the server's, kept current by `ServerMsg::PaneNotes`. Panes without notes have no entry.
    pub reply_notes: HashMap<PaneId, Vec<WireNote>>,
    /// The quote waiting for its note while the note prompt is open.
    pub pending_note: Option<(PaneId, String)>,
    /// Panes whose notes are on their way to an agent (payload being built or paste unanswered).
    pub notes_sending: HashSet<PaneId>,
    /// Brief visual flash over yanked command output rows.
    pub yank_highlight: Option<(YankHighlight, Instant)>,
    pub last_click: Option<(Instant, PaneId, u64, u16, u8)>,
    pub pointer_buttons_down: u8,
    pub mouse_captured_pane: Option<PaneId>,
    pub rename_tab: Option<(TabId, String)>,
    /// "Swap with…" picker labelling the active tab's panes (`Ctrl+b S`).
    pub pane_pick: Option<PanePick>,
    pub attention_tabs: HashSet<TabId>,
    pub pane_progress: HashMap<PaneId, (WireProgressState, Option<u8>)>,
    pub hovered_link: Option<HoveredLink>,
    pub last_link_query: Option<(PaneId, u16, u16)>,
    pub last_pointer_pos: Option<(f32, f32)>,
    pub pending_hyperlink: Option<PendingHyperlink>,
    pub pressed_path: Option<PressedPath>,
    pub toast: Option<Toast>,
    /// Every toast shown so far (capped), for the history picker.
    pub toast_log: ToastLog,
    /// "Send to agent" in flight: waiting for the output text, an overview, or the picker.
    pub agent_send: Option<PendingAgentSend>,
    /// For `LastPane`, and to prefer the last-used agent.
    pub focus_history: FocusHistory,
    /// Last waiting-agent preview capture requested `((server, pane), when)` (refreshed about once
    /// a second).
    pub preview_captured: Option<((ServerId, PaneId), Instant)>,
    /// Last redraw driven only by "time in state" labels ageing.
    pub agent_clock_tick: Instant,
    /// `Some(actions supported)` once the notification service answered.
    pub notifier_actions: Option<bool>,
    /// Off-thread context-file payload preparation for `deliver_agent_send`.
    pub agent_send_tx: LoopSender<AgentSendPrepared>,
    /// Off-thread theme catalog scans and external theme file loads.
    pub theme_events_tx: LoopSender<ThemeWorkerEvent>,
    /// Cached catalog of built-in + user + Ghostty themes (refreshed off-thread).
    pub theme_catalog: Vec<ThemeEntry>,
    /// Cached parsed external themes keyed by lowercase theme name (cleared on reload).
    pub theme_cache: HashMap<String, ThemePalette>,
    /// Lowercase names of external themes currently being loaded off-thread.
    pub theme_loading: HashSet<String>,
    /// The theme the user picked while its file was still loading.
    pub theme_commit_pending: Option<String>,
    /// Avoids spamming `RequestResync` when multiple partial frames arrive for an absent pane.
    pub resync_requested: bool,
    /// Last effective `(state, state_since_ms)` per pane of each server seen on the event stream.
    pub agent_seen: HashMap<(ServerId, PaneId), (WireAgentState, u64)>,
    /// Shown agent notifications by notification id, and the one per pane of each server.
    pub agent_notices: HashMap<u32, AgentNotice>,
    /// Notifications sent but not yet assigned an id, by local tag.
    pub pending_notices: HashMap<u64, AgentNotice>,
    pub next_notice_tag: u64,
    /// `ActivationToken` signals waiting for their `ActionInvoked`.
    pub activation_tokens: HashMap<u32, String>,
    pub logical_width: u32,
    pub logical_height: u32,
    /// Last non-maximized/non-fullscreen logical size, restored if the compositor configures
    /// `(None, None)` when unmaximizing.
    pub floating_size: Option<(u32, u32)>,
    /// Set with [`AppCore::set_scale`].
    pub scale: Scale,
    pub configured: bool,
    pub focused: bool,
    pub show_overlay: bool,
    pub debug_keys: bool,
    pub debug_mouse: bool,
    pub debug_render: bool,
    pub start_time: Instant,
    pub modifiers: InputMods,
    /// Parts of a scroll step not used yet, horizontal and vertical.
    pub scroll_steps: (ScrollSteps, ScrollSteps),
    pub keys: KeyDispatcher,
    pub needs_redraw: bool,
    /// What is shown in place of the config's theme, see [`AppCore::theme`].
    pub themes: ThemeLayers,
    pub pending_frame_ack: Option<u64>,
    pub last_ipc_ms: f64,
    pub last_ipc_msgs: usize,
    pub last_frame_seq: u64,
    pub exit: bool,
    pub exit_error: bool,
    pub detach_requested: bool,
    pub incoming: Vec<ServerMsg>,
}

/// What [`AppCore::start`] needs from whoever hosts it.
pub struct AppInit {
    pub config: Config,
    /// The Lua state `config` was evaluated in, when it registered actions.
    pub lua: Option<LuaRuntime>,
    pub config_path: PathBuf,
    /// The directory `config_path` was found in, or `None` when the user named the file.
    pub config_dir: Option<PathBuf>,
    /// What [`AppCore::config_files`] starts as: the files `config` was read from.
    pub config_files: Vec<PathBuf>,
    /// Send the config's daemon settings to the server on attach, because the server may not
    /// have read this file (it was named explicitly) or cannot (a `config.lua`, ADR-0022).
    /// Never for a config that failed to load, whose defaults would replace good settings.
    pub send_server_config: bool,
    /// A fresh connection to the window's home server; `start` performs the handshake on it.
    pub client: ServerClient,
    /// The socket `client` is connected to.
    pub socket: PathBuf,
    /// How `iskra` CLI work for the home server runs.
    pub runner: CliRunner,
    pub session_name: String,
    /// The host when attached through `iskra remote` (ADR-0014): the home server is there.
    pub remote_host: Option<String>,
    /// The log of the daemon behind `client` when it is on this machine and iskra started it
    /// (ADR-0021); named when the daemon goes away.
    pub server_log: Option<PathBuf>,
    /// Shown at startup, e.g. for a config that failed to load.
    pub initial_toast: Option<Toast>,
    /// Sending halves of loop channels whose receivers call
    /// [`AppCore::handle_agent_send_prepared`] and [`AppCore::handle_theme_worker_event`].
    pub agent_send_tx: LoopSender<AgentSendPrepared>,
    pub theme_events_tx: LoopSender<ThemeWorkerEvent>,
}

/// `files`, and with a directory the config is looked for in, both names it can have there.
fn files_to_watch(mut files: Vec<PathBuf>, config_dir: Option<&Path>) -> Vec<PathBuf> {
    for file in config_dir.map(config_files_in).into_iter().flatten() {
        if !files.contains(&file) {
            files.push(file);
        }
    }
    files
}

/// The message that hands the server a config's daemon settings (ADR-0022), with the colors of
/// `theme`, or without any when they did not change. A server on another host (`iskra remote`)
/// reads the config there: it gets the colors only.
fn server_config_msg(
    config: &Config,
    theme: Option<&ThemePalette>,
    remote: bool,
) -> Option<ClientMsg> {
    let theme = theme.map(ThemePalette::to_wire);
    if remote {
        return theme.map(|theme| ClientMsg::SetTheme {
            session: None,
            theme: Some(theme),
        });
    }
    let mut settings = config.server_settings();
    settings.theme = theme;
    Some(ClientMsg::ApplyServerConfig {
        config: settings.to_wire(),
        announce: false,
    })
}

/// Have a request that names no session act on `session`, not on the one the window is attached to.
fn use_session(request: &mut WireRequest, session: iskra_proto::SessionId) {
    if let WireRequest::NewTab { session: unset, .. }
    | WireRequest::OpenPopup { session: unset, .. }
    | WireRequest::ClosePopup { session: unset }
    | WireRequest::SetSessionCwd { session: unset, .. } = request
    {
        unset.get_or_insert_with(|| session.0.to_string());
    }
}

/// Server event filters the GUI subscribes to on a server: its own baseline (`status.changed`,
/// `status.stalled`, `pane.exited`, `inbox`, `mail`), plus, on the shown server only, any extra
/// filters registered by `iskra.on(...)` in `config.lua` (ADR-0029, point 15).
fn compute_event_filters(lua: Option<&LuaRuntime>) -> Vec<String> {
    let mut set = std::collections::BTreeSet::from([
        "inbox".to_string(),
        "mail".to_string(),
        "pane.exited".to_string(),
        "status.changed".to_string(),
        "status.stalled".to_string(),
    ]);
    if let Some(lua) = lua {
        for filter in lua.server_event_filters() {
            if filter == "*" {
                return vec!["*".to_string()];
            }
            set.insert(filter);
        }
    }
    set.into_iter().collect()
}

fn env_flag(name: &str) -> bool {
    std::env::var(name)
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false)
}

/// Title of the window before any pane has set one.
pub fn initial_window_title(session_name: &str, remote_host: Option<&str>) -> String {
    match remote_host {
        Some(host) => format!("iskra [{host}:{session_name}]"),
        None => format!("iskra [{session_name}]"),
    }
}

impl AppCore {
    /// Build the GUI state for `session_name` and attach to it: `Hello`, `Attach` sized from the
    /// configured window size, and the agent-status subscription that drives notifications.
    /// The window is not configured yet; call [`Self::on_configure`] once it is.
    pub fn start(init: AppInit) -> io::Result<Self> {
        let AppInit {
            config,
            lua,
            config_path,
            config_dir,
            config_files,
            send_server_config,
            mut client,
            socket,
            runner,
            session_name,
            remote_host,
            server_log,
            initial_toast,
            agent_send_tx,
            theme_events_tx,
        } = init;
        let text = TextEngine::with_options(
            config.font.family.as_deref(),
            config.font.size,
            config.font.line_height,
            1.0,
        );
        let m = text.metrics();
        let bar_h = tab_bar_height(m.height);
        let init_w = config.window.width;
        let init_h = config.window.height;
        // First guess assumes we draw the title bar; the first configure corrects it.
        let init_titlebar_h = if config.window.titlebar {
            Decorations::titlebar_height(1.0, m.height)
        } else {
            0.0
        };
        let init_viewport = local_viewport(
            init_w as f32,
            init_h as f32 - bar_h - init_titlebar_h,
            (m.width, m.height),
            config.window.padding,
        );

        client.send(&ClientMsg::Hello {
            protocol_version: PROTOCOL_VERSION,
        })?;
        let _ = client.send(&ClientMsg::IdentifyWindow);
        if remote_host.is_none() {
            let _ = client.send(&ClientMsg::TakeHostRequests);
        }
        // Through `iskra remote` the pixels cross a network: ask for them compressed before the
        // first frame brings any (ADR-0028). Locally raw pixels are cheaper than compressing.
        if remote_host.is_some() {
            client.send(&ClientMsg::SetImageEncoding {
                encoding: WireImageEncoding::Zstd,
            })?;
        }
        // Before `Attach`, so a session's first pane already runs the config's shell.
        if send_server_config
            && let Some(msg) =
                server_config_msg(&config, Some(&config.theme), remote_host.is_some())
        {
            let _ = client.send(&msg);
        }
        client.send(&ClientMsg::Attach {
            session: Some(session_name.clone()),
            viewport: init_viewport,
        })?;
        // Agent status changes across every session drive desktop notifications, plus any extra
        // filters registered by `iskra.on(...)` in `config.lua`.
        let event_filters = compute_event_filters(lua.as_ref());
        let _ = client.send(&ClientMsg::SubscribeEvents {
            enabled: true,
            session: None,
            filters: event_filters.clone(),
        });
        let mut servers = Servers::new(client, socket, remote_host.clone(), runner);
        if let Some(home) = servers.get_mut(ServerId::HOME) {
            home.event_filters = event_filters;
            home.last_session = Some(session_name.clone());
        }

        let (init_cols, init_rows) = init_viewport.grid(init_viewport.bounds());
        let fallback_frame = Frame::blank(
            init_cols,
            init_rows,
            Rgb::new(
                config.theme.foreground.r,
                config.theme.foreground.g,
                config.theme.foreground.b,
            ),
            Rgb::new(
                config.theme.background.r,
                config.theme.background.g,
                config.theme.background.b,
            ),
        );
        let mut toast_log = ToastLog::default();
        if let Some(toast) = &initial_toast {
            toast_log.record(&toast.title, &toast.body, Instant::now());
        }
        let mut core = Self {
            reported_refresh_mhz: 0,
            window_info: WindowInfo::INITIAL,
            effects: Vec::new(),
            window_title: initial_window_title(&session_name, remote_host.as_deref()),
            titlebar_hover: None,
            titlebar_pressed: None,
            last_titlebar_click: None,
            config_path,
            config_files: files_to_watch(config_files, config_dir.as_deref()),
            config_dir,
            lua,
            lua_generation: 0,
            next_lua_task: 0,
            lua_prompts: Vec::new(),
            lua_prompt_queue: VecDeque::new(),
            modal_aside: None,
            held_prompts: VecDeque::new(),
            modal_key: None,
            typed_at: None,
            lua_event_burst: (Instant::now(), 0),
            lua_event_busy_toast_at: None,
            window_override: WindowOverride::default(),
            chrome_colors: config.chrome_colors(),
            font_size_offset_pt: 0.0,
            renderer: None,
            custom_shader: None,
            custom_shader_dirty: false,
            shader_frame_pending: false,
            shader_frame_due: None,
            text,
            servers,
            pending_switch: None,
            shown_notice: None,
            pending_disconnect: None,
            host_requests: Vec::new(),
            attention_collect: None,
            lua_task_server: HashMap::new(),
            session_name,
            session_cwd: None,
            server_log,
            focused_pane: None,
            layout: None,
            frames: HashMap::new(),
            pane_scrollbars: HashMap::new(),
            pane_mouse_tracking: HashMap::new(),
            pane_kitty_flags: HashMap::new(),
            pane_placements: HashMap::new(),
            pane_command_times: HashMap::new(),
            show_time_marks: config.window.time_marks,
            images: ImageAssembler::default(),
            fallback_frame,
            tab_hitboxes: Vec::new(),
            sidebar_hitboxes: Vec::new(),
            agent_send: None,
            focus_history: FocusHistory::default(),
            preview_captured: None,
            agent_clock_tick: Instant::now(),
            notifier_actions: None,
            agent_send_tx,
            theme_events_tx,
            theme_catalog: builtin_theme_entries(),
            theme_cache: HashMap::new(),
            theme_loading: HashSet::new(),
            theme_commit_pending: None,
            resync_requested: false,
            agent_seen: HashMap::new(),
            agent_notices: HashMap::new(),
            pending_notices: HashMap::new(),
            next_notice_tag: 1,
            activation_tokens: HashMap::new(),
            modal_rows: Vec::new(),
            modal_bounds: ModalBounds::default(),
            inbox_rows: Vec::new(),
            inbox_bounds: ModalBounds::default(),
            sidebar: SidebarState::new(config.sidebar.enabled, config.sidebar.width_cols),
            modal: None,
            project_list_pending: None,
            project_known_sessions: HashMap::new(),
            inbox: None,
            inbox_badge_count: 0,
            overview_subscribed: false,
            pending_focus_moves: VecDeque::new(),
            last_title: String::new(),
            mouse_drag: None,
            copy_mode: None,
            held_views: Vec::new(),
            copy_mode_focus_pending: None,
            pending_requests: HashMap::new(),
            next_request_id: 0,
            open_flows: HashMap::new(),
            next_open_flow: 1,
            open_lua_tasks: HashMap::new(),
            open_task_depth: HashMap::new(),
            reply_notes: HashMap::new(),
            pending_note: None,
            notes_sending: HashSet::new(),
            yank_highlight: None,
            last_click: None,
            pointer_buttons_down: 0,
            mouse_captured_pane: None,
            rename_tab: None,
            pane_pick: None,
            attention_tabs: HashSet::new(),
            pane_progress: HashMap::new(),
            hovered_link: None,
            last_link_query: None,
            last_pointer_pos: None,
            pending_hyperlink: None,
            pressed_path: None,
            toast: initial_toast,
            toast_log,
            logical_width: init_w,
            logical_height: init_h,
            floating_size: Some((init_w, init_h)),
            scale: Scale::ONE,
            configured: false,
            focused: true,
            show_overlay: false,
            debug_keys: env_flag("ISKRA_DEBUG_KEYS"),
            debug_mouse: env_flag("ISKRA_DEBUG_MOUSE"),
            debug_render: env_flag("ISKRA_DEBUG_RENDER"),
            start_time: Instant::now(),
            modifiers: InputMods::default(),
            scroll_steps: Default::default(),
            keys: KeyDispatcher::with_config(config.keys.clone()),
            needs_redraw: true,
            themes: ThemeLayers::default(),
            pending_frame_ack: None,
            last_ipc_ms: 0.0,
            last_ipc_msgs: 0,
            last_frame_seq: 0,
            exit: false,
            exit_error: false,
            detach_requested: false,
            incoming: Vec::with_capacity(32),
            config,
        };
        core.spawn_theme_catalog_refresh();
        core.load_custom_shader();
        if core.uses_config_hosts() {
            for host in core.config.remote.hosts.clone() {
                core.add_host(host, true);
            }
        }
        Ok(core)
    }

    /// The window gained or lost keyboard focus.
    pub fn on_focus(&mut self, focused: bool) {
        let changed = self.focused != focused;
        self.focused = focused;
        if !focused {
            self.keys.cancel_leader();
            self.on_modifiers(InputMods::default());
        }
        // Each picks the window used last to tell about its agents, and home for `iskra
        // connect-host`, whatever that window shows.
        for server in self.servers.up() {
            self.send_to(server, &ClientMsg::WindowFocus { focused });
        }
        self.request_redraw();
        if changed {
            let session = self.layout.as_ref().map(|l| l.session.0);
            let session_name = self.session_name.clone();
            let ev = if focused {
                LocalEvent::WindowFocused {
                    session,
                    session_name,
                }
            } else {
                LocalEvent::WindowUnfocused {
                    session,
                    session_name,
                }
            };
            self.dispatch_lua_local_event(&ev);
        }
    }

    pub fn on_modifiers(&mut self, mods: InputMods) {
        let held = |app: &Self| (app.link_modifier_held(), app.path_modifier_held());
        let was_held = held(self);
        self.modifiers = mods;
        if was_held != held(self) {
            // An OSC 8 link asked about for one modifier may be one for the other.
            self.last_link_query = None;
            self.refresh_hovered_link();
        }
    }

    /// Whether the modifier that makes a click open the link under the pointer is held
    /// (`[mouse] link_modifier`). Links show as links only while it is.
    fn link_modifier_held(&self) -> bool {
        self.modifier_held(self.config.mouse.link_modifier)
    }

    /// Whether the modifier that makes a click open the file path under the pointer in the
    /// editor is held (`[mouse] path_modifier`).
    fn path_modifier_held(&self) -> bool {
        self.config
            .mouse
            .path_modifier
            .is_some_and(|modifier| self.modifier_held(modifier))
    }

    fn modifier_held(&self, modifier: ClickModifier) -> bool {
        match modifier {
            ClickModifier::Ctrl => self.modifiers.ctrl,
            ClickModifier::Alt => self.modifiers.alt,
            ClickModifier::Shift => self.modifiers.shift,
            ClickModifier::Super => self.modifiers.logo,
        }
    }

    /// The window manager (re)configured the window. `None` keeps a dimension. Resizes the
    /// renderer if there is one; follow with [`Self::after_configure`] once any renderer the
    /// host creates on first configure is in place.
    pub fn on_configure(&mut self, width: Option<u32>, height: Option<u32>, info: WindowInfo) {
        let was_floating = !self.window_info.maximized && !self.window_info.fullscreen;
        let is_floating = !info.maximized && !info.fullscreen;
        if was_floating && !is_floating {
            self.floating_size = Some((self.logical_width, self.logical_height));
        }
        let fallback = if !was_floating && is_floating {
            self.floating_size
                .unwrap_or((self.logical_width, self.logical_height))
        } else {
            (self.logical_width, self.logical_height)
        };
        self.logical_width = width.unwrap_or(fallback.0).max(64);
        self.logical_height = height.unwrap_or(fallback.1).max(64);
        if is_floating {
            self.floating_size = Some((self.logical_width, self.logical_height));
        }
        self.configured = true;
        self.window_info = info;
        let (pw, ph) = self.physical_size();
        if let Some(renderer) = self.renderer.as_mut() {
            renderer.resize(pw, ph);
        }
    }

    /// The GPU was reset, and what `renderer` held is gone. Get everything ready for a new one,
    /// which the host makes when the driver is back.
    pub fn on_renderer_lost(&mut self) {
        self.renderer = None;
        self.text.clear_atlas();
        // Only the server still has the pixels.
        self.send(&ClientMsg::ResendImages);
        if self.custom_shader.take().is_some() {
            // It may be what hung the GPU, and would do so again.
            self.shader_frame_pending = false;
            self.shader_frame_due = None;
            self.show_toast(
                "Shader off",
                "the GPU was reset while it ran; reload the config to use it again",
                Duration::from_secs(6),
            );
        }
        self.custom_shader_dirty = false;
        self.request_redraw();
    }

    /// Tell the server the new grid size and draw.
    pub fn after_configure(&mut self) {
        self.send_resize();
        self.request_redraw();
        self.draw_if_needed();
    }

    /// Housekeeping once per loop iteration: expire the toast and the yank flash, and age the
    /// agent clocks.
    pub fn tick(&mut self, now: Instant) {
        if let Some(ref t) = self.toast
            && now >= t.expires_at
        {
            self.toast = None;
            self.request_redraw();
        }
        if let Some((_, expires_at)) = self.yank_highlight
            && now >= expires_at
        {
            self.yank_highlight = None;
            self.request_redraw();
        }
        if self.shader_frame_due.is_some_and(|due| now >= due) {
            self.shader_frame_due = None;
            self.shader_frame_pending = true;
        }
        self.tick_agent_clock();
        if self.typing_until().is_none() {
            while let Some(prompt) = self.held_prompts.pop_front() {
                self.open_prompt(prompt);
            }
        }
        self.sync_lua_prompts();
        self.sync_held_view();
        self.retry_servers(now);
    }

    /// Ask the shown server to hold this client's view of the pane Copy Mode is in, so output
    /// does not move the text being read, and to let go of a pane Copy Mode left. Runs every
    /// turn. Call it sooner, before sending anything that takes the view to the bottom (a
    /// paste, a key for the pane, leaving Copy Mode for the bottom): the bottom is held
    /// otherwise, and output arriving before the hold ends would leave the client short of it.
    /// A hold is let go of before the window leaves its server (`complete_switch`).
    fn sync_held_view(&mut self) {
        let want = self
            .copy_mode
            .as_ref()
            .map(CopyMode::panes_to_hold)
            .unwrap_or_default();
        if want == self.held_views {
            return;
        }
        let held = std::mem::replace(&mut self.held_views, want.clone());
        for &pane in held.iter().filter(|pane| !want.contains(pane)) {
            self.send(&ClientMsg::HoldView { pane, hold: false });
        }
        for &pane in want.iter().filter(|pane| !held.contains(pane)) {
            self.send(&ClientMsg::HoldView { pane, hold: true });
        }
    }

    /// Paste `text` into `pane` of the shown server, and say so in a toast called `title` that
    /// shows its start, or in another why not.
    fn paste_and_say(&mut self, title: &str, pane: PaneId, text: String) {
        let preview: String = text.chars().take(42).collect();
        match self.paste_into(PasteTarget::Pane(self.servers.shown, pane), text) {
            Ok(()) => self.show_toast(title, preview, Duration::from_millis(1400)),
            Err(e) => self.show_toast("Not pasted", e, Duration::from_secs(4)),
        }
    }

    /// The server closed the connection without being asked to. The window is about to go,
    /// so the reason and where to read more go to a desktop notification as well as `stderr`.
    /// The home server is of another version. It runs on, with its sessions; the window ends.
    fn home_refused(&mut self, message: &str) {
        eprintln!("iskra-gui: the server refused this window: {message}");
        self.effects.push(PlatformEffect::Notify(Notification {
            summary: "iskra cannot use the server that runs".to_string(),
            body: format!(
                "{message}. Its sessions are still there: `iskra daemons` says how to open them."
            ),
            actions: Vec::new(),
            urgency: Urgency::Critical,
            tag: None,
        }));
        self.exit_error = true;
        self.exit = true;
    }

    fn report_server_gone(&mut self, socket_path: &Path, err: Option<&io::Error>) {
        // Only a log that exists is worth sending someone to: a daemon started by hand logs
        // wherever it was told to.
        let log = self.server_log.as_deref().filter(|path| path.exists());
        let log_hint = log
            .map(|path| format!(" Its log: {}", path.display()))
            .unwrap_or_default();
        let cause = err.map(|e| format!(" ({e})")).unwrap_or_default();
        eprintln!(
            "iskra-gui: server at {} closed the connection unexpectedly{cause}.{log_hint}",
            socket_path.display()
        );
        let home_host = self.servers.home().and_then(|h| h.host.clone());
        let (summary, body) = match &home_host {
            Some(host) => (
                format!("iskra lost its server on {host}"),
                "The connection closed. Sessions keep running if the daemon is still up."
                    .to_string(),
            ),
            None => (
                "iskra-server closed the connection".to_string(),
                format!("If the daemon stopped, its sessions ended with it.{log_hint}"),
            ),
        };
        self.effects.push(PlatformEffect::Notify(Notification {
            summary,
            body,
            actions: Vec::new(),
            urgency: Urgency::Critical,
            tag: None,
        }));
    }

    pub fn physical_size(&self) -> (u32, u32) {
        (
            self.scale.to_device(self.logical_width),
            self.scale.to_device(self.logical_height),
        )
    }

    /// The output the window is on has this scale now.
    pub fn set_scale(&mut self, scale: Scale) {
        if self.scale == scale {
            return;
        }
        self.scale = scale;
        let eff_pt = self.effective_font_size_pt();
        self.text.reconfigure(
            self.config.font.family.as_deref(),
            eff_pt,
            self.config.font.line_height,
            scale.factor(),
        );
        let (pw, ph) = self.physical_size();
        if let Some(renderer) = self.renderer.as_mut() {
            renderer.resize(pw, ph);
        }
        self.send_resize();
        self.request_redraw();
    }

    pub fn effective_font_size_pt(&self) -> f32 {
        (self.config.font.size + self.font_size_offset_pt).clamp(MIN_FONT_SIZE_PT, MAX_FONT_SIZE_PT)
    }

    pub fn show_toast(&mut self, title: impl Into<String>, body: impl Into<String>, dur: Duration) {
        let (title, body) = (title.into(), body.into());
        let now = Instant::now();
        self.toast_log.record(&title, &body, now);
        self.toast = Some(Toast {
            title,
            body,
            expires_at: now + dur,
        });
        self.request_redraw();
    }

    /// Open the picker over the toasts shown so far; Enter copies the picked one in full.
    pub fn open_toast_history(&mut self) {
        if self.toast_log.is_empty() {
            // Not through `show_toast`: this one says nothing worth reading back.
            self.toast = Some(Toast {
                title: "Notification history".to_string(),
                body: "Nothing shown yet".to_string(),
                expires_at: Instant::now() + Duration::from_millis(1400),
            });
        } else {
            let picker = UiModal::toast_history_picker(&self.toast_log, Instant::now());
            self.replace_modal(picker);
        }
        self.request_redraw();
    }

    pub fn apply_font_zoom(&mut self, new_offset_pt: f32) {
        let clamped_size =
            (self.config.font.size + new_offset_pt).clamp(MIN_FONT_SIZE_PT, MAX_FONT_SIZE_PT);
        let actual_offset = clamped_size - self.config.font.size;
        if (actual_offset - self.font_size_offset_pt).abs() < 0.01 {
            return;
        }
        self.font_size_offset_pt = actual_offset;
        let changed = self.text.reconfigure(
            self.config.font.family.as_deref(),
            clamped_size,
            self.config.font.line_height,
            self.scale.factor(),
        );
        if changed {
            self.mouse_drag = None;
            self.send_resize();
        }
        let body = format!("{clamped_size:.1} pt · {}", self.text.family_name());
        self.show_toast("Font", body, Duration::from_millis(1400));
    }

    /// Watch `files` for changes from now on. Asked for on every reload, also when they are the
    /// files watched already: a directory one of them is in may have been made just now.
    fn watch_config_files(&mut self, files: Vec<PathBuf>) {
        let files = files_to_watch(files, self.config_dir.as_deref());
        self.config_files = files.clone();
        self.effects.push(PlatformEffect::WatchConfigFiles(files));
    }

    /// Read the config file again and apply it. Its daemon settings go to the servers too (the
    /// colors only when they changed), unless a server announced the reload (`announced_by`).
    /// That one has read the user's config itself, which is not this window's if that was named.
    pub fn reload_config(&mut self, announced_by: Option<ServerId>) {
        if let Some(dir) = &self.config_dir {
            self.config_path = current_config_in(dir);
        }
        match iskra_lua::load_config_file(&self.config_path) {
            Ok(LoadedConfig {
                config: new_cfg,
                warnings,
                files,
                runtime,
            }) => {
                self.watch_config_files(files);
                // A server has the config's theme or the one an action put in its place, so with
                // the latter there is none to compare the new one with.
                let theme_changed = new_cfg.theme != self.config.theme || self.themes.has_global();
                self.replace_lua(runtime);
                for w in &warnings {
                    eprintln!(
                        "iskra-gui config warning ({}): {w}",
                        self.config_path.display()
                    );
                }
                let base_font_changed = (new_cfg.font.size - self.config.font.size).abs() >= 0.01;
                if base_font_changed {
                    self.font_size_offset_pt = 0.0;
                }
                let pad_changed =
                    (new_cfg.window.padding - self.config.window.padding).abs() >= 0.01;
                let sidebar_width_changed =
                    new_cfg.sidebar.width_cols != self.config.sidebar.width_cols;
                let titlebar_changed = new_cfg.window.titlebar != self.config.window.titlebar;
                let click_modifiers_changed = new_cfg.mouse != self.config.mouse;
                if titlebar_changed {
                    self.effects
                        .push(PlatformEffect::Window(WindowOp::RequestDecorations {
                            server: new_cfg.window.titlebar,
                        }));
                    if !new_cfg.window.titlebar {
                        self.titlebar_hover = None;
                        self.titlebar_pressed = None;
                    }
                }

                // Any other edit leaves the marks as the user toggled them.
                if new_cfg.window.time_marks != self.config.window.time_marks {
                    self.show_time_marks = new_cfg.window.time_marks;
                }

                self.config = new_cfg;
                if click_modifiers_changed {
                    // A link shown for the old modifier, still held, is one no longer.
                    self.last_link_query = None;
                    self.refresh_hovered_link();
                }
                self.theme_cache.clear();
                self.theme_loading.clear();
                self.theme_commit_pending = None;
                self.spawn_theme_catalog_refresh();
                // Any other edit keeps the width set with the resize keys.
                if sidebar_width_changed {
                    self.sidebar.width_cols = self.config.sidebar.width_cols;
                }
                self.refresh_theme();
                self.keys.set_config(self.config.keys.clone());

                let eff_pt = self.effective_font_size_pt();
                let font_changed = self.text.reconfigure(
                    self.config.font.family.as_deref(),
                    eff_pt,
                    self.config.font.line_height,
                    self.scale.factor(),
                );
                if font_changed
                    || pad_changed
                    || titlebar_changed
                    || (self.sidebar.open && sidebar_width_changed)
                {
                    self.mouse_drag = None;
                    self.send_resize();
                }
                if let Some(server) = announced_by {
                    let remote = self.servers.get(server).map(|srv| srv.host.is_some());
                    let theme = Some(&self.config.theme);
                    if self.config_dir.is_none()
                        && let Some(msg) =
                            remote.and_then(|remote| server_config_msg(&self.config, theme, remote))
                    {
                        self.send_to(server, &msg);
                    }
                } else {
                    // Every server that has this window's config gets the change: a remote
                    // daemon only the colors, when they changed.
                    let configured: Vec<(ServerId, bool)> = self
                        .servers
                        .iter()
                        .filter(|srv| srv.configured)
                        .map(|srv| (srv.id, srv.host.is_some()))
                        .collect();
                    let theme = theme_changed.then(|| self.config.theme.clone());
                    for (id, remote) in configured {
                        if let Some(msg) = server_config_msg(&self.config, theme.as_ref(), remote) {
                            self.send_to(id, &msg);
                        }
                    }
                }
                self.sync_config_hosts();
                let warn_note = if warnings.is_empty() {
                    String::new()
                } else {
                    format!(" ({} warning)", warnings.len())
                };
                self.show_toast(
                    "Config reloaded",
                    format!(
                        "{} · {:.1}pt {}{warn_note}",
                        self.theme().name,
                        eff_pt,
                        self.text.family_name()
                    ),
                    Duration::from_millis(2000),
                );
                // The shader file may have changed even when its path did not.
                self.load_custom_shader();
                // Last, so that what a handler sets goes on top of the config. A window with no
                // session yet gets `session.attached` when it has one.
                if self.has_live_session()
                    && let Some(session) = self.layout.as_ref().map(|l| l.session.0)
                {
                    self.dispatch_lua_local_event(&LocalEvent::WindowReloaded {
                        session: Some(session),
                        session_name: self.session_name.clone(),
                        cwd: self.session_cwd.clone(),
                    });
                }
            }
            Err(ConfigError { message, files }) => {
                // The config stays as it was. Fixing any file it read, or creating a module
                // it looked for, loads it again.
                let mut watched = self.config_files.clone();
                for file in files {
                    if !watched.contains(&file) {
                        watched.push(file);
                    }
                }
                self.watch_config_files(watched);
                eprintln!(
                    "iskra-gui config error ({}): {message}",
                    self.config_path.display()
                );
                self.show_toast("Config error", message, Duration::from_secs(4));
            }
        }
    }

    /// (Re)load the `[shader]` file: read it, compile it, and leave it for the renderer to pick
    /// up at the next draw. A missing or broken file turns the shader off and says why.
    pub fn load_custom_shader(&mut self) {
        let had_shader = self.custom_shader.take().is_some();
        self.shader_frame_pending = false;
        self.shader_frame_due = None;
        let home = std::env::var_os("HOME").map(PathBuf::from);
        // A Lua action may have put another file in the config's place.
        let shader = match &self.window_override.shader {
            Some(path) => ShaderConfig {
                path: path.clone(),
                ..self.config.shader.clone()
            },
            None => self.config.shader.clone(),
        };
        let path = shader.resolved_path(&self.config_path, home.as_deref());
        if let Some(path) = path {
            let compiled = std::fs::read_to_string(&path)
                .map_err(|e| format!("cannot read file: {e}"))
                .and_then(|source| custom_shader::compile(&source));
            match compiled {
                Ok(module) => {
                    self.custom_shader = Some(CustomShader::new(module, &shader, Instant::now()));
                }
                Err(err) => self.report_shader_error(&path.display().to_string(), &err),
            }
        }
        if had_shader || self.custom_shader.is_some() {
            self.custom_shader_dirty = true;
            self.request_redraw();
        }
    }

    fn report_shader_error(&mut self, what: &str, err: &str) {
        eprintln!("iskra-gui shader error ({what}): {err}");
        let first = err.lines().next().unwrap_or(err).to_string();
        self.show_toast("Shader error", first, Duration::from_secs(6));
    }

    /// Hand a newly loaded (or removed) custom shader to the renderer, once there is one.
    fn sync_custom_shader(&mut self) {
        if !self.custom_shader_dirty {
            return;
        }
        let Some(renderer) = self.renderer.as_mut() else {
            return;
        };
        self.custom_shader_dirty = false;
        let module = self
            .custom_shader
            .as_mut()
            .and_then(CustomShader::take_module);
        if let Err(err) = renderer.set_custom_shader(module) {
            self.custom_shader = None;
            self.report_shader_error("GPU", &err);
        }
    }

    /// What the custom shader sees this frame: its target (the focused pane or the window,
    /// by `[shader] scope`) and the cursor in the target's own pixels. `None` before the first
    /// layout or frame.
    pub fn shader_scene(&self) -> Option<ShaderScene> {
        let layout = self.layout.as_ref()?;
        let geom = self.pane_geom()?;
        let p = layout
            .panes
            .iter()
            .find(|p| p.pane == layout.focused_pane)?;
        let frame = self.frames.get(&p.pane)?;
        let m = self.text.metrics();
        let area = geom.area(p);
        let (grid_x, grid_y) = geom.grid_origin(p);
        // The target's top-left corner in scene space (the window's is above the title bar)
        // and its size.
        let (target, corner, size) = match self.config.shader.scope {
            ShaderScope::Pane => (
                ShaderTarget::Pane(p.pane),
                (area.x, area.y),
                (area.w, area.h),
            ),
            ShaderScope::Window => {
                let (w, h) = self.physical_size();
                (
                    ShaderTarget::Window,
                    (0.0, -self.decorations().titlebar_h),
                    (w as f32, h as f32),
                )
            }
        };
        // As the renderer decides it: a popup has focus with the window, a tiled pane loses
        // it to the sidebar.
        let focused = self.focused && (p.floating || !self.sidebar.captures_keys());
        let in_copy_mode = self.copy_mode.as_ref().is_some_and(|cm| cm.pane == p.pane);
        let float3 = |c: Rgb| {
            custom_shader::rgb(iskra_proto::WireRgb {
                r: c.r,
                g: c.g,
                b: c.b,
            })
        };
        let cursor = frame
            .cursor
            .filter(|c| {
                !in_copy_mode && c.x < frame.cols.min(p.cols) && c.y < frame.rows.min(p.rows)
            })
            .map(|c| {
                let cell = frame
                    .cells
                    .get(usize::from(c.y) * usize::from(frame.cols) + usize::from(c.x));
                let under = cell
                    .filter(|cell| cell.flags & CELL_FLAG_HAS_EXPLICIT_BG != 0)
                    .map_or(frame.default_bg, |cell| cell.bg);
                let text = if focused && c.style == CursorStyle::Block {
                    cursor_text(c.color, under)
                } else {
                    cell.map_or(frame.default_fg, |cell| cell.fg)
                };
                // A cursor drawn translucent over its cell has the colour of that mix.
                let alpha = f32::from(if focused {
                    CURSOR_ALPHA_FOCUSED
                } else {
                    CURSOR_ALPHA_UNFOCUSED
                }) / 255.0;
                let (over, base) = (float3(c.color), float3(under));
                let color = [0, 1, 2].map(|i| base[i] + (over[i] - base[i]) * alpha);
                let style = match c.style {
                    CursorStyle::Bar => custom_shader::CURSOR_STYLE_BAR,
                    CursorStyle::Underline => custom_shader::CURSOR_STYLE_UNDERLINE,
                    CursorStyle::Block if focused => custom_shader::CURSOR_STYLE_BLOCK,
                    CursorStyle::Block | CursorStyle::BlockHollow => {
                        custom_shader::CURSOR_STYLE_BLOCK_HOLLOW
                    }
                };
                let row = usize::from(c.y) * usize::from(frame.cols);
                let vis_cols = usize::from(frame.cols.min(p.cols));
                let on = cursor_cells(&frame.cells[row..row + vis_cols], usize::from(c.x));
                let [dx, dy, w, h] = cursor_rect(c.style, (m.width, m.height), on.len());
                ShaderCursor {
                    rect: [
                        grid_x - corner.0 + on.start as f32 * m.width + dx,
                        grid_y - corner.1 + f32::from(c.y) * m.height + dy,
                        w,
                        h,
                    ],
                    color,
                    text: float3(text),
                    style,
                }
            });
        let theme = self.theme();
        let selection = self.chrome_colors.selection_bg;
        Some(ShaderScene {
            target,
            pane: (self.servers.shown, p.pane),
            size,
            cursor,
            focused,
            window_focused: self.focused,
            background: float3(frame.default_bg),
            foreground: float3(frame.default_fg),
            theme_cursor: custom_shader::rgb(theme.cursor),
            selection_foreground: float3(frame.default_fg),
            selection_background: [selection[0], selection[1], selection[2]],
            ansi: theme.ansi_16,
        })
    }

    /// A custom shader is loaded: the host asks the compositor for a frame callback with
    /// every draw and answers it with [`Self::on_frame_callback`].
    pub fn wants_frame_callback(&self) -> bool {
        self.custom_shader.is_some()
    }

    /// The compositor is ready for another frame. While the custom shader is animating that
    /// is the next frame of the animation, now or when `[shader] max_fps` allows it; otherwise
    /// nothing is drawn.
    pub fn on_frame_callback(&mut self) {
        let Some(shader) = self.custom_shader.as_ref() else {
            return;
        };
        if !shader.animating() {
            return;
        }
        match shader.next_frame_due(Instant::now()) {
            None => self.shader_frame_pending = true,
            Some(due) => self.shader_frame_due = Some(due),
        }
    }

    /// The next [`Self::draw_if_needed`] will draw a frame.
    pub fn will_draw(&self) -> bool {
        self.configured && (self.needs_redraw || self.shader_frame_pending)
    }

    /// Draw the next frame of the custom shader's animation when nothing else has changed:
    /// the scene already on the GPU again, with the shader's clock moved on. If that cannot
    /// be done the frame is left to a full draw.
    fn draw_shader_frame(&mut self) {
        self.shader_frame_pending = false;
        let Some(shader) = self.custom_shader.as_mut() else {
            return;
        };
        let Some(renderer) = self.renderer.as_mut() else {
            // No window (tests): the frame is its uniforms.
            shader.tick(Instant::now());
            return;
        };
        if self.custom_shader_dirty || !renderer.can_replay() {
            self.needs_redraw = true;
            return;
        }
        let t0 = self.debug_render.then(Instant::now);
        if !renderer.replay_scene(shader.tick(Instant::now())) {
            self.needs_redraw = true;
            return;
        }
        if let Some(start) = t0 {
            let t = renderer.last_timings();
            eprintln!(
                "[iskra:render] +{}ms shader frame={:.2}ms (acq={:.2} sub={:.2} pres={:.2} inst={})",
                self.start_time.elapsed().as_millis(),
                start.elapsed().as_secs_f64() * 1000.0,
                t.acquire_ms,
                t.submit_ms,
                t.present_ms,
                t.instances,
            );
        }
    }

    pub fn padding_px(&self) -> f32 {
        (self.config.window.padding * self.scale.factor()).round()
    }

    pub fn sidebar_width_px(&self) -> f32 {
        let (pw, _) = self.physical_size();
        self.sidebar.width_px(self.text.metrics().width, pw as f32)
    }

    /// Where the server's pane layout lands in this window (`None` before the first layout).
    pub fn pane_geom(&self) -> Option<PaneGeom> {
        let layout = self.layout.as_ref()?;
        let m = self.text.metrics();
        Some(PaneGeom::new(
            &layout.viewport,
            (m.width, m.height),
            self.sidebar_width_px(),
        ))
    }

    /// Closing the window detaches; the session keeps running in the server.
    pub fn close_window(&mut self) {
        self.detach_requested = true;
        self.send(&ClientMsg::Detach);
        self.exit = true;
    }

    /// Whether mouse events in `pane` are its program's: it asked for them, Shift does not keep
    /// them here, and what is shown is its live screen, which is all it knows positions of.
    fn program_takes_mouse(&self, pane: PaneId) -> bool {
        let scrolled_back = self
            .pane_scrollbars
            .get(&pane)
            .is_some_and(|sb| sb.offset + sb.len < sb.total);
        self.pane_mouse_tracking.get(&pane) == Some(&true)
            && !self.modifiers.shift
            && !scrolled_back
    }

    /// Name the window after the focused pane's title, or only the session when it has none.
    fn show_pane_title(&mut self, title: &str) {
        if title == self.last_title {
            return;
        }
        self.last_title = title.to_string();
        let tag = initial_window_title(&self.session_name, self.shown_host());
        self.set_window_title(if title.is_empty() {
            tag
        } else {
            format!("{title} — {tag}")
        });
    }

    /// The Kitty keyboard flags of the program in the focused pane.
    fn focused_kitty_flags(&self) -> u8 {
        self.focused_pane
            .and_then(|pane| self.pane_kitty_flags.get(&pane).copied())
            .unwrap_or(0)
    }

    pub fn set_window_title(&mut self, title: String) {
        self.effects.push(PlatformEffect::SetTitle(title.clone()));
        if title != self.window_title {
            self.window_title = title;
            self.request_redraw();
        }
    }

    /// Client-side decoration geometry for the current surface. Empty when the compositor
    /// draws decorations; the title bar is also dropped when hidden or fullscreen.
    pub fn decorations(&self) -> Decorations {
        let (pw, ph) = self.physical_size();
        let scale = self.scale.factor();
        let info = self.window_info;
        if !info.client_decorations || info.fullscreen {
            return Decorations::none(pw as f32, ph as f32, scale);
        }
        let titlebar_h = if self.config.window.titlebar {
            Decorations::titlebar_height(scale, self.text.metrics().height)
        } else {
            0.0
        };
        let resizable = if info.maximized {
            ResizableEdges::NONE
        } else {
            ResizableEdges {
                top: !info.tiled_top,
                bottom: !info.tiled_bottom,
                left: !info.tiled_left,
                right: !info.tiled_right,
            }
        };
        Decorations {
            width: pw as f32,
            height: ph as f32,
            scale,
            titlebar_h,
            resizable,
            minimize: info.can_minimize,
            maximize: info.can_maximize,
        }
    }

    pub fn toggle_maximized(&mut self) {
        let maximize = !self.window_info.maximized;
        self.effects
            .push(PlatformEffect::Window(WindowOp::SetMaximized(maximize)));
    }

    pub fn set_cursor(&mut self, icon: CursorIcon) {
        self.effects.push(PlatformEffect::SetCursor(icon));
    }

    /// Title bar / resize-border half of pointer handling. `y` is in surface pixels;
    /// returns `true` when the event was consumed and must not reach the scene.
    pub fn handle_decoration_pointer(&mut self, ev: &PointerInput, x: f32, y: f32) -> bool {
        let deco = self.decorations();
        let hit = deco.hit(x, y);
        let dragging = self.mouse_drag.is_some()
            || self.mouse_captured_pane.is_some()
            || self.pane_pick.as_ref().is_some_and(|p| p.drag.is_some());
        let hover = if ev.kind == PointerKind::Leave || dragging {
            None
        } else {
            match hit {
                DecorationHit::Button(b)
                    if self.titlebar_pressed.is_none() || self.titlebar_pressed == Some(b) =>
                {
                    Some(b)
                }
                _ => None,
            }
        };
        if hover != self.titlebar_hover {
            self.titlebar_hover = hover;
            self.request_redraw();
        }
        match ev.kind {
            PointerKind::Enter => {
                self.last_pointer_pos = Some((x, y));
                self.update_cursor(hit, x, y - deco.titlebar_h);
                false
            }
            PointerKind::Leave => {
                self.last_pointer_pos = None;
                self.scroll_steps = Default::default();
                if self.hovered_link.take().is_some() {
                    self.last_link_query = None;
                    self.request_redraw();
                } else {
                    self.last_link_query = None;
                }
                if self.titlebar_pressed.take().is_some() {
                    self.request_redraw();
                }
                false
            }
            PointerKind::Motion => {
                self.last_pointer_pos = Some((x, y));
                if self.titlebar_pressed.is_some() {
                    return true;
                }
                if !dragging {
                    self.update_cursor(hit, x, y - deco.titlebar_h);
                    if hit != DecorationHit::Content && self.hovered_link.take().is_some() {
                        self.last_link_query = None;
                        self.request_redraw();
                    }
                }
                !dragging && hit != DecorationHit::Content
            }
            PointerKind::Press(button) => {
                if hit == DecorationHit::Content {
                    return false;
                }
                match (hit, button) {
                    (DecorationHit::Resize(edge), PointerButton::Left) => {
                        self.effects
                            .push(PlatformEffect::Window(WindowOp::Resize(edge)));
                    }
                    (DecorationHit::Button(b), PointerButton::Left) => {
                        self.titlebar_pressed = Some(b);
                        self.request_redraw();
                    }
                    (DecorationHit::Titlebar, PointerButton::Left) => {
                        let now = Instant::now();
                        let max_dist = DOUBLE_CLICK_MAX_DIST_LOGICAL * deco.scale;
                        let double = self.last_titlebar_click.is_some_and(|(t, lx, ly)| {
                            now.duration_since(t) <= Duration::from_millis(DOUBLE_CLICK_MS)
                                && (x - lx).abs() <= max_dist
                                && (y - ly).abs() <= max_dist
                        });
                        if double && self.window_info.can_maximize {
                            self.last_titlebar_click = None;
                            self.toggle_maximized();
                        } else {
                            self.last_titlebar_click = Some((now, x, y));
                            self.effects.push(PlatformEffect::Window(WindowOp::Move));
                        }
                    }
                    (DecorationHit::Titlebar | DecorationHit::Button(_), PointerButton::Right)
                        if self.window_info.can_window_menu =>
                    {
                        self.effects
                            .push(PlatformEffect::Window(WindowOp::ShowMenu {
                                x: ev.x as i32,
                                y: ev.y as i32,
                            }));
                    }
                    _ => {}
                }
                true
            }
            PointerKind::Release(button) => {
                if button != PointerButton::Left {
                    return false;
                }
                let Some(pressed) = self.titlebar_pressed.take() else {
                    return false;
                };
                self.request_redraw();
                if hit == DecorationHit::Button(pressed) {
                    match pressed {
                        TitlebarButton::Minimize => {
                            self.effects
                                .push(PlatformEffect::Window(WindowOp::Minimize));
                        }
                        TitlebarButton::Maximize => self.toggle_maximized(),
                        TitlebarButton::Close => self.close_window(),
                    }
                }
                true
            }
            PointerKind::Axis { .. } => hit != DecorationHit::Content,
        }
    }

    pub fn update_cursor(&mut self, hit: DecorationHit, x: f32, scene_y: f32) {
        let icon = match hit {
            DecorationHit::Resize(edge) => match edge {
                ResizeEdge::Top => CursorIcon::NResize,
                ResizeEdge::Bottom => CursorIcon::SResize,
                ResizeEdge::Left => CursorIcon::WResize,
                ResizeEdge::Right => CursorIcon::EResize,
                ResizeEdge::TopLeft => CursorIcon::NwResize,
                ResizeEdge::TopRight => CursorIcon::NeResize,
                ResizeEdge::BottomLeft => CursorIcon::SwResize,
                ResizeEdge::BottomRight => CursorIcon::SeResize,
            },
            DecorationHit::Button(_) | DecorationHit::Titlebar => CursorIcon::Default,
            DecorationHit::Content => {
                if !self.panes_covered() {
                    if let Some(pick) = self.pane_pick.as_ref() {
                        if pick.is_dragging() {
                            CursorIcon::Grabbing
                        } else if self
                            .pane_at_physical(x, scene_y)
                            .is_some_and(|p| pick.is_draggable(p))
                        {
                            CursorIcon::Grab
                        } else {
                            CursorIcon::Default
                        }
                    } else if self.pane_hit_at_physical(x, scene_y).is_some() {
                        if self.hovered_link.is_some() {
                            CursorIcon::Pointer
                        } else {
                            CursorIcon::Text
                        }
                    } else {
                        CursorIcon::Default
                    }
                } else {
                    CursorIcon::Default
                }
            }
        };
        self.set_cursor(icon);
    }

    /// Whether something is drawn over the panes that has the pointer to itself.
    fn panes_covered(&self) -> bool {
        self.show_overlay
            || self.modal.is_some()
            || self.inbox.is_some()
            || self.sidebar.switcher_open()
    }

    pub fn update_pointer_cursor(&mut self) {
        let Some((px, surface_y)) = self.last_pointer_pos else {
            return;
        };
        let deco = self.decorations();
        let hit = deco.hit(px, surface_y);
        self.update_cursor(hit, px, surface_y - deco.titlebar_h);
    }

    pub fn clear_hovered_link(&mut self) {
        self.last_link_query = None;
        if self.hovered_link.take().is_some() {
            self.request_redraw();
        }
    }

    pub fn refresh_hovered_link(&mut self) {
        let (link_held, path_held) = (self.link_modifier_held(), self.path_modifier_held());
        if !(link_held || path_held)
            || self.panes_covered()
            || self.pane_pick.is_some()
            || self.mouse_drag.is_some()
            || self.mouse_captured_pane.is_some()
        {
            self.clear_hovered_link();
            self.update_pointer_cursor();
            return;
        }
        let Some((px, surface_y)) = self.last_pointer_pos else {
            self.clear_hovered_link();
            return;
        };
        let deco = self.decorations();
        if deco.hit(px, surface_y) != DecorationHit::Content {
            self.clear_hovered_link();
            self.update_pointer_cursor();
            return;
        }
        let py = surface_y - deco.titlebar_h;
        if let Some((pane, _, _, row, col)) = self.pane_hit_at_physical(px, py) {
            if let Some((query_col, start_col, end_col)) = self
                .frames
                .get(&pane)
                .and_then(|f| flash::osc8_span_at(f, row, col))
            {
                let covers_current = self.hovered_link.as_ref().is_some_and(|l| {
                    l.pane == pane
                        && l.row == row
                        && l.start_col == start_col
                        && l.end_col == end_col
                });
                if !covers_current && self.hovered_link.take().is_some() {
                    self.request_redraw();
                }
                if self.last_link_query != Some((pane, row, query_col)) {
                    self.last_link_query = Some((pane, row, query_col));
                    self.send(&ClientMsg::QueryHyperlink {
                        pane,
                        row,
                        col: query_col,
                        open: false,
                    });
                }
            } else if let Some(((start_col, end_col, uri), modifier)) =
                self.frames.get(&pane).and_then(|f| {
                    let mouse = &self.config.mouse;
                    let url = link_held
                        .then(|| flash::plain_url_at(f, row, col, &self.config.open))
                        .flatten()
                        .map(|url| (url, mouse.link_modifier));
                    url.or_else(|| {
                        let modifier = mouse.path_modifier.filter(|_| path_held)?;
                        Some((flash::plain_path_at(f, row, col)?, modifier))
                    })
                })
            {
                self.last_link_query = None;
                let next = Some(HoveredLink {
                    pane,
                    row,
                    start_col,
                    end_col,
                    label: links::describe(&uri),
                    modifier,
                });
                if self.hovered_link != next {
                    self.hovered_link = next;
                    self.request_redraw();
                }
            } else {
                self.clear_hovered_link();
            }
        } else {
            self.clear_hovered_link();
        }
        self.update_pointer_cursor();
    }

    /// Subscribe every connected server to its overview while the sidebar or switcher shows
    /// them, and only then.
    pub fn sync_overview_subscription(&mut self) {
        let wanted = self.sidebar.needs_subscription();
        self.overview_subscribed = wanted;
        for id in self.servers.up() {
            let changed = self
                .servers
                .get_mut(id)
                .is_some_and(|s| std::mem::replace(&mut s.overview_subscribed, wanted) != wanted);
            if changed {
                self.send_to(id, &ClientMsg::SubscribeOverview { enabled: wanted });
            }
        }
    }

    /// Show or hide when each command ran. The server sends that either way, so commands that ran
    /// while it was hidden are labelled too.
    fn toggle_time_marks(&mut self) {
        self.show_time_marks = !self.show_time_marks;
        let body = if self.show_time_marks { "On" } else { "Off" };
        self.show_toast("Time marks", body, Duration::from_millis(1200));
        self.request_redraw();
    }

    /// The time marks drawn on `pane` now.
    pub fn time_marks(&self, pane: PaneId) -> Vec<TimeMark> {
        let times = self.pane_command_times.get(&pane);
        match (self.show_time_marks, times, self.frames.get(&pane)) {
            (true, Some(times), Some(frame)) => time_marks(times, frame, frame.cols, unix_now_ms()),
            _ => Vec::new(),
        }
    }

    /// The bars drawn beside failed commands on `pane` now.
    pub fn failure_marks(&self, pane: PaneId) -> Vec<FailureMark> {
        let times = self.pane_command_times.get(&pane);
        match (
            self.config.window.failure_marks,
            times,
            self.frames.get(&pane),
        ) {
            (true, Some(times), Some(frame)) => failure_marks(times, frame),
            _ => Vec::new(),
        }
    }

    pub fn toggle_sidebar(&mut self) {
        self.sidebar.open = !self.sidebar.open;
        if !self.sidebar.open {
            self.sidebar.focus_pane();
        }
        self.sync_overview_subscription();
        self.mouse_drag = None;
        self.send_resize();
        self.request_redraw();
    }

    /// Focus moved left past the leftmost pane: the open sidebar is what is there.
    fn focus_sidebar_past_edge(&mut self) {
        if self.sidebar.open
            && !self.sidebar.captures_keys()
            && self.modal.is_none()
            && !self.has_floating_popup()
        {
            self.copy_mode = None;
            self.mouse_drag = None;
            self.sidebar.focus_dock(&self.session_name);
            self.request_redraw();
        }
    }

    /// Run an agent or notes action ([`WithSidebarFocus::OnSelectedTab`]) for the tab selected in
    /// the sidebar. A session row names no
    /// tab, and must not stand for the pane the focus came from.
    fn dispatch_on_selected_tab(&mut self, local: LocalAction) {
        let Some((server, tab)) = self.sidebar.selected_tab(&self.session_name) else {
            self.show_toast(
                "Sidebar",
                "select a tab, not a session",
                Duration::from_millis(1800),
            );
            return;
        };
        let active = tab.active_pane;
        let agent = tab_agent_pane(tab);
        let notes = self.notes_pane_in(tab);
        // Output and notes go to an agent of the same machine (ADR-0029, point 14).
        let pastes = matches!(
            local,
            LocalAction::SendLastOutputToAgent
                | LocalAction::SendReplyNotes
                | LocalAction::ReviewReplyNotes
                | LocalAction::ClearReplyNotes
        );
        if pastes && server != self.servers.shown {
            self.show_toast(
                "Sidebar",
                "that tab is on another host; show it first",
                Duration::from_millis(2200),
            );
            return;
        }
        match local {
            LocalAction::CloseTab => self.close_selected_row(),
            LocalAction::AgentCli(kind) => self.effects.push(PlatformEffect::RunAgentCli {
                server,
                kind,
                pane: agent,
            }),
            LocalAction::SendLastOutputToAgent => self.start_agent_send(active, None, None),
            LocalAction::SendReplyNotes => self.send_reply_notes(notes),
            LocalAction::ReviewReplyNotes => self.review_reply_notes(notes),
            LocalAction::ClearReplyNotes => self.clear_reply_notes(notes),
            _ => {}
        }
    }

    /// Close the tab selected in the sidebar, or ask whether to close the selected session.
    fn close_selected_row(&mut self) {
        match self.sidebar.selected_row(&self.session_name) {
            Some(SidebarRow::Tab { server, tab_id, .. }) => {
                self.request_close(server, CloseTarget::Tab(tab_id));
            }
            Some(SidebarRow::Session {
                server,
                name,
                tab_count,
                ..
            }) => {
                let label = self.session_label(server, &name);
                self.replace_modal(UiModal::close_session_confirm(
                    server, &name, &label, tab_count,
                ));
            }
            Some(SidebarRow::Host { .. } | SidebarRow::NewSession { .. }) | None => {}
        }
    }

    /// Resize the focused sidebar: its right edge follows `dir`, as a pane's border does.
    fn resize_sidebar(&mut self, dir: Direction) {
        let delta = match dir {
            Direction::Left => -SIDEBAR_RESIZE_STEP_COLS,
            Direction::Right => SIDEBAR_RESIZE_STEP_COLS,
            Direction::Up | Direction::Down => return,
        };
        let (pw, _) = self.physical_size();
        let cell_w = self.text.metrics().width;
        if self.sidebar.resize_by(delta, cell_w, pw as f32) {
            self.mouse_drag = None;
            self.send_resize();
            self.request_redraw();
        }
    }

    /// Focus the agent after the current one in the attention order of every server (wrapping),
    /// switching sessions, or servers, when it lives elsewhere.
    pub fn jump_to_attention(&mut self, items: &[(ServerId, AttentionItem)]) {
        let shown = self.servers.shown;
        let current = self.focused_pane.and_then(|fp| {
            items
                .iter()
                .position(|(srv, it)| *srv == shown && it.pane == fp)
        });
        let next = match current {
            Some(i) => items
                .iter()
                .cycle()
                .skip(i + 1)
                .take(items.len() - 1)
                .next(),
            None => items.first(),
        };
        let Some(target) = next else {
            let body = if items.is_empty() {
                "no agent is waiting, failed or done"
            } else {
                "this is the only one"
            };
            self.show_toast("Agents", body, Duration::from_millis(1400));
            return;
        };
        let (server, session, pane) = (target.0, target.1.session_name.clone(), target.1.pane);
        self.focus_pane_on(server, &session, pane);
    }

    /// Focus the pane focused before this one, in whichever tab or session it is.
    fn focus_last_pane(&mut self) {
        let shown = self.servers.shown;
        let last = self
            .focus_history
            .last_before(self.focused_pane.map(|p| (shown, p)))
            .map(|(server, pane, session)| (server, pane, session.to_string()));
        let Some((server, pane, session)) = last else {
            self.show_toast(
                "Last pane",
                "No other pane yet",
                Duration::from_millis(1400),
            );
            return;
        };
        if self.popup_covers(server, &session) {
            self.show_toast("Last pane", "Close the popup first", Duration::from_secs(2));
            return;
        }
        self.focus_pane_on(server, &session, pane);
    }

    /// Whether `session` of `server` is on screen with a popup open, which keeps the focus over
    /// every tab of its session.
    fn popup_covers(&self, server: ServerId, session: &str) -> bool {
        server == self.servers.shown
            && session == self.session_name
            && self.has_live_session()
            && self.has_floating_popup()
    }

    /// Whether the shown server is currently showing a live session this window is attached to.
    /// False while the shown host is lost, reconnecting, or has no sessions (ADR-0029, point 8).
    pub(super) fn has_live_session(&self) -> bool {
        self.shown_notice.is_none()
    }

    /// Send `ClientMsg::FocusPane` while keeping `pending_focus_moves` aligned with the server's
    /// `ServerMsg::FocusMoved` reply.
    fn send_focus_pane(&mut self, pane: PaneId) {
        self.pending_focus_moves.push_back(false);
        self.send(&ClientMsg::FocusPane { pane });
    }

    /// Give the keyboard back to the panes when the docked sidebar has it.
    fn leave_docked_sidebar(&mut self) {
        if self.sidebar.dock_focused() {
            self.sidebar.focus_pane();
            self.request_redraw();
        }
    }

    /// Focus the pane on screen that the pointer pressed or scrolled.
    fn focus_pointed_pane(&mut self, pane: PaneId) {
        if self.focused_pane == Some(pane) {
            return;
        }
        // Switching focus to another pane exits Copy Mode / Flash / Search on the previous pane
        // so jumping and selection never span across split panes.
        self.mouse_drag = None;
        if self.copy_mode.take().is_some() {
            self.request_redraw();
        }
        self.send_focus_pane(pane);
    }

    /// The wheel scrolled `pane`: it takes the focus, as with a click, unless
    /// `[mouse] focus_on_scroll` is off.
    fn focus_scrolled_pane(&mut self, pane: PaneId) {
        // A held button keeps its selection, or its drag in a program, and picking a pane to swap
        // with keeps the pane that is moved.
        if !self.config.mouse.focus_on_scroll
            || self.mouse_drag.is_some()
            || self.mouse_captured_pane.is_some()
            || self.pane_pick.is_some()
        {
            return;
        }
        self.leave_docked_sidebar();
        // Each focus request is answered with the whole layout and its frames, and a touchpad
        // scrolls many steps before the first answer is here.
        if self.pending_focus_moves.is_empty() {
            self.focus_pointed_pane(pane);
        }
    }

    /// Show `pane` (in `session` of the shown server) in this window, switching session when
    /// needed.
    pub fn focus_pane_in(&mut self, session: &str, pane: PaneId) {
        let shown = self.servers.shown;
        self.focus_pane_on(shown, session, pane);
    }

    /// Show `pane` (in `session` of `server`) in this window, switching session, or server,
    /// when needed.
    pub fn focus_pane_on(&mut self, server: ServerId, session: &str, pane: PaneId) {
        let is_popup = |l: &LayoutSnapshot| l.panes.iter().any(|p| p.floating && p.pane == pane);
        if self.popup_covers(server, session) && !self.layout.as_ref().is_some_and(is_popup) {
            self.show_toast(
                "Go to pane",
                "Close the popup first",
                Duration::from_secs(2),
            );
            return;
        }
        self.mouse_drag = None;
        self.copy_mode = None;
        if self.sidebar.captures_keys() {
            self.sidebar.focus_pane();
            self.sync_overview_subscription();
        }
        if server != self.servers.shown || self.shown_notice.is_some() {
            self.show_session_on(server, session.to_string(), false, None, Some(pane));
            self.request_redraw();
            return;
        }
        self.cancel_pending_switch();
        // Focus first so the session arrives already showing the target pane.
        self.send_focus_pane(pane);
        if session != self.session_name {
            self.switch_shown_server(session.to_string(), false, None);
        }
        self.request_redraw();
    }

    /// An event `from` a server. Lua handlers hear only the shown server's (ADR-0029, point 15).
    pub fn handle_server_event(&mut self, from: ServerId, ev: WireEvent) {
        match &ev.kind {
            // Hidden (test-harness) sessions never notify.
            WireEventKind::ProgramStatusChanged { .. } if ev.session_hidden => {}
            WireEventKind::ProgramStatusChanged {
                pane, effective, ..
            } => {
                let session = ev.session_name.clone().unwrap_or_default();
                let effective = effective.as_deref().cloned();
                self.on_agent_status(from, *pane, session, effective, ev.timestamp_ms);
                if self.inbox.is_some() {
                    self.refresh_inbox_on(from);
                }
            }
            WireEventKind::ProgramStatusStalled { .. } if !ev.session_hidden => {
                if self.inbox.is_some() {
                    self.refresh_inbox_on(from);
                }
            }
            WireEventKind::HumanQuestionAdded {
                id,
                title,
                question,
                ..
            } => {
                self.refresh_inbox_on(from);
                if !ev.session_hidden && self.notifies_about_agents(from) {
                    let summary = title
                        .as_deref()
                        .filter(|t| !t.is_empty())
                        .map(|t| format!("Question: {t}"))
                        .unwrap_or_else(|| "Agent has a question".to_string());
                    let body = match self.servers.prefix(from) {
                        Some(host) => format!("{question}\non {host}"),
                        None => question.clone(),
                    };
                    self.notify_about_agent(
                        Notification {
                            summary,
                            body,
                            actions: vec![("default".to_string(), "Show".to_string())],
                            urgency: Urgency::Critical,
                            tag: None,
                        },
                        AgentNotice {
                            server: from,
                            about: NoticeAbout::Question(*id),
                        },
                    );
                }
            }
            WireEventKind::HumanQuestionResolved { id, .. } => {
                self.close_agent_notices(|n| {
                    n.server == from && matches!(&n.about, NoticeAbout::Question(q) if q == id)
                });
                self.refresh_inbox_on(from);
            }
            WireEventKind::MailSent { .. }
            | WireEventKind::MailDelivered { .. }
            | WireEventKind::MailUpdated { .. } => {
                self.refresh_inbox_on(from);
            }
            WireEventKind::PaneExited { pane, .. } => {
                let pane = *pane;
                // Kept per server: forget this server's pane alone.
                self.agent_seen.remove(&(from, pane));
                self.focus_history.forget(from, pane);
                self.close_agent_notice(from, pane);
                if self.inbox.is_some() {
                    self.refresh_inbox_on(from);
                }
                if from != self.servers.shown {
                    return;
                }
                // Kept for the session on screen.
                self.reply_notes.remove(&pane);
                self.notes_sending.remove(&pane);
                self.pending_requests.retain(|_, r| match r {
                    PendingRequest::Extract { pane: p, .. }
                    | PendingRequest::ListOutputs { pane: p }
                    | PendingRequest::CopyOutput { pane: p }
                    | PendingRequest::AddNote { pane: p }
                    | PendingRequest::DropNotes { pane: p }
                    | PendingRequest::Jump { pane: p, .. }
                    | PendingRequest::HistorySplit { pane: p, .. } => *p != pane,
                    // The action hears of it from the daemon.
                    PendingRequest::AgentSend { .. }
                    | PendingRequest::Lua(_)
                    | PendingRequest::QueryInbox(_)
                    | PendingRequest::InboxAction(..)
                    | PendingRequest::Close(..)
                    | PendingRequest::SwitchSession(_)
                    | PendingRequest::SwitchShown(_)
                    | PendingRequest::SpawnCommand(_)
                    | PendingRequest::SetSessionCwd(_)
                    | PendingRequest::SearchHistory(..)
                    | PendingRequest::DeleteFromHistory(..)
                    | PendingRequest::Open(..) => true,
                });
                if self.pending_note.as_ref().is_some_and(|(p, _)| *p == pane) {
                    self.pending_note = None;
                    if self
                        .modal
                        .as_ref()
                        .is_some_and(|m| m.origin == ModalOrigin::ReplyNote)
                    {
                        self.modal = None;
                        self.request_redraw();
                    }
                }
                if self
                    .modal
                    .as_ref()
                    .is_some_and(|m| m.origin == ModalOrigin::ReviewNotes(pane))
                {
                    self.modal = None;
                    self.request_redraw();
                }
                self.pane_progress.remove(&pane);
            }
            _ => {}
        }
        if from == self.servers.shown && !ev.session_hidden {
            self.dispatch_lua_server_event(&ev);
        }
    }

    fn close_agent_notice(&mut self, server: ServerId, pane: PaneId) {
        self.close_agent_notices(|n| {
            n.server == server && matches!(n.about, NoticeAbout::State { pane: p, .. } if p == pane)
        });
    }

    /// Withdraw the notifications for which `gone` holds, also those the notification service has
    /// not answered for yet.
    fn close_agent_notices(&mut self, gone: impl Fn(&AgentNotice) -> bool) {
        for (id, _) in self.agent_notices.extract_if(|_, n| gone(n)) {
            self.activation_tokens.remove(&id);
            self.effects.push(PlatformEffect::CloseNotification(id));
        }
        self.pending_notices.retain(|_, n| !gone(n));
    }

    /// Whether this window is to raise desktop notifications about `server`'s agents now.
    fn notifies_about_agents(&self, server: ServerId) -> bool {
        !self.focused
            && self.config.notifications.agents
            && self.servers.get(server).is_some_and(|s| s.agent_notices)
    }

    /// Show `notification` and remember what it is about, for when it is clicked or stale.
    fn notify_about_agent(&mut self, notification: Notification, notice: AgentNotice) {
        let tag = self.next_notice_tag;
        self.next_notice_tag += 1;
        // If the notifier can't take it, a `NotifierEvent::Failed` retires the pending notice.
        self.effects.push(PlatformEffect::Notify(Notification {
            tag: Some(tag),
            ..notification
        }));
        self.pending_notices.insert(tag, notice);
    }

    /// Track the effective agent state of each pane of each server; on entering a notifying
    /// state while the window is unfocused, show a desktop notification. Any state change
    /// retires the previous one. `event_ms` is when the server saw the change, on its clock.
    pub fn on_agent_status(
        &mut self,
        server: ServerId,
        pane: PaneId,
        session_name: String,
        effective: Option<WireAgentStatus>,
        event_ms: u64,
    ) {
        let now = effective
            .as_ref()
            .filter(|st| st.state != WireAgentState::Idle)
            .map(|st| (st.state, st.state_since_ms));
        let prev = match now {
            Some(v) => self.agent_seen.insert((server, pane), v),
            None => self.agent_seen.remove(&(server, pane)),
        };
        if prev == now {
            return;
        }
        self.close_agent_notice(server, pane);
        let (Some(st), Some((state, since_ms))) = (effective, now) else {
            return;
        };
        // An old state is news if it began behind the one seen until now, as when a child record
        // outlasts the agent. One that is older still was seen before.
        let hidden = prev.is_some_and(|(_, prev_since_ms)| since_ms >= prev_since_ms);
        if !self.notifies_about_agents(server)
            || !self.config.notifications.agent_states.contains(&state)
            || (event_ms.saturating_sub(since_ms) > AGENT_NOTIFY_MAX_AGE_MS && !hidden)
        {
            return;
        }
        let approve_key = (state == WireAgentState::Waiting
            && st.kind == Some(WireBlockedKind::Permission))
        .then(|| self.config.approval_keys(st.app.as_deref()).approve)
        .flatten();
        let label = self.session_label(server, &session_name);
        let (summary, body) = agent_notification_text(&st, &label);
        let mut actions = vec![
            ("default".to_string(), "Show".to_string()),
            ("focus".to_string(), "Show".to_string()),
        ];
        if approve_key.is_some() {
            actions.push(("approve".to_string(), "Approve".to_string()));
        }
        self.notify_about_agent(
            Notification {
                summary,
                body,
                actions,
                urgency: if state == WireAgentState::Waiting {
                    Urgency::Critical
                } else {
                    Urgency::Normal
                },
                tag: None,
            },
            AgentNotice {
                server,
                about: NoticeAbout::State {
                    pane,
                    session_name,
                    since_ms,
                    approve_key,
                },
            },
        );
    }

    pub fn handle_agent_cli_done(&mut self, done: AgentCliDone) {
        let title = done.kind.title();
        match done.outcome {
            AgentCliOutcome::Done(line) => {
                self.show_toast(title, line, Duration::from_millis(2500));
            }
            AgentCliOutcome::Cancelled => {}
            AgentCliOutcome::Failed(msg) => {
                self.show_toast(format!("{title} failed"), msg, Duration::from_secs(5));
            }
        }
        self.request_redraw();
    }

    /// Handle an asynchronous reply from `iskra projects list` / `iskra projects mkdir`, run for
    /// `server`.
    pub fn handle_project_worker_event(&mut self, server: ServerId, ev: ProjectWorkerEvent) {
        if self.servers.get(server).is_none() {
            return;
        }
        if matches!(ev, ProjectWorkerEvent::Listed(_)) {
            if self.project_list_pending != Some(server) {
                return;
            }
            self.project_list_pending = None;
            if server != self.servers.shown {
                return;
            }
        }
        match ev {
            ProjectWorkerEvent::Listed(Ok(mut list)) => {
                // Why a host has no projects is about its config, not this window's.
                let host = self.servers.get(server).and_then(|s| s.host.as_deref());
                if let (Some(host), Some(hint)) = (host, list.hint.as_mut()) {
                    *hint = format!("On {host}: {hint}");
                }
                self.project_known_sessions
                    .insert(server, list.sessions.clone());
                self.replace_modal(UiModal::open_project_picker(server, list));
            }
            ProjectWorkerEvent::Listed(Err(msg)) => {
                self.show_toast("Open project failed", msg, Duration::from_secs(5));
            }
            ProjectWorkerEvent::Created(Ok(created)) => {
                let (session, create) = match created.session {
                    Some(name) => (name, false),
                    None => (self.pick_project_session_name(server, &created.name), true),
                };
                let cwd = create.then(|| created.path.clone());
                self.show_session_on(server, session, create, cwd, None);
                if created.created_dir {
                    self.show_toast("Project created", created.path, Duration::from_secs(3));
                }
            }
            ProjectWorkerEvent::Created(Err(msg)) => {
                self.show_toast("Create project failed", msg, Duration::from_secs(5));
            }
        }
        self.request_redraw();
    }

    /// A free session name on `server` for a project called `raw`.
    fn pick_project_session_name(&self, server: ServerId, raw: &str) -> String {
        let trimmed: String = raw.trim().chars().filter(|c| !c.is_control()).collect();
        let base = if trimmed.is_empty() {
            "project".to_string()
        } else if trimmed.bytes().all(|b| b.is_ascii_digit()) {
            format!("p-{trimmed}")
        } else {
            trimmed
        };
        let in_use = |candidate: &str| {
            (server == self.servers.shown && self.session_name == candidate)
                || self
                    .servers
                    .get(server)
                    .is_some_and(|s| s.overview.iter().any(|o| o.name == candidate))
                || self
                    .project_known_sessions
                    .get(&server)
                    .is_some_and(|names| names.iter().any(|n| n == candidate))
        };
        if !in_use(&base) {
            return base;
        }
        for n in 2..=1000 {
            let candidate = format!("{base}-{n}");
            if !in_use(&candidate) {
                return candidate;
            }
        }
        base
    }

    fn handle_open_project_pick(
        &mut self,
        server: ServerId,
        projects: &[ProjectEntry],
        values: &[String],
        indices: &[usize],
    ) {
        if let Some(&idx) = indices.first()
            && let Some(proj) = projects.get(idx)
        {
            if let Some(existing) = &proj.session {
                self.show_session_on(server, existing.clone(), false, None, None);
            } else {
                let session = self.pick_project_session_name(server, &proj.name);
                let cwd = Some(proj.path.clone());
                self.show_session_on(server, session, true, cwd, None);
            }
            return;
        }
        // Dynamic `+ Create <name>` entry (at `idx == projects.len()`): resolve & `mkdir -p` via CLI.
        if let Some(query) = values.first() {
            let trimmed = query.trim();
            if !trimmed.is_empty() {
                self.effects.push(PlatformEffect::CreateProjectDir {
                    server,
                    query: trimmed.to_string(),
                });
            }
        }
    }

    pub fn handle_notifier_event(&mut self, ev: NotifierEvent) {
        match ev {
            NotifierEvent::Ready { actions } => self.notifier_actions = Some(actions),
            NotifierEvent::Shown { tag, id } => {
                let Some(notice) = self.pending_notices.remove(&tag) else {
                    // Retired before the daemon answered.
                    self.effects.push(PlatformEffect::CloseNotification(id));
                    return;
                };
                self.agent_notices.insert(id, notice);
            }
            NotifierEvent::Failed { tag } => {
                self.pending_notices.remove(&tag);
            }
            NotifierEvent::ActivationToken { id, token } => {
                if self.agent_notices.contains_key(&id) {
                    self.activation_tokens.insert(id, token);
                }
            }
            NotifierEvent::Action { id, key } => {
                let token = self.activation_tokens.remove(&id);
                let Some(notice) = self.agent_notices.remove(&id) else {
                    return;
                };
                let server = notice.server;
                match notice.about {
                    NoticeAbout::State {
                        pane,
                        since_ms,
                        approve_key,
                        ..
                    } if key == "approve" => {
                        if let Some(app_key) = approve_key {
                            self.send_to(
                                server,
                                &ClientMsg::ReplyToWaiting {
                                    pane,
                                    event: approval_key_event(app_key),
                                    expected_state_since_ms: Some(since_ms),
                                    expected_kind: Some(WireBlockedKind::Permission),
                                },
                            );
                        }
                    }
                    NoticeAbout::State {
                        pane, session_name, ..
                    } => {
                        self.close_inbox();
                        self.show_overlay = false;
                        self.focus_pane_on(server, &session_name, pane);
                        self.raise_window(token);
                    }
                    NoticeAbout::Question(question) => {
                        if self.inbox.is_none() {
                            self.open_inbox();
                        }
                        if let Some(inbox) = self.inbox.as_mut() {
                            inbox.select(server, InboxKey::Question(question));
                        }
                        self.raise_window(token);
                        self.request_redraw();
                    }
                }
            }
            NotifierEvent::Closed { id } => {
                self.activation_tokens.remove(&id);
                self.agent_notices.remove(&id);
            }
        }
    }

    pub fn raise_window(&mut self, token: Option<String>) {
        self.effects
            .push(PlatformEffect::Window(WindowOp::Raise { token }));
    }

    /// Active waiting pane, and its server, whose live preview should be captured (Inbox modal
    /// takes precedence over the sidebar when open).
    fn active_preview_pane(&self) -> Option<(ServerId, PaneId)> {
        if let Some(ref inbox) = self.inbox {
            return inbox
                .selected_entry()
                .and_then(InboxEntry::waiting_pane)
                .map(|(srv, p, _)| (srv, p));
        }
        self.sidebar.selected_waiting_pane(&self.session_name)
    }

    /// Keep the waiting-agent preview in step with the Inbox or sidebar selection; `force`
    /// recaptures even when the last capture is recent (status just changed).
    pub fn refresh_reply_preview(&mut self, force: bool) {
        let Some(pane) = self.active_preview_pane() else {
            self.preview_captured = None;
            return;
        };
        let fresh_target = self.preview_captured.is_none_or(|(p, _)| p != pane);
        let stale = self
            .preview_captured
            .is_none_or(|(_, t)| t.elapsed() >= Duration::from_secs(1));
        if force || fresh_target || stale {
            self.preview_captured = Some((pane, Instant::now()));
            let (server, pane) = pane;
            self.send_to(
                server,
                &ClientMsg::CapturePane {
                    pane,
                    lines: Some(60),
                },
            );
        }
    }

    /// Compute the next wakeup interval for background GUI timers (toast expiry, agent elapsed
    /// clock, waiting-agent preview refresh), or `None` when completely idle (0 Hz wakeups).
    pub fn next_idle_timeout(&self) -> Option<Duration> {
        let mut timeout: Option<Duration> = None;
        let mut clamp = |d: Duration| {
            timeout = Some(match timeout {
                Some(cur) => cur.min(d),
                None => d,
            });
        };
        if let Some(ref t) = self.toast {
            let now = Instant::now();
            clamp(
                t.expires_at
                    .saturating_duration_since(now)
                    .max(Duration::from_millis(1)),
            );
        }
        if let Some((_, expires_at)) = self.yank_highlight {
            let now = Instant::now();
            clamp(
                expires_at
                    .saturating_duration_since(now)
                    .max(Duration::from_millis(1)),
            );
        }
        if let Some((_, captured_at)) = self.preview_captured {
            let rem = Duration::from_secs(1).saturating_sub(captured_at.elapsed());
            clamp(rem.max(Duration::from_millis(1)));
        } else if self.active_preview_pane().is_some() {
            clamp(Duration::from_millis(1));
        }
        if let Some(period) = self.agent_clock_period() {
            let rem = period.saturating_sub(self.agent_clock_tick.elapsed());
            clamp(rem.max(Duration::from_millis(1)));
        }
        if let Some(due) = self.shader_frame_due {
            clamp(
                due.saturating_duration_since(Instant::now())
                    .max(Duration::from_millis(1)),
            );
        }
        if !self.held_prompts.is_empty() {
            let until = self.typing_until().unwrap_or_else(Instant::now);
            clamp(
                until
                    .saturating_duration_since(Instant::now())
                    .max(Duration::from_millis(1)),
            );
        }
        if let Some(due) = self.next_server_deadline() {
            clamp(
                due.saturating_duration_since(Instant::now())
                    .max(Duration::from_millis(1)),
            );
        }
        // If a frame is still pending after the previous draw (e.g. a failed swapchain present
        // set `needs_redraw = true` without committing), wake promptly to retry so `FrameAck`
        // backpressure and custom shader animations never stall indefinitely.
        if self.will_draw() {
            clamp(Duration::from_millis(8));
        }
        timeout
    }

    pub fn has_non_idle_agent(&self) -> bool {
        let layout_non_idle = self.layout.as_ref().is_some_and(|l| {
            l.tabs
                .iter()
                .filter_map(|t| t.agent.as_ref())
                .any(|st| st.state != WireAgentState::Idle)
        });
        if layout_non_idle {
            return true;
        }
        self.sidebar.open
            && self
                .sidebar
                .sessions()
                .flat_map(|(_, s)| &s.tabs)
                .filter_map(|t| t.agent.as_ref())
                .any(|st| st.state != WireAgentState::Idle)
    }

    pub fn agent_clock_period(&self) -> Option<Duration> {
        if !self.has_non_idle_agent() {
            return None;
        }
        let now_ms = unix_now_ms();
        let mut youngest: Option<u64> = None;
        let mut note = |st: &iskra_proto::WireAgentStatus| {
            if st.state != WireAgentState::Idle {
                let age = now_ms.saturating_sub(crate::sidebar::agent_status_since(st));
                youngest = Some(youngest.map_or(age, |y| y.min(age)));
            }
        };
        if let Some(layout) = self.layout.as_ref() {
            layout
                .tabs
                .iter()
                .filter_map(|t| t.agent.as_ref())
                .for_each(&mut note);
        }
        if self.sidebar.open {
            self.sidebar
                .sessions()
                .flat_map(|(_, s)| &s.tabs)
                .filter_map(|t| t.agent.as_ref())
                .for_each(&mut note);
        }
        youngest.map(|age| {
            if age < 60_000 {
                Duration::from_secs(1)
            } else {
                Duration::from_secs(30)
            }
        })
    }

    /// Redraw while "time in state" labels are visible: every second while any is under a
    /// minute old, otherwise every 30 s. Also keeps the reply preview fresh.
    pub fn tick_agent_clock(&mut self) {
        self.refresh_reply_preview(false);
        if self.agent_clock_tick.elapsed() < Duration::from_secs(1) {
            return;
        }
        let Some(period) = self.agent_clock_period() else {
            return;
        };
        if self.agent_clock_tick.elapsed() >= period {
            self.agent_clock_tick = Instant::now();
            self.request_redraw();
        }
    }

    pub fn execute_sidebar_target(&mut self, target: SidebarTarget) {
        self.mouse_drag = None;
        self.copy_mode = None;
        // Another server, or the shown one while it shows nothing, is asked first.
        let (shown, showing_nothing) = (self.servers.shown, self.shown_notice.is_some());
        let elsewhere = |server: ServerId| server != shown || showing_nothing;
        let here = match &target {
            SidebarTarget::Host { .. } | SidebarTarget::NewSession { .. } => false,
            SidebarTarget::Session { server, .. } | SidebarTarget::Tab { server, .. } => {
                !elsewhere(*server)
            }
        };
        if here {
            self.cancel_pending_switch();
        }
        match target {
            SidebarTarget::Host { server } => self.reconnect_now(server),
            SidebarTarget::NewSession { server, name } => {
                self.show_session_on(server, name, true, None, None);
            }
            SidebarTarget::Session { server, name } if elsewhere(server) => {
                self.show_session_on(server, name, false, None, None);
            }
            SidebarTarget::Tab {
                server,
                session_name,
                tab_id,
                ..
            } if elsewhere(server) => {
                // Its active pane, focused first, brings the tab with it.
                let pane = self
                    .servers
                    .get(server)
                    .and_then(|s| {
                        s.overview
                            .iter()
                            .flat_map(|o| &o.tabs)
                            .find(|t| t.id == tab_id)
                    })
                    .map(|t| t.active_pane);
                self.show_session_on(server, session_name, false, None, pane);
            }
            SidebarTarget::Session { name, .. } => {
                if name != self.session_name {
                    self.switch_shown_server(name, false, None);
                }
            }
            SidebarTarget::Tab {
                session_name,
                tab_id,
                ..
            } => {
                if session_name != self.session_name {
                    // Select first so the session arrives already showing the tab: the pane it
                    // showed before must not flash by, or count as the last one focused.
                    self.send(&ClientMsg::SelectTabById {
                        session: Some(session_name.clone()),
                        tab: tab_id,
                    });
                    self.switch_shown_server(session_name, false, None);
                } else {
                    self.send(&ClientMsg::SelectTabById {
                        session: None,
                        tab: tab_id,
                    });
                }
            }
        }
        self.request_redraw();
    }

    /// The pixel space this window asks the server to lay its session out in (ADR-0013).
    pub fn viewport(&self) -> WireViewport {
        let (pw, ph) = self.physical_size();
        let m = self.text.metrics();
        let bar_h = tab_bar_height(m.height) + self.decorations().titlebar_h;
        let sidebar_w = self.sidebar.width_px(m.width, pw as f32);
        local_viewport(
            pw as f32 - sidebar_w,
            ph as f32 - bar_h,
            (m.width, m.height),
            self.padding_px(),
        )
    }

    pub fn send_resize(&mut self) {
        if self.focused_pane.is_none() {
            return;
        }
        let viewport = self.viewport();
        self.send(&ClientMsg::ResizeViewport { viewport });
    }

    pub fn request_redraw(&mut self) {
        self.needs_redraw = true;
    }

    /// Tell the server the refresh rate of the fastest output the window is on (0 = unknown),
    /// so it paces unprompted frames to what the display can show (interactive input stays 0 ms).
    pub fn set_display_refresh(&mut self, millihertz: u32) {
        // Keep the last known display rate while transiently off-output (e.g. moving between
        // monitors or hidden) instead of resetting the server back to its 250 fps fallback.
        if millihertz == 0 {
            return;
        }
        if millihertz != self.reported_refresh_mhz {
            self.reported_refresh_mhz = millihertz;
            for id in self.servers.up() {
                self.send_to(id, &ClientMsg::DisplayRefresh { millihertz });
            }
        }
    }

    pub fn draw_if_needed(&mut self) {
        if !self.configured {
            return;
        }
        if !self.needs_redraw && self.shader_frame_pending {
            self.draw_shader_frame();
        }
        if !self.needs_redraw {
            return;
        }
        // A full frame is also the next frame of any animation.
        self.shader_frame_pending = false;
        self.shader_frame_due = None;
        self.sync_custom_shader();
        self.needs_redraw = false;
        self.sync_theme_preview();

        let t0 = if self.debug_render {
            Some(Instant::now())
        } else {
            None
        };

        let pad = self.padding_px();
        let active_progress = self
            .focused_pane
            .and_then(|pid| self.pane_progress.get(&pid).copied());
        let hovered_link = self.hovered_link.as_ref();
        let now_inst = Instant::now();
        let active_toast = self
            .toast
            .as_ref()
            .filter(|t| t.expires_at > now_inst)
            .map(|t| (t.title.as_str(), t.body.as_str()));
        let active_yank_highlight = self
            .yank_highlight
            .filter(|(_, exp)| *exp > now_inst)
            .map(|(yh, _)| yh);
        // Nothing here runs without a `[shader]`.
        let shader_scene = self
            .custom_shader
            .is_some()
            .then(|| self.shader_scene())
            .flatten();
        let shader_target = match (self.custom_shader.as_mut(), shader_scene) {
            (Some(shader), Some(scene)) => {
                shader.frame(now_inst, &scene);
                Some(scene.target)
            }
            (Some(shader), None) => {
                shader.idle();
                None
            }
            (None, _) => None,
        };
        let font_info = if self.show_overlay {
            format!(
                "{:.1}pt {}",
                self.effective_font_size_pt(),
                self.text.family_name()
            )
        } else {
            String::new()
        };
        let leader_label = if self.show_overlay {
            self.keys.leader_label()
        } else {
            String::new()
        };
        let now_ms = if self.has_non_idle_agent() {
            unix_now_ms()
        } else {
            0
        };
        // Borrowed field by field: the renderer takes others of `self` while `chrome` lives.
        let (server, session) = (self.servers.shown, self.servers.shown_session());
        let theme = self.themes.shown(&self.config.theme, server, session);
        let committed = self.themes.committed(&self.config.theme, server, session);
        let theme_remap = (committed != theme).then(|| ThemeRemap::new(committed, theme));
        let chrome = SceneChrome {
            padding: pad,
            window_focused: self.focused,
            show_overlay: self.show_overlay,
            leader_active: self.keys.is_leader_active(),
            kitty_flags: self.focused_kitty_flags(),
            session_name: &self.session_name,
            theme_name: &theme.name,
            font_info: &font_info,
            leader_label: &leader_label,
            chrome_colors: &self.chrome_colors,
            theme_remap,
            selection: None,
            copy_mode: self.copy_mode.as_ref(),
            copy_mode_notes: self
                .copy_mode
                .as_ref()
                .and_then(|cm| self.reply_notes.get(&cm.pane))
                .map_or(0, Vec::len),
            yank_highlight: active_yank_highlight,
            sidebar: &self.sidebar,
            modal: self.modal.as_ref(),
            inbox: self.inbox.as_ref(),
            inbox_badge_count: self.inbox_badge_count,
            config: &self.config,
            pane_scrollbars: &self.pane_scrollbars,
            pane_placements: &self.pane_placements,
            command_times: &self.pane_command_times,
            show_time_marks: self.show_time_marks,
            local_now_ms: if self.show_time_marks {
                unix_now_ms()
            } else {
                0
            },
            rename_prompt: self.rename_tab.as_ref().map(|(_, s)| s.as_str()),
            pane_pick: self.pane_pick.as_ref(),
            attention_tabs: &self.attention_tabs,
            progress: active_progress,
            hovered_link,
            toast: active_toast,
            shown_notice: self.shown_notice.as_deref(),
            now_ms,
            titlebar: Some(TitlebarScene {
                decorations: self.decorations(),
                title: &self.window_title,
                focused: self.focused,
                maximized: self.window_info.maximized,
                hovered: self.titlebar_hover,
                pressed: self
                    .titlebar_pressed
                    .filter(|p| self.titlebar_hover == Some(*p)),
            }),
            custom_shader: shader_target
                .zip(self.custom_shader.as_ref())
                .map(|(target, shader)| (target, shader.globals())),
        };
        let mut presented = true;
        if let Some(renderer) = self.renderer.as_mut() {
            if self.images.has_ops() {
                renderer.apply_image_ops(self.images.take_ops(), self.debug_render);
            }
            let SceneHitboxes {
                tabs,
                sidebar,
                modal_rows,
                modal_bounds,
                inbox_rows,
                inbox_bounds,
                inbox_detail,
                presented: did_present,
            } = renderer.render_scene(
                self.layout.as_ref(),
                &self.frames,
                &self.fallback_frame,
                &mut self.text,
                &chrome,
            );
            self.tab_hitboxes = tabs;
            self.sidebar_hitboxes = sidebar;
            self.modal_rows = modal_rows;
            self.modal_bounds = modal_bounds;
            self.inbox_rows = inbox_rows;
            if let Some(inbox) = self.inbox.as_mut() {
                inbox.detail_room = inbox_detail;
            }
            self.inbox_bounds = inbox_bounds;
            presented = did_present;
            // The shader did not run, so there is no animation to draw frames for.
            if !renderer.can_replay()
                && let Some(shader) = self.custom_shader.as_mut()
            {
                shader.idle();
            }
        }

        if !presented {
            self.needs_redraw = true;
            return;
        }

        if let Some(seq) = self.pending_frame_ack.take() {
            self.last_frame_seq = seq;
            self.send(&ClientMsg::FrameAck { seq });
            let shown = self.servers.shown;
            self.flush_now(shown);
        }

        if let Some(start) = t0 {
            let stats = self.text.take_stats();
            let t = self
                .renderer
                .as_ref()
                .map(|r| r.last_timings())
                .unwrap_or_default();
            let ms = start.elapsed().as_secs_f64() * 1000.0;
            let ts = self.start_time.elapsed().as_millis();
            eprintln!(
                "[iskra:render] +{ts}ms seq={} frame={ms:.2}ms (scene={:.2} acq={:.2} sub={:.2} pres={:.2} inst={}) ipc={:.2}ms({}) row_cache={}/{} ascii_fast={} hb_runs={} kitty=0b{:05b}",
                self.last_frame_seq,
                t.scene_ms,
                t.acquire_ms,
                t.submit_ms,
                t.present_ms,
                t.instances,
                self.last_ipc_ms,
                self.last_ipc_msgs,
                stats.row_hits,
                stats.row_hits + stats.row_misses,
                stats.ascii_fast_runs,
                stats.harfbuzz_runs,
                self.focused_kitty_flags(),
            );
            self.last_ipc_ms = 0.0;
            self.last_ipc_msgs = 0;
        }
    }

    /// Top-left of the pane's grid, and its size in cells.
    pub fn pane_origin_and_size(&self, pane: PaneId) -> Option<(f32, f32, u16, u16)> {
        let geom = self.pane_geom()?;
        let p = self
            .layout
            .as_ref()?
            .panes
            .iter()
            .find(|p| p.pane == pane)?;
        let (x, y) = geom.grid_origin(p);
        Some((x, y, p.cols, p.rows))
    }

    /// The pane under `(px, py)` and the grid cell nearest to it: a point in the pane's padding
    /// counts as the closest edge cell. When a floating popup is open, clicks outside the popup do
    /// not fall through to dimmed tiled panes underneath.
    pub fn pane_hit_at_physical(&self, px: f32, py: f32) -> Option<(PaneId, f32, f32, u16, u16)> {
        let geom = self.pane_geom()?;
        let layout = self.layout.as_ref()?;
        let m = self.text.metrics();
        let p = if let Some(pop) = layout.panes.iter().find(|p| p.floating) {
            if geom.area(pop).contains(px, py) {
                pop
            } else {
                return None;
            }
        } else {
            layout
                .panes
                .iter()
                .rev()
                .find(|p| geom.area(p).contains(px, py))?
        };
        let (x0, y0) = geom.grid_origin(p);
        let lx = (px - x0).clamp(0.0, (p.cols as f32 * m.width - 1.0).max(0.0));
        let ly = (py - y0).clamp(0.0, (p.rows as f32 * m.height - 1.0).max(0.0));
        let col = ((lx / m.width).floor() as u16).min(p.cols.saturating_sub(1));
        let row = ((ly / m.height).floor() as u16).min(p.rows.saturating_sub(1));
        Some((p.pane, lx, ly, row, col))
    }

    /// Map pane-local physical pixels `(lx, ly)` (in this window's cell metrics) into the server's
    /// `layout.viewport.cell_px()` space so fractional advances and secondary-window scaling
    /// (ADR-0013) never drift mouse cell coordinates in `libghostty-vt`'s mouse encoder.
    fn mouse_px_in_layout_space(&self, pane: PaneId, lx: f32, ly: f32) -> (f32, f32) {
        let Some(layout) = self.layout.as_ref() else {
            return (lx, ly);
        };
        let Some(p) = layout.panes.iter().find(|p| p.pane == pane) else {
            return (lx, ly);
        };
        let m = self.text.metrics();
        let (scw, sch) = layout.viewport.cell_px();
        let sx = ((lx / m.width.max(1.0)) * scw as f32)
            .clamp(0.0, (p.cols as f32 * scw as f32 - 1.0).max(0.0));
        let sy = ((ly / m.height.max(1.0)) * sch as f32)
            .clamp(0.0, (p.rows as f32 * sch as f32 - 1.0).max(0.0));
        (sx, sy)
    }

    pub fn cell_in_pane_clamped(
        &self,
        pane: PaneId,
        px: f32,
        py: f32,
    ) -> Option<(f32, f32, u16, u16)> {
        let (x0, y0, cols, rows) = self.pane_origin_and_size(pane)?;
        let m = self.text.metrics();
        let max_w = cols as f32 * m.width;
        let max_h = rows as f32 * m.height;
        let lx = (px - x0).clamp(0.0, (max_w - 1.0).max(0.0));
        let ly = (py - y0).clamp(0.0, (max_h - 1.0).max(0.0));
        let col = ((lx / m.width).floor() as u16).min(cols.saturating_sub(1));
        let row = ((ly / m.height).floor() as u16).min(rows.saturating_sub(1));
        Some((lx, ly, row, col))
    }

    pub fn pane_at_physical(&self, px: f32, py: f32) -> Option<PaneId> {
        self.pane_hit_at_physical(px, py).map(|(pid, ..)| pid)
    }

    fn tiled_pane_areas(&self) -> Option<(Vec<(PaneId, Area)>, Area)> {
        let geom = self.pane_geom()?;
        let layout = self.layout.as_ref()?;
        let panes: Vec<(PaneId, Area)> = layout
            .panes
            .iter()
            .filter(|p| !p.floating)
            .map(|p| (p.pane, geom.area(p)))
            .collect();
        let tab_area = pane_pick::tab_bounds(&panes)?;
        Some((panes, tab_area))
    }

    pub fn has_floating_popup(&self) -> bool {
        self.layout
            .as_ref()
            .is_some_and(|l| l.panes.iter().any(|p| p.floating))
    }

    pub fn show_copied_toast(&mut self, text: &str) {
        let chars = text.chars().count();
        let lines = text.lines().count().max(1);
        let preview: String = text
            .lines()
            .next()
            .unwrap_or("")
            .trim()
            .chars()
            .take(42)
            .collect();
        let body = if lines > 1 {
            format!("{chars} chars · {lines} lines")
        } else if !preview.is_empty() {
            preview
        } else {
            format!("{chars} chars")
        };
        self.show_toast("Copied", body, Duration::from_millis(1600));
    }

    pub fn set_clipboard_text(&mut self, text: String) {
        if text.is_empty() {
            return;
        }
        self.effects.push(PlatformEffect::SetClipboard(text));
    }

    pub fn flash_yank_highlight(&mut self, pane: PaneId, start_row: u64, end_row: u64) {
        let (start_row, end_row) = if start_row <= end_row {
            (start_row, end_row)
        } else {
            (end_row, start_row)
        };
        self.yank_highlight = Some((
            YankHighlight {
                pane,
                start_row,
                end_row,
            },
            Instant::now() + YANK_HIGHLIGHT_DURATION,
        ));
        self.request_redraw();
    }

    pub fn copy_selection_to_clipboard(&mut self) {
        if let Some((pane, cmd)) = self.copy_mode.as_ref().and_then(|cm| {
            let frame = self.frames.get(&cm.pane)?;
            let sb = self.pane_scrollbar(cm.pane, frame);
            Some((cm.pane, cm.yank_or_redraw(frame, sb)))
        }) {
            self.execute_copy_command(pane, cmd);
        }
    }

    /// Mark `tab`, where something happened, unless it is the one on screen.
    fn mark_background_tab(&mut self, tab: Option<TabId>) {
        if let Some(tab) = tab
            && self
                .layout
                .as_ref()
                .is_some_and(|l| tab != l.active_tab && l.tabs.iter().any(|t| t.id == tab))
        {
            self.attention_tabs.insert(tab);
            self.request_redraw();
        }
    }

    /// A shell command finished in `pane` of `from`. One that ran at least `[notifications]
    /// command_finished_after` is reported unless the user is looking at it: with a toast, a mark
    /// on its tab when that is another tab of the shown session, and a desktop notification while
    /// the window is unfocused. Without `notify` another window does the telling, and this one only
    /// marks the tab.
    #[expect(clippy::too_many_arguments, reason = "the fields of one message")]
    fn on_command_finished(
        &mut self,
        from: ServerId,
        pane: PaneId,
        tab: Option<TabId>,
        exit_code: Option<i32>,
        ran: Duration,
        command: Option<&str>,
        notify: bool,
    ) {
        let Some(min) = self.config.notifications.command_finished_after else {
            return;
        };
        let shown = self.servers.shown;
        let on_screen = from == shown
            && self
                .layout
                .as_ref()
                .is_some_and(|l| l.panes.iter().any(|p| p.pane == pane));
        if ran < min || (self.focused && on_screen) {
            return;
        }
        if from == shown {
            self.mark_background_tab(tab);
        }
        if !notify {
            return;
        }
        let title = match exit_code {
            Some(code) if code != 0 => format!("Command failed (exit {code})"),
            _ => "Command finished".to_string(),
        };
        let took = format!("after {}", duration_label(ran));
        let host_prefix = (from != shown)
            .then(|| self.servers.get(from).map(|s| s.label().to_string()))
            .flatten();
        let tab_part = tab
            .and_then(|t| self.tab_label(from, t))
            .map(|label| format!("tab {label}"));
        let command = command.map(|text| {
            let mut chars = iskra_proto::visible(text);
            let mut shown: String = chars.by_ref().take(MAX_COMMAND_CHARS).collect();
            if chars.next().is_some() {
                shown.push('…');
            }
            shown
        });
        let parts = [command, host_prefix, tab_part, Some(took)];
        let body = parts.into_iter().flatten().collect::<Vec<_>>().join(" · ");
        if !self.focused {
            self.effects.push(PlatformEffect::Notify(Notification {
                summary: title.clone(),
                body: body.clone(),
                actions: Vec::new(),
                urgency: Urgency::Normal,
                tag: None,
            }));
        }
        self.show_toast(title, body, Duration::from_secs(4));
    }

    /// Handle one message `from` a server. One about the session on screen is dropped unless it
    /// came from the shown server ([`hosts::delivery`], ADR-0029 point 12).
    pub fn handle_server_msg(&mut self, from: ServerId, msg: ServerMsg) {
        let shown = self.servers.shown;
        if from != shown && hosts::delivery(&msg) == hosts::Delivery::Shown {
            return;
        }
        match msg {
            ServerMsg::Welcome { .. } => {
                if let Some(s) = self.servers.get_mut(from) {
                    s.welcomed = true;
                }
                self.answer_host_requests(from, WireHostOp::Connect, None);
            }
            ServerMsg::HostRequest { id, host, op } => self.host_requested(from, id, &host, op),
            ServerMsg::OpenAsk { id, ask } => self.open_asked(from, id, ask),
            ServerMsg::Inventory(_)
            | ServerMsg::Ok
            | ServerMsg::ExtractedText { .. }
            | ServerMsg::Sessions(_)
            | ServerMsg::PaneCreated { .. }
            | ServerMsg::WaitResult { .. }
            | ServerMsg::EditorCandidates { .. }
            | ServerMsg::WatchEnded { .. }
            | ServerMsg::UiPromptResponse { .. }
            | ServerMsg::HumanQuestionAnswered { .. }
            | ServerMsg::MailReply { .. }
            | ServerMsg::PaneRpcRequest { .. }
            | ServerMsg::PaneRpcCancel { .. }
            | ServerMsg::PaneRpcEnded { .. } => {}
            ServerMsg::UiPromptRequest { id, prompt } => {
                let prompt = UiModal::from_wire(id, prompt, &self.search_from());
                // A search of the history is what the user just pressed a key for: what is typed
                // next is for it.
                let asked_for = matches!(prompt.kind, ModalKind::History(_));
                if self.typing_until().is_some() && !asked_for {
                    self.held_prompts.push_back(prompt);
                } else {
                    self.open_prompt(prompt);
                }
                if asked_for {
                    // What a search before this one asked for is not for this one.
                    self.pending_requests.retain(|_, r| {
                        !matches!(
                            r,
                            PendingRequest::SearchHistory(..)
                                | PendingRequest::DeleteFromHistory(..)
                                | PendingRequest::HistorySplit { .. }
                        )
                    });
                    self.ask_history();
                }
            }
            ServerMsg::UiPromptCancel { id } => {
                self.held_prompts.retain(|p| p.remote_id() != Some(id));
                if self.modal.as_ref().and_then(UiModal::remote_id) == Some(id) {
                    self.modal = None;
                    self.request_redraw();
                }
            }
            ServerMsg::FocusMoved {
                moved, forwarded, ..
            } => {
                if self.pending_focus_moves.pop_front().unwrap_or(false) && !moved && !forwarded {
                    self.focus_sidebar_past_edge();
                }
            }
            ServerMsg::PaneNotes { pane, notes } => {
                if notes.is_empty() {
                    self.reply_notes.remove(&pane);
                } else {
                    self.reply_notes.insert(pane, notes);
                }
                self.request_redraw();
            }
            ServerMsg::FocusEdge { dir } => {
                if dir == Direction::Left {
                    self.focus_sidebar_past_edge();
                }
            }
            ServerMsg::OverviewUpdate(mut overview) => {
                let there = overview
                    .iter()
                    .flat_map(|s| s.tabs.iter().flat_map(|t| &t.panes).chain(&s.floating))
                    .map(|p| p.id)
                    .collect();
                self.focus_history.keep_only(from, &there);
                // Hidden (test-harness) sessions stay out of the sidebar and session switcher,
                // unless this window is attached to one to watch it.
                let current = (from == shown).then(|| self.session_name.clone());
                overview.retain(|s| !s.hidden || current.as_deref() == Some(s.name.as_str()));
                for s in &overview {
                    self.focus_history.rename_session(from, s.id, &s.name);
                }
                // An agent receives output only from its own machine (ADR-0029, point 14).
                if from == shown {
                    self.resolve_agent_send(&overview);
                }
                if let Some(srv) = self.servers.get_mut(from) {
                    srv.overview = overview;
                }
                self.sync_sidebar_overview();
                self.refresh_reply_preview(true);
                self.request_redraw();
            }
            ServerMsg::Event(ev) => self.handle_server_event(from, *ev),
            ServerMsg::AttentionQueue(items) => self.on_attention_queue(from, items),
            ServerMsg::AgentNotices { here } => {
                if let Some(srv) = self.servers.get_mut(from) {
                    srv.agent_notices = here;
                }
            }
            ServerMsg::CapturedText { pane, text } => {
                let mut updated = false;
                if let Some(ref mut inbox) = self.inbox
                    && inbox
                        .selected_entry()
                        .and_then(InboxEntry::waiting_pane)
                        .is_some_and(|(s, p, _)| s == from && p == pane)
                {
                    inbox.set_preview(from, pane, &text);
                    updated = true;
                }
                if self.sidebar.selected_waiting_pane(&self.session_name) == Some((from, pane)) {
                    self.sidebar.preview = Some(((from, pane), preview_lines(&text)));
                    updated = true;
                }
                if updated {
                    self.request_redraw();
                }
            }
            ServerMsg::SendRefused { reason, .. } => self.show_send_refused(&reason),
            ServerMsg::Attached {
                session,
                session_name,
                session_cwd,
                pane,
                ..
            } => {
                // Moving between servers (and recovering from `shown_notice`) commits on the
                // matching `WireRequest::SwitchSession` reply right before this message. Any
                // `Attached` from another server is stale: tell it to `Leave` unless another
                // switch to that same server is already in flight behind it.
                if from != shown {
                    if !self
                        .pending_switch
                        .as_ref()
                        .is_some_and(|p| p.server == from)
                    {
                        self.send_to(from, &ClientMsg::Leave);
                    }
                    return;
                }
                if self.shown_notice.is_some() {
                    return;
                }
                if let Some(s) = self.servers.get_mut(from) {
                    s.showed(session, &session_name);
                }
                self.session_name = session_name.clone();
                self.session_cwd = session_cwd.clone();
                self.refresh_theme();
                self.focused_pane = Some(pane);
                // The shell that asked for it is not on screen any more.
                if let Some(search) = self.modal.as_mut().and_then(UiModal::history_search)
                    && search.asker.session != session_name
                {
                    self.close_history_search();
                }
                self.pending_focus_moves.clear();
                // Text asked for in the old session is no longer wanted; pastes, Inbox and Lua actions
                // still finish.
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
                            | PendingRequest::SearchHistory(..)
                            | PendingRequest::DeleteFromHistory(..)
                            | PendingRequest::Open(..)
                    )
                });
                self.pending_hyperlink = None;
                self.mouse_drag = None;
                self.mouse_captured_pane = None;
                self.pointer_buttons_down = 0;
                self.rename_tab = None;
                if matches!(
                    self.modal.as_ref().map(|m| &m.origin),
                    Some(ModalOrigin::RenameTab(_))
                ) {
                    self.modal = None;
                }
                self.yank_highlight = None;
                self.pane_progress.clear();
                self.last_title.clear();
                self.images.clear();
                self.pane_placements.clear();
                self.pane_command_times.clear();
                self.set_window_title(initial_window_title(&self.session_name, self.shown_host()));
                self.sync_sidebar_overview();
                self.sync_overview_subscription();
                if self.configured {
                    self.send_resize();
                }
                if let Some(lua) = self.lua.as_ref() {
                    lua.set_window_session(Some((session.0, session_name.clone())));
                }
                self.dispatch_lua_local_event(&LocalEvent::SessionAttached {
                    session: Some(session.0),
                    session_name,
                    cwd: session_cwd,
                });
                self.refresh_inbox();
            }
            ServerMsg::LayoutUpdate(layout) => {
                self.session_name = layout.session_name.clone();
                self.session_cwd = layout.session_cwd.clone();
                if let Some(s) = self.servers.get_mut(from)
                    && s.last_session_id != Some(layout.session)
                {
                    s.showed(layout.session, &layout.session_name);
                    self.refresh_theme();
                }
                if let Some(lua) = self.lua.as_ref() {
                    lua.set_window_session(Some((layout.session.0, layout.session_name.clone())));
                }
                self.focus_history.record(
                    from,
                    layout.focused_pane,
                    layout.session,
                    &layout.session_name,
                );
                self.focused_pane = Some(layout.focused_pane);
                self.attention_tabs.remove(&layout.active_tab);
                let live_tabs: HashSet<TabId> = layout.tabs.iter().map(|t| t.id).collect();
                self.attention_tabs.retain(|tid| live_tabs.contains(tid));
                if let Some((tab, _)) = self.rename_tab.as_ref()
                    && (*tab != layout.active_tab || !live_tabs.contains(tab))
                {
                    self.rename_tab = None;
                }
                let visible_ids: HashSet<u64> = layout.panes.iter().map(|p| p.pane.0).collect();
                let stale_modal = match self.modal.as_ref().map(|m| &m.origin) {
                    Some(ModalOrigin::RenameTab(tab)) => !live_tabs.contains(tab),
                    Some(ModalOrigin::ConfirmClose { server, target }) if *server == from => {
                        match target {
                            // The sidebar closes tabs of the other sessions too.
                            CloseTarget::Tab(tab) => {
                                !live_tabs.contains(tab)
                                    && !self.servers.get(from).is_some_and(|s| {
                                        s.overview
                                            .iter()
                                            .filter(|s| s.id != layout.session)
                                            .any(|s| s.tabs.iter().any(|t| t.id == *tab))
                                    })
                            }
                            CloseTarget::Pane(pane) => !visible_ids.contains(&pane.0),
                        }
                    }
                    _ => false,
                };
                if stale_modal {
                    self.modal = None;
                }
                self.frames.retain(|pid, _| visible_ids.contains(&pid.0));
                self.pane_scrollbars
                    .retain(|pid, _| visible_ids.contains(&pid.0));
                self.pane_mouse_tracking
                    .retain(|pid, _| visible_ids.contains(&pid.0));
                self.pane_kitty_flags
                    .retain(|pid, _| visible_ids.contains(&pid.0));
                self.pane_placements
                    .retain(|pid, _| visible_ids.contains(&pid.0));
                self.pane_command_times
                    .retain(|pid, _| visible_ids.contains(&pid.0));
                self.pane_progress
                    .retain(|pid, _| visible_ids.contains(&pid.0));
                if let Some(drag) = self.mouse_drag
                    && !visible_ids.contains(&drag.pane.0)
                {
                    self.mouse_drag = None;
                }
                if let Some(captured) = self.mouse_captured_pane
                    && !visible_ids.contains(&captured.0)
                {
                    self.mouse_captured_pane = None;
                    self.pointer_buttons_down = 0;
                }
                if let Some((yh, _)) = self.yank_highlight
                    && !visible_ids.contains(&yh.pane.0)
                {
                    self.yank_highlight = None;
                }
                if self
                    .copy_mode_focus_pending
                    .is_some_and(|p| p == layout.focused_pane || !visible_ids.contains(&p.0))
                {
                    self.copy_mode_focus_pending = None;
                }
                if let Some(ref cm) = self.copy_mode
                    && (!visible_ids.contains(&cm.pane.0)
                        || (cm.pane != layout.focused_pane
                            && self.mouse_drag.is_none_or(|d| d.pane != cm.pane)
                            && self.copy_mode_focus_pending != Some(cm.pane)))
                {
                    let stale = cm.pane;
                    self.copy_mode = None;
                    self.pending_requests.retain(
                        |_, r| !matches!(r, PendingRequest::Extract { pane, .. } if *pane == stale),
                    );
                }
                // Drop any extract requests targeting panes that are no longer visible (e.g. tab switch).
                self.pending_requests.retain(|_, r| {
                    !matches!(r, PendingRequest::Extract { pane, .. } if !visible_ids.contains(&pane.0))
                });
                self.hovered_link = None;
                self.last_link_query = None;
                let has_popup = layout.panes.iter().any(|p| p.floating);
                if has_popup && (self.sidebar.dock_focused() || !self.has_floating_popup()) {
                    self.sidebar.focus_pane();
                    self.sync_overview_subscription();
                }
                let had_pane_pick = self.pane_pick.is_some();
                self.pane_pick = self
                    .pane_pick
                    .as_ref()
                    .and_then(|pick| pick.refreshed(&layout));
                self.text.prune_panes(&visible_ids);
                let focused = layout.panes.iter().find(|p| p.pane == layout.focused_pane);
                self.show_pane_title(focused.map_or("", |p| &p.title));
                self.layout = Some(layout);
                if had_pane_pick && self.pane_pick.is_none() {
                    self.update_pointer_cursor();
                }
                // Panes came or went: a window-wide flash session labels the ones shown now.
                if let Some(host) = self
                    .copy_mode
                    .as_ref()
                    .filter(|cm| cm.flash_spans_window())
                    .map(|cm| cm.pane)
                {
                    self.refresh_copy_mode(host);
                }
                self.update_pointer_cursor();
                self.request_redraw();
            }
            ServerMsg::ClipboardSet { text, .. } => {
                self.set_clipboard_text(text);
            }
            ServerMsg::DesktopNotification {
                tab, title, body, ..
            } => {
                self.mark_background_tab(tab);
                if !self.focused {
                    self.effects.push(PlatformEffect::Notify(Notification {
                        summary: if title.is_empty() {
                            "iskra".to_string()
                        } else {
                            title.clone()
                        },
                        body: body.clone(),
                        actions: Vec::new(),
                        urgency: Urgency::Normal,
                        tag: None,
                    }));
                }
                self.show_toast(title, body, Duration::from_secs(4));
            }
            ServerMsg::ProgressReport {
                pane,
                state,
                progress,
            } => {
                if state == WireProgressState::Remove {
                    self.pane_progress.remove(&pane);
                } else {
                    self.pane_progress.insert(pane, (state, progress));
                }
                if self.focused_pane == Some(pane) {
                    self.request_redraw();
                }
            }
            ServerMsg::Bell { tab, .. } => self.mark_background_tab(tab),
            ServerMsg::CommandFinished {
                pane,
                tab,
                exit_code,
                duration_ms,
                command,
                notify,
            } => self.on_command_finished(
                from,
                pane,
                tab,
                exit_code,
                Duration::from_millis(duration_ms),
                command.as_deref(),
                notify,
            ),
            ServerMsg::HyperlinkUri {
                pane,
                row,
                col,
                uri,
                open,
            } => {
                if open {
                    if self
                        .pending_hyperlink
                        .as_ref()
                        .is_some_and(|p| p.pane == pane && p.row == row && p.col == col)
                    {
                        match self.pending_hyperlink.take().map(|p| p.purpose) {
                            Some(HyperlinkFor::Hint {
                                action: HintAction::Open,
                                fallback,
                                origin,
                            }) => match uri {
                                Some(uri) => {
                                    self.copy_mode = None;
                                    self.open_clicked_link(pane, uri);
                                    self.request_redraw();
                                }
                                None => {
                                    self.apply_hint_text(pane, origin, HintAction::Open, fallback);
                                }
                            },
                            Some(HyperlinkFor::Hint {
                                action,
                                fallback,
                                origin,
                            }) => {
                                let text = uri.unwrap_or(fallback);
                                self.apply_hint_text(pane, origin, action, text);
                            }
                            Some(HyperlinkFor::Open) => {
                                if let Some(uri) = uri.filter(|uri| linked_path(uri).is_some()) {
                                    self.open_clicked_link(pane, uri);
                                }
                            }
                            None => {}
                        }
                    } else if let Some(uri) = uri {
                        self.open_clicked_link(pane, uri);
                    }
                } else if (self.link_modifier_held() || self.path_modifier_held())
                    && self.last_link_query == Some((pane, row, col))
                {
                    // A link that names a file opens with either modifier, any other only with
                    // the links' own.
                    let mouse = &self.config.mouse;
                    let link = uri.and_then(|u| {
                        let modifier = if self.link_modifier_held() {
                            mouse.link_modifier
                        } else {
                            linked_path(&u).and(mouse.path_modifier)?
                        };
                        Some((u, modifier))
                    });
                    if let Some((u, modifier)) = link {
                        let (_, start_col, end_col) = self
                            .frames
                            .get(&pane)
                            .and_then(|f| flash::osc8_span_at(f, row, col))
                            .unwrap_or((col, col, col));
                        self.hovered_link = Some(HoveredLink {
                            pane,
                            row,
                            start_col,
                            end_col,
                            label: links::describe(&u),
                            modifier,
                        });
                    } else {
                        self.hovered_link = None;
                    }
                    self.update_pointer_cursor();
                    self.request_redraw();
                }
            }
            ServerMsg::SearchResults {
                pane,
                query,
                matches,
                truncated,
            } => {
                let cmd = if let Some(ref mut cm) = self.copy_mode
                    && cm.pane == pane
                    && let Some(frame) = self.frames.get(&pane)
                {
                    let sb = self
                        .pane_scrollbars
                        .get(&pane)
                        .copied()
                        .unwrap_or(WireScrollbar {
                            total: u64::from(frame.rows),
                            offset: 0,
                            len: u64::from(frame.rows),
                        });
                    cm.apply_search_results(query, matches, truncated, frame, sb)
                } else {
                    CopyCommand::None
                };
                self.execute_copy_command(pane, cmd);
            }
            ServerMsg::Reply { id, reply } => self.handle_reply(from, id, reply),
            ServerMsg::CommandOutputRange {
                pane, text, turn, ..
            } if self
                .agent_send
                .as_ref()
                .is_some_and(|p| p.source == pane && p.text.is_none()) =>
            {
                self.on_agent_send_output(pane, text, turn);
            }
            ServerMsg::CommandOutputRange {
                pane, range, text, ..
            } => {
                if let Some(txt) = text {
                    if !txt.is_empty()
                        && let Some((sr, er)) = range
                    {
                        self.flash_yank_highlight(pane, sr, er);
                    }
                    let exit_cm = self.copy_mode.as_ref().is_some_and(|cm| cm.pane == pane);
                    self.finish_yank(txt, exit_cm);
                } else if let Some((sr, er)) = range {
                    if let Some(frame) = self.frames.get(&pane).cloned() {
                        let sb =
                            self.pane_scrollbars
                                .get(&pane)
                                .copied()
                                .unwrap_or(WireScrollbar {
                                    total: u64::from(frame.rows),
                                    offset: 0,
                                    len: u64::from(frame.rows),
                                });
                        let need_new = self.copy_mode.as_ref().is_none_or(|cm| cm.pane != pane);
                        if need_new {
                            self.show_overlay = false;
                            self.rename_tab = None;
                            self.pane_pick = None;
                            self.sidebar.focus_pane();
                            self.sync_overview_subscription();
                            self.mouse_drag = None;
                            self.copy_mode = Some(CopyMode::enter(pane, &frame, sb));
                        }
                        let cmd = self
                            .copy_mode
                            .as_mut()
                            .map(|cm| cm.select_line_range(sr, er, &frame, sb))
                            .unwrap_or(CopyCommand::None);
                        self.execute_copy_command(pane, cmd);
                    }
                } else {
                    self.show_toast(
                        "Command output",
                        "No command output or agent reply found",
                        Duration::from_millis(1600),
                    );
                }
            }
            ServerMsg::ImageData(chunk) => {
                let (pane, image_id) = (chunk.pane, chunk.image_id);
                if self.images.push_chunk(chunk) {
                    if self.debug_render {
                        let traffic = self.images.traffic();
                        eprintln!(
                            "[iskra:gui] kitty image pane={} id={image_id} received; total wire_bytes={} pixel_bytes={}",
                            pane.0, traffic.wire_bytes, traffic.pixel_bytes
                        );
                    }
                    self.request_redraw();
                }
            }
            ServerMsg::ImageDrop { pane, image_id } => {
                self.images.drop_image((pane, image_id));
                self.request_redraw();
            }
            ServerMsg::FrameUpdate(mut upd) => {
                let pane_id = upd.pane;
                match upd.placements.take() {
                    Some(p) if p.is_empty() => {
                        self.pane_placements.remove(&pane_id);
                    }
                    Some(p) => {
                        self.pane_placements.insert(pane_id, p);
                    }
                    None => {}
                }
                if let Some(times) = upd.command_times.take() {
                    self.pane_command_times.insert(pane_id, times);
                }
                if upd.seq != 0 {
                    self.pending_frame_ack = Some(upd.seq);
                }
                let sb = upd.scrollbar;
                self.pane_scrollbars.insert(pane_id, sb);
                if upd.rows_moved != 0 {
                    self.rows_moved(pane_id, upd.rows_moved);
                }
                self.pane_mouse_tracking.insert(pane_id, upd.mouse_tracking);
                self.pane_kitty_flags.insert(pane_id, upd.kitty_flags);
                if self.focused_pane == Some(pane_id) {
                    self.show_pane_title(upd.title.as_deref().unwrap_or_default());
                }
                let absent = !self.frames.contains_key(&pane_id);
                if absent && !upd.full {
                    // Partial update (possibly with `row_copies`) for a pane we don't have yet:
                    // skip decoding entirely, ack backpressure, and ask for a resync.
                    if let Some(seq) = self.pending_frame_ack.take() {
                        self.send(&ClientMsg::FrameAck { seq });
                    }
                    if !self.resync_requested {
                        self.resync_requested = true;
                        self.send(&ClientMsg::RequestResync);
                    }
                    return;
                }
                if upd.full {
                    self.resync_requested = false;
                }
                let frame = self.frames.entry(pane_id).or_insert_with(|| {
                    Frame::blank(
                        upd.cols,
                        upd.rows,
                        iskra_vt::Rgb::new(upd.default_fg.r, upd.default_fg.g, upd.default_fg.b),
                        iskra_vt::Rgb::new(upd.default_bg.r, upd.default_bg.g, upd.default_bg.b),
                    )
                });
                apply_wire_update(frame, upd);
                self.refresh_copy_mode(pane_id);
                if self
                    .hovered_link
                    .as_ref()
                    .is_some_and(|l| l.pane == pane_id)
                {
                    self.last_link_query = None;
                    self.refresh_hovered_link();
                }
                self.request_redraw();
            }
            ServerMsg::SessionClosed { .. } => {
                // The home server's last session ends the window. Another host's leaves it
                // showing that host has none, until the user picks another (ADR-0029, point 8).
                if shown == ServerId::HOME {
                    self.exit = true;
                } else {
                    let label = self
                        .servers
                        .get(shown)
                        .map_or_else(String::new, |s| s.label().to_string());
                    if let Some(s) = self.servers.get_mut(shown) {
                        s.forget_last_session();
                    }
                    self.session_name.clear();
                    self.session_cwd = None;
                    if let Some(lua) = self.lua.as_ref() {
                        lua.set_window_session(None);
                    }
                    self.reset_shown_state();
                    self.shown_notice = Some(format!("{label} has no sessions"));
                }
            }
            ServerMsg::ConfigReloaded => {
                self.reload_config(Some(from));
            }
            ServerMsg::Error { message } => {
                // A server that answers `Hello` with an error speaks another protocol version.
                if from != ServerId::HOME && !self.servers.get(from).is_some_and(|s| s.welcomed) {
                    self.server_refused(from, message);
                    return;
                }
                if !self.servers.get(from).is_some_and(|s| s.welcomed) {
                    self.home_refused(&message);
                    return;
                }
                if from != shown {
                    let label = self
                        .servers
                        .get(from)
                        .map_or_else(String::new, |s| s.label().to_string());
                    eprintln!("iskra-server error ({label}): {message}");
                    return;
                }
                // Errors to `ClientMsg::Request`s (including `WireRequest::SwitchSession`) arrive
                // wrapped in their `Reply`, never here.
                self.pending_focus_moves.clear();
                self.agent_send = None;
                self.pending_hyperlink = None;
                eprintln!("iskra-server error: {message}");
            }
        }
    }

    pub fn select_relative_tab(&mut self, delta: isize) {
        let Some(layout) = self.layout.as_ref() else {
            return;
        };
        let count = layout.tabs.len();
        if count <= 1 {
            return;
        }
        let cur_pos = layout.tabs.iter().position(|t| t.active).unwrap_or(0) as isize;
        let next_pos = (cur_pos + delta).rem_euclid(count as isize) as usize;
        let next_tab = layout.tabs[next_pos].id;
        self.send(&ClientMsg::SelectTabById {
            session: None,
            tab: next_tab,
        });
    }

    pub fn handle_rename_key(&mut self, event: &KeyInput, action: WireKeyAction) {
        if action == WireKeyAction::Release {
            self.keys.clear_swallowed_release(event.key);
            return;
        }
        let key = event.named_key();
        match key {
            Key::Escape => {
                self.rename_tab = None;
                self.keys.swallow_release(event.key);
                self.request_redraw();
            }
            Key::Enter | Key::NumpadEnter => {
                if let Some((tab, name)) = self.rename_tab.take() {
                    let trimmed = name.trim().to_string();
                    if !trimmed.is_empty() {
                        self.send(&ClientMsg::RenameTab { tab, name: trimmed });
                    }
                }
                self.keys.swallow_release(event.key);
                self.request_redraw();
            }
            Key::Backspace => {
                if let Some((_, ref mut buf)) = self.rename_tab {
                    buf.pop();
                    self.request_redraw();
                }
            }
            _ => {
                if !self.modifiers.ctrl
                    && !self.modifiers.alt
                    && !self.modifiers.logo
                    && let Some(ref s) = event.utf8
                    && let Some((_, ref mut buf)) = self.rename_tab
                {
                    for ch in s.chars() {
                        if !ch.is_control() && buf.chars().count() < 32 {
                            buf.push(ch);
                        }
                    }
                    self.request_redraw();
                }
            }
        }
    }

    /// The rows of the scrolled view of `pane` have other numbers now
    /// (`WireFrameUpdate::rows_moved`).
    fn rows_moved(&mut self, pane: PaneId, by: i64) {
        if let Some(cm) = self.copy_mode.as_mut().filter(|cm| cm.pane == pane) {
            cm.rows_moved(by);
        }
        if let Some(drag) = self.mouse_drag.as_mut().filter(|d| d.pane == pane) {
            drag.anchor.0 = drag.anchor.0.saturating_add_signed(by);
        }
        if let Some((lines, _)) = self.yank_highlight.as_mut()
            && lines.pane == pane
        {
            lines.start_row = lines.start_row.saturating_add_signed(by);
            lines.end_row = lines.end_row.saturating_add_signed(by);
        }
    }

    /// Re-clamp Copy Mode and relabel its flash session after `changed` got a new frame. A
    /// window-wide session relabels for any pane's frame.
    fn refresh_copy_mode(&mut self, changed: PaneId) {
        let Some(cm) = self.copy_mode.as_mut() else {
            return;
        };
        let spans_window = cm.flash_spans_window();
        if cm.pane != changed && !spans_window {
            return;
        }
        let Some(frame) = self.frames.get(&cm.pane) else {
            return;
        };
        let sb = self
            .pane_scrollbars
            .get(&cm.pane)
            .copied()
            .unwrap_or(WireScrollbar {
                total: u64::from(frame.rows),
                offset: 0,
                len: u64::from(frame.rows),
            });
        let peers = if spans_window {
            flash_peers(self.layout.as_ref(), &self.frames, cm.pane)
        } else {
            Vec::new()
        };
        cm.on_frame_updated(frame, sb, &peers);
    }

    pub fn pane_scrollbar(&self, pane: PaneId, frame: &Frame) -> WireScrollbar {
        self.pane_scrollbars
            .get(&pane)
            .copied()
            .unwrap_or(WireScrollbar {
                total: u64::from(frame.rows),
                offset: 0,
                len: u64::from(frame.rows),
            })
    }

    /// Start "send to agent" from `source`: hinted `text`, or the OSC 133 output block at
    /// `at_row` (`None` = the last one), which arrives as `CommandOutputRange`.
    pub fn start_agent_send(&mut self, source: PaneId, text: Option<String>, at_row: Option<u64>) {
        let is_output = text.is_none();
        self.agent_send = Some(PendingAgentSend {
            source,
            text,
            is_output,
            turn: None,
            source_cwd: None,
            candidates: Vec::new(),
            notes: None,
        });
        if is_output {
            self.send(&ClientMsg::QueryCommandOutput {
                pane: source,
                at_row,
                yank: true,
                source: WireBlockSource::Any,
            });
        } else {
            self.send(&ClientMsg::GetOverview);
        }
    }

    pub fn on_agent_send_output(
        &mut self,
        pane: PaneId,
        text: Option<String>,
        turn: Option<WireTurnMeta>,
    ) {
        if self.copy_mode.as_ref().is_some_and(|cm| cm.pane == pane) {
            self.copy_mode = None;
            self.request_redraw();
        }
        match text.filter(|t| !t.trim().is_empty()) {
            Some(t) => {
                if let Some(p) = self.agent_send.as_mut() {
                    p.text = Some(t);
                    p.turn = turn;
                }
                self.send(&ClientMsg::GetOverview);
            }
            None => {
                self.agent_send = None;
                self.show_toast(
                    "Send to agent",
                    "No command output or agent reply found",
                    Duration::from_millis(1600),
                );
            }
        }
    }

    /// With the text in hand, pick the receiving agent from a fresh overview.
    pub fn resolve_agent_send(&mut self, overview: &[iskra_proto::SessionOverview]) {
        let Some(p) = self.agent_send.as_mut() else {
            return;
        };
        if p.text.is_none() || !p.candidates.is_empty() {
            return; // still waiting for the output, or the picker is open
        }
        p.source_cwd = overview
            .iter()
            .flat_map(|s| {
                s.tabs
                    .iter()
                    .flat_map(|t| t.panes.iter())
                    .chain(s.floating.iter())
            })
            .find(|pane| pane.id == p.source)
            .and_then(|pane| pane.cwd.clone());
        let shown = self.servers.shown;
        let choice = if p.notes.is_some() {
            agent_send::choose_notes_target(overview, shown, p.source, &self.focus_history)
        } else {
            agent_send::choose_target(overview, shown, p.source, &self.focus_history)
        };
        match choice {
            agent_send::TargetChoice::One(target) => self.deliver_agent_send(target),
            agent_send::TargetChoice::Pick(candidates) => {
                p.candidates = candidates.clone();
                if let Some(prev) = self.modal.take()
                    && let Some(prev_id) = prev.remote_id()
                {
                    self.send(&ClientMsg::RespondUiPrompt {
                        id: prev_id,
                        result: WireUiPromptResult::Cancelled {
                            reason: "replaced".to_string(),
                        },
                    });
                }
                self.show_overlay = false;
                self.rename_tab = None;
                self.pane_pick = None;
                self.sidebar.focus_pane();
                self.sync_overview_subscription();
                self.modal = Some(UiModal::agent_target_picker(&candidates));
                self.request_redraw();
            }
            agent_send::TargetChoice::None => {
                self.agent_send = None;
                self.show_toast(
                    "Send to agent",
                    "No agent pane found (needs an OSC 7501 app= status)",
                    Duration::from_millis(2200),
                );
            }
        }
    }

    pub fn deliver_agent_send(&mut self, target: agent_send::AgentCandidate) {
        let Some(p) = self.agent_send.take() else {
            return;
        };
        let text = p.text.unwrap_or_default();
        let source = p.source;
        let notes = p.notes;
        let server = self.servers.shown;
        if !p.is_output && notes.is_none() {
            self.finish_agent_send(server, target, Ok(format!("{text} ")), None);
            return;
        }
        // Build the context payload off the Wayland thread so large outputs that spill to disk
        // (creating/pruning/writing context files) never stall rendering or input.
        let mut cfg = self.config.agents.clone();
        if self.shown_host().is_some() {
            // Context files would land on this machine, out of the remote agent's reach.
            cfg.send_inline_max_bytes = usize::MAX;
        }
        let source_id = p.source.0;
        let is_reply = p.turn.is_some();
        let turn_app = p.turn.and_then(|t| t.app);
        let source_cwd = p.source_cwd;
        let tx = self.agent_send_tx.clone();
        let notes = notes.map(|ids| NotesSend { source, ids });
        let sending_notes = notes.is_some();
        let spawned = std::thread::Builder::new()
            .name("iskra-agent-send".to_string())
            .spawn(move || {
                let kind = if notes.is_some() {
                    iskra_config::agents::ContextKind::Notes {
                        own_reply: target.pane.0 == source_id,
                    }
                } else if is_reply {
                    iskra_config::agents::ContextKind::Reply {
                        app: turn_app.as_deref(),
                    }
                } else {
                    iskra_config::agents::ContextKind::Output
                };
                let result = iskra_config::agents::build_context_payload(
                    &cfg,
                    source_id,
                    kind,
                    source_cwd.as_deref(),
                    target.cwd.as_deref(),
                    &text,
                );
                tx.send(AgentSendPrepared {
                    server,
                    target,
                    result,
                    notes,
                });
            });
        if spawned.is_ok() && sending_notes {
            self.notes_sending.insert(source);
        }
        if let Err(e) = spawned {
            self.show_toast(
                "Not sent to agent",
                format!("cannot start background send worker: {e}"),
                Duration::from_millis(2600),
            );
        }
    }

    pub fn handle_agent_send_prepared(&mut self, done: AgentSendPrepared) {
        self.finish_agent_send(done.server, done.target, done.result, done.notes);
    }

    /// Paste the prepared `payload` into `target` on `server`, the server it was chosen on.
    pub fn finish_agent_send(
        &mut self,
        server: ServerId,
        target: agent_send::AgentCandidate,
        payload: Result<String, String>,
        notes: Option<NotesSend>,
    ) {
        let payload = match payload {
            Ok(payload) => payload,
            Err(e) => {
                if let Some(n) = &notes {
                    self.notes_sending.remove(&n.source);
                }
                self.show_toast("Not sent to agent", e, Duration::from_millis(2600));
                return;
            }
        };
        let pane = target.pane;
        self.request_on(
            server,
            WireRequest::SendText {
                pane,
                text: payload,
                refuse_if_waiting: true,
                bracketed: true,
                require_bracketed: true,
                require_agent: true,
            },
            PendingRequest::AgentSend {
                server,
                target,
                notes,
            },
        );
    }

    /// Send `request` to the shown server as a `ClientMsg::Request`; [`Self::handle_reply`]
    /// finishes `pending` when the server answers it.
    pub fn request(&mut self, request: WireRequest, pending: PendingRequest) {
        let shown = self.servers.shown;
        self.request_on(shown, request, pending);
    }

    /// [`Self::request`] to `server`. Request ids are unique in the window, so the reply finds
    /// `pending` whichever server is shown by then (ADR-0029, point 11).
    pub fn request_on(&mut self, server: ServerId, request: WireRequest, pending: PendingRequest) {
        let id = self.new_request_id(server);
        let sent = match self.servers.client_mut(server) {
            Some(client) => client
                .send(&ClientMsg::Request { id, request })
                .map_err(|e| (e.to_string(), is_connection_lost(&e))),
            None => Err(("its host is not connected".to_string(), false)),
        };
        if let Err((err, lost)) = sent {
            // The loop finds the connection closed on its next turn, and the notice of that would
            // replace one shown here: it mentions what is pending instead.
            if lost
                && matches!(
                    pending,
                    PendingRequest::AgentSend { .. } | PendingRequest::InboxAction(..)
                )
            {
                self.pending_requests.insert(id, pending);
                return;
            }
            match pending {
                PendingRequest::AgentSend { server, notes, .. } => {
                    if let Some(n) = notes
                        && server == self.servers.shown
                    {
                        self.notes_sending.remove(&n.source);
                    }
                    self.show_toast("Not sent to agent", err, Duration::from_millis(2600));
                }
                PendingRequest::QueryInbox(server) => {
                    if let Some(s) = self.servers.get_mut(server) {
                        s.inbox_pending = false;
                    }
                }
                PendingRequest::SpawnCommand(_) => {
                    self.show_toast("Command not started", err, Duration::from_millis(2600));
                }
                PendingRequest::SetSessionCwd(_) => {
                    self.show_toast("Session root not updated", err, Duration::from_secs(3));
                }
                PendingRequest::Open(id, _) => self.open_unsent(id, err),
                PendingRequest::InboxAction(_, failed) => {
                    self.show_toast(failed, err, Duration::from_secs(3));
                }
                _ => {}
            }
            return;
        }
        self.pending_requests.insert(id, pending);
    }

    /// An id for a request to `server`. It names the server, so that no other one can answer.
    pub(crate) fn new_request_id(&mut self, server: ServerId) -> RequestId {
        let n = self.next_request_id;
        self.next_request_id = n.wrapping_add(1);
        RequestId(u64::from(server.0) << 32 | u64::from(n))
    }

    /// The server `from` answered request `id`.
    pub fn handle_reply(&mut self, from: ServerId, id: RequestId, reply: WireReply) {
        if id.0 >> 32 != u64::from(from.0) {
            return; // It was not asked: ids are easy to guess.
        }
        let Some(pending) = self.pending_requests.remove(&id) else {
            return; // given up on (its pane exited, or the session changed)
        };
        match pending {
            PendingRequest::Extract { pane, purpose } => {
                if let WireReply::ExtractedText { text, .. } = reply {
                    match purpose {
                        ExtractFor::Yank(exit_cm) => {
                            let still_cm_pane =
                                self.copy_mode.as_ref().is_some_and(|cm| cm.pane == pane);
                            self.finish_yank(text, exit_cm && still_cm_pane);
                        }
                        ExtractFor::Note => {
                            if self.frames.contains_key(&pane) {
                                self.begin_note(pane, &text);
                            }
                        }
                        ExtractFor::PasteBack(dest) => self.paste_back(dest, &text),
                    }
                } else if let Some(cm) = self.copy_mode.as_mut().filter(|cm| cm.pane == pane)
                    && cm.visual.is_some()
                {
                    cm.visual = None;
                    self.request_redraw();
                }
            }
            PendingRequest::AgentSend {
                server,
                target,
                notes,
            } => self.finish_agent_paste(server, &target, notes, reply),
            PendingRequest::Lua(task) => self.resume_lua(task, Resume::Reply(reply)),
            PendingRequest::Jump {
                pane,
                delta,
                mut then,
                ..
            } => {
                if let WireReply::StopRow { row, .. } = reply {
                    self.finish_jump(pane, delta, row);
                    if let Some((stop, delta)) = then.pop_front() {
                        self.start_jump(pane, stop, delta, then);
                    }
                }
            }
            PendingRequest::AddNote { pane } => self.finish_add_note(pane, reply),
            // The notes left come as `ServerMsg::PaneNotes`.
            PendingRequest::DropNotes { .. } => {}
            PendingRequest::ListOutputs { pane } => self.open_output_history(pane, reply),
            PendingRequest::CopyOutput { .. } => match reply {
                WireReply::ExtractedText { text, .. } => self.finish_yank(text, false),
                WireReply::Error { message } => {
                    self.show_toast("Output not copied", message, Duration::from_millis(2600));
                }
                _ => {}
            },
            PendingRequest::QueryInbox(server) => {
                if let Some(s) = self.servers.get_mut(server) {
                    s.inbox_pending = false;
                    if let WireReply::Inbox(snap) = reply {
                        s.inbox = Some(snap);
                    }
                }
                self.apply_inbox_parts();
            }
            PendingRequest::InboxAction(server, label) => {
                if let WireReply::Error { message } = reply {
                    self.show_toast(label, message, Duration::from_millis(2600));
                }
                self.refresh_inbox_on(server);
            }
            PendingRequest::Close(server, target) => {
                if let WireReply::CloseBlocked { running } = reply {
                    self.ask_to_close(server, target, &running);
                }
            }
            PendingRequest::SwitchSession(server) => self.finish_switch_reply(id, server, reply),
            PendingRequest::SwitchShown(_) => {
                if let WireReply::Error { message } = reply {
                    self.show_toast("Not switched", message, Duration::from_secs(4));
                }
            }
            PendingRequest::SpawnCommand(_) => {
                if let WireReply::Error { message } = reply {
                    self.show_toast("Command not started", message, Duration::from_millis(2600));
                }
            }
            PendingRequest::SetSessionCwd(_) => match reply {
                WireReply::Ok => {
                    self.show_toast(
                        "Session root updated",
                        "Pinned focused pane directory",
                        Duration::from_secs(3),
                    );
                }
                WireReply::Error { message } => {
                    self.show_toast("Session root not updated", message, Duration::from_secs(3));
                }
                _ => {}
            },
            PendingRequest::Open(id, step) => self.open_reply(id, step, reply),
            PendingRequest::SearchHistory(server, question) => {
                self.history_found(server, question, reply);
            }
            PendingRequest::DeleteFromHistory(_, text) => {
                if let Some(search) = self.modal.as_mut().and_then(UiModal::history_search) {
                    match reply {
                        WireReply::HistoryDeleted { runs, erased } => {
                            search.deleted(&text, runs, erased);
                        }
                        WireReply::Error { message } => search.notice = Some(message),
                        _ => {}
                    }
                }
                self.ask_history();
                self.request_redraw();
            }
            PendingRequest::HistorySplit { server, pane, text } => {
                self.history_split(server, pane, text, reply);
            }
        }
    }

    /// Open the link `uri` shown in `pane` as `[open]` says.
    fn open_clicked_link(&mut self, pane: PaneId, uri: String) {
        self.open_shown(open::OpenStart::new(uri, pane));
    }

    /// The desktop did not open `url` ([`PlatformEffect::OpenUrl`]), for `reason`.
    pub fn link_open_failed(&mut self, url: String, reason: &str) {
        self.show_toast(
            "Link not opened",
            format!("{reason}. The address is on your clipboard"),
            Duration::from_secs(4),
        );
        self.set_clipboard_text(url);
    }

    /// Go to the pane `id` that a link names, found in the `sessions` of `server`.
    /// Returns `Err(reason)` when the pane is gone or covered by a popup.
    fn follow_pane_link(
        &mut self,
        server: ServerId,
        id: PaneId,
        sessions: &[SessionOverview],
    ) -> Result<(), String> {
        let found = sessions.iter().find_map(|s| {
            let tiled = s.tabs.iter().flat_map(|t| &t.panes);
            let pane = tiled.chain(&s.floating).find(|p| p.id == id)?;
            Some((s, pane))
        });
        let Some((session, pane)) = found else {
            return Err(format!("pane {} is gone", id.0));
        };
        if !pane.floating && self.popup_covers(server, &session.name) {
            return Err("Close the popup first".to_string());
        }
        self.focus_pane_on(server, &session.name, id);
        Ok(())
    }

    /// Close `target` of `server` as `[terminal] confirm_close` says: at once, after asking, or
    /// after asking only when the server finds a program running in it.
    fn request_close(&mut self, server: ServerId, target: CloseTarget) {
        match self.config.terminal.confirm_close {
            ConfirmClose::Never => self.close_now(server, target),
            ConfirmClose::Always => self.ask_to_close(server, target, &[]),
            ConfirmClose::Running => {
                let request = match target {
                    CloseTarget::Pane(pane) => WireRequest::ClosePane {
                        session: None,
                        pane: Some(pane),
                        if_idle: true,
                    },
                    CloseTarget::Tab(tab) => WireRequest::CloseTab {
                        session: None,
                        tab: Some(tab),
                        if_idle: true,
                    },
                };
                self.request_on(server, request, PendingRequest::Close(server, target));
            }
        }
    }

    fn close_now(&mut self, server: ServerId, target: CloseTarget) {
        let msg = match target {
            CloseTarget::Pane(pane) => ClientMsg::ClosePane {
                session: None,
                pane: Some(pane),
            },
            CloseTarget::Tab(tab) => ClientMsg::CloseTab {
                session: None,
                tab: Some(tab),
            },
        };
        self.send_to(server, &msg);
    }

    fn ask_to_close(&mut self, server: ServerId, target: CloseTarget, running: &[String]) {
        let tab = match target {
            CloseTarget::Tab(id) => self.tab_label(server, id),
            CloseTarget::Pane(_) => None,
        };
        self.mouse_drag = None;
        self.replace_modal(UiModal::close_confirm(
            server,
            target,
            tab.as_deref(),
            running,
        ));
    }

    /// Install `modal`, notifying whoever waited on any modal it replaces (`iskra input`/`pick`
    /// or a Lua action) so callers never hang.
    fn replace_modal(&mut self, modal: UiModal) {
        let prev = self.modal.replace(modal);
        self.keys.cancel_leader();
        self.request_redraw();
        match prev {
            // Resuming the run here could open a prompt in the middle of opening this one.
            // `sync_lua_prompts` finds it.
            Some(UiModal {
                origin: ModalOrigin::Lua(_),
                ..
            })
            | None => {}
            // Holds text the user wrote: back once this one is done.
            Some(note) if note.origin == ModalOrigin::ReplyNote => self.modal_aside = Some(note),
            Some(prev) => self.modal_dropped(prev.origin, "replaced"),
        }
    }

    /// A tab of `server` as its pill shows it: `2`, or `2:name` once it has a name.
    fn tab_label(&self, server: ServerId, tab: TabId) -> Option<String> {
        let (index, name) = if server == self.servers.shown
            && let Some(t) = self
                .layout
                .as_ref()
                .and_then(|l| l.tabs.iter().find(|t| t.id == tab))
        {
            (t.index, t.name.clone())
        } else {
            let t = self
                .servers
                .get(server)?
                .overview
                .iter()
                .flat_map(|s| &s.tabs)
                .find(|t| t.id == tab)?;
            (t.index, t.name.clone())
        };
        Some(if name == index.to_string() {
            index.to_string()
        } else {
            format!("{index}:{name}")
        })
    }

    pub fn open_inbox(&mut self) {
        self.show_overlay = false;
        self.rename_tab = None;
        self.pane_pick = None;
        self.mouse_drag = None;
        if self.sidebar.switcher_open() {
            self.sidebar.focus_pane();
            self.sync_overview_subscription();
        }
        let mut inbox = InboxState::new();
        // What every server answered last, until their fresh answers come.
        if self.servers.iter().any(|s| s.inbox.is_some()) {
            inbox.apply_snapshots(
                self.servers
                    .iter()
                    .filter_map(|s| Some((s.id, s.prefix(), s.inbox.as_ref()?))),
            );
        }
        self.inbox = Some(inbox);
        self.refresh_inbox();
        self.request_redraw();
    }

    pub fn close_inbox(&mut self) {
        if self.inbox.take().is_some() {
            self.inbox_rows.clear();
            self.inbox_bounds = ModalBounds::default();
            self.preview_captured = None;
            self.request_redraw();
        }
    }

    /// Ask every connected server for its part of the Inbox. Each answers on its own, so a
    /// slow link delays its own rows and nobody else's (ADR-0029, point 13).
    pub fn refresh_inbox(&mut self) {
        for id in self.servers.up() {
            self.refresh_inbox_on(id);
        }
    }

    pub fn handle_inbox_key(&mut self, event: &KeyInput, action: WireKeyAction) {
        if action == WireKeyAction::Release {
            self.keys.clear_swallowed_release(event.key);
            return;
        }
        if is_modifier_key(event.key) {
            return;
        }
        if action == WireKeyAction::Repeat
            && self.inbox.as_ref().is_some_and(|i| {
                !i.repeats(event.named_key(), event.utf8.as_deref(), &self.modifiers)
            })
        {
            return;
        }
        let Some(cmd) = self.inbox.as_mut().map(|inbox| {
            inbox.handle_key(
                event.named_key(),
                event.utf8.as_deref(),
                &self.modifiers,
                &self.config,
            )
        }) else {
            return;
        };
        if matches!(cmd, InboxCommand::Close | InboxCommand::JumpToPane { .. }) {
            self.keys.swallow_release(event.key);
        }
        self.execute_inbox_command(cmd, event, action);
    }

    fn execute_inbox_command(
        &mut self,
        cmd: InboxCommand,
        event: &KeyInput,
        action: WireKeyAction,
    ) {
        match cmd {
            InboxCommand::None => {}
            InboxCommand::Redraw => {
                self.refresh_reply_preview(false);
                self.request_redraw();
            }
            InboxCommand::Close => self.close_inbox(),
            InboxCommand::JumpToPane {
                server,
                session_name,
                pane,
            } => {
                // If jumping from an unread mail item, mark it read too.
                if let Some(InboxItem::Mail(m)) =
                    self.inbox.as_ref().and_then(InboxState::selected_item)
                    && !m.read
                {
                    let id = m.id;
                    self.request_on(
                        server,
                        WireRequest::ReadMail {
                            id,
                            mark_read: true,
                        },
                        PendingRequest::InboxAction(server, "Read mail failed"),
                    );
                }
                self.close_inbox();
                self.focus_pane_on(server, &session_name, pane);
            }
            InboxCommand::ApproveWaiting {
                server,
                pane,
                state_since_ms,
                expected_kind,
                key,
            } => {
                self.send_to(
                    server,
                    &ClientMsg::ReplyToWaiting {
                        pane,
                        event: approval_key_event(key),
                        expected_state_since_ms: Some(state_since_ms),
                        expected_kind,
                    },
                );
                self.show_toast(
                    "Approved",
                    format!("Sent `{}` to pane {}", key.display_label(), pane.0),
                    Duration::from_millis(1600),
                );
                self.refresh_inbox_on(server);
            }
            InboxCommand::DenyWaiting {
                server,
                pane,
                state_since_ms,
                expected_kind,
                key,
            } => {
                self.send_to(
                    server,
                    &ClientMsg::ReplyToWaiting {
                        pane,
                        event: approval_key_event(key),
                        expected_state_since_ms: Some(state_since_ms),
                        expected_kind,
                    },
                );
                self.show_toast(
                    "Denied",
                    format!("Sent `{}` to pane {}", key.display_label(), pane.0),
                    Duration::from_millis(1600),
                );
                self.refresh_inbox_on(server);
            }
            InboxCommand::ReplyWaitingKey {
                server,
                pane,
                state_since_ms,
            } => {
                let wire = to_wire_key_event(event, &self.modifiers, action);
                self.send_to(
                    server,
                    &ClientMsg::ReplyToWaiting {
                        pane,
                        event: wire,
                        expected_state_since_ms: Some(state_since_ms),
                        expected_kind: None,
                    },
                );
                self.refresh_reply_preview(true);
            }
            InboxCommand::AnswerQuestion {
                server,
                id,
                value,
                option_index,
            } => {
                // Before the request, which says so when it cannot be sent.
                self.show_toast(
                    "Answered",
                    "Verified reply sent",
                    Duration::from_millis(1600),
                );
                self.request_on(
                    server,
                    WireRequest::AnswerHumanQuestion {
                        id,
                        value,
                        option_index,
                    },
                    PendingRequest::InboxAction(server, "Answer failed"),
                );
            }
            InboxCommand::DismissQuestion { server, id } => {
                self.request_on(
                    server,
                    WireRequest::DismissHumanQuestion {
                        id,
                        reason: "dismissed".to_string(),
                    },
                    PendingRequest::InboxAction(server, "Dismiss failed"),
                );
            }
            InboxCommand::SendMailReply {
                server,
                reply_to,
                to_pane,
                body,
            } => {
                self.show_toast(
                    "Reply sent",
                    format!("Verified reply to mail #{}", reply_to.0),
                    Duration::from_millis(1800),
                );
                self.request_on(
                    server,
                    WireRequest::SendMail {
                        from_pane: None,
                        from_app: None,
                        to_pane,
                        kind: WireMailKind::Reply,
                        subject: None,
                        body,
                        reply_to: Some(reply_to),
                        deliver_to_pty: to_pane.is_some(),
                    },
                    PendingRequest::InboxAction(server, "Mail reply failed"),
                );
                self.request_on(
                    server,
                    WireRequest::ReadMail {
                        id: reply_to,
                        mark_read: true,
                    },
                    PendingRequest::InboxAction(server, "Read mail failed"),
                );
            }
            InboxCommand::MarkMailRead { server, id } => {
                self.request_on(
                    server,
                    WireRequest::ReadMail {
                        id,
                        mark_read: true,
                    },
                    PendingRequest::InboxAction(server, "Read mail failed"),
                );
            }
            InboxCommand::DismissMail { server, id } => {
                self.request_on(
                    server,
                    WireRequest::DismissMail { id },
                    PendingRequest::InboxAction(server, "Dismiss mail failed"),
                );
            }
        }
    }

    /// Move copy mode's cursor by `delta` stops. While the answer for an earlier jump is awaited,
    /// one of the same kind is added to it and another kind follows it, so quick presses add up.
    fn jump(&mut self, pane: PaneId, stop: WireJumpStop, delta: isize) {
        let waiting = self
            .pending_requests
            .iter_mut()
            .find_map(|(id, r)| match r {
                PendingRequest::Jump {
                    pane: p,
                    stop,
                    from,
                    delta,
                    then,
                } if *p == pane => Some((*id, *stop, *from, delta, then)),
                _ => None,
            });
        match waiting {
            None => self.start_jump(pane, stop, delta, VecDeque::new()),
            Some((id, first, from, before, then)) if then.is_empty() && first == stop => {
                let delta = before.saturating_add(delta);
                self.pending_requests.remove(&id);
                self.find_stop(pane, stop, from, delta, VecDeque::new());
            }
            Some((.., then)) => match then.back_mut() {
                Some((last, before)) if *last == stop => *before = before.saturating_add(delta),
                _ => then.push_back((stop, delta)),
            },
        }
    }

    /// Jump from where copy mode's cursor is now, and on by the jumps in `then`.
    fn start_jump(
        &mut self,
        pane: PaneId,
        stop: WireJumpStop,
        delta: isize,
        then: VecDeque<(WireJumpStop, isize)>,
    ) {
        let copy_mode = self.copy_mode.as_ref().filter(|cm| cm.pane == pane);
        if let Some(from) = copy_mode.map(|cm| cm.cursor.0) {
            self.find_stop(pane, stop, from, delta, then);
        }
    }

    fn find_stop(
        &mut self,
        pane: PaneId,
        stop: WireJumpStop,
        from: u64,
        delta: isize,
        then: VecDeque<(WireJumpStop, isize)>,
    ) {
        self.request(
            WireRequest::FindStop {
                pane,
                stop,
                from_row: from,
                delta,
            },
            PendingRequest::Jump {
                pane,
                stop,
                from,
                delta,
                then,
            },
        );
    }

    /// Move copy mode's cursor to the row the server found. With none below, it goes to the
    /// last row; with none above, it stays.
    fn finish_jump(&mut self, pane: PaneId, delta: isize, row: Option<u64>) {
        let Some(frame) = self.frames.get(&pane).cloned() else {
            return;
        };
        let sb = self.pane_scrollbar(pane, &frame);
        let Some(row) = row.or((delta > 0).then(|| sb.total.saturating_sub(1))) else {
            return;
        };
        if let Some(cm) = self.copy_mode.as_mut().filter(|cm| cm.pane == pane) {
            let cmd = cm.jump_to_row(row, &frame, sb);
            self.request_redraw();
            self.execute_copy_command(pane, cmd);
        }
    }

    /// Open the picker over the past commands and agent replies of `pane` the server listed. A list that arrives
    /// while another dialog is open doesn't replace it.
    fn open_output_history(&mut self, pane: PaneId, reply: WireReply) {
        if self.modal.is_some() {
            return;
        }
        match reply {
            WireReply::CommandOutputs { list, outputs, .. } if !outputs.is_empty() => {
                self.modal = Some(UiModal::output_history_picker(pane, list, outputs));
                self.request_redraw();
            }
            WireReply::CommandOutputs { .. } => self.show_toast(
                "Output history",
                "None found (needs OSC 133 shell integration or agent turns)",
                Duration::from_millis(2600),
            ),
            WireReply::Error { message } => {
                self.show_toast("Output history", message, Duration::from_millis(2600));
            }
            _ => {}
        }
    }

    /// The server's answer to a paste into an agent. On `Ok` the notes it carried leave their
    /// pane (notes added or dropped meanwhile are untouched); otherwise they all stay.
    fn finish_agent_paste(
        &mut self,
        server: ServerId,
        target: &agent_send::AgentCandidate,
        notes: Option<NotesSend>,
        reply: WireReply,
    ) {
        if let Some(n) = &notes
            && server == self.servers.shown
        {
            self.notes_sending.remove(&n.source);
        }
        match reply {
            WireReply::Ok => {
                if let Some(n) = notes {
                    self.drop_notes_on(server, n.source, n.ids);
                }
                self.show_toast(
                    "Sent to agent",
                    format!("{} ({})", target.location, target.app),
                    Duration::from_millis(1400),
                );
            }
            WireReply::SendRefused { reason, .. } => self.show_send_refused(&reason),
            WireReply::Error { message } => {
                self.show_toast("Not sent to agent", message, Duration::from_millis(2600))
            }
            WireReply::ExtractedText { .. }
            | WireReply::CommandOutputs { .. }
            | WireReply::StopRow { .. }
            | WireReply::OpenResult(_)
            | WireReply::PaneCreated { .. }
            | WireReply::CapturedText { .. }
            | WireReply::Overview(_)
            | WireReply::Inbox(_)
            | WireReply::MailSent(_)
            | WireReply::MailList(_)
            | WireReply::MailMessage(_)
            | WireReply::CloseBlocked { .. }
            | WireReply::Located { .. }
            | WireReply::PaneCaps(_)
            | WireReply::PaneRpcResult(_)
            | WireReply::AgentSession(_)
            | WireReply::History { .. }
            | WireReply::HistoryImported(_)
            | WireReply::HistoryDeleted { .. }
            | WireReply::Opened(_) => {}
        }
        self.request_redraw();
    }

    /// Tell the user why the server refused a paste or a reply.
    fn show_send_refused(&mut self, reason: &str) {
        match reason {
            "agent_not_waiting" => {
                self.sidebar.replying = None;
                if let Some(ref mut inbox) = self.inbox
                    && matches!(
                        inbox.mode,
                        crate::inbox::InboxInputMode::ReplyWaiting { .. }
                    )
                {
                    inbox.input_ended();
                }
                self.show_toast(
                    "Reply not sent",
                    "agent is no longer waiting",
                    Duration::from_millis(1600),
                );
            }
            "agent_prompt_changed" => {
                self.sidebar.replying = None;
                if let Some(ref mut inbox) = self.inbox
                    && matches!(
                        inbox.mode,
                        crate::inbox::InboxInputMode::ReplyWaiting { .. }
                    )
                {
                    inbox.input_ended();
                }
                self.show_toast(
                    "Reply not sent",
                    "agent prompt changed",
                    Duration::from_millis(1800),
                );
            }
            "agent_waiting" => self.show_toast(
                "Not sent to agent",
                "it is waiting for your answer",
                Duration::from_millis(2000),
            ),
            "bracketed_paste_disabled" => self.show_toast(
                "Not sent to agent",
                "target pane does not support bracketed paste",
                Duration::from_millis(2400),
            ),
            "no_agent" => self.show_toast(
                "Not sent to agent",
                "the agent in that pane has quit",
                Duration::from_millis(2400),
            ),
            _ => {}
        }
    }

    /// Open the note prompt for `text` selected on `pane` (copy mode `c`). A quote that arrives
    /// from the server while another dialog is open doesn't replace it.
    pub fn begin_note(&mut self, pane: PaneId, text: &str) {
        if self.modal.is_some() {
            self.show_toast(
                "Note not added",
                "another dialog is open",
                Duration::from_millis(1800),
            );
            return;
        }
        let quote = notes::clean_quote(text);
        if quote.is_empty() {
            self.show_toast(
                "Note",
                "Nothing selected to note",
                Duration::from_millis(1400),
            );
            return;
        }
        self.modal = Some(UiModal::reply_note_input(&quote));
        self.pending_note = Some((pane, quote));
        self.request_redraw();
    }

    /// Hand the note typed for the pending quote to the server, which keeps it with the pane.
    pub fn add_note(&mut self, typed: &str) {
        let Some((pane, quote)) = self.pending_note.take() else {
            return;
        };
        let Some(note) = notes::expand_verdict(typed) else {
            return;
        };
        self.request(
            WireRequest::AddNote { pane, quote, note },
            PendingRequest::AddNote { pane },
        );
    }

    fn finish_add_note(&mut self, pane: PaneId, reply: WireReply) {
        if let WireReply::Error { message } = reply {
            self.show_toast("Note not added", message, Duration::from_millis(2600));
            return;
        }
        let what = match self.reply_notes.get(&pane).map_or(0, Vec::len) {
            1 => "1 note".to_string(),
            n => format!("{n} notes"),
        };
        self.show_toast(
            "Note added",
            format!("{what} on this pane · C sends them to the agent"),
            Duration::from_millis(1600),
        );
    }

    /// Drop notes from `pane` on the server, and here at once so they can't be sent twice.
    fn drop_notes(&mut self, pane: PaneId, ids: Vec<u64>) {
        self.drop_notes_on(self.servers.shown, pane, ids);
    }

    /// Drop notes `ids` from `pane` of `server`. The window keeps notes of the shown server's
    /// panes only, so another server's are dropped there alone.
    fn drop_notes_on(&mut self, server: ServerId, pane: PaneId, ids: Vec<u64>) {
        if server == self.servers.shown
            && let Some(list) = self.reply_notes.get_mut(&pane)
        {
            list.retain(|n| !ids.contains(&n.id));
            if list.is_empty() {
                self.reply_notes.remove(&pane);
            }
        }
        self.request_on(
            server,
            WireRequest::DropNotes { pane, ids },
            PendingRequest::DropNotes { pane },
        );
        self.request_redraw();
    }

    /// The pane whose notes an action on `hint` means: `hint` itself when it has notes, otherwise
    /// the only pane that has any.
    pub fn notes_pane(&self, hint: Option<PaneId>) -> Option<PaneId> {
        if let Some(p) = hint.filter(|p| self.reply_notes.contains_key(p)) {
            return Some(p);
        }
        let mut panes = self.reply_notes.keys();
        match (panes.next(), panes.next()) {
            (Some(&only), None) => Some(only),
            _ => None,
        }
    }

    /// The pane of `tab` whose notes an action on the tab means: the active one when it has notes,
    /// otherwise the only one that has any. Notes in other tabs are never meant.
    fn notes_pane_in(&self, tab: &TabOverview) -> Option<PaneId> {
        let mut noted = tab
            .panes
            .iter()
            .map(|p| p.id)
            .filter(|p| self.reply_notes.contains_key(p));
        if self.reply_notes.contains_key(&tab.active_pane) {
            return Some(tab.active_pane);
        }
        match (noted.next(), noted.next()) {
            (Some(only), None) => Some(only),
            _ => None,
        }
    }

    /// Send the notes on `source` to the agent as one bracketed paste (copy mode `C`).
    pub fn send_reply_notes(&mut self, source: Option<PaneId>) {
        let Some(source) = source else {
            self.show_toast(
                "Send notes",
                "No notes yet (copy mode c adds one)",
                Duration::from_millis(1800),
            );
            return;
        };
        if self.notes_sending.contains(&source) {
            self.show_toast(
                "Send notes",
                "already sending these notes",
                Duration::from_millis(1600),
            );
            return;
        }
        let list = self
            .reply_notes
            .get(&source)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let text = notes::format_notes(list);
        let ids: Vec<u64> = list.iter().map(|n| n.id).collect();
        if self.copy_mode.as_ref().is_some_and(|cm| cm.pane == source) {
            self.copy_mode = None;
            self.mouse_drag = None;
            self.request_redraw();
        }
        self.agent_send = Some(PendingAgentSend {
            source,
            text: Some(text),
            is_output: false,
            turn: None,
            source_cwd: None,
            candidates: Vec::new(),
            notes: Some(ids),
        });
        self.send(&ClientMsg::GetOverview);
    }

    pub fn review_reply_notes(&mut self, source: Option<PaneId>) {
        match source {
            Some(pane) => {
                let list = self
                    .reply_notes
                    .get(&pane)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let picker = UiModal::review_notes_picker(pane, list);
                self.replace_modal(picker);
            }
            None => self.show_toast("Review notes", "No notes", Duration::from_millis(1400)),
        }
    }

    pub fn clear_reply_notes(&mut self, source: Option<PaneId>) {
        if let Some(pane) = source
            && let Some(list) = self.reply_notes.get(&pane)
        {
            let ids: Vec<u64> = list.iter().map(|n| n.id).collect();
            self.show_toast(
                "Notes cleared",
                format!("dropped {}", ids.len()),
                Duration::from_millis(1400),
            );
            self.drop_notes(pane, ids);
        }
    }

    pub fn finish_yank(&mut self, text: String, exit_copy_mode: bool) {
        if !text.is_empty() {
            self.show_copied_toast(&text);
            self.set_clipboard_text(text);
        }
        if exit_copy_mode {
            self.copy_mode = None;
            self.mouse_drag = None;
            self.request_redraw();
        }
    }

    pub fn finish_mouse_copy(&mut self, pane: PaneId, exit_copy_mode: bool) {
        let cmd = self.frames.get(&pane).and_then(|frame| {
            let sb = self
                .pane_scrollbars
                .get(&pane)
                .copied()
                .unwrap_or(WireScrollbar {
                    total: u64::from(frame.rows),
                    offset: 0,
                    len: u64::from(frame.rows),
                });
            let cm = self.copy_mode.as_mut()?;
            if cm.pane != pane || cm.visual.is_none() {
                return None;
            }
            let cmd = cm.yank_or_redraw(frame, sb);
            if !exit_copy_mode {
                // Cleared from view, but the next key may be `c`, which notes this selection.
                cm.last_mouse_selection = cm.visual.take();
            }
            Some(cmd)
        });
        let Some(cmd) = cmd else {
            if exit_copy_mode && self.copy_mode.as_ref().is_some_and(|cm| cm.pane == pane) {
                self.copy_mode = None;
                self.request_redraw();
            }
            return;
        };
        match cmd {
            CopyCommand::YankLocal(text) => {
                self.finish_yank(text, exit_copy_mode);
                self.request_redraw();
            }
            CopyCommand::YankRange {
                start_row,
                start_col,
                end_row,
                end_col,
                mode,
            } => {
                self.request(
                    WireRequest::ExtractRange {
                        pane,
                        start_row,
                        start_col,
                        end_row,
                        end_col,
                        mode,
                    },
                    PendingRequest::Extract {
                        pane,
                        purpose: ExtractFor::Yank(exit_copy_mode),
                    },
                );
                self.request_redraw();
            }
            other => self.execute_copy_command(pane, other),
        }
    }

    pub fn execute_copy_command(&mut self, pane: PaneId, cmd: CopyCommand) {
        match cmd {
            CopyCommand::None => {}
            CopyCommand::Redraw => self.request_redraw(),
            CopyCommand::Exit { scroll_bottom } => {
                self.copy_mode = None;
                self.mouse_drag = None;
                self.sync_held_view();
                if scroll_bottom {
                    self.send(&ClientMsg::ScrollBottom { pane });
                }
                self.request_redraw();
            }
            CopyCommand::ScrollDelta(delta) => {
                self.send(&ClientMsg::Scroll { pane, delta });
            }
            CopyCommand::ScrollTop => {
                self.send(&ClientMsg::ScrollTop { pane });
            }
            CopyCommand::ScrollBottom => {
                self.send(&ClientMsg::ScrollBottom { pane });
                self.request_redraw();
            }
            CopyCommand::ScrollToRow(row) => {
                self.send(&ClientMsg::ScrollToRow { pane, row });
            }
            CopyCommand::JumpTo(stop, delta) => self.jump(pane, stop, delta),
            CopyCommand::YankCommandOutput { at_row } => {
                self.send(&ClientMsg::QueryCommandOutput {
                    pane,
                    at_row,
                    yank: true,
                    source: WireBlockSource::Any,
                });
            }
            CopyCommand::SelectCommandOutput { at_row } => {
                self.send(&ClientMsg::QueryCommandOutput {
                    pane,
                    at_row,
                    yank: false,
                    source: WireBlockSource::Any,
                });
            }
            CopyCommand::SearchScrollback { query, around } => {
                self.send(&ClientMsg::SearchScrollback {
                    pane,
                    query,
                    case_sensitive: None,
                    around,
                });
                self.request_redraw();
            }
            CopyCommand::YankLocal(text) => {
                self.finish_yank(text, true);
            }
            CopyCommand::YankRange {
                start_row,
                start_col,
                end_row,
                end_col,
                mode,
            } => {
                self.request(
                    WireRequest::ExtractRange {
                        pane,
                        start_row,
                        start_col,
                        end_row,
                        end_col,
                        mode,
                    },
                    PendingRequest::Extract {
                        pane,
                        purpose: ExtractFor::Yank(true),
                    },
                );
            }
            CopyCommand::HintYank(text) => {
                self.apply_hint_text(pane, pane, HintAction::Yank, text);
            }
            CopyCommand::SendCommandOutput { at_row } => {
                self.start_agent_send(pane, None, at_row);
            }
            CopyCommand::HintSend(text) => {
                self.apply_hint_text(pane, pane, HintAction::Send, text);
            }
            CopyCommand::NoteLocal(text) => {
                self.begin_note(pane, &text);
            }
            CopyCommand::NoteRange {
                start_row,
                start_col,
                end_row,
                end_col,
                mode,
            } => {
                self.request(
                    WireRequest::ExtractRange {
                        pane,
                        start_row,
                        start_col,
                        end_row,
                        end_col,
                        mode,
                    },
                    PendingRequest::Extract {
                        pane,
                        purpose: ExtractFor::Note,
                    },
                );
                self.request_redraw();
            }
            CopyCommand::SendNotes => {
                self.send_reply_notes(self.notes_pane(Some(pane)));
            }
            CopyCommand::PasteBackLocal(text) => {
                let dest = self.paste_back_pane(pane);
                self.paste_back(dest, &text);
            }
            CopyCommand::PasteBackRange {
                start_row,
                start_col,
                end_row,
                end_col,
                mode,
            } => {
                let dest = self.paste_back_pane(pane);
                self.request(
                    WireRequest::ExtractRange {
                        pane,
                        start_row,
                        start_col,
                        end_row,
                        end_col,
                        mode,
                    },
                    PendingRequest::Extract {
                        pane,
                        purpose: ExtractFor::PasteBack(dest),
                    },
                );
                self.request_redraw();
            }
            CopyCommand::HintPaste(text) => {
                self.apply_hint_text(pane, pane, HintAction::Paste, text);
            }
            CopyCommand::HintOpen { text, is_url } => {
                if is_url {
                    self.copy_mode = None;
                    self.open_clicked_link(pane, text);
                    self.request_redraw();
                } else {
                    self.apply_hint_text(pane, pane, HintAction::Open, text);
                }
            }
            CopyCommand::NothingToOpen => self.show_toast(
                "Nothing to open",
                "No path or link under the cursor",
                Duration::from_millis(1200),
            ),
            CopyCommand::HintHyperlink {
                row,
                col,
                action,
                fallback,
            } => {
                self.resolve_hyperlink(PendingHyperlink {
                    pane,
                    row,
                    col,
                    purpose: HyperlinkFor::Hint {
                        action,
                        fallback,
                        origin: pane,
                    },
                });
            }
            CopyCommand::PickInPane { target, action } => {
                self.pick_in_other_pane(pane, target, action);
            }
        }
    }

    /// Where copy mode `p` on `pane` pastes: the pane a flash jump or hint `SELECT` came from
    /// while it is still shown, else `pane` itself.
    fn paste_back_pane(&self, pane: PaneId) -> PaneId {
        self.copy_mode
            .as_ref()
            .filter(|cm| cm.pane == pane)
            .and_then(|cm| cm.came_from)
            .filter(|from| {
                self.layout
                    .as_ref()
                    .is_some_and(|l| l.panes.iter().any(|p| p.pane == *from))
            })
            .unwrap_or(pane)
    }

    /// Leave copy mode, paste `text` into `dest` and give it the focus. The line break ending a
    /// line-wise selection is left out, so a shell prompt gets the text and no empty line.
    fn paste_back(&mut self, dest: PaneId, text: &str) {
        self.copy_mode = None;
        self.mouse_drag = None;
        let text = text.trim_end_matches(['\r', '\n']);
        if !text.is_empty() {
            self.paste_and_say("Pasted", dest, text.to_string());
        }
        if self.focused_pane != Some(dest) {
            self.send_focus_pane(dest);
        }
        self.request_redraw();
    }

    /// Leave hints and ask the server for the target of the OSC 8 link `pending` points at; the
    /// `HyperlinkUri` reply carries out its purpose.
    fn resolve_hyperlink(&mut self, pending: PendingHyperlink) {
        self.copy_mode = None;
        self.send(&ClientMsg::QueryHyperlink {
            pane: pending.pane,
            row: pending.row,
            col: pending.col,
            open: true,
        });
        self.pending_hyperlink = Some(pending);
        self.request_redraw();
    }

    /// Carry out a flash or hint pick in `target.pane`, made from a session started in `origin`.
    /// A flash jump and hint `SELECT` move focus and Copy Mode to that pane; the other hint
    /// actions leave focus where it is.
    fn pick_in_other_pane(
        &mut self,
        origin: PaneId,
        target: FlashTarget,
        action: Option<HintAction>,
    ) {
        let pane = target.pane;
        let action = match action {
            Some(action) if action != HintAction::Select => action,
            jump_or_select => {
                self.mouse_drag = None;
                self.copy_mode = self.frames.get(&pane).map(|frame| {
                    let row = self.pane_scrollbar(pane, frame).offset + u64::from(target.row);
                    let mut cm = CopyMode::enter_at(pane, (row, target.start_col));
                    cm.came_from = Some(origin);
                    if jump_or_select.is_some() {
                        cm.visual = Some(VisualSelection::new(
                            (row, target.start_col),
                            SelectionMode::Char,
                        ));
                        let rows_down = u64::from(target.end_row.saturating_sub(target.row));
                        cm.cursor = (row + rows_down, target.end_col);
                    }
                    cm
                });
                if self.copy_mode.is_some() {
                    self.copy_mode_focus_pending = Some(pane);
                    self.send_focus_pane(pane);
                }
                self.request_redraw();
                return;
            }
        };
        if target.hint_kind == Some(HintKind::Hyperlink) {
            self.resolve_hyperlink(PendingHyperlink {
                pane,
                row: target.row,
                col: target.start_col,
                purpose: HyperlinkFor::Hint {
                    action,
                    fallback: target.text,
                    origin,
                },
            });
        } else if action == HintAction::Open && target.hint_kind == Some(HintKind::Url) {
            self.copy_mode = None;
            self.open_clicked_link(pane, target.text);
            self.request_redraw();
        } else {
            self.apply_hint_text(pane, origin, action, target.text);
        }
    }

    /// Carry out a hint `action` on `text`, shown in pane `shown_in` and picked from a session
    /// started in pane `origin` (the same pane unless the hints cover the window). `PASTE` types
    /// into `origin`. `OPEN` resolves a relative path against `shown_in`'s directory and enters
    /// a directory in `origin`. `SEND` names `shown_in` as the source.
    pub fn apply_hint_text(
        &mut self,
        shown_in: PaneId,
        origin: PaneId,
        action: HintAction,
        text: String,
    ) {
        match action {
            HintAction::Yank => {
                self.finish_yank(text, true);
            }
            HintAction::Send => {
                self.copy_mode = None;
                if !text.is_empty() {
                    self.start_agent_send(shown_in, Some(text), None);
                }
                self.request_redraw();
            }
            HintAction::Paste => {
                self.copy_mode = None;
                if !text.is_empty() {
                    self.paste_and_say("Pasted hint", origin, text);
                }
                self.request_redraw();
            }
            HintAction::Open => {
                self.copy_mode = None;
                if !text.is_empty() {
                    // `[open]` decides; `use = "cd"` types into `origin`.
                    let mut start = open::OpenStart::new(text, shown_in);
                    start.cd_pane = origin;
                    self.open_shown(start);
                }
                self.request_redraw();
            }
            HintAction::Select => {}
        }
    }

    pub fn handle_copy_mode_key(&mut self, event: &KeyInput, action: WireKeyAction) {
        if action == WireKeyAction::Release {
            self.keys.clear_swallowed_release(event.key);
            return;
        }
        let key = event.named_key();
        if is_modifier_key(key) {
            return;
        }
        // The key of a hint's label, held a little long, must not also choose the action.
        if action == WireKeyAction::Repeat
            && let Some(flash) = self.copy_mode.as_ref().and_then(|cm| cm.flash.as_ref())
            && flash.picked.is_some()
        {
            return;
        }
        let Some((pane, cmd)) = self.copy_mode.as_mut().and_then(|cm| {
            let pane = cm.pane;
            let frame = self.frames.get(&pane)?;
            let sb = self
                .pane_scrollbars
                .get(&pane)
                .copied()
                .unwrap_or(WireScrollbar {
                    total: u64::from(frame.rows),
                    offset: 0,
                    len: u64::from(frame.rows),
                });
            let peers = if cm.flash_spans_window() {
                flash_peers(self.layout.as_ref(), &self.frames, pane)
            } else {
                Vec::new()
            };
            let cmd = cm.handle_key(
                key,
                event.utf8.as_deref(),
                &self.modifiers,
                frame,
                sb,
                &peers,
            );
            Some((pane, cmd))
        }) else {
            return;
        };
        if matches!(
            cmd,
            CopyCommand::Exit { .. }
                | CopyCommand::YankLocal(_)
                | CopyCommand::YankRange { .. }
                | CopyCommand::HintYank(_)
                | CopyCommand::HintPaste(_)
                | CopyCommand::HintOpen { .. }
                | CopyCommand::HintSend(_)
                | CopyCommand::HintHyperlink { .. }
                | CopyCommand::PickInPane { .. }
                | CopyCommand::NoteLocal(_)
                | CopyCommand::NoteRange { .. }
                | CopyCommand::SendNotes
                | CopyCommand::PasteBackLocal(_)
                | CopyCommand::PasteBackRange { .. }
        ) {
            self.keys.swallow_release(event.key);
        }
        self.execute_copy_command(pane, cmd);
    }

    pub fn handle_sidebar_key(&mut self, event: &KeyInput, action: WireKeyAction) {
        if action == WireKeyAction::Release {
            self.keys.clear_swallowed_release(event.key);
            return;
        }
        let key = event.named_key();
        let cmd = self.sidebar.handle_key(
            key,
            event.utf8.as_deref(),
            &self.modifiers,
            &self.session_name,
        );
        self.sidebar.sync_reply_target(&self.session_name);
        self.refresh_reply_preview(false);
        match cmd {
            SidebarCommand::ReplyKey {
                server,
                pane,
                state_since_ms,
            } => {
                let event = to_wire_key_event(event, &self.modifiers, action);
                self.send_to(
                    server,
                    &ClientMsg::ReplyToWaiting {
                        pane,
                        event,
                        expected_state_since_ms: Some(state_since_ms),
                        expected_kind: None,
                    },
                );
                // Show the agent's reaction without waiting for the next periodic capture.
                self.preview_captured = None;
            }
            SidebarCommand::None => {}
            SidebarCommand::Redraw => self.request_redraw(),
            SidebarCommand::Unfocus => {
                self.keys.swallow_release(event.key);
                self.request_redraw();
            }
            SidebarCommand::CloseSwitcher => {
                self.keys.swallow_release(event.key);
                self.sync_overview_subscription();
                self.request_redraw();
            }
            SidebarCommand::ToggleDock => {
                self.keys.swallow_release(event.key);
                self.toggle_sidebar();
            }
            SidebarCommand::SelectTarget(target) => {
                self.keys.swallow_release(event.key);
                self.sync_overview_subscription();
                self.execute_sidebar_target(target);
            }
            SidebarCommand::NewTab { server, session } => {
                self.send_to(
                    server,
                    &ClientMsg::NewTab {
                        session: Some(session),
                        name: None,
                        cwd: None,
                        command: None,
                        focus: true,
                    },
                );
            }
            SidebarCommand::MergeWorktree => {
                // A held key must not ask twice.
                if action == WireKeyAction::Press {
                    self.dispatch_on_selected_tab(LocalAction::AgentCli(
                        AgentCliKind::FinishWorktree,
                    ));
                }
            }
            SidebarCommand::CloseRow => {
                // A held key must not close one row after another.
                if action == WireKeyAction::Press {
                    self.close_selected_row();
                }
            }
        }
    }

    pub fn spawn_theme_catalog_refresh(&self) {
        let tx = self.theme_events_tx.clone();
        let _ = std::thread::Builder::new()
            .name("iskra-theme-catalog".to_string())
            .spawn(move || {
                let catalog = iskra_config::theme_file::theme_catalog();
                tx.send(ThemeWorkerEvent::Catalog(catalog));
            });
    }

    pub fn resolve_cached_theme(&self, name: &str) -> Option<ThemePalette> {
        if let Some(p) = ThemePalette::by_name(name) {
            return Some(p);
        }
        self.theme_cache.get(&name.to_ascii_lowercase()).cloned()
    }

    pub fn request_theme_load(&mut self, name: &str) {
        let key = name.to_ascii_lowercase();
        if !self.theme_loading.insert(key) {
            return;
        }
        let name_owned = name.to_string();
        let tx = self.theme_events_tx.clone();
        let _ = std::thread::Builder::new()
            .name("iskra-theme-load".to_string())
            .spawn(move || {
                let result = iskra_config::theme_file::resolve_theme(&name_owned);
                tx.send(ThemeWorkerEvent::Loaded {
                    name: name_owned,
                    result,
                });
            });
    }

    pub fn handle_theme_worker_event(&mut self, ev: ThemeWorkerEvent) {
        match ev {
            ThemeWorkerEvent::Catalog(catalog) => {
                self.theme_catalog = catalog;
            }
            ThemeWorkerEvent::Loaded { name, result } => {
                let key = name.to_ascii_lowercase();
                self.theme_loading.remove(&key);
                match result {
                    Ok(palette) => {
                        self.theme_cache.insert(key, palette.clone());
                        if self.is_theme_pick_pending(&name) {
                            self.theme_commit_pending = None;
                            self.commit_theme(palette);
                        } else if let Some(preview) = self.themes.preview.as_mut()
                            && preview.name.eq_ignore_ascii_case(&name)
                        {
                            preview.palette = Some(palette);
                            self.refresh_theme();
                            self.request_redraw();
                        }
                    }
                    Err(e) => {
                        if self.is_theme_pick_pending(&name) {
                            self.theme_commit_pending = None;
                            self.show_toast("Theme", e, Duration::from_millis(4000));
                        }
                    }
                }
            }
        }
    }

    fn is_theme_pick_pending(&self, name: &str) -> bool {
        self.theme_commit_pending
            .as_ref()
            .is_some_and(|pending| pending.eq_ignore_ascii_case(name))
    }

    pub fn apply_live_theme(&mut self, name: &str) {
        if let Some(palette) = self.resolve_cached_theme(name) {
            self.theme_commit_pending = None;
            self.commit_theme(palette);
        } else {
            self.theme_commit_pending = Some(name.to_string());
            self.request_theme_load(name);
        }
    }

    /// Preview the highlighted theme locally while the theme picker is open, and drop the preview
    /// once the picker closes (Esc, or replaced by another modal). Runs before each redraw without
    /// touching disk or broadcasting `SetTheme` to the daemon; external theme files load
    /// asynchronously and are cached in `theme_cache`.
    pub fn sync_theme_preview(&mut self) {
        let Some(preview) = self.themes.preview.as_mut() else {
            return;
        };
        let picker = self
            .modal
            .as_ref()
            .filter(|m| m.origin == ModalOrigin::SwitchTheme);
        let Some(picker) = picker else {
            self.themes.preview = None;
            self.refresh_theme();
            return;
        };
        // No match for the filter: keep showing whatever is previewed.
        let Some(name) = picker.highlighted_value() else {
            return;
        };
        if name.eq_ignore_ascii_case(&preview.name) {
            return;
        }
        let name = name.to_string();
        preview.name.clone_from(&name);
        match self.resolve_cached_theme(&name) {
            Some(palette) => {
                if let Some(preview) = self.themes.preview.as_mut() {
                    preview.palette = Some(palette);
                }
                self.refresh_theme();
            }
            None => self.request_theme_load(&name),
        }
    }

    /// The theme on screen.
    pub fn theme(&self) -> &ThemePalette {
        let session = self.servers.shown_session();
        self.themes
            .shown(&self.config.theme, self.servers.shown, session)
    }

    /// Color the chrome and empty panes as [`Self::theme`] says, with the config's `[theme.chrome]`
    /// and then what Lua actions set laid over it. For after anything any of them depends on
    /// changed: the config, a theme layer, the shown server or session.
    pub fn refresh_theme(&mut self) {
        let overrides = self
            .config
            .chrome_overrides
            .layered_with(&self.window_override.chrome);
        let theme = self.theme();
        let rgb = |c: iskra_proto::WireRgb| Rgb::new(c.r, c.g, c.b);
        let (fg, bg) = (rgb(theme.foreground), rgb(theme.background));
        self.chrome_colors = theme.derive_chrome(&overrides);
        self.fallback_frame.default_fg = fg;
        self.fallback_frame.default_bg = bg;
    }

    /// Take away the themes Lua actions set, here and in the sessions that had one of their own.
    /// Returns the servers whose other panes still have a global one.
    fn clear_lua_themes(&mut self) -> Vec<ServerId> {
        let cleared = self.themes.clear_lua();
        for (server, session) in cleared.sessions {
            self.clear_session_theme(server, session);
        }
        cleared.global_servers
    }

    fn clear_session_theme(&mut self, server: ServerId, session: String) {
        self.send_to(
            server,
            &ClientMsg::SetTheme {
                session: Some(session),
                theme: None,
            },
        );
    }

    /// Send a global theme update to every server that has received this window's config.
    fn send_global_theme_to_configured(&mut self, theme: iskra_proto::WireTheme) {
        let configured: Vec<ServerId> = self
            .servers
            .iter()
            .filter(|s| s.configured)
            .map(|s| s.id)
            .collect();
        for id in configured {
            self.send_to(
                id,
                &ClientMsg::SetTheme {
                    session: None,
                    theme: Some(theme.clone()),
                },
            );
        }
    }

    /// Commit `palette` as the active theme locally and on the daemon (once).
    pub fn commit_theme(&mut self, palette: ThemePalette) {
        // A theme picked by hand is the one `iskra.window.reset_theme` returns to from now on.
        self.clear_lua_themes();
        // Whoever gave the attached session a theme of its own, the global pick has to reach its
        // panes too (no-op on the server when it has none).
        if !self.session_name.is_empty() {
            self.clear_session_theme(self.servers.shown, self.session_name.clone());
        }
        self.config.theme = palette;
        self.refresh_theme();
        // Every server with this window's config gets the window's theme.
        let theme = self.config.wire_theme();
        self.send_global_theme_to_configured(theme);
        let theme_name = self.config.theme.name.clone();
        self.show_toast("Theme", theme_name, Duration::from_millis(1600));
    }

    pub fn spawn_layout_from_palette(&mut self, layout_name: &str) {
        if !self.has_live_session() || self.session_name.is_empty() {
            return;
        }
        let focused_cwd = self.layout.as_ref().and_then(|l| {
            l.panes
                .iter()
                .find(|p| p.focused)
                .and_then(|p| p.cwd.clone())
        });
        self.effects.push(PlatformEffect::ApplyLayout {
            server: self.servers.shown,
            layout: layout_name.to_string(),
            session: self.session_name.clone(),
            cwd: focused_cwd,
        });
    }

    /// How the `iskra layout-apply` of a [`PlatformEffect::ApplyLayout`] for `server` ended. A
    /// layout that opened shows itself; one that did not says why, and on which machine: the
    /// palette lists this window's layouts, and the host's config decides.
    pub fn layout_applied(&mut self, server: ServerId, done: LayoutApplied) {
        let Some(srv) = self.servers.get(server) else {
            return;
        };
        if let AgentCliOutcome::Failed(msg) = done.outcome {
            let title = match &srv.host {
                Some(host) => format!("Layout `{}` failed on {host}", done.layout),
                None => format!("Layout `{}` failed", done.layout),
            };
            self.show_toast(title, msg, Duration::from_secs(5));
            self.request_redraw();
        }
    }

    fn search_from(&self) -> SearchFrom<'_> {
        SearchFrom {
            config: &self.config.history_search,
            home: self.servers.shown,
            several: self.servers.up().len() > 1,
        }
    }

    /// Ask the servers for what an open history search wants to know and has not asked.
    pub(super) fn ask_history(&mut self) {
        let Some(modal) = self.modal.as_mut() else {
            return;
        };
        let origin = modal.origin.clone();
        let Some(search) = modal.history_search() else {
            return;
        };
        let up: Vec<(ServerId, String)> = self
            .servers
            .iter()
            .filter(|s| s.is_up())
            .map(|s| (s.id, s.label().to_string()))
            .collect();
        let servers = search.to_ask(&up);
        if let Some(text) = search.awaited() {
            self.complete_modal_outcome(ModalOutcome::Submitted {
                origin,
                values: vec![text],
                indices: Vec::new(),
            });
            return;
        }
        let (query, question) = (search.query(), search.question);
        for server in servers {
            self.request_on(
                server,
                WireRequest::SearchHistory(query.clone()),
                PendingRequest::SearchHistory(server, question),
            );
        }
    }

    fn history_found(&mut self, server: ServerId, question: Question, reply: WireReply) {
        let Some(search) = self.modal.as_mut().and_then(UiModal::history_search) else {
            return;
        };
        let found = match reply {
            WireReply::History { found, .. } => Ok(found),
            WireReply::Error { message } => Err(message),
            _ => Err("not an answer to a search".to_string()),
        };
        search.answered(server, question, found);
        self.ask_history();
        self.request_redraw();
    }

    fn run_history_command(&mut self, command: HistoryCommand) {
        let server = self.servers.shown;
        match command {
            HistoryCommand::Copy(text) => {
                self.close_history_search();
                self.finish_yank(text, false);
            }
            HistoryCommand::Delete(text) => {
                let request = WireRequest::DeleteFromHistory { text: text.clone() };
                self.request_on(
                    server,
                    request,
                    PendingRequest::DeleteFromHistory(server, text),
                );
            }
            HistoryCommand::Split { pane, dir, text } => {
                let request = WireRequest::LocatePath {
                    pane,
                    // Without the slash, what follows a colon could be a line.
                    location: format!("{}/", dir.trim_end_matches('/')),
                };
                let pending = PendingRequest::HistorySplit { server, pane, text };
                self.request_on(server, request, pending);
            }
            HistoryCommand::GoToOutput(output) => {
                let in_popup = self
                    .layout
                    .as_ref()
                    .is_some_and(|l| l.panes.iter().any(|p| p.floating && p.pane == output.pane));
                if !in_popup && self.popup_covers(server, &output.session) {
                    if let Some(search) = self.modal.as_mut().and_then(UiModal::history_search) {
                        search.notice = Some("Its output is under the popup".to_string());
                    }
                } else {
                    self.close_history_search();
                    self.focus_pane_on(server, &output.session, output.pane);
                    self.send(&ClientMsg::ScrollToRun {
                        pane: output.pane,
                        run: output.run,
                    });
                }
            }
        }
        self.request_redraw();
    }

    /// Open a split of `pane` with `text` on its prompt, in the directory that `reply` has found.
    fn history_split(&mut self, server: ServerId, pane: PaneId, text: String, reply: WireReply) {
        let Some(search) = self.modal.as_mut().and_then(UiModal::history_search) else {
            return;
        };
        let WireReply::Located {
            path, is_dir: true, ..
        } = reply
        else {
            search.notice = Some("The directory it ran in is gone".to_string());
            self.request_redraw();
            return;
        };
        self.close_history_search();
        let request = WireRequest::SplitPane {
            session: None,
            pane: Some(pane),
            axis: SplitAxis::Horizontal,
            ratio: 0.5,
            cwd: Some(path),
            command: None,
            // zsh's integration puts it on the first prompt.
            env: vec![("ISKRA_PREFILL".to_string(), text)],
            focus: true,
        };
        self.request_on(server, request, PendingRequest::SpawnCommand(server));
    }

    /// Close the search and leave the shell's line as it is.
    fn close_history_search(&mut self) {
        if let Some(modal) = self.modal.take() {
            self.modal_dropped(modal.origin, "closed");
        }
    }

    pub fn complete_modal_outcome(&mut self, outcome: ModalOutcome) {
        match outcome {
            ModalOutcome::None => {}
            ModalOutcome::Redraw => {
                self.ask_history();
                self.request_redraw();
            }
            ModalOutcome::History(command) => self.run_history_command(command),
            ModalOutcome::RequestPaste => self.paste_into_modal(),
            ModalOutcome::Cancelled { origin, reason } => {
                self.modal = None;
                if origin == ModalOrigin::SendToAgent {
                    self.agent_send = None;
                }
                if origin == ModalOrigin::ReplyNote {
                    self.pending_note = None;
                }
                self.modal_dropped(origin, reason);
                self.request_redraw();
            }
            ModalOutcome::Submitted {
                origin,
                values,
                indices,
            } => {
                self.modal = None;
                match origin {
                    ModalOrigin::Remote(id) => {
                        self.send(&ClientMsg::RespondUiPrompt {
                            id,
                            result: WireUiPromptResult::Submitted { values, indices },
                        });
                    }
                    ModalOrigin::Lua(task) => {
                        let answer = WireUiPromptResult::Submitted { values, indices };
                        self.answer_lua_prompt(task, answer);
                    }
                    ModalOrigin::CommandPalette(actions) => {
                        if let Some(act) = indices.first().and_then(|&i| actions.get(i)).cloned() {
                            // The sidebar keeps the focus under a palette opened from it, for the
                            // actions on its selected tab. One picked by name is never ignored:
                            // the rest run on the pane.
                            let stays = matches!(
                                &act,
                                PaletteAction::Local(local) if matches!(
                                    local.with_sidebar_focus(),
                                    WithSidebarFocus::OnSelectedTab | WithSidebarFocus::Unchanged
                                )
                            );
                            if !stays {
                                self.sidebar.focus_pane();
                            }
                            match act {
                                PaletteAction::Local(local) => {
                                    self.dispatch_local_action(local, WireKeyAction::Press);
                                }
                                PaletteAction::SwitchThemePrompt => {
                                    let name = self.theme().name.clone();
                                    self.modal =
                                        Some(UiModal::theme_picker(&name, &self.theme_catalog));
                                    self.themes.preview = Some(ThemePreview {
                                        name,
                                        palette: None,
                                    });
                                }
                                PaletteAction::NewSessionPrompt => {
                                    self.modal = Some(UiModal::new_session_input());
                                }
                                PaletteAction::RenameTabPrompt => {
                                    if let Some(layout) = self.layout.as_ref() {
                                        let cur_name = layout
                                            .tabs
                                            .iter()
                                            .find(|t| t.id == layout.active_tab)
                                            .map(|t| t.name.clone())
                                            .unwrap_or_default();
                                        self.modal = Some(UiModal::rename_tab_input(
                                            layout.active_tab,
                                            cur_name,
                                        ));
                                    }
                                }
                                PaletteAction::PopupCommandPrompt => {
                                    self.modal = Some(UiModal::popup_command_input());
                                }
                                PaletteAction::ApplyLayout(name) => {
                                    self.spawn_layout_from_palette(&name);
                                }
                                PaletteAction::RunCommand(name) => {
                                    // By name: the config may have been reloaded under the
                                    // open palette.
                                    let commands = &self.config.commands;
                                    if let Some(index) =
                                        commands.iter().position(|c| c.name == name)
                                    {
                                        self.run_named_command(index);
                                    }
                                }
                                PaletteAction::RunLuaAction(name) => {
                                    // By name, as a command is.
                                    let actions = &self.config.lua_actions;
                                    if let Some(index) = actions.iter().position(|a| a.name == name)
                                    {
                                        self.run_lua_action(index);
                                    }
                                }
                            }
                        }
                    }
                    ModalOrigin::SendToAgent => {
                        let picked =
                            values
                                .first()
                                .and_then(|v| v.parse::<u64>().ok())
                                .and_then(|id| {
                                    self.agent_send
                                        .as_ref()?
                                        .candidates
                                        .iter()
                                        .find(|c| c.pane.0 == id)
                                        .cloned()
                                });
                        match picked {
                            Some(target) => self.deliver_agent_send(target),
                            None => self.agent_send = None,
                        }
                    }
                    ModalOrigin::ReplyNote => {
                        let typed = values.first().map(String::as_str).unwrap_or("");
                        self.add_note(typed);
                    }
                    ModalOrigin::CloseSession { server, name } => {
                        if values.first().is_some_and(|v| v == "close") {
                            self.send_to(server, &ClientMsg::KillSession { target: name });
                        }
                    }
                    ModalOrigin::ConfirmClose { server, target } => {
                        if values.first().is_some_and(|v| v == "close") {
                            self.close_now(server, target);
                        }
                    }
                    ModalOrigin::ConnectHost => {
                        if let Some(host) = values.first() {
                            self.connect_host(host);
                        }
                    }
                    ModalOrigin::DisconnectHost => {
                        if let Some(id) = values.first().and_then(|v| v.parse().ok()) {
                            self.disconnect_host(ServerId(id));
                        }
                    }
                    ModalOrigin::ToastHistory => {
                        if let Some(text) = values.into_iter().next() {
                            self.show_copied_toast(&text);
                            self.set_clipboard_text(text);
                        }
                    }
                    ModalOrigin::OutputHistory { pane, list } => {
                        if let Some(index) = indices.first().and_then(|&i| u32::try_from(i).ok()) {
                            self.request(
                                WireRequest::ExtractCommandOutput { pane, list, index },
                                PendingRequest::CopyOutput { pane },
                            );
                        }
                    }
                    ModalOrigin::ReviewNotes(pane) => {
                        let ids = values.iter().filter_map(|v| v.parse().ok()).collect();
                        self.drop_notes(pane, ids);
                    }
                    ModalOrigin::SwitchTheme => {
                        self.themes.preview = None;
                        self.refresh_theme();
                        if let Some(name) = values.first() {
                            self.apply_live_theme(name);
                        }
                    }
                    ModalOrigin::NewSession => {
                        if let Some(raw) = values.first() {
                            let (server, name) = self.new_session_target(raw);
                            if !name.is_empty() {
                                self.show_session_on(server, name, true, None, None);
                            }
                        }
                    }
                    ModalOrigin::OpenProject { server, projects } => {
                        self.handle_open_project_pick(server, &projects, &values, &indices);
                    }
                    ModalOrigin::RenameTab(tab) => {
                        if let Some(raw) = values.first() {
                            let trimmed = raw.trim().to_string();
                            if !trimmed.is_empty() {
                                self.send(&ClientMsg::RenameTab { tab, name: trimmed });
                            }
                        }
                    }
                    ModalOrigin::PopupCommand => {
                        if let Some(raw) = values.first() {
                            let argv = split_shell_words(raw);
                            if !argv.is_empty() {
                                self.spawn_command(argv, CommandTarget::Popup);
                            }
                        }
                    }
                }
                self.request_redraw();
            }
        }
    }

    pub fn handle_modal_key(&mut self, event: &KeyInput, action: WireKeyAction) {
        if action == WireKeyAction::Release {
            self.keys.clear_swallowed_release(event.key);
            return;
        }
        let key = event.named_key();
        if is_modifier_key(key) {
            return;
        }
        // Held a little too long, a key must not confirm its own delete, run through the scopes or
        // take a row that is about to change.
        if action == WireKeyAction::Repeat
            && let Some(search) = self.modal.as_mut().and_then(UiModal::history_search)
            && search.is_command(key, &self.modifiers)
        {
            return;
        }
        let Some(outcome) = self
            .modal
            .as_mut()
            .map(|m| m.handle_key(key, event.utf8.as_deref(), &self.modifiers))
        else {
            return;
        };
        let closes = matches!(
            outcome,
            ModalOutcome::Submitted { .. } | ModalOutcome::Cancelled { .. }
        );
        self.modal_key = (!closes).then_some(key);
        // Neither its repeat nor its release is for the program, if the modal closes before them. It
        // can do so later, when the answer an Enter was waiting for is here.
        self.keys.swallow_release(event.key);
        self.complete_modal_outcome(outcome);
    }

    pub fn handle_overlay_key(&mut self, event: &KeyInput, action: WireKeyAction) {
        match action {
            WireKeyAction::Release => {
                self.keys.clear_swallowed_release(event.key);
            }
            WireKeyAction::Repeat => {}
            WireKeyAction::Press => {
                if self.keys.should_dismiss_overlay(event, &self.modifiers) {
                    self.show_overlay = false;
                    self.keys.cancel_leader();
                    self.keys.swallow_release(event.key);
                    self.request_redraw();
                }
            }
        }
    }

    /// Open the pane swap / drag-docking picker for the active tab.
    pub fn start_pane_pick(&mut self) {
        let (Some(layout), Some(source)) = (self.layout.as_ref(), self.focused_pane) else {
            return;
        };
        if self.has_floating_popup() {
            self.show_toast("Swap pane", "Close the popup first", Duration::from_secs(2));
            return;
        }
        match PanePick::new(layout, source) {
            Ok(pick) => {
                self.release_held_buttons(translate_mods(&self.modifiers).0);
                self.copy_mode = None;
                self.pane_pick = Some(pick);
                self.update_pointer_cursor();
                self.request_redraw();
            }
            Err(why) => {
                let body = match why {
                    PickUnavailable::Zoomed => "Unzoom the tab first",
                    PickUnavailable::NothingToSwap => "No other pane in this tab",
                };
                self.show_toast("Swap pane", body, Duration::from_secs(2));
            }
        }
    }

    pub fn swap_panes(&mut self, a: PaneId, b: PaneId) {
        self.send(&ClientMsg::SwapPanes { a, b });
    }

    pub fn move_pane(&mut self, pane: PaneId, place: WirePanePlace) {
        self.send(&ClientMsg::MovePane { pane, place });
    }

    /// Finish the picker on `target` (or cancel with `None`).
    pub fn finish_pane_pick(&mut self, target: Option<PaneId>) {
        if let Some(pick) = self.pane_pick.take()
            && let Some(target) = target
        {
            self.swap_panes(pick.source, target);
        }
        self.update_pointer_cursor();
        self.request_redraw();
    }

    /// Finish a drag inside the picker, applying `drop` (or cancelling with `None`).
    fn finish_pane_drag(&mut self, dragged: PaneId, drop: Option<DropTarget>) {
        self.pane_pick = None;
        if let Some(drop) = drop {
            match drop {
                DropTarget::Swap(target) => self.swap_panes(dragged, target),
                DropTarget::Beside { target, side } => {
                    self.move_pane(dragged, WirePanePlace::Beside { target, side });
                }
                DropTarget::Edge(side) => {
                    self.move_pane(dragged, WirePanePlace::Edge { side });
                }
            }
        }
        self.update_pointer_cursor();
        self.request_redraw();
    }

    pub fn handle_pane_pick_key(&mut self, event: &KeyInput, action: WireKeyAction) {
        match action {
            WireKeyAction::Release => {
                self.keys.clear_swallowed_release(event.key);
            }
            WireKeyAction::Repeat => {}
            WireKeyAction::Press => {
                if is_modifier_key(event.key) {
                    return;
                }
                self.keys.swallow_release(event.key);
                // Ignore modified chords (Ctrl/Alt/Logo) so e.g. Alt+a cancels rather than swapping.
                let target = if self.modifiers.ctrl || self.modifiers.alt || self.modifiers.logo {
                    None
                } else if event.key == Key::Enter {
                    self.pane_pick.as_ref().and_then(PanePick::only_target)
                } else {
                    event
                        .utf8
                        .as_deref()
                        .and_then(|t| self.pane_pick.as_ref()?.target_for_text(t))
                };
                self.finish_pane_pick(target);
            }
        }
    }

    /// What takes every key now, bindings included; `None` when they go by the bindings.
    fn keyboard_owner(&self) -> Option<KeyboardOwner> {
        let sidebar_prompt = self.sidebar.dock_focused()
            && (self.sidebar.replying.is_some() || self.sidebar.filtering);
        [
            (self.show_overlay, KeyboardOwner::Overlay),
            (self.modal.is_some(), KeyboardOwner::Modal),
            (self.inbox.is_some(), KeyboardOwner::Inbox),
            (self.rename_tab.is_some(), KeyboardOwner::RenameTab),
            (self.pane_pick.is_some(), KeyboardOwner::PanePick),
            (
                self.sidebar.switcher_open() || sidebar_prompt,
                KeyboardOwner::Sidebar,
            ),
        ]
        .into_iter()
        .find_map(|(open, owner)| open.then_some(owner))
    }

    pub fn handle_key_tagged(&mut self, event: KeyInput, action: WireKeyAction, tag: &str) {
        if action != WireKeyAction::Release && !is_modifier_key(event.key) {
            let m = &self.modifiers;
            let types = !m.ctrl && !m.alt && !m.logo && !self.keys.is_leader_active();
            let text = event.utf8.as_deref().is_some_and(|t| !t.is_empty());
            let ends = matches!(event.key, Key::Enter | Key::NumpadEnter | Key::Escape);
            self.typed_at = (types && text && !ends).then(Instant::now);
        }
        if action == WireKeyAction::Press && !is_modifier_key(event.key) {
            self.modal_key = None;
        }
        if let Some(owner) = self.keyboard_owner() {
            let own = self.modal_key == Some(event.key);
            match action {
                // A release that never came, as when the window lost the focus.
                WireKeyAction::Press => self.keys.clear_swallowed_release(event.key),
                // The key that opened it is still held.
                WireKeyAction::Repeat if self.keys.is_taken(event.key) && !own => return,
                WireKeyAction::Repeat | WireKeyAction::Release => {}
            }
            match owner {
                KeyboardOwner::Overlay => self.handle_overlay_key(&event, action),
                KeyboardOwner::Modal => self.handle_modal_key(&event, action),
                KeyboardOwner::Inbox => self.handle_inbox_key(&event, action),
                KeyboardOwner::RenameTab => self.handle_rename_key(&event, action),
                KeyboardOwner::PanePick => self.handle_pane_pick_key(&event, action),
                KeyboardOwner::Sidebar => self.handle_sidebar_key(&event, action),
            }
            return;
        }
        let was_leader = self.keys.is_leader_active();
        let disposition = self.keys.process(&event, &self.modifiers, action);
        if self.debug_keys {
            let m = &self.modifiers;
            let ts = self.start_time.elapsed().as_millis();
            eprintln!(
                "[iskra:keys] +{ts}ms {action:?}{tag} key={:?} utf8={:?} mods=(c:{} a:{} s:{} l:{} caps:{} num:{}) leader:{}->{} => {disposition:?}",
                event.key,
                event.utf8,
                u8::from(m.ctrl),
                u8::from(m.alt),
                u8::from(m.shift),
                u8::from(m.logo),
                u8::from(m.caps_lock),
                u8::from(m.num_lock),
                u8::from(was_leader),
                u8::from(self.keys.is_leader_active()),
            );
        }
        match disposition {
            KeyDisposition::Consumed { redraw } => {
                if redraw || was_leader != self.keys.is_leader_active() {
                    self.request_redraw();
                }
                return;
            }
            KeyDisposition::Action(local) => {
                if was_leader != self.keys.is_leader_active() {
                    self.request_redraw();
                }
                // A direct (non-leader) focus/resize key goes to the pane instead when its
                // program is in `[keys] passthrough`; the server decides (ADR-0020).
                // Copy mode owns input for the pane, so pane navigation never passes through.
                let passthrough = (!was_leader
                    && self.copy_mode.is_none()
                    && matches!(local, LocalAction::FocusDir(_) | LocalAction::ResizeDir(_))
                    && !self.config.keys.passthrough.is_empty())
                .then(|| WirePassthrough {
                    key: to_wire_key_event(&event, &self.modifiers, action),
                    programs: self.config.keys.passthrough.clone(),
                });
                self.dispatch_action(local, action, passthrough);
                return;
            }
            KeyDisposition::Forward => {
                if was_leader != self.keys.is_leader_active() {
                    self.request_redraw();
                }
                if self.sidebar.captures_keys() {
                    self.handle_sidebar_key(&event, action);
                    return;
                }
                if self.copy_mode.is_some() {
                    self.handle_copy_mode_key(&event, action);
                    return;
                }
            }
        }

        if !self.has_live_session() {
            return;
        }
        let Some(pane) = self.focused_pane else {
            return;
        };
        // Skip forwarding key-release IPC when Kitty `REPORT_EVENTS` (bit 1) is off:
        // legacy VT protocols never encode key releases, avoiding unnecessary server wakeups.
        if action == WireKeyAction::Release && (self.focused_kitty_flags() & 0b00010) == 0 {
            return;
        }
        let wire_event = to_wire_key_event(&event, &self.modifiers, action);
        self.sync_held_view();
        self.send(&ClientMsg::KeyInput {
            pane,
            event: wire_event,
        });
    }

    pub fn dispatch_local_action(&mut self, local: LocalAction, action: WireKeyAction) {
        self.dispatch_action(local, action, None);
    }

    /// The actions with a meaning of their own while the sidebar has the focus
    /// ([`WithSidebarFocus::OnSidebar`]).
    fn dispatch_on_sidebar(&mut self, local: LocalAction, action: WireKeyAction) {
        match local {
            LocalAction::ResizeDir(dir) => self.resize_sidebar(dir),
            LocalAction::FocusDir(Direction::Right) if action == WireKeyAction::Press => {
                self.sidebar.focus_pane();
                self.request_redraw();
            }
            LocalAction::ClosePane if action == WireKeyAction::Press => self.close_selected_row(),
            _ => {}
        }
    }

    fn dispatch_action(
        &mut self,
        local: LocalAction,
        action: WireKeyAction,
        passthrough: Option<WirePassthrough>,
    ) {
        if self.sidebar.dock_focused() {
            match local.with_sidebar_focus() {
                WithSidebarFocus::Ignored => return,
                WithSidebarFocus::OnSidebar => {
                    self.dispatch_on_sidebar(local, action);
                    return;
                }
                WithSidebarFocus::OnSelectedTab => {
                    if action == WireKeyAction::Press {
                        self.dispatch_on_selected_tab(local);
                    }
                    return;
                }
                WithSidebarFocus::LeavesSidebar if action == WireKeyAction::Press => {
                    self.sidebar.focus_pane();
                    self.request_redraw();
                }
                WithSidebarFocus::LeavesSidebar | WithSidebarFocus::Unchanged => {}
            }
        }
        // While the shown server is lost, reconnecting, or has no sessions, pane and session
        // actions for it go nowhere (ADR-0029, point 8). Window-level actions (switcher, sidebar,
        // Inbox, attention jump, host connect/disconnect, palette, detach) still work.
        if !self.has_live_session() {
            let pane_or_session_action = matches!(
                local,
                LocalAction::CopySelection
                    | LocalAction::PasteClipboard
                    | LocalAction::ScrollUp(_)
                    | LocalAction::ScrollDown(_)
                    | LocalAction::ScrollTop
                    | LocalAction::ScrollBottom
                    | LocalAction::JumpTo(..)
                    | LocalAction::AgentCli(_)
                    | LocalAction::SendLastOutputToAgent
                    | LocalAction::SendReplyNotes
                    | LocalAction::ReviewReplyNotes
                    | LocalAction::ClearReplyNotes
                    | LocalAction::YankLastOutput
                    | LocalAction::SelectLastOutput
                    | LocalAction::OutputHistory
                    | LocalAction::NewTab
                    | LocalAction::NextTab
                    | LocalAction::PrevTab
                    | LocalAction::SelectTab { .. }
                    | LocalAction::Split(_)
                    | LocalAction::ClosePane
                    | LocalAction::ToggleZoom
                    | LocalAction::StartRenameTab
                    | LocalAction::ResizeDir(_)
                    | LocalAction::TogglePopup
                    | LocalAction::EnterCopyMode
                    | LocalAction::EnterCopyModeMoving(_)
                    | LocalAction::StartFlash
                    | LocalAction::StartSearch
                    | LocalAction::StartHints
                    | LocalAction::SetSessionCwd
                    | LocalAction::CloseTab
                    | LocalAction::SwapPick
                    | LocalAction::Equalize
                    | LocalAction::SwapPane(_)
                    | LocalAction::RunCommand(_)
            );
            if pane_or_session_action {
                return;
            }
            if let LocalAction::FocusDir(dir) = local {
                if action == WireKeyAction::Press && dir == Direction::Left && self.sidebar.open {
                    self.sidebar.focus_dock(&self.session_name);
                    self.sync_overview_subscription();
                    self.request_redraw();
                }
                return;
            }
        }
        match local {
            LocalAction::ToggleOverlay if action == WireKeyAction::Press => {
                self.show_overlay = !self.show_overlay;
                if self.show_overlay {
                    self.mouse_drag = None;
                }
                self.request_redraw();
            }
            LocalAction::CopySelection if action == WireKeyAction::Press => {
                self.copy_selection_to_clipboard();
            }
            LocalAction::PasteClipboard if action == WireKeyAction::Press => {
                self.paste_from_clipboard();
            }
            LocalAction::Detach if action == WireKeyAction::Press => {
                self.detach_requested = true;
                self.send(&ClientMsg::Detach);
                self.exit = true;
            }
            LocalAction::ScrollUp(d) | LocalAction::ScrollDown(d) => {
                if let Some(pane) = self.focused_pane {
                    if self.copy_mode.as_ref().is_some_and(|cm| cm.pane == pane)
                        && let Some(frame) = self.frames.get(&pane).cloned()
                    {
                        let sb = self.pane_scrollbar(pane, &frame);
                        if let Some(cm) = self.copy_mode.as_mut() {
                            let cmd = cm.scroll_by(d, &frame, sb);
                            self.request_redraw();
                            self.execute_copy_command(pane, cmd);
                        }
                    } else {
                        self.send(&ClientMsg::Scroll { pane, delta: d });
                    }
                }
            }
            LocalAction::ScrollTop if action == WireKeyAction::Press => {
                if let Some(pane) = self.focused_pane {
                    if let Some(cm) = self.copy_mode.as_mut().filter(|cm| cm.pane == pane) {
                        let cmd = cm.scroll_top();
                        self.request_redraw();
                        self.execute_copy_command(pane, cmd);
                    } else {
                        self.send(&ClientMsg::ScrollTop { pane });
                    }
                }
            }
            LocalAction::ScrollBottom if action == WireKeyAction::Press => {
                if let Some(pane) = self.focused_pane {
                    if self.copy_mode.as_ref().is_some_and(|cm| cm.pane == pane)
                        && let Some(frame) = self.frames.get(&pane).cloned()
                    {
                        let sb = self.pane_scrollbar(pane, &frame);
                        if let Some(cm) = self.copy_mode.as_mut() {
                            let cmd = cm.scroll_bottom(sb);
                            self.request_redraw();
                            self.execute_copy_command(pane, cmd);
                        }
                    } else {
                        self.send(&ClientMsg::ScrollBottom { pane });
                    }
                }
            }
            LocalAction::JumpTo(stop, delta) => {
                if let Some(pane) = self.focused_pane {
                    if self.copy_mode.as_ref().is_some_and(|cm| cm.pane == pane) {
                        self.jump(pane, stop, delta);
                    } else {
                        self.send(&ClientMsg::JumpTo { pane, stop, delta });
                    }
                }
            }
            LocalAction::AgentCli(kind) if action == WireKeyAction::Press => {
                if let Some(pane) = self.focused_pane {
                    let server = self.servers.shown;
                    self.effects
                        .push(PlatformEffect::RunAgentCli { server, kind, pane });
                }
            }
            LocalAction::SendLastOutputToAgent if action == WireKeyAction::Press => {
                if let Some(pane) = self.focused_pane {
                    self.start_agent_send(pane, None, None);
                }
            }
            LocalAction::SendReplyNotes if action == WireKeyAction::Press => {
                self.send_reply_notes(self.notes_pane(self.focused_pane));
            }
            LocalAction::ReviewReplyNotes if action == WireKeyAction::Press => {
                self.review_reply_notes(self.notes_pane(self.focused_pane));
            }
            LocalAction::ClearReplyNotes if action == WireKeyAction::Press => {
                self.clear_reply_notes(self.notes_pane(self.focused_pane));
            }
            LocalAction::YankLastOutput if action == WireKeyAction::Press => {
                if let Some(pane) = self.focused_pane {
                    self.send(&ClientMsg::QueryCommandOutput {
                        pane,
                        at_row: None,
                        yank: true,
                        source: WireBlockSource::Any,
                    });
                }
            }
            LocalAction::SelectLastOutput if action == WireKeyAction::Press => {
                if let Some(pane) = self.focused_pane {
                    self.send(&ClientMsg::QueryCommandOutput {
                        pane,
                        at_row: None,
                        yank: false,
                        source: WireBlockSource::Any,
                    });
                }
            }
            LocalAction::OutputHistory if action == WireKeyAction::Press => {
                if let Some(pane) = self.focused_pane {
                    self.mouse_drag = None;
                    self.request(
                        WireRequest::ListCommandOutputs { pane },
                        PendingRequest::ListOutputs { pane },
                    );
                }
            }
            LocalAction::NewTab if action == WireKeyAction::Press => {
                self.send(&ClientMsg::NewTab {
                    session: None,
                    name: None,
                    cwd: None,
                    command: None,
                    focus: true,
                });
            }
            LocalAction::NextTab if action == WireKeyAction::Press => {
                self.select_relative_tab(1);
            }
            LocalAction::PrevTab if action == WireKeyAction::Press => {
                self.select_relative_tab(-1);
            }
            LocalAction::SelectTab {
                index,
                create_if_missing,
            } if action == WireKeyAction::Press => {
                self.send(&ClientMsg::SelectTab {
                    session: None,
                    index,
                    create_if_missing,
                });
            }
            LocalAction::Split(axis) if action == WireKeyAction::Press => {
                self.send(&ClientMsg::SplitPane {
                    session: None,
                    pane: None,
                    axis,
                    ratio: 0.5,
                    cwd: None,
                    command: None,
                    focus: true,
                });
            }
            LocalAction::ClosePane if action == WireKeyAction::Press => {
                if let Some(pane) = self.focused_pane {
                    let shown = self.servers.shown;
                    self.request_close(shown, CloseTarget::Pane(pane));
                }
            }
            LocalAction::ToggleZoom if action == WireKeyAction::Press => {
                self.send(&ClientMsg::ToggleZoom { session: None });
            }
            LocalAction::StartRenameTab if action == WireKeyAction::Press => {
                if let Some(layout) = self.layout.as_ref() {
                    let cur_name = layout
                        .tabs
                        .iter()
                        .find(|t| t.id == layout.active_tab)
                        .map(|t| t.name.clone())
                        .unwrap_or_default();
                    self.rename_tab = Some((layout.active_tab, cur_name));
                    self.request_redraw();
                }
            }
            // A repeat is only for a program that takes the key.
            LocalAction::FocusDir(dir)
                if action == WireKeyAction::Press
                    || (action == WireKeyAction::Repeat && passthrough.is_some()) =>
            {
                let try_sidebar = action == WireKeyAction::Press
                    && dir == Direction::Left
                    && self.sidebar.open
                    && !self.has_floating_popup();
                self.pending_focus_moves.push_back(try_sidebar);
                self.send(&ClientMsg::FocusDirection {
                    session: None,
                    dir,
                    passthrough,
                });
            }
            LocalAction::LastPane if action == WireKeyAction::Press => self.focus_last_pane(),
            LocalAction::ResizeDir(dir) => {
                self.send(&ClientMsg::ResizePane {
                    session: None,
                    // The daemon knows that a popup has the focus.
                    pane: self.focused_pane.filter(|_| !self.has_floating_popup()),
                    dir,
                    delta: 0.05,
                    passthrough,
                });
            }
            LocalAction::TogglePopup if action == WireKeyAction::Press => {
                if let Some(popup) = self
                    .layout
                    .as_ref()
                    .and_then(|l| l.panes.iter().find(|p| p.floating).map(|p| p.pane))
                {
                    self.request_close(self.servers.shown, CloseTarget::Pane(popup));
                } else {
                    self.send(&ClientMsg::OpenPopup {
                        session: None,
                        width_pct: 85,
                        height_pct: 80,
                        cwd: None,
                        command: None,
                    });
                }
            }
            LocalAction::FontIncrease => {
                self.apply_font_zoom(self.font_size_offset_pt + FONT_ZOOM_STEP_PT);
            }
            LocalAction::FontDecrease => {
                self.apply_font_zoom(self.font_size_offset_pt - FONT_ZOOM_STEP_PT);
            }
            LocalAction::FontReset if action == WireKeyAction::Press => {
                self.apply_font_zoom(0.0);
            }
            LocalAction::ReloadConfig if action == WireKeyAction::Press => {
                self.reload_config(None);
            }
            LocalAction::EnterCopyMode if action == WireKeyAction::Press => {
                if let Some(pane) = self.focused_pane
                    && self.copy_mode.as_ref().is_none_or(|cm| cm.pane != pane)
                    && let Some(frame) = self.frames.get(&pane)
                {
                    let sb = self.pane_scrollbar(pane, frame);
                    self.mouse_drag = None;
                    self.copy_mode = Some(CopyMode::enter(pane, frame, sb));
                    self.request_redraw();
                }
            }
            LocalAction::EnterCopyModeMoving(dir) if action == WireKeyAction::Press => {
                if let Some(pane) = self.focused_pane
                    && let Some(frame) = self.frames.get(&pane).cloned()
                {
                    let sb = self.pane_scrollbar(pane, &frame);
                    self.mouse_drag = None;
                    let cmd = if let Some(cm) = self.copy_mode.as_mut().filter(|cm| cm.pane == pane)
                    {
                        cm.step(dir, &frame, sb)
                    } else {
                        let mut cm = CopyMode::enter(pane, &frame, sb);
                        let cmd = cm.step(dir, &frame, sb);
                        self.copy_mode = Some(cm);
                        cmd
                    };
                    self.request_redraw();
                    self.execute_copy_command(pane, cmd);
                }
            }
            LocalAction::StartFlash if action == WireKeyAction::Press => {
                if let Some(pane) = self.focused_pane
                    && let Some(frame) = self.frames.get(&pane)
                {
                    let sb = self.pane_scrollbar(pane, frame);
                    let peers = flash_peers(self.layout.as_ref(), &self.frames, pane);
                    let scope = self.config.flash.scope;
                    self.mouse_drag = None;
                    if let Some(cm) = self.copy_mode.as_mut().filter(|cm| cm.pane == pane) {
                        cm.start_flash(frame, sb, scope, &peers);
                    } else {
                        self.copy_mode =
                            Some(CopyMode::enter_with_flash(pane, frame, sb, scope, &peers));
                    }
                    self.request_redraw();
                }
            }
            LocalAction::StartSearch if action == WireKeyAction::Press => {
                if let Some(pane) = self.focused_pane
                    && let Some(frame) = self.frames.get(&pane)
                {
                    let sb = self.pane_scrollbar(pane, frame);
                    self.mouse_drag = None;
                    if let Some(cm) = self.copy_mode.as_mut().filter(|cm| cm.pane == pane) {
                        cm.start_search(true);
                    } else {
                        self.copy_mode = Some(CopyMode::enter_with_search(pane, frame, sb, true));
                    }
                    self.request_redraw();
                }
            }
            LocalAction::StartHints if action == WireKeyAction::Press => {
                if let Some(pane) = self.focused_pane
                    && let Some(frame) = self.frames.get(&pane)
                {
                    let sb = self.pane_scrollbar(pane, frame);
                    let peers = flash_peers(self.layout.as_ref(), &self.frames, pane);
                    let scope = self.config.flash.scope;
                    if let Some(cm) = self.copy_mode.as_mut().filter(|cm| cm.pane == pane) {
                        let used_scope = if cm.visual.is_some() {
                            iskra_config::FlashScope::Pane
                        } else {
                            scope
                        };
                        if !cm.start_hints(frame, sb, used_scope, &peers) {
                            let body = if used_scope == iskra_config::FlashScope::Window {
                                "No targets in this window"
                            } else {
                                "No targets in focused pane"
                            };
                            self.show_toast("Hints", body, Duration::from_millis(1200));
                        } else {
                            self.mouse_drag = None;
                            self.request_redraw();
                        }
                    } else {
                        let cm = CopyMode::enter_with_hints(pane, frame, sb, scope, &peers);
                        if cm.flash.as_ref().is_some_and(|fl| fl.targets.is_empty()) {
                            let body = if cm.flash_spans_window() {
                                "No targets in this window"
                            } else {
                                "No targets in focused pane"
                            };
                            self.show_toast("Hints", body, Duration::from_millis(1200));
                        } else {
                            self.mouse_drag = None;
                            self.copy_mode = Some(cm);
                            self.request_redraw();
                        }
                    }
                }
            }
            LocalAction::ToggleTimeMarks if action == WireKeyAction::Press => {
                self.toggle_time_marks();
            }
            LocalAction::ToggleSidebar if action == WireKeyAction::Press => {
                self.toggle_sidebar();
            }
            LocalAction::CloseSidebar if action == WireKeyAction::Press => {
                if self.sidebar.open {
                    self.toggle_sidebar();
                }
            }
            LocalAction::NextAttention if action == WireKeyAction::Press => {
                self.start_attention_jump();
            }
            LocalAction::OpenInbox if action == WireKeyAction::Press => {
                self.open_inbox();
            }
            LocalAction::FocusSidebar if action == WireKeyAction::Press => {
                if !(self.has_live_session() && self.has_floating_popup()) {
                    self.copy_mode = None;
                    self.mouse_drag = None;
                    let was_open = self.sidebar.open;
                    self.sidebar.focus_dock(&self.session_name);
                    self.sync_overview_subscription();
                    if !was_open && self.has_live_session() {
                        self.send_resize();
                    }
                    self.request_redraw();
                }
            }
            LocalAction::SessionSwitcher if action == WireKeyAction::Press => {
                self.sidebar.open_switcher(&self.session_name);
                self.sync_overview_subscription();
                for id in self.servers.up() {
                    self.send_to(id, &ClientMsg::GetOverview);
                }
                self.request_redraw();
            }
            LocalAction::OpenProject if action == WireKeyAction::Press => {
                self.mouse_drag = None;
                let server = self.servers.shown;
                if self.project_list_pending == Some(server) {
                    // Its picker opens once the scan is done.
                } else if self.servers.get(server).is_some_and(|s| s.is_up()) {
                    self.project_list_pending = Some(server);
                    self.effects.push(PlatformEffect::ListProjects { server });
                } else {
                    let label = self
                        .servers
                        .get(server)
                        .map_or_else(String::new, |s| s.label().to_string());
                    self.show_toast(
                        "Not connected",
                        format!("{label} is not connected"),
                        Duration::from_secs(3),
                    );
                }
            }
            LocalAction::ConnectHost if action == WireKeyAction::Press => {
                self.mouse_drag = None;
                self.replace_modal(UiModal::connect_host_input());
            }
            LocalAction::DisconnectHost if action == WireKeyAction::Press => {
                let hosts: Vec<(ServerId, String, String)> = self
                    .servers
                    .iter()
                    .filter(|s| s.id != ServerId::HOME)
                    .map(|s| {
                        let state = match (s.id == self.servers.shown, s.status()) {
                            (true, _) => "shown".to_string(),
                            (false, Some(status)) => status,
                            (false, None) => "connected".to_string(),
                        };
                        (s.id, s.label().to_string(), state)
                    })
                    .collect();
                if hosts.is_empty() {
                    self.show_toast(
                        "Disconnect host",
                        "this window shows no other host",
                        Duration::from_secs(2),
                    );
                } else {
                    self.mouse_drag = None;
                    self.replace_modal(UiModal::disconnect_host_picker(&hosts));
                }
            }
            LocalAction::SetSessionCwd if action == WireKeyAction::Press => {
                let server = self.servers.shown;
                self.request(
                    WireRequest::SetSessionCwd {
                        session: None,
                        cwd: iskra_proto::WireSessionCwd::FromPane(None),
                    },
                    PendingRequest::SetSessionCwd(server),
                );
            }
            LocalAction::CommandPalette if action == WireKeyAction::Press => {
                self.mouse_drag = None;
                let leader = self.keys.leader_label();
                self.replace_modal(UiModal::command_palette(&leader, &self.config));
            }
            LocalAction::ToastHistory if action == WireKeyAction::Press => {
                self.mouse_drag = None;
                self.open_toast_history();
            }
            LocalAction::CloseTab if action == WireKeyAction::Press => {
                if let Some(tab) = self.layout.as_ref().map(|l| l.active_tab) {
                    let shown = self.servers.shown;
                    self.request_close(shown, CloseTarget::Tab(tab));
                }
            }
            LocalAction::SwapPick if action == WireKeyAction::Press => {
                self.start_pane_pick();
            }
            LocalAction::Equalize if action == WireKeyAction::Press => {
                self.send(&ClientMsg::EqualizePanes {
                    session: None,
                    tab: None,
                });
            }
            LocalAction::SwapPane(dir)
                if action == WireKeyAction::Press && !self.has_floating_popup() =>
            {
                self.send(&ClientMsg::SwapPane {
                    session: None,
                    pane: self.focused_pane,
                    dir,
                });
            }
            LocalAction::RunCommand(index) if action == WireKeyAction::Press => {
                self.run_named_command(index);
            }
            LocalAction::RunLuaAction(index) if action == WireKeyAction::Press => {
                self.run_lua_action(index);
            }
            _ => {}
        }
    }

    /// Run the `[commands.*]` entry at `index` in a new pane of its own. The server starts it
    /// in the focused pane's directory and closes the pane when the command exits.
    fn run_named_command(&mut self, index: usize) {
        let Some(named) = self.config.commands.get(index) else {
            return;
        };
        let (argv, target) = (named.argv.clone(), named.target);
        self.spawn_command(argv, target);
    }

    /// The path under a cell of `pane` that a click opens in the editor.
    fn path_at(&self, pane: PaneId, row: u16, col: u16) -> Option<PressedPath> {
        let frame = self.frames.get(&pane)?;
        if let Some((col, _, _)) = flash::osc8_span_at(frame, row, col) {
            return Some(PressedPath::Linked { row, col });
        }
        flash::plain_path_at(frame, row, col).map(|(_, _, path)| PressedPath::Shown(path))
    }

    /// Open the path clicked in `pane` as `[open]` says.
    fn open_clicked_path(&mut self, pane: PaneId, path: PressedPath) {
        match path {
            PressedPath::Shown(location) => self.open_shown(open::OpenStart::new(location, pane)),
            PressedPath::Linked { row, col } => self.resolve_hyperlink(PendingHyperlink {
                pane,
                row,
                col,
                purpose: HyperlinkFor::Open,
            }),
        }
    }

    /// Start `argv` in a new pane where `target` says. The pane gets `ISKRA_SOURCE_PANE`, the pane
    /// that had the focus, so a script started from a key knows which pane it was started on.
    fn spawn_command(&mut self, argv: Vec<String>, target: CommandTarget) {
        let env: Vec<(String, String)> = self
            .focused_pane
            .map(|p| ("ISKRA_SOURCE_PANE".to_string(), p.0.to_string()))
            .into_iter()
            .collect();
        let command = Some(argv);
        let request = match target {
            CommandTarget::Popup => WireRequest::OpenPopup {
                session: None,
                width_pct: 85,
                height_pct: 80,
                cwd: None,
                command,
                env,
            },
            CommandTarget::Split(axis) => WireRequest::SplitPane {
                session: None,
                pane: None,
                axis,
                ratio: 0.5,
                cwd: None,
                command,
                env,
                focus: true,
            },
            CommandTarget::Tab => WireRequest::NewTab {
                session: None,
                name: None,
                cwd: None,
                command,
                env,
                focus: true,
            },
        };
        self.request(request, PendingRequest::SpawnCommand(self.servers.shown));
    }

    /// Start a run of the Lua action at `index` of the config's `lua_actions` (ADR-0023).
    pub fn run_lua_action(&mut self, index: usize) {
        let Some(name) = self.config.lua_actions.get(index).map(|a| a.name.clone()) else {
            return;
        };
        let ctx = self.lua_action_context();
        let task = TaskId(self.next_lua_task);
        let step = match self.lua.as_mut() {
            Some(lua) if lua.waiting() >= MAX_WAITING_ACTIONS => {
                let body = format!("{MAX_WAITING_ACTIONS} are still waiting; `{name}` not started");
                self.show_toast("Lua actions busy", body, Duration::from_secs(3));
                return;
            }
            Some(lua) => lua.start(task, &name, &ctx),
            None => return,
        };
        self.next_lua_task += 1;
        self.lua_task_server.insert(task, self.servers.shown);
        self.lua_step(task, step);
    }

    /// Where an action starts: this window's session, active tab and focused pane.
    fn lua_action_context(&self) -> ActionContext {
        let Some(layout) = self.layout.as_ref() else {
            return ActionContext::default();
        };
        let tab = layout
            .tabs
            .iter()
            .find(|t| t.id == layout.active_tab)
            .map(|t| (t.id.0, t.index, t.name.clone()));
        let pane = layout
            .panes
            .iter()
            .find(|p| p.pane == layout.focused_pane)
            .map(|p| PaneInfo {
                id: p.pane.0,
                title: p.title.clone(),
                cwd: p.cwd.clone(),
                foreground: p.process.clone(),
                agent: p.agent.clone(),
            })
            .or_else(|| {
                Some(PaneInfo {
                    id: layout.focused_pane.0,
                    ..PaneInfo::default()
                })
            });
        ActionContext {
            session: Some((layout.session.0, layout.session_name.clone())),
            session_cwd: layout.session_cwd.clone(),
            tab,
            pane,
        }
    }

    /// A run of an action got to `step`: carry out what it asked of the window, then what it
    /// waits for.
    fn lua_step(&mut self, task: TaskId, step: Step) {
        let generation = self.lua_generation;
        // A run acts on the server that was shown when it started, also after the window moved
        // on, and ends once it asks anything of a server that is lost: every run gets one when it
        // starts, and it is taken away only then (ADR-0029, point 15).
        let server = self.lua_task_server.get(&task).copied();
        let mut lost = false;
        let commands = self
            .lua
            .as_mut()
            .map(LuaRuntime::take_commands)
            .unwrap_or_default();
        for command in commands {
            let for_server = matches!(
                command,
                WindowCommand::SetTheme { .. }
                    | WindowCommand::ResetTheme
                    | WindowCommand::SwitchSession { .. }
            );
            if for_server && server.is_none() {
                lost = true;
                continue;
            }
            self.apply_window_command(server.unwrap_or(self.servers.shown), command);
            // A command reloaded the config: stop running commands from the replaced state.
            if self.lua_generation != generation {
                return;
            }
        }
        if self
            .lua
            .as_ref()
            .is_some_and(LuaRuntime::take_handlers_changed)
        {
            self.sync_lua_event_subscriptions();
        }
        let asks = matches!(
            step,
            Step::Waiting(HostRequest::Open(_) | HostRequest::Server(_))
        );
        let Some(server) = server.or((!lost && !asks).then_some(self.servers.shown)) else {
            return self.end_lua_run(task, "its host is gone".to_string());
        };
        match step {
            Step::Finished => {
                self.lua_task_server.remove(&task);
            }
            Step::Opened(outcome) => {
                self.lua_task_server.remove(&task);
                self.opener_decided(task, Ok(outcome));
            }
            Step::Failed(message) if self.open_lua_tasks.contains_key(&task) => {
                self.lua_task_server.remove(&task);
                eprintln!("iskra-gui: Lua opener error: {message}");
                self.opener_decided(task, Err(message));
            }
            Step::Failed(message) => {
                self.lua_task_server.remove(&task);
                eprintln!("iskra-gui: Lua error: {message}");
                self.show_toast("Lua error", message, Duration::from_secs(5));
            }
            Step::Waiting(HostRequest::Open(req)) => {
                self.lua_open(task, server, req);
            }
            Step::Waiting(HostRequest::Server(mut request)) => {
                // A server knows no session of a window that moved on: the one it had there.
                if server != self.servers.shown
                    && let Some(left) = self.servers.get(server).and_then(|s| s.last_session_id)
                {
                    use_session(&mut request, left);
                }
                let id = self.new_request_id(server);
                let sent = match self.servers.client_mut(server) {
                    Some(client) => client
                        .send(&ClientMsg::Request { id, request })
                        .map_err(|e| e.to_string()),
                    None => Err("its host is gone".to_string()),
                };
                match sent {
                    Ok(()) => {
                        self.pending_requests.insert(id, PendingRequest::Lua(task));
                    }
                    Err(err) => self.end_lua_run(task, err),
                }
            }
            Step::Waiting(HostRequest::Prompt(prompt)) => {
                self.lua_prompts.push(task);
                let prompt = UiModal::prompt(ModalOrigin::Lua(task), prompt, &self.search_from());
                if self.modal.is_some() {
                    // Two runs that ask until they get an answer would replace each other forever.
                    self.lua_prompt_queue.push_back((task, prompt));
                } else {
                    self.open_prompt(prompt);
                }
            }
            Step::Waiting(
                HostRequest::Wait(_)
                | HostRequest::OpenEvents(_)
                | HostRequest::NextEvent { .. }
                | HostRequest::CloseEvents { .. },
            ) => {
                let only = "wait() and events() are only available in `iskra do` scripts";
                self.end_lua_run(task, only.to_string());
            }
        }
    }

    /// Stop a run of an action that cannot go on, and say why.
    fn end_lua_run(&mut self, task: TaskId, why: String) {
        self.lua_task_server.remove(&task);
        if let Some(lua) = self.lua.as_mut() {
            lua.cancel(task);
        }
        // An opener's open ends with it: whoever waits for that open is told why.
        if self.open_lua_tasks.contains_key(&task) {
            eprintln!("iskra-gui: Lua opener error: {why}");
            return self.opener_decided(task, Err(why));
        }
        self.show_toast("Lua error", why, Duration::from_secs(5));
    }

    /// Until when the user counts as being in the middle of a line, if they are.
    fn typing_until(&self) -> Option<Instant> {
        let until = self.typed_at? + TYPING_PAUSE;
        (Instant::now() < until).then_some(until)
    }

    /// Show a prompt someone waits on (`iskra input`/`pick`, a Lua action) over whatever the
    /// window was doing; a modal it replaces is answered as cancelled.
    fn open_prompt(&mut self, modal: UiModal) {
        self.show_overlay = false;
        self.rename_tab = None;
        self.pane_pick = None;
        self.agent_send = None;
        self.copy_mode = None;
        self.sidebar.focus_pane();
        self.sync_overview_subscription();
        self.mouse_drag = None;
        self.replace_modal(modal);
    }

    /// Resume a run of an action with the answer it waited for.
    fn resume_lua(&mut self, task: TaskId, resume: Resume) {
        if let Some(step) = self.lua.as_mut().map(|lua| lua.resume(task, resume)) {
            self.lua_step(task, step);
        }
    }

    /// A modal closed without an answer (`reason`): tell whoever waits on it.
    fn modal_dropped(&mut self, origin: ModalOrigin, reason: &str) {
        let cancelled = WireUiPromptResult::Cancelled {
            reason: reason.to_string(),
        };
        match origin {
            ModalOrigin::Remote(id) => {
                self.send(&ClientMsg::RespondUiPrompt {
                    id,
                    result: cancelled,
                });
            }
            ModalOrigin::Lua(task) => self.answer_lua_prompt(task, cancelled),
            _ => {}
        }
    }

    /// Resume `task` with the answer to its prompt, if it still waits for one.
    fn answer_lua_prompt(&mut self, task: TaskId, answer: WireUiPromptResult) {
        let before = self.lua_prompts.len();
        self.lua_prompts.retain(|&t| t != task);
        if self.lua_prompts.len() != before {
            self.resume_lua(task, Resume::Prompt(answer));
        }
    }

    /// Lua actions' prompts that something else closed or replaced answer `nil`. Run once per
    /// loop iteration.
    fn sync_lua_prompts(&mut self) {
        let shown = match self.modal.as_ref().map(|m| &m.origin) {
            Some(ModalOrigin::Lua(task)) => Some(*task),
            _ => None,
        };
        let closed: Vec<TaskId> = self
            .lua_prompts
            .iter()
            .copied()
            .filter(|&t| Some(t) != shown && !self.lua_prompt_queue.iter().any(|(q, _)| *q == t))
            .collect();
        for task in closed {
            self.modal_dropped(ModalOrigin::Lua(task), "closed");
        }
        if self.modal.is_none()
            && let Some(aside) = self.modal_aside.take()
        {
            self.modal = Some(aside);
            self.request_redraw();
        }
        while self.modal.is_none()
            && let Some((task, prompt)) = self.lua_prompt_queue.pop_front()
        {
            if self.lua_prompts.contains(&task) {
                self.open_prompt(prompt);
            }
        }
    }

    /// The config loaded again: its new Lua state replaces the old one, whose runs end, and
    /// what actions changed about the window goes back to the config's.
    fn replace_lua(&mut self, runtime: Option<LuaRuntime>) {
        let prev_session = self
            .layout
            .as_ref()
            .map(|l| (l.session.0, l.session_name.clone()))
            .or_else(|| self.lua.as_ref().and_then(LuaRuntime::window_session));
        if let Some(rt) = runtime.as_ref()
            && let Some(sess) = prev_session
        {
            rt.set_window_session(Some(sess));
        }
        self.lua = runtime;
        self.lua_generation += 1;
        // Opens waiting on an opener of the replaced state end with it.
        let deciding: Vec<(TaskId, u64)> = self.open_lua_tasks.drain().collect();
        self.open_task_depth.clear();
        for (_, flow_id) in deciding {
            self.open_failed(flow_id, "the config was reloaded".to_string());
        }
        self.pending_requests
            .retain(|_, r| !matches!(r, PendingRequest::Lua(_)));
        self.lua_task_server.clear();
        self.lua_prompts.clear();
        self.lua_prompt_queue.clear();
        if matches!(
            self.modal.as_ref().map(|m| &m.origin),
            Some(ModalOrigin::Lua(_))
        ) {
            self.modal = None;
        }
        // The global theme is the reload's to send, along with the config's.
        self.clear_lua_themes();
        // The reload brings the config's theme, chrome and shader back.
        self.window_override = WindowOverride::default();
        self.sync_lua_event_subscriptions();
    }

    /// Keep each server's `SubscribeEvents` filters matched to our baseline, plus `iskra.on(...)`
    /// on the shown server.
    fn sync_lua_event_subscriptions(&mut self) {
        self.sync_event_subscriptions();
    }

    /// Guardrail against runaway event storms (e.g. `layout.changed` triggering `split()`).
    fn allow_lua_event_dispatch(&mut self) -> bool {
        const MAX_EVENTS_PER_SEC: u32 = 64;
        let now = Instant::now();
        if now.duration_since(self.lua_event_burst.0) >= Duration::from_secs(1) {
            self.lua_event_burst = (now, 0);
        }
        let waiting = self.lua.as_ref().map_or(0, LuaRuntime::waiting);
        if waiting >= MAX_WAITING_ACTIONS || self.lua_event_burst.1 >= MAX_EVENTS_PER_SEC {
            let warn = self
                .lua_event_busy_toast_at
                .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(3));
            if warn {
                self.lua_event_busy_toast_at = Some(now);
                self.show_toast(
                    "Lua events busy",
                    "Dropping excess Lua event handler runs (check for a feedback loop)",
                    Duration::from_secs(3),
                );
            }
            return false;
        }
        self.lua_event_burst.1 += 1;
        true
    }

    /// Dispatch a server event to matching `iskra.on(...)` handlers.
    fn dispatch_lua_server_event(&mut self, ev: &WireEvent) {
        let Some(handlers) = self
            .lua
            .as_ref()
            .map(|lua| lua.matching_server_handlers(ev.kind.event_name()))
            .filter(|h| !h.is_empty())
        else {
            return;
        };
        let generation = self.lua_generation;
        for handler_id in handlers {
            if self.lua_generation != generation {
                break;
            }
            if !self.allow_lua_event_dispatch() {
                break;
            }
            let task = TaskId(self.next_lua_task);
            self.next_lua_task += 1;
            self.lua_task_server.insert(task, self.servers.shown);
            if let Some(step) = self
                .lua
                .as_mut()
                .map(|lua| lua.start_server_event(task, handler_id, ev))
            {
                self.lua_step(task, step);
            }
        }
    }

    /// Dispatch a client-local event (`session.attached`, `window.*`).
    fn dispatch_lua_local_event(&mut self, ev: &LocalEvent) {
        let Some(handlers) = self
            .lua
            .as_ref()
            .map(|lua| lua.matching_local_handlers(ev.event_name()))
            .filter(|h| !h.is_empty())
        else {
            return;
        };
        let generation = self.lua_generation;
        for handler_id in handlers {
            if self.lua_generation != generation {
                break;
            }
            if !self.allow_lua_event_dispatch() {
                break;
            }
            let task = TaskId(self.next_lua_task);
            self.next_lua_task += 1;
            self.lua_task_server.insert(task, self.servers.shown);
            if let Some(step) = self
                .lua
                .as_mut()
                .map(|lua| lua.start_local_event(task, handler_id, ev))
            {
                self.lua_step(task, step);
            }
        }
    }

    /// Carry out a change to the window a Lua action asked for (`iskra.window.*`), scoped to
    /// `task_server`, the server that was shown when the Lua run started (ADR-0029, point 15).
    fn apply_window_command(&mut self, task_server: ServerId, command: WindowCommand) {
        match command {
            WindowCommand::Toast {
                title,
                body,
                duration,
            } => self.show_toast(title, body, duration),
            WindowCommand::SetTheme { palette, scope } => {
                // The session the run sees: the last one the window showed on its server.
                let session = self
                    .servers
                    .get(task_server)
                    .and_then(|s| Some((s.last_session_id?, s.last_session.clone()?)));
                let theme = Some(palette.to_wire());
                match (scope, session) {
                    (ThemeScope::Global, session) => {
                        // It has to reach the panes of a session this window gave its own theme.
                        if let Some((id, _)) = session
                            && let Some(name) = self.themes.clear_session(task_server, id)
                        {
                            self.clear_session_theme(task_server, name);
                        }
                        self.themes.set_global(task_server, palette);
                        let session = None;
                        self.send_to(task_server, &ClientMsg::SetTheme { session, theme });
                    }
                    (ThemeScope::Session, Some((id, name))) => {
                        self.themes
                            .set_session(task_server, id, name.clone(), palette);
                        let session = Some(name);
                        self.send_to(task_server, &ClientMsg::SetTheme { session, theme });
                    }
                    (ThemeScope::Session, None) => {}
                }
                self.refresh_theme();
                self.request_redraw();
            }
            WindowCommand::ResetTheme => {
                // An earlier window or `iskra theme` may have given the session its theme.
                let shown = self.servers.get(task_server);
                if let Some(session) = shown.and_then(|s| s.last_session.clone()) {
                    self.clear_session_theme(task_server, session);
                }
                let theme = self.config.wire_theme();
                for server in self.clear_lua_themes() {
                    self.send_to(
                        server,
                        &ClientMsg::SetTheme {
                            session: None,
                            theme: Some(theme.clone()),
                        },
                    );
                }
                self.refresh_theme();
                self.request_redraw();
            }
            WindowCommand::SetChrome(chrome) => {
                self.window_override.chrome = self.window_override.chrome.layered_with(&chrome);
                self.refresh_theme();
                self.request_redraw();
            }
            WindowCommand::ResetChrome => {
                self.window_override.chrome = ChromeOverrides::default();
                self.refresh_theme();
                self.request_redraw();
            }
            WindowCommand::SetShader(path) => {
                self.window_override.shader = Some(path);
                self.load_custom_shader();
            }
            WindowCommand::ResetShader => {
                if self.window_override.shader.take().is_some() {
                    self.load_custom_shader();
                }
            }
            WindowCommand::SwitchSession {
                session,
                create,
                cwd,
            } => {
                self.show_session_on(task_server, session, create, cwd, None);
            }
            WindowCommand::Run(action) => {
                if let Some(local) = config_action_to_local(action) {
                    self.dispatch_local_action(local, WireKeyAction::Press);
                }
            }
        }
    }

    pub fn paste_into_modal(&mut self) {
        self.effects
            .push(PlatformEffect::RequestPaste(PasteTarget::Modal));
    }

    pub fn paste_from_clipboard(&mut self) {
        if !self.has_live_session() {
            return;
        }
        if self
            .copy_mode
            .as_ref()
            .is_some_and(CopyMode::takes_search_text)
        {
            self.effects
                .push(PlatformEffect::RequestPaste(PasteTarget::Search));
            return;
        }
        if let Some(pane) = self.focused_pane {
            if self.copy_mode.take().is_some() {
                self.mouse_drag = None;
                self.request_redraw();
            }
            let server = self.servers.shown;
            self.effects
                .push(PlatformEffect::RequestPaste(PasteTarget::Pane(
                    server, pane,
                )));
        }
    }

    /// What the clipboard held, asked for with `PlatformEffect::RequestPaste`, has arrived.
    /// Files of this machine pasted into a server on another, and an image pasted anywhere, are
    /// first made files where that server's programs can read them (ADR-0032).
    pub fn on_paste(&mut self, target: PasteTarget, pasted: Pasted) {
        let server = match target {
            PasteTarget::Pane(server, _) => server,
            PasteTarget::Modal | PasteTarget::Search => self.servers.shown,
        };
        let host = self.servers.get(server).and_then(|s| s.host.clone());
        let image = matches!(pasted, Pasted::Image(_));
        let needs_staging = match &pasted {
            Pasted::Image(_) => true,
            Pasted::Text(_) => false,
            Pasted::UriList(list) => host.is_some() && crate::pasted::has_local_files(list),
        };
        if !needs_staging {
            let paste = pasted.into_text();
            if !paste.text.is_empty()
                && let Err(e) = self.paste_into(target, paste.text)
            {
                self.show_toast("Not pasted", e, Duration::from_secs(4));
            }
            return;
        }
        let PasteTarget::Pane(server, pane) = target else {
            // The prompt may be gone, or another one open, by the time a copy is done.
            match host {
                Some(host) if !image => self.show_toast(
                    "Files not pasted",
                    format!("They are on this machine, not on {host}"),
                    Duration::from_secs(4),
                ),
                _ => self.show_toast(
                    "Image not pasted",
                    "A prompt takes text only",
                    Duration::from_secs(4),
                ),
            }
            return;
        };
        if self.runner(server).is_none()
            || (server == self.servers.shown && !self.has_live_session())
        {
            return;
        }
        if let Some(host) = host {
            let what = if image { "the image" } else { "files" };
            self.show_toast(
                format!("Copying {what} to {host}…"),
                "The path is pasted when it is there",
                Duration::from_secs(4),
            );
        }
        self.effects.push(PlatformEffect::StagePaste {
            server,
            pane,
            pasted,
        });
    }

    /// `PlatformEffect::StagePaste` is done: paste where the files are now, or say what failed.
    pub fn paste_staged(&mut self, server: ServerId, pane: PaneId, staged: Result<String, String>) {
        let failed = match staged {
            Ok(text) => self.paste_into(PasteTarget::Pane(server, pane), text),
            Err(e) => Err(e),
        };
        if let Err(e) = failed {
            self.show_toast("Files not pasted", e, Duration::from_secs(8));
        }
    }

    /// Paste `text`, or say why it did not reach the pane. One that is too long is not cut: a part
    /// of it could do harm. A prompt or a search that is gone by now takes nothing.
    fn paste_into(&mut self, target: PasteTarget, text: String) -> Result<(), String> {
        let gone = || Err("The connection to the pane is gone".to_string());
        match target {
            PasteTarget::Pane(..) if text.len() > MAX_PASTE_BYTES => {
                return Err(format!("It is longer than {} MiB", MAX_PASTE_BYTES >> 20));
            }
            // Into the pane it was asked for, on its server, even if the window shows another
            // by now; nowhere if that server is gone or waiting to reattach.
            PasteTarget::Pane(server, pane) => {
                if server == self.servers.shown {
                    if !self.has_live_session() {
                        return gone();
                    }
                    self.sync_held_view();
                }
                if !self.send_to(server, &ClientMsg::Paste { pane, text }) {
                    return gone();
                }
                self.flush_now(server);
            }
            PasteTarget::Modal => {
                if self.modal.as_mut().is_some_and(|m| m.paste_text(&text)) {
                    self.ask_history();
                    self.request_redraw();
                }
            }
            PasteTarget::Search => {
                if let Some((pane, cmd)) = self
                    .copy_mode
                    .as_mut()
                    .filter(|cm| cm.takes_search_text())
                    .map(|cm| (cm.pane, cm.paste_into_search(&text)))
                {
                    self.execute_copy_command(pane, cmd);
                }
            }
        }
        Ok(())
    }

    /// Something was dropped on the window at this point, in logical surface coordinates. It is
    /// pasted into the pane under it, which takes the focus; with a prompt open, into the prompt.
    pub fn on_drop(&mut self, x: f64, y: f64, pasted: Pasted) {
        if self.modal.is_some() {
            return self.on_paste(PasteTarget::Modal, pasted);
        }
        if self.panes_covered() || !self.has_live_session() {
            return;
        }
        let scale = self.scale.factor();
        let px = x as f32 * scale;
        let py = y as f32 * scale - self.decorations().titlebar_h;
        let Some(pane) = self.pane_at_physical(px, py).or(self.focused_pane) else {
            return;
        };
        if self.focused_pane != Some(pane) {
            self.send_focus_pane(pane);
        }
        let server = self.servers.shown;
        self.on_paste(PasteTarget::Pane(server, pane), pasted);
    }

    /// Tell the program that got the press of `button` that it was let go at this point of the
    /// scene. False when no program holds it.
    fn release_in_program(&mut self, button: PointerButton, px: f32, py: f32, mods: u16) -> bool {
        let Some((wire, bit)) = button_to_wire(button) else {
            return false;
        };
        if self.pointer_buttons_down & bit == 0 {
            return false;
        }
        self.pointer_buttons_down &= !bit;
        let target = self
            .mouse_captured_pane
            .or_else(|| self.pane_at_physical(px, py));
        if self.pointer_buttons_down == 0 {
            self.mouse_captured_pane = None;
        }
        if let Some(pane) = target
            && let Some((lx, ly, _, _)) = self.cell_in_pane_clamped(pane, px, py)
        {
            if self.debug_mouse {
                eprintln!(
                    "[iskra:mouse] Release btn={button:?} pane={} pos=({lx:.1},{ly:.1})",
                    pane.0
                );
            }
            let (x_px, y_px) = self.mouse_px_in_layout_space(pane, lx, ly);
            self.send(&ClientMsg::MouseInput {
                pane,
                event: WireMouseEvent {
                    action: WireMouseAction::Release,
                    button: Some(wire),
                    mods,
                    x_px,
                    y_px,
                    any_button_pressed: self.pointer_buttons_down != 0,
                },
            });
        }
        true
    }

    /// The pointer went elsewhere, and with it every release that was to come.
    fn release_held_buttons(&mut self, mods: u16) {
        if let Some((px, surface_y)) = self.last_pointer_pos
            && self.has_live_session()
        {
            let py = surface_y - self.decorations().titlebar_h;
            for button in [
                PointerButton::Left,
                PointerButton::Middle,
                PointerButton::Right,
            ] {
                self.release_in_program(button, px, py, mods);
            }
        }
        self.pointer_buttons_down = 0;
        self.mouse_captured_pane = None;
        self.mouse_drag = None;
        self.pressed_path = None;
        if let Some(ref mut pick) = self.pane_pick
            && pick.drag.take().is_some()
        {
            self.request_redraw();
        }
    }

    /// One pointer event. Positions arrive in logical surface coordinates.
    pub fn on_pointer(&mut self, ev: &PointerInput) {
        let scale = self.scale.factor();
        let mods_bits = translate_mods(&self.modifiers).0;
        let px = ev.x as f32 * scale;
        let surface_y = ev.y as f32 * scale;
        if ev.kind == PointerKind::Leave {
            self.release_held_buttons(mods_bits);
        }
        if self.handle_decoration_pointer(ev, px, surface_y) {
            return;
        }
        // Everything below works in scene space, which starts under the title bar.
        let py = surface_y - self.decorations().titlebar_h;
        match ev.kind {
            PointerKind::Press(button) => {
                if self.show_overlay {
                    if matches!(
                        button,
                        PointerButton::Left | PointerButton::Right | PointerButton::Middle
                    ) {
                        self.show_overlay = false;
                        self.request_redraw();
                    }
                    return;
                }
                if self.modal.is_some() {
                    if button == PointerButton::Left {
                        if let Some(filtered_pos) = self
                            .modal_rows
                            .iter()
                            .find(|h| px >= h.x0 && px <= h.x1 && py >= h.y0 && py <= h.y1)
                            .map(|h| h.filtered_pos)
                        {
                            if let Some(outcome) = self
                                .modal
                                .as_mut()
                                .map(|m| m.handle_row_click(filtered_pos))
                            {
                                self.complete_modal_outcome(outcome);
                            }
                        } else if !self.modal_bounds.contains(px, py)
                            && let Some(m) = self.modal.as_ref()
                        {
                            let origin = m.origin.clone();
                            self.complete_modal_outcome(ModalOutcome::Cancelled {
                                origin,
                                reason: "closed",
                            });
                        }
                    }
                    return;
                }
                if self.inbox.is_some() {
                    if button == PointerButton::Left {
                        if let Some(idx) = self
                            .inbox_rows
                            .iter()
                            .find(|h| px >= h.x0 && px <= h.x1 && py >= h.y0 && py <= h.y1)
                            .map(|h| h.index)
                        {
                            if let Some(ref mut inbox) = self.inbox {
                                inbox.select_index(idx);
                            }
                            self.refresh_reply_preview(false);
                            self.request_redraw();
                        } else if !self.inbox_bounds.contains(px, py) {
                            self.close_inbox();
                        }
                    }
                    return;
                }
                if self.sidebar.switcher_open() {
                    if matches!(
                        button,
                        PointerButton::Left | PointerButton::Right | PointerButton::Middle
                    ) {
                        self.sidebar.focus_pane();
                        self.sync_overview_subscription();
                        self.request_redraw();
                    }
                    return;
                }
                if self.rename_tab.is_some() {
                    self.rename_tab = None;
                    self.request_redraw();
                }
                if self.pane_pick.is_some() {
                    // Left press on any tiled pane starts a click-or-drag; any other click cancels.
                    let hit = (button == PointerButton::Left)
                        .then(|| self.pane_at_physical(px, py))
                        .flatten()
                        .filter(|p| {
                            self.pane_pick
                                .as_ref()
                                .is_some_and(|pk| pk.is_draggable(*p))
                        });
                    if let Some(pane) = hit
                        && let Some(ref mut pick) = self.pane_pick
                    {
                        pick.begin_drag(pane, (px, py));
                    } else {
                        self.finish_pane_pick(None);
                    }
                    return;
                }
                let popup_open = self.has_live_session() && self.has_floating_popup();
                // Check bottom tab pills first on left click (blocked while a floating popup is open).
                if self.has_live_session()
                    && !popup_open
                    && button == PointerButton::Left
                    && let Some(hit) = self
                        .tab_hitboxes
                        .iter()
                        .find(|h| px >= h.x0 && px <= h.x1 && py >= h.y0 && py <= h.y1)
                {
                    self.mouse_drag = None;
                    self.copy_mode = None;
                    self.sidebar.focus_pane();
                    self.send(&ClientMsg::SelectTabById {
                        session: None,
                        tab: hit.id,
                    });
                    self.request_redraw();
                    return;
                }

                // Check collapsible Agent Sidebar rows on left click (blocked while a floating popup is open).
                if !popup_open
                    && button == PointerButton::Left
                    && let Some(target) = self
                        .sidebar_hitboxes
                        .iter()
                        .find(|h| px >= h.x0 && px <= h.x1 && py >= h.y0 && py <= h.y1)
                        .map(|h| h.target.clone())
                {
                    self.sidebar.focus_pane();
                    self.execute_sidebar_target(target);
                    return;
                }
                if !self.has_live_session() {
                    return;
                }
                self.leave_docked_sidebar();

                let Some((pane, lx, ly, row, col)) = self.pane_hit_at_physical(px, py) else {
                    return;
                };
                self.focus_pointed_pane(pane);

                // A left click with the link modifier held (Ctrl unless `[mouse] link_modifier`
                // says otherwise) opens an OSC 8 hyperlink or plain-text URL directly.
                if button == PointerButton::Left && self.link_modifier_held() {
                    if let Some((query_col, _, _)) = self
                        .frames
                        .get(&pane)
                        .and_then(|f| flash::osc8_span_at(f, row, col))
                    {
                        self.send(&ClientMsg::QueryHyperlink {
                            pane,
                            row,
                            col: query_col,
                            open: true,
                        });
                        return;
                    }
                    if let Some((_, _, url)) = self
                        .frames
                        .get(&pane)
                        .and_then(|f| flash::plain_url_at(f, row, col, &self.config.open))
                    {
                        self.open_clicked_link(pane, url);
                        return;
                    }
                }

                self.pressed_path = (button == PointerButton::Left && self.path_modifier_held())
                    .then(|| self.path_at(pane, row, col))
                    .flatten();
                let in_copy_mode = self.copy_mode.as_ref().is_some_and(|cm| cm.pane == pane);
                let app_wants_mouse =
                    !in_copy_mode && self.pressed_path.is_none() && self.program_takes_mouse(pane);
                if self.debug_mouse {
                    eprintln!(
                        "[iskra:mouse] Press btn={button:?} pane={} pos=({lx:.1},{ly:.1}) cell=({row},{col}) in_cm={in_copy_mode} app_mouse={app_wants_mouse} shift={}",
                        pane.0, self.modifiers.shift
                    );
                }

                if app_wants_mouse {
                    if let Some((wbtn, bit)) = button_to_wire(button) {
                        self.pointer_buttons_down |= bit;
                        self.mouse_captured_pane = Some(pane);
                        self.mouse_drag = None;
                        let (mx, my) = self.mouse_px_in_layout_space(pane, lx, ly);
                        self.send(&ClientMsg::MouseInput {
                            pane,
                            event: WireMouseEvent {
                                action: WireMouseAction::Press,
                                button: Some(wbtn),
                                mods: mods_bits,
                                x_px: mx,
                                y_px: my,
                                any_button_pressed: self.pointer_buttons_down != 0,
                            },
                        });
                    }
                } else if button == PointerButton::Left
                    && let Some(frame) = self.frames.get(&pane).cloned()
                {
                    let sb = self.pane_scrollbar(pane, &frame);
                    let abs_pos = (sb.offset + u64::from(row), col);
                    let now = Instant::now();
                    let click_count = match self.last_click {
                        Some((prev_t, prev_p, prev_r, prev_c, prev_n))
                            if prev_p == pane
                                && prev_r == abs_pos.0
                                && prev_c == abs_pos.1
                                && now.duration_since(prev_t) <= Duration::from_millis(350) =>
                        {
                            (prev_n % 3) + 1
                        }
                        _ => 1,
                    };
                    self.last_click = Some((now, pane, abs_pos.0, abs_pos.1, click_count));

                    if click_count == 1 {
                        if let Some(ref mut cm) = self.copy_mode
                            && cm.pane == pane
                        {
                            cm.cursor = abs_pos;
                            cm.visual = None;
                            cm.last_mouse_selection = None;
                            cm.flash = None;
                            cm.search.editing = false;
                            cm.entered_for_prompt = false;
                            self.request_redraw();
                        }
                        self.mouse_drag = Some(MouseDrag {
                            pane,
                            anchor: abs_pos,
                            mode: SelectionMode::Char,
                            active: false,
                            always_exit_on_release: false,
                        });
                    } else {
                        let mode = if click_count == 2 {
                            SelectionMode::Word
                        } else {
                            SelectionMode::Line
                        };
                        let cm = match self.copy_mode.as_mut().filter(|cm| cm.pane == pane) {
                            Some(cm) => cm,
                            None => self.copy_mode.insert(CopyMode::enter_at(pane, abs_pos)),
                        };
                        cm.start_mouse_selection(abs_pos, abs_pos, mode, &frame, sb);
                        self.mouse_drag = Some(MouseDrag {
                            pane,
                            anchor: abs_pos,
                            mode,
                            active: true,
                            always_exit_on_release: true,
                        });
                        self.request_redraw();
                    }
                }
            }
            PointerKind::Enter => {
                self.refresh_hovered_link();
            }
            PointerKind::Motion => {
                if self.panes_covered() || !self.has_live_session() {
                    return;
                }
                if self.pane_pick.is_some() {
                    if self.pane_pick.as_ref().is_some_and(|p| p.drag.is_some())
                        && let Some((panes, tab_area)) = self.tiled_pane_areas()
                    {
                        let threshold = 6.0 * scale;
                        let edge_band = 16.0 * scale;
                        let (became_active, changed) =
                            self.pane_pick.as_mut().map_or((false, false), |pick| {
                                pick.update_drag((px, py), &panes, tab_area, threshold, edge_band)
                            });
                        if became_active {
                            self.update_pointer_cursor();
                        }
                        if changed {
                            self.request_redraw();
                        }
                    }
                    return;
                }
                self.refresh_hovered_link();
                if let Some(pane) = self.mouse_captured_pane {
                    if let Some((lx, ly, _, _)) = self.cell_in_pane_clamped(pane, px, py) {
                        let (mx, my) = self.mouse_px_in_layout_space(pane, lx, ly);
                        self.send(&ClientMsg::MouseInput {
                            pane,
                            event: WireMouseEvent {
                                action: WireMouseAction::Motion,
                                button: active_button_from_mask(self.pointer_buttons_down),
                                mods: mods_bits,
                                x_px: mx,
                                y_px: my,
                                any_button_pressed: self.pointer_buttons_down != 0,
                            },
                        });
                    }
                } else if let Some(mut drag) = self.mouse_drag {
                    if let Some((_, _, row, col)) = self.cell_in_pane_clamped(drag.pane, px, py)
                        && let Some(frame) = self.frames.get(&drag.pane).cloned()
                    {
                        let sb = self.pane_scrollbar(drag.pane, &frame);
                        let abs_pos = (sb.offset + u64::from(row), col);
                        if !drag.active {
                            if abs_pos != drag.anchor {
                                drag.active = true;
                                self.mouse_drag = Some(drag);
                                let cm =
                                    match self.copy_mode.as_mut().filter(|cm| cm.pane == drag.pane)
                                    {
                                        Some(cm) => cm,
                                        None => self
                                            .copy_mode
                                            .insert(CopyMode::enter_at(drag.pane, drag.anchor)),
                                    };
                                cm.start_mouse_selection(
                                    drag.anchor,
                                    abs_pos,
                                    drag.mode,
                                    &frame,
                                    sb,
                                );
                                self.request_redraw();
                            }
                        } else if let Some(ref mut cm) = self.copy_mode
                            && cm.pane == drag.pane
                            && cm.cursor != abs_pos
                        {
                            cm.cursor = abs_pos;
                            self.request_redraw();
                        }
                    }
                } else if let Some((pane, lx, ly, _, _)) = self.pane_hit_at_physical(px, py)
                    && self.copy_mode.as_ref().is_none_or(|cm| cm.pane != pane)
                    && self.program_takes_mouse(pane)
                {
                    // Forward hover motion when app requested any-event tracking (mode 1003).
                    let (mx, my) = self.mouse_px_in_layout_space(pane, lx, ly);
                    self.send(&ClientMsg::MouseInput {
                        pane,
                        event: WireMouseEvent {
                            action: WireMouseAction::Motion,
                            button: None,
                            mods: mods_bits,
                            x_px: mx,
                            y_px: my,
                            any_button_pressed: false,
                        },
                    });
                }
            }
            PointerKind::Release(button) => {
                if !self.has_live_session() {
                    self.mouse_drag = None;
                    self.mouse_captured_pane = None;
                    self.pointer_buttons_down = 0;
                    return;
                }
                if self.pane_pick.is_some() {
                    if button == PointerButton::Left {
                        if self.pane_pick.as_ref().is_some_and(PanePick::is_dragging)
                            && let Some((panes, tab_area)) = self.tiled_pane_areas()
                            && let Some(ref mut pick) = self.pane_pick
                        {
                            pick.update_drag((px, py), &panes, tab_area, 6.0 * scale, 16.0 * scale);
                        }
                        if let Some(drag) = self.pane_pick.as_mut().and_then(|p| p.drag.take()) {
                            if drag.active {
                                self.finish_pane_drag(drag.pane, drag.drop);
                            } else {
                                let target = self
                                    .pane_pick
                                    .as_ref()
                                    .filter(|p| p.is_target(drag.pane))
                                    .map(|_| drag.pane);
                                self.finish_pane_pick(target);
                            }
                        }
                    }
                    return;
                }
                if self.release_in_program(button, px, py, mods_bits) {
                    // The program's, not a click or a selection of the window's own.
                } else if button == PointerButton::Left
                    && let Some(drag) = self.mouse_drag.take()
                {
                    let pressed_path = self.pressed_path.take();
                    if !drag.active {
                        if let Some(path) = pressed_path {
                            self.open_clicked_path(drag.pane, path);
                        }
                        return;
                    }
                    if let Some((_, _, row, col)) = self.cell_in_pane_clamped(drag.pane, px, py)
                        && let Some(frame) = self.frames.get(&drag.pane)
                    {
                        let sb = self.pane_scrollbar(drag.pane, frame);
                        if let Some(ref mut cm) = self.copy_mode
                            && cm.pane == drag.pane
                        {
                            cm.cursor = (sb.offset + u64::from(row), col);
                        }
                    }
                    let exit_cm =
                        drag.always_exit_on_release || self.config.copy_mode.exit_on_mouse_copy;
                    self.finish_mouse_copy(drag.pane, exit_cm);
                }
            }
            PointerKind::Axis {
                vertical,
                horizontal,
            } => {
                if self.show_overlay || self.pane_pick.is_some() {
                    return;
                }
                let v_steps = self.scroll_steps.1.add(vertical);
                let h_steps = self.scroll_steps.0.add(horizontal);
                if let Some(ref mut modal) = self.modal {
                    if modal.handle_scroll(v_steps) {
                        self.request_redraw();
                    }
                    return;
                }
                if let Some(ref mut inbox) = self.inbox {
                    if v_steps != 0 && !inbox.items.is_empty() {
                        let len = inbox.items.len() as isize;
                        let next =
                            (inbox.selected as isize + v_steps as isize).rem_euclid(len) as usize;
                        inbox.select_index(next);
                        self.refresh_reply_preview(false);
                        self.request_redraw();
                    }
                    return;
                }
                if self.sidebar.switcher_open() {
                    if v_steps != 0 {
                        let len = self.sidebar.visible_rows(&self.session_name).len();
                        if len > 0 {
                            let next = (self.sidebar.selected_idx as isize + v_steps as isize)
                                .rem_euclid(len as isize)
                                as usize;
                            self.sidebar.selected_idx = next;
                            self.request_redraw();
                        }
                    }
                    return;
                }
                if !self.has_live_session() {
                    return;
                }
                if let Some((pane, lx, ly, _, _)) = self.pane_hit_at_physical(px, py) {
                    let in_copy_mode = self.copy_mode.as_ref().is_some_and(|cm| cm.pane == pane);
                    let app_wants_mouse = !in_copy_mode && self.program_takes_mouse(pane);
                    // Only a program that takes the mouse scrolls sideways.
                    if v_steps != 0 || (app_wants_mouse && h_steps != 0) {
                        self.focus_scrolled_pane(pane);
                    }
                    if app_wants_mouse {
                        let (mx, my) = self.mouse_px_in_layout_space(pane, lx, ly);
                        if v_steps != 0 {
                            let wbtn = if v_steps < 0 {
                                WireMouseButton::WheelUp
                            } else {
                                WireMouseButton::WheelDown
                            };
                            for _ in 0..v_steps.unsigned_abs().min(5) {
                                self.send(&ClientMsg::MouseInput {
                                    pane,
                                    event: WireMouseEvent {
                                        action: WireMouseAction::Press,
                                        button: Some(wbtn),
                                        mods: mods_bits,
                                        x_px: mx,
                                        y_px: my,
                                        any_button_pressed: self.pointer_buttons_down != 0,
                                    },
                                });
                            }
                        }
                        if h_steps != 0 {
                            let wbtn = if h_steps < 0 {
                                WireMouseButton::WheelLeft
                            } else {
                                WireMouseButton::WheelRight
                            };
                            for _ in 0..h_steps.unsigned_abs().min(5) {
                                self.send(&ClientMsg::MouseInput {
                                    pane,
                                    event: WireMouseEvent {
                                        action: WireMouseAction::Press,
                                        button: Some(wbtn),
                                        mods: mods_bits,
                                        x_px: mx,
                                        y_px: my,
                                        any_button_pressed: self.pointer_buttons_down != 0,
                                    },
                                });
                            }
                        }
                    } else if v_steps != 0 {
                        let lines = v_steps as isize * 3;
                        self.send(&if in_copy_mode {
                            ClientMsg::Scroll { pane, delta: lines }
                        } else {
                            ClientMsg::Wheel { pane, lines }
                        });
                    }
                }
            }
            _ => {}
        }
    }
}

pub fn button_to_wire(button: PointerButton) -> Option<(WireMouseButton, u8)> {
    match button {
        PointerButton::Left => Some((WireMouseButton::Left, 1 << 0)),
        PointerButton::Middle => Some((WireMouseButton::Middle, 1 << 1)),
        PointerButton::Right => Some((WireMouseButton::Right, 1 << 2)),
        PointerButton::Other => None,
    }
}

pub fn active_button_from_mask(mask: u8) -> Option<WireMouseButton> {
    if (mask & (1 << 0)) != 0 {
        Some(WireMouseButton::Left)
    } else if (mask & (1 << 1)) != 0 {
        Some(WireMouseButton::Middle)
    } else if (mask & (1 << 2)) != 0 {
        Some(WireMouseButton::Right)
    } else {
        None
    }
}

/// Whether writing failed because the other end of the connection is gone.
fn is_connection_lost(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset | io::ErrorKind::WriteZero
    )
}
