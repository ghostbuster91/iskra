//! Single-threaded `calloop`-driven headless multiplexer daemon.
//!
//! Domain model: `Session → Vec<Tab> → SplitNode` + optional `FloatingPane` popup layer.
//! All PTYs and `libghostty-vt` terminals live strictly here with zero mutexes and zero dual parsing.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use calloop::channel as loop_channel;
use calloop::generic::Generic;
use calloop::timer::{TimeoutAction, Timer};
use calloop::{EventLoop, Interest, LoopHandle, Mode, PostAction, RegistrationToken};
use iskra_config::{Config, HistoryConfig, NewTabCwd, ServerSettings};
use iskra_proto::debug::IpcDebug;
use iskra_proto::framing::{FrameReader, FrameWriter, ReadStatus};
use iskra_proto::log_line;
use iskra_proto::logs::{self, StderrLog};
use iskra_proto::{
    AttentionItem, ClientMsg, HostRequestId, Inventory, InventorySession, LayoutSnapshot,
    MAX_TERM_COLS, MAX_TERM_ROWS, MailId, OPEN_ASK_TAKEN_WITHIN_MS, OpenAskId, PROTOCOL_VERSION,
    PaneId, PaneOverview, PanePlacement, PaneRpcId, PxRect, RequestId, ServerMsg, SessionId,
    SessionInfo, SessionOverview, SplitAxis, TabId, TabInfo, TabOverview, UiPromptId,
    WireAgentReport, WireAgentSession, WireAgentState, WireAgentStatus, WireBlockSource,
    WireBlockedKind, WireEditorCandidate, WireEvent, WireEventKind, WireHistoryEntry, WireHostOp,
    WireInboxSnapshot, WireJumpStop, WireMailDelivery, WireMailKind, WireMailMessage, WireNote,
    WireOpenAnswer, WireOpenAsk, WireOpenOutcome, WirePanePlace, WirePaneRpcResult,
    WirePassthrough, WireReply, WireRequest, WireRunOutput, WireSessionCwd, WireTurnMeta,
    WireTurnOp, WireUiPromptKind, WireUiPromptResult, WireViewport, check_pane_env,
};
use iskra_vt::{
    DirtyFrame, ExtractMode, Key, KeyAction, KeyInput, KittyGraphicsOptions, MarkId, Mods,
    Terminal, TerminalEvent, Theme, TurnMessage,
};

use crate::commands::{PaneCommands, SentTimes};
use crate::config_file::{ConfigFile, is_lua};
use crate::conversation::{Conversation, Owner};
use crate::convert::{
    blocked_kind_to_wire, dirty_frame_to_wire, program_status_state_to_wire,
    progress_state_to_wire, search_match_to_wire, wire_selection_mode_to_extract, wire_theme_to_vt,
    wire_to_key_input, wire_to_mouse_input,
};
use crate::history::{Asker, FromThread, Recorder, Report, ShellAnswer, ShellId, ShellSearch};
use crate::inbox::{InboxStore, NewMail, NewQuestion, format_mail_pty_payload};
use crate::kept::{KeptPanes, SessionLayout, TabLayout};
use crate::key_names::NamedKey;
use crate::kitty::{ClientImages, PaneKitty, graphics_options};
use crate::layout::{RemoveOutcome, SplitNode, centered_popup_rect};
use crate::outputs::{self, ListedOutputs};
use crate::pane_caps::{FinishedCall, PaneCapsStore};
use crate::pty::{Pty, PtyExitStatus, PtySpawnConfig};
use crate::restore::{
    SavedAgent, SavedPane, SavedSession, SavedShell, SavedTab, SessionStore, shell_was_left,
};
use crate::rowcopy::RowShadow;
use crate::shell::ShellFiles;
use crate::status::ProgramStatusStore;
use crate::turns::{DoneTurn, PaneTurns, TurnAt};
use crate::view::{Hold, ScrolledView, ViewPlace};

type ClientId = u64;

/// Minimum interval between consecutive unprompted PTY frame broadcasts during sustained output
/// floods (~250 fps cap, above 60–240 Hz displays). Idle panes and interactive input (`KeyInput`,
/// `MouseInput`, `Paste`, `SendText`) bypass this floor completely so key-to-frame stays at 0 ms.
const BURST_FRAME_MIN_INTERVAL: Duration = Duration::from_millis(4);
/// Quiet period after unprompted PTY output before its frame is built (foot's
/// `delayed-render-lower`): lets an app finish a screen update split across several writes so a
/// half-drawn frame (e.g. erased but not yet rewritten) is never shown. Capped at one frame
/// interval since the first unsent output, so floods keep their frame rate.
const OUTPUT_SETTLE: Duration = Duration::from_micros(500);
/// Bytes per PTY `read(2)`; each chunk is parsed immediately while cache-hot.
const PTY_READ_CHUNK: usize = 64 * 1024;
/// Max bytes read and parsed per readable wakeup before yielding to the event loop.
const PTY_READ_BUDGET: usize = 256 * 1024;
/// Slowest pacing a display report may select (keeps sub-30 Hz reports from feeling laggy).
const BURST_FRAME_MAX_INTERVAL: Duration = Duration::from_millis(33);
/// Hard upper bounds on concurrent sessions and panes in one daemon.
const MAX_SESSIONS: usize = 128;
const MAX_PANES: usize = 512;
const STALL_OFF_WAIT_ERROR: &str =
    "stall detection is off: set `[agents] stall_after` to wait for a stall";

/// A bogus size in a request must not take all of the memory.
fn clamp_term_size(cols: u16, rows: u16) -> (u16, u16) {
    (cols.clamp(1, MAX_TERM_COLS), rows.clamp(1, MAX_TERM_ROWS))
}

/// Whether unprompted output is still inside its [`OUTPUT_SETTLE`] quiet period: more output
/// arrived less than `OUTPUT_SETTLE` ago, and the first unsent output is younger than `cap`.
fn output_still_settling(
    now: Instant,
    settle_at: Option<Instant>,
    pending_since: Option<Instant>,
    cap: Duration,
) -> bool {
    settle_at.is_some_and(|t| now < t) && pending_since.is_none_or(|t| now.duration_since(t) < cap)
}

/// How long to wait before a paced dirty pane may be flushed, combining burst throttling and
/// `OUTPUT_SETTLE` (clamped at `pending_since + interval`). Returns `None` if neither blocks it.
fn pane_wait_duration(
    now: Instant,
    last_sent: Option<Instant>,
    settle_at: Option<Instant>,
    pending_since: Option<Instant>,
    interval: Duration,
) -> Option<Duration> {
    let burst_rem = last_sent.and_then(|last| {
        let elapsed = now.duration_since(last);
        (elapsed < interval).then(|| (interval - elapsed).max(Duration::from_micros(500)))
    });
    let settle_rem = if output_still_settling(now, settle_at, pending_since, interval) {
        settle_at.map(|t| {
            let deadline = match pending_since {
                Some(since) => t.min(since + interval),
                None => t,
            };
            deadline
                .saturating_duration_since(now)
                .max(Duration::from_micros(50))
        })
    } else {
        None
    };
    match (burst_rem, settle_rem) {
        (Some(b), Some(s)) => Some(b.max(s)),
        (Some(b), None) => Some(b),
        (None, Some(s)) => Some(s),
        (None, None) => None,
    }
}

/// How [`ServerState::build_frame_update`] extracts rows and whether [`RowShadow`] may turn
/// shifted rows into `row_copies`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FrameSnapshotMode {
    /// Only dirty rows; library full redraws (scrolls) may reuse prior rows via `RowShadow`.
    Dirty,
    /// Snapshot every row and send a real full frame (`full = true`, no `row_copies`): used when
    /// a client may hold no prior state (attach, tab switch, resize, theme change).
    ForcedFull,
}

/// Why a client's scrolled view of a pane is being looked at (see [`ScrolledView`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewRefresh {
    /// The pane changed: send rows only if the view shows rows that can have.
    PaneChanged,
    /// The client moved the view: send its rows, as a diff against the ones it holds.
    Moved,
    /// The client may hold nothing (attach, tab switch, resize, theme change): send every row.
    Forced,
}

/// What [`ServerState::send_view_frame`] did.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewOutcome {
    Sent,
    /// The client already has what the view shows.
    UpToDate,
    /// The client has no scrolled view of the pane (any more): it follows the pane, and holds
    /// rows the pane's shared `RowShadow` knows nothing about until it is sent a full frame.
    Follows,
}

/// Where a client asks its view of a pane to go.
#[derive(Clone, Copy)]
enum ScrollTo {
    Delta(isize),
    Top,
    Bottom,
    Row(u64),
    /// This many stops up (negative) or down.
    Stop(WireJumpStop, isize),
}

/// Pacing interval for unprompted frames on a display refreshing at `millihertz`.
///
/// Uses 90% of the refresh period, so a `Mailbox` client always has a fresh frame for every
/// vblank without jitter dropping one, while the server stops snapshotting frames the display
/// can never show. `0` (unknown) falls back to [`BURST_FRAME_MIN_INTERVAL`].
fn frame_interval_for_refresh(millihertz: u32) -> Duration {
    if millihertz == 0 {
        return BURST_FRAME_MIN_INTERVAL;
    }
    let period_us = 1_000_000_000u64 / u64::from(millihertz);
    Duration::from_micros(period_us * 9 / 10)
        .clamp(BURST_FRAME_MIN_INTERVAL, BURST_FRAME_MAX_INTERVAL)
}

#[derive(Default)]
struct PanePerf {
    pty_bytes: usize,
    pty_reads: u32,
    vt_ms: f64,
    key_inputs: u32,
    sync_defers: u32,
    dirty_since: Option<Instant>,
}

/// What is known of the line at the shell's prompt from what clients typed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TypedLine {
    /// Enter or Ctrl+C was last.
    Empty,
    /// Something was typed since. It may have been deleted again, or gone to a program that ended.
    Typed,
    /// Something was typed before the shell marked a new prompt: into the program that ended, or
    /// ahead for the shell. The screen tells.
    BeforePrompt,
}

struct Pane {
    id: PaneId,
    session_id: SessionId,
    tab_id: Option<TabId>,
    pty: Pty,
    /// Started as the user's shell, not with a command of its own (a named command, a layout
    /// pane, a forked agent).
    started_as_shell: bool,
    terminal: Terminal,
    cols: u16,
    rows: u16,
    cell_width_px: u32,
    cell_height_px: u32,
    title: String,
    pwd: Option<String>,
    cwd_dirty: bool,
    status_store: ProgramStatusStore,
    /// Agent conversation reported by the agent's hooks (`SetAgentSession`); opaque here.
    conversation: Conversation,
    /// Agent turns (`OSC 7502` / `iskra set-turn`), created on the first turn message.
    turns: Option<Box<PaneTurns>>,
    /// Notes the user took on this pane's text, oldest first; every window shows the same ones.
    notes: Vec<WireNote>,
    /// A scrolled view borrowed the terminal's viewport since the last frame of the active area
    /// (`Terminal::with_viewport_at`), so the next one must snapshot every row.
    live_stale: bool,
    sync_deferred_since: Option<Instant>,
    last_frame_sent_at: Option<Instant>,
    /// End of the [`OUTPUT_SETTLE`] quiet period after the latest unprompted output (`None` = no
    /// wait, e.g. the output just ended a synchronized update).
    output_settle_at: Option<Instant>,
    /// First PTY output not yet covered by a sent frame (bounds the settle wait).
    output_pending_since: Option<Instant>,
    immediate_flush_requested: bool,
    /// Kitty graphics placements/images last published to clients.
    kitty: PaneKitty,
    /// Rows last published to clients, for scroll reuse (`row_copies`).
    row_shadow: RowShadow,
    /// The keyboard and mouse modes and the title of the last frame of the live screen.
    sent_modes: (u8, bool),
    sent_title: String,
    pty_token: Option<RegistrationToken>,
    /// One-shot stall timer, armed while the pane is `working` and not yet stalled (7D.1).
    stall_timer: Option<RegistrationToken>,
    /// Monotonic time of the latest status report: the stall deadline is measured from it, so a
    /// wall-clock step neither delays nor hastens a stall.
    last_status_report: Option<Instant>,
    /// When the shell marked the start of the command now running (`OSC 133;C`), and what it
    /// calls this run.
    command_started: Option<(Instant, Option<String>)>,
    /// The last commands its shell reported for the history, by run: at most [`MAX_REPORTED`].
    reported: VecDeque<(String, String)>,
    /// When a client last typed into it.
    last_input: Option<Instant>,
    typed_line: TypedLine,
    /// When the shell's commands ran, and on which rows.
    commands: PaneCommands,
    perf: PanePerf,
}

/// What changed on a pane's live screen, for the clients that follow it.
struct LiveChange {
    dirty: DirtyFrame,
    placements: Option<Vec<iskra_proto::WirePlacement>>,
    command_times: Option<Vec<iskra_proto::WireCommandTime>>,
}

impl Pane {
    /// Snapshot what changed on the live screen since its last snapshot (every row with
    /// `forced_full`), planned against the shared `RowShadow`: the rows to send every follower,
    /// and the placements and command times if those changed. `None` when nothing did. The caller commits the
    /// frame with `row_shadow.commit_owned` once it is encoded.
    fn snapshot_live(&mut self, forced_full: bool) -> Option<LiveChange> {
        // After a scrolled view borrowed the viewport every row is snapshotted, and `RowShadow`
        // finds the ones that changed.
        let snapshot_full = forced_full || std::mem::take(&mut self.live_stale);
        let dirty = self.terminal.snapshot_dirty(snapshot_full);
        let placements = self
            .kitty
            .refresh(&mut self.terminal, dirty.is_some(), forced_full);
        self.commands.check_prompt(&mut self.terminal);
        let visible = self.commands.visible(&self.terminal);
        let command_times = self.commands.sent.update(visible, forced_full);
        let modes = (
            self.terminal.kitty_keyboard_flags(),
            self.terminal.mouse_tracking_enabled(),
        );
        let modes_changed = self.sent_modes != modes || self.sent_title != self.title;
        if modes_changed {
            self.sent_modes = modes;
            self.sent_title.clone_from(&self.title);
        }
        let mut dirty = match dirty {
            Some(dirty) => dirty,
            // Only placements (e.g. image retransmitted under an existing placement), command
            // times, the title or a mode changed: ship a row-less header update instead of a full
            // snapshot.
            None if placements.is_some() || command_times.is_some() || modes_changed => {
                self.terminal.snapshot_header()
            }
            None => return None,
        };
        self.row_shadow.plan(&mut dirty, forced_full);
        Some(LiveChange {
            dirty,
            placements,
            command_times,
        })
    }

    /// What a client holds of the pane when its own scrolled view begins: a viewer was sent the
    /// shared frames until then, anyone else nothing.
    fn held_by_client(&self, viewing: bool) -> (RowShadow, PaneKitty, SentTimes) {
        if viewing {
            (
                self.row_shadow.fork(),
                self.kitty.fork(),
                self.commands.sent.clone(),
            )
        } else {
            Default::default()
        }
    }

    /// Rows where agent turns start, sorted: stops for prompt jumps besides OSC 133 prompts.
    fn turn_rows(&self) -> Vec<u64> {
        self.turns
            .as_deref()
            .map(|t| t.anchor_rows(|m| self.terminal.mark_row(m)))
            .unwrap_or_default()
    }

    /// The row of the `delta`-th `stop` above (`delta < 0`) or below the absolute screen row
    /// `from`, or the furthest one there is.
    fn stop_from(&self, stop: WireJumpStop, from: u64, delta: isize) -> Option<u64> {
        match stop {
            WireJumpStop::Prompt => self.terminal.anchor_from(from, delta, &self.turn_rows()),
            WireJumpStop::FailedCommand => self.commands.failed_from(&self.terminal, from, delta),
        }
    }

    /// Whether a line typed into the pane lands on an interactive shell's prompt: the pane was
    /// started as a shell, nothing that shell ran has the terminal, and it has not `exec`ed
    /// into some other kind of program. A pane started with a command fails the first test
    /// whatever it runs: its first process is that program, or a script's shell whose children
    /// share its process group. A shell running a builtin still passes: it has the terminal itself.
    fn shell_reads_keys(&self) -> bool {
        self.started_as_shell
            && self.pty.foreground_pgid() == Some(self.pty.child_pid())
            && self
                .pty
                .foreground_process()
                .is_some_and(|comm| is_shell_name(&comm, self.pty.program_name()))
    }

    /// A client typed `bytes` into the pane.
    fn note_input(&mut self, bytes: &[u8]) {
        self.last_input = Some(Instant::now());
        self.typed_line = match bytes.last() {
            None => self.typed_line,
            Some(b'\r' | b'\n' | 0x03) => TypedLine::Empty,
            Some(_) => TypedLine::Typed,
        };
    }

    /// Whether Enter at the shell's prompt would run only what is typed there now. False when
    /// that is not known.
    fn prompt_line_is_empty(&self) -> bool {
        match self.typed_line {
            TypedLine::Empty => true,
            TypedLine::Typed => false,
            TypedLine::BeforePrompt => !self.terminal.has_input_at_prompt(),
        }
    }

    fn set_theme(&mut self, theme: &Theme) {
        self.terminal.set_theme(theme);
        for report in self.terminal.take_pty_writes() {
            self.pty.queue_write(&report);
        }
    }

    /// Whether an agent runs in the pane and gets what is typed there. Its records can outlive it,
    /// so what has the terminal now counts as well.
    fn agent_reads_keys(&self) -> bool {
        (self.status_store.has_app() || self.conversation.current().is_some())
            && !self.shell_reads_keys()
    }

    /// The program closing the pane would end, or `None` for a shell waiting at its prompt and
    /// for a pane whose process has gone. A pane started with a command is always running it.
    /// Only what has the terminal counts: a shell's background jobs do not.
    fn running_program(&self) -> Option<String> {
        let foreground = self.pty.foreground_pgid()?;
        let started_as = self.pty.program_name();
        let fg_name = self.pty.foreground_process();
        if self.started_as_shell
            && foreground == self.pty.child_pid()
            && fg_name
                .as_deref()
                .is_some_and(|comm| is_shell_name(comm, started_as))
        {
            return None;
        }
        let name = fg_name.unwrap_or_else(|| started_as.to_string());
        // Between `fork` and `exec` the shell still has the name this thread gives a child it
        // forks: nothing runs yet.
        let not_started = self.started_as_shell
            && foreground == self.pty.child_pid()
            && iskra_os::forked_child_name().is_some_and(|own| own == name);
        (!not_started).then_some(name)
    }
}

/// What a pane's first process may be called after an `exec` (say `exec fish` in `.bashrc`)
/// and still be a shell.
const SHELL_NAMES: &[&str] = &[
    "sh", "bash", "zsh", "fish", "dash", "ksh", "mksh", "yash", "tcsh", "csh", "nu", "elvish",
    "xonsh", "pwsh", "ion", "osh", "ysh",
];

/// Whether the process named `comm` is a shell: the one the pane was started as, or a known one.
/// Linux keeps 15 bytes of a name, macOS all of it, and a Nix `wrapProgram` binary shows up as
/// `.zsh-wrapped` (or truncated to 15 bytes like `.elvish-wrapped` / `.nushell-wrappe`).
fn is_shell_name(comm: &str, started_as: &str) -> bool {
    let name = comm.strip_prefix('.').unwrap_or(comm);
    let name = name
        .strip_suffix("-wrapped")
        .or_else(|| {
            // A Nix-wrapped name longer than 15 bytes truncates `-wrapped` at byte 15.
            (comm.starts_with('.') && comm.len() == 15)
                .then(|| name.split_once('-').map(|(base, _)| base))
                .flatten()
        })
        .unwrap_or(name);
    let started_prefix = &started_as[..started_as.floor_char_boundary(15)];
    comm == started_as || comm == started_prefix || SHELL_NAMES.contains(&name)
}

struct Tab {
    id: TabId,
    /// 1-based slot number, sparse: `SelectTab` and `MoveTab` can leave gaps. Closing another
    /// tab changes it only with `[terminal] renumber_tabs` (see [`Session::close_slot_gaps`]).
    slot: usize,
    name: String,
    /// `true` when explicitly named via `NewTab { name: Some(_) }` or `RenameTab`.
    /// Otherwise the tab name tracks the last segment of its active pane's current directory.
    custom_name: bool,
    tree: SplitNode,
    active_pane: PaneId,
    zoomed: bool,
}

struct FloatingPane {
    pane_id: PaneId,
    width_pct: u8,
    height_pct: u8,
}

/// Optional parameters for a session created by `ClientMsg::NewSession`.
#[derive(Default)]
struct SessionSpawn {
    /// Its root, where the first pane starts too unless `start_cwd` says otherwise. With neither
    /// that pane starts at home.
    cwd: Option<String>,
    start_cwd: Option<String>,
    command: Option<Vec<String>>,
    /// Added to its first pane's environment (checked with `check_pane_env`).
    env: Vec<(String, String)>,
    pinned: bool,
    hidden: bool,
}

/// What a new pane runs and where. Missing parts are the defaults: the directory of the pane it
/// is opened from (or the daemon's), the configured shell, no added environment.
#[derive(Clone, Default)]
struct PaneSpawn<'a> {
    cwd: Option<&'a str>,
    /// Where to start when `cwd` cannot be entered; the home directory is tried after it.
    or_cwd: Option<String>,
    command: Option<&'a [String]>,
    /// Checked with `check_pane_env`; iskra's own `ISKRA_*` variables are set after it.
    env: &'a [(String, String)],
    /// The conversation the pane had before the daemon was started again.
    resume: Option<WireAgentSession>,
    /// For the first pane of a hidden session: its commands do not go into the history.
    hidden: bool,
}

/// What a request leaves to do once its answer has been sent: the answer goes first, as it
/// always has for the bare messages.
enum AfterReply {
    Nothing,
    Layout {
        session: SessionId,
        full_frames: bool,
    },
    Overview,
    SwitchSession {
        client_id: ClientId,
        session: SessionId,
        viewport: WireViewport,
    },
}

struct Session {
    id: SessionId,
    name: String,
    /// Optional root working directory of the session (ADR-0025).
    cwd: Option<String>,
    tabs: Vec<Tab>,
    active_tab_idx: usize,
    floating: Option<FloatingPane>,
    /// Pixel space the split tree is laid out in (ADR-0013).
    viewport: WireViewport,
    window_focused: bool,
    /// `NewSession { pinned: true }`: attaching/resizing clients don't change `viewport`.
    size_pinned: bool,
    /// `NewSession { hidden: true }`: GUIs leave it out of sidebar, attention and notifications.
    hidden: bool,
    /// When a client last attached or switched to it (`ServerState::next_attach_seq`; 0 = never).
    /// A client whose session closes moves to the most recently attached one left.
    last_attached: u64,
    /// Per-session terminal palette override (`ClientMsg::SetTheme { session: Some(_), .. }`).
    /// `None` inherits the daemon's global [`ServerState::theme`].
    theme_override: Option<Theme>,
}

impl Session {
    fn layout_to_save(&self) -> SessionLayout {
        let tab = |t: &Tab| TabLayout {
            id: t.id,
            slot: t.slot,
            name: t.custom_name.then(|| t.name.clone()),
            zoomed: t.zoomed,
            tree: t.tree.clone(),
            active_pane: t.active_pane,
        };
        SessionLayout {
            id: self.id,
            name: self.name.clone(),
            cwd: self.cwd.clone(),
            size_pinned: self.size_pinned,
            last_attached: self.last_attached,
            viewport: self.viewport.into(),
            active_tab: self.active_tab_idx,
            tabs: self.tabs.iter().map(tab).collect(),
        }
    }

    fn active_tab(&self) -> &Tab {
        &self.tabs[self.active_tab_idx]
    }

    fn active_tab_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.active_tab_idx]
    }

    fn popup(&self) -> Option<PaneId> {
        self.floating.as_ref().map(|f| f.pane_id)
    }

    fn focused_pane(&self) -> PaneId {
        if let Some(ref fl) = self.floating {
            fl.pane_id
        } else {
            self.active_tab().active_pane
        }
    }

    fn viewport_bounds(&self) -> PxRect {
        self.viewport.bounds()
    }

    /// Grid of a pane laid out in `area`, within the terminal size limits.
    fn grid_in(&self, area: PxRect) -> (u16, u16) {
        let (cols, rows) = self.viewport.grid(area);
        clamp_term_size(cols, rows)
    }

    /// Grid of a pane that has the whole viewport (a new tab, or a lone pane).
    fn full_grid(&self) -> (u16, u16) {
        self.grid_in(self.viewport_bounds())
    }

    fn visible_pane_rects(&self) -> Vec<(PaneId, PxRect, bool)> {
        let bounds = self.viewport_bounds();
        let tab = self.active_tab();
        let mut out: Vec<(PaneId, PxRect, bool)> = if tab.zoomed && tab.tree.pane_count() > 1 {
            vec![(tab.active_pane, bounds, false)]
        } else {
            tab.tree
                .compute_rects(bounds)
                .into_iter()
                .map(|(id, rect)| (id, rect, false))
                .collect()
        };
        if let Some(ref fl) = self.floating {
            let popup_rect = centered_popup_rect(bounds, fl.width_pct, fl.height_pct);
            out.push((fl.pane_id, popup_rect, true));
        }
        out
    }

    fn pane_count(&self) -> u16 {
        let tiled: u16 = self.tabs.iter().map(|t| t.tree.pane_count()).sum();
        tiled + u16::from(self.floating.is_some())
    }

    fn lowest_free_slot(&self) -> usize {
        let mut slot = 1usize;
        while self.tabs.iter().any(|t| t.slot == slot) {
            slot += 1;
        }
        slot
    }

    /// Renumber the tabs to `1..=N` in the order they are in. When `record_moves` is true,
    /// returns `(tab, old slot, new slot)` for each one whose number changed; otherwise avoids
    /// allocating (ADR-0005).
    fn close_slot_gaps(&mut self, record_moves: bool) -> Vec<(TabId, usize, usize)> {
        let mut moves = Vec::new();
        for (t, slot) in self.tabs.iter_mut().zip(1usize..) {
            if t.slot != slot {
                let old = std::mem::replace(&mut t.slot, slot);
                if record_moves {
                    moves.push((t.id, old, slot));
                }
            }
        }
        moves
    }
}

/// Upper bound on queued outbound bytes for an unattached event-stream subscriber before we drop
/// the slow consumer so a stalled reader can never grow daemon memory unboundedly.
const MAX_EVENT_SUBSCRIBER_BUFFER_BYTES: usize = 4 * 1024 * 1024;
/// Upper bound on queued outbound bytes for any attached/control client before disconnecting it so
/// a wedged client cannot grow daemon memory unboundedly.
const MAX_CLIENT_OUTBOUND_BUFFER_BYTES: usize = 64 * 1024 * 1024;

/// No more image chunks are queued for a client that has this much left to read. They go on when it
/// has read it all, so frames and replies get in between.
const MAX_IMAGE_BACKLOG_BYTES: usize = 1024 * 1024;
/// Most quote and note text one pane keeps: the whole list goes to every window on a change, and
/// has to fit a frame.
const MAX_PANE_NOTES_BYTES: usize = 1024 * 1024;
/// Most individual notes one pane keeps, bounding both RAM and serialized `PaneNotes` overhead
/// even for tiny or empty notes.
const MAX_PANE_NOTES_COUNT: usize = 1024;
/// Snapshot of same-tab candidate panes and source-pane cwd metadata (zero `/proc` or socket I/O).
struct SameTabEditors {
    source_osc7_cwd: Option<String>,
    source_fg_pgid: Option<i32>,
    source_child_pid: i32,
    candidates: Vec<WireEditorCandidate>,
}

/// How long a new tab waits to learn whether the focused pane is in a linked worktree.
const MAIN_CHECKOUT_TIMEOUT: Duration = Duration::from_millis(100);

/// `dir`, or the main checkout of its repository when it is in a linked worktree.
///
/// Takes a few small reads, on a thread of their own because `dir` can be on a mount that no
/// longer answers, which must not stop the event loop. Without an answer in time it is `dir`.
fn main_checkout_or(dir: String) -> String {
    let (tx, rx) = mpsc::sync_channel(1);
    let asked = PathBuf::from(&dir);
    let spawned = std::thread::Builder::new()
        .name("iskra-checkout".to_string())
        .spawn(move || {
            let _ = tx.send(iskra_history::main_checkout_of(&asked));
        });
    if spawned.is_err() {
        return dir;
    }
    rx.recv_timeout(MAIN_CHECKOUT_TIMEOUT)
        .ok()
        .flatten()
        .and_then(|main| main.into_os_string().into_string().ok())
        .unwrap_or(dir)
}

/// Maximum queued off-thread `OpenInEditor` and `LocatePath` requests.
const MAX_QUEUED_EDITOR_JOBS: usize = 16;

struct EditorJob {
    client_id: ClientId,
    task: EditorTask,
    req: crate::nvim::OpenInEditorRequest,
}

/// What to do with the location of an [`EditorJob`].
enum EditorTask {
    /// Open it, in a directory's case by `cd` in this pane, and answer this request.
    Open { id: RequestId, cd_pane: PaneId },
    /// Only find it, and answer this request.
    Locate { id: RequestId },
}

struct EditorJobDone {
    client_id: ClientId,
    outcome: EditorOutcome,
}

enum EditorOutcome {
    Opened {
        id: RequestId,
        cd_pane: PaneId,
        target: Option<crate::nvim::OpenTarget>,
    },
    Located {
        id: RequestId,
        found: Result<crate::nvim::Located, String>,
    },
}

struct EventSubscription {
    session_filter: Option<String>,
    filters: Vec<String>,
}

impl EventSubscription {
    fn matches(&self, ev: &WireEvent) -> bool {
        if let Some(ref target) = self.session_filter {
            let sid_match = ev.session.is_some_and(|sid| sid.0.to_string() == *target);
            let name_match = ev.session_name.as_deref() == Some(target.as_str());
            if !sid_match && !name_match {
                return false;
            }
        }
        if self.filters.is_empty() {
            return true;
        }
        let name = ev.kind.event_name();
        self.filters
            .iter()
            .any(|f| WireEventKind::matches_filter(name, f))
    }
}

struct StatusWaiter {
    client_id: ClientId,
    targets: Vec<PaneId>,
    states: Vec<WireAgentState>,
    stalled: bool,
    any: bool,
    newer_than_ms: Option<u64>,
}

/// Commands remembered per pane until they end, to name them in a notification. One that is worth
/// a notification is the last for as long as it runs.
const MAX_REPORTED: usize = 8;

/// Who is told the answer to a prompt.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PromptCaller {
    Client(ClientId),
    /// One that searches the history (ADR-0038).
    Shell(ShellId),
}

struct PendingUiPrompt {
    id: UiPromptId,
    caller: PromptCaller,
    gui_id: ClientId,
    prompt: WireUiPromptKind,
    dispatched: bool,
    /// The shell that asked for it knows that the window shows it.
    shell_told: bool,
}

/// `iskra connect-host` / `disconnect-host` waiting for the window that was asked.
struct PendingHostRequest {
    id: HostRequestId,
    caller_id: ClientId,
    window_id: ClientId,
}

/// `iskra open` waiting for the window that was asked to route its target (ADR-0039).
struct PendingOpenAsk {
    id: OpenAskId,
    caller_id: ClientId,
    request_id: RequestId,
    window_id: ClientId,
    /// The window said it routes the target (`WireRequest::TakeOpenAsk`): it has as long as it
    /// needs from then on. Until then it may be a window that does not read.
    taken: bool,
}

struct ClientConn {
    stream: Rc<UnixStream>,
    reader: FrameReader,
    writer: FrameWriter,
    handshaked: bool,
    attached_session: Option<SessionId>,
    /// The size it last asked for, for when it is the one a session is laid out for.
    viewport: Option<WireViewport>,
    /// Sent the pane notes on attach and told of every change since, until it leaves
    /// (`ServerMsg::PaneNotes`).
    follows_notes: bool,
    /// A window with a person at it (`IdentifyWindow`, `Attach` or `SwitchSession`, ADR-0029),
    /// attached now or not: its Inbox answers and mail are the human's.
    is_window: bool,
    /// Carries out `HostRequest`s (`TakeHostRequests`).
    takes_host_requests: bool,
    window_focused: bool,
    /// Where this window's keys go while it does not know yet that it moved the focus.
    focus_moved: Option<FocusMovedByWindow>,
    last_focus_seq: u64,
    /// What it was last told, or takes for granted (`ServerMsg::AgentNotices`).
    raises_agent_notices: bool,
    subscribed_overview: bool,
    event_sub: Option<EventSubscription>,
    /// Panes whose frames this client asked for with `ClientMsg::WatchPane`.
    watched: Vec<PaneId>,
    /// The panes this client scrolled into the history of. It follows every other pane.
    scrolled: HashMap<PaneId, ScrolledView>,
    /// The Enter that took this client back to the bottom of a pane and was not sent to it
    /// (`enter_only_returns`), while it is down: its repeats and its release are not the
    /// pane's either.
    returning_enter: Option<Key>,
    /// Per-pane output listings requested by this client (`WireRequest::ListCommandOutputs`),
    /// so concurrent readers (`iskra turns`, GUI Output History) don't clobber each other.
    listed_outputs: HashMap<PaneId, ListedOutputs>,
    in_flight_frame: Option<(u64, Instant)>,
    /// Since when `writer` has held bytes the client does not read.
    blocked_since: Option<Instant>,
    /// Panes whose frames this client was left out of while it did not read, so that the pane's
    /// other viewers go on. It is sent a full frame of each once it has caught up.
    missed: Vec<PaneId>,
    /// Why nothing can be sent to this client any more. It stays until the end of the loop turn,
    /// when what it sent before it went away has been handled.
    write_failed: Option<String>,
    /// Panes some of whose images are still to be sent, once this client has read the ones it was.
    images_pending: Vec<PaneId>,
    /// Panes whose scrolled view this client may not have as it is now: they changed while it was
    /// busy, and their followers were not made to wait for it.
    views_due: Vec<PaneId>,
    /// The last frame this client was sent was one of `views_due`, so other panes go first.
    due_view_sent: bool,
    next_frame_seq: u64,
    /// Kitty images already delivered to this client.
    images: ClientImages,
    /// Unprompted-frame pacing interval derived from the client's display refresh rate.
    frame_interval: Option<Duration>,
    token: Option<RegistrationToken>,
}

impl ClientConn {
    /// Whether this client is sent `pane`'s frames (ADR-0015): it is attached to the pane's
    /// `session` while the layout shows the pane (`shown`), or it watches the pane.
    #[inline]
    fn views(&self, pane: PaneId, session: SessionId, shown: bool) -> bool {
        (shown && self.attached_session == Some(session)) || self.watched.contains(&pane)
    }

    /// Whether this client has not read, or not acknowledged, the last frame it was sent.
    fn busy(&self, now: Instant) -> bool {
        !self.writer.is_empty()
            || self
                .in_flight_frame
                .is_some_and(|(_, sent_at)| now.duration_since(sent_at) < FRAME_WATCHDOG)
    }

    /// Whether `pane`'s other viewers should go on without this client: it has not read what it
    /// was sent for a while, or still lacks frames from when it did not.
    fn lags(&self, pane: PaneId, now: Instant) -> bool {
        self.missed.contains(&pane)
            || (!self.writer.is_empty()
                && self
                    .blocked_since
                    .is_some_and(|since| now.duration_since(since) >= FRAME_WATCHDOG))
    }
}

/// How long a viewer may leave a frame unacknowledged, or unread, before the pane's next frame
/// stops waiting for it.
const FRAME_WATCHDOG: Duration = Duration::from_millis(50);

/// Queue `msg`. One that is too large for a frame is replaced by an error: nothing of it was
/// queued, so the connection is still good, and whoever asked must hear that there is no answer.
fn enqueue_or_say_why(
    writer: &mut FrameWriter,
    client_id: ClientId,
    msg: &ServerMsg,
) -> io::Result<usize> {
    writer.enqueue(msg).or_else(|e| {
        let message = format!("{}: {e}", msg.name());
        log_line!("[iskra] client={client_id} not sent: {message}");
        writer.enqueue(&match msg {
            ServerMsg::Reply { id, .. } => ServerMsg::Reply {
                id: *id,
                reply: WireReply::Error { message },
            },
            _ => ServerMsg::Error { message },
        })
    })
}

/// What became of typing a mailbox message into its pane.
enum MailToPty {
    Written,
    /// Not now: the agent waits at a prompt, or the pane's input buffer is full.
    Later,
    /// Not at all, and why (see [`WireMailDelivery::Failed`]).
    Refused(&'static str),
}

/// Pacing inputs for a pane's unprompted frames, taken over the clients that view it.
struct ViewerPacing {
    /// Burst interval of the fastest display among the viewers. A viewer without a display
    /// report (CLI, headless bench) keeps the [`BURST_FRAME_MIN_INTERVAL`] cap.
    interval: Duration,
    /// A viewer still has queued bytes or an unacknowledged frame younger than 50 ms.
    busy: bool,
}

/// A move of the focus that a window asked for and may not have heard of yet.
#[derive(Default)]
struct FocusMovedByWindow {
    /// The panes it left on the way.
    from: Vec<PaneId>,
    to: Option<PaneId>,
}

/// The most arrow keys one event of the wheel presses.
const MAX_WHEEL_ARROWS: usize = 60;

struct ServerState {
    loop_handle: LoopHandle<'static, ServerState>,
    socket_path: PathBuf,
    config_file: ConfigFile,
    /// Whether the settings are those of the config. If not, it is a `config.lua` or has an error,
    /// and they are defaults until a client sends or reloads them.
    config_read: bool,
    /// Where Neovim sockets are scanned for (see [`ServerOptions::runtime_dir`]).
    runtime_dir: Option<PathBuf>,
    /// Home directory for `~` in editor locations (see [`ServerOptions::home`]).
    home: Option<PathBuf>,
    theme: Theme,
    scrollback_lines: usize,
    config_shell: Option<String>,
    /// `[terminal] shell_integration`: new panes' shells load iskra's integration.
    shell_integration: bool,
    /// `[terminal] restore_sessions`: keep `session_store` up to date.
    restore_sessions: bool,
    session_store: Option<SessionStore>,
    kept_panes: KeptPanes,
    /// Keeps the history of shell commands. `None`: nowhere to keep it.
    recorder: Option<Recorder>,
    shell_files: ShellFiles,
    new_tab_cwd: NewTabCwd,
    /// `[terminal] renumber_tabs`: closing a tab renumbers the ones left in its session.
    renumber_tabs: bool,
    graphics: KittyGraphicsOptions,
    /// `[agents] stall_after`: a `working` pane with no status report for this long is stalled.
    stall_after: Option<Duration>,
    sessions: HashMap<SessionId, Session>,
    panes: HashMap<PaneId, Pane>,
    clients: HashMap<ClientId, ClientConn>,
    waiters: Vec<StatusWaiter>,
    ui_prompts: Vec<PendingUiPrompt>,
    host_requests: Vec<PendingHostRequest>,
    open_asks: Vec<PendingOpenAsk>,
    next_open_ask_id: u64,
    inbox: InboxStore,
    pane_caps: PaneCapsStore,
    next_ui_prompt_id: u64,
    next_host_request_id: u64,
    next_focus_seq: u64,
    next_note_id: u64,
    next_attach_seq: u64,
    event_subscriber_count: usize,
    /// Clients whose [`ClientConn::write_failed`] was set in this loop turn.
    unwritable_clients: Vec<ClientId>,
    /// While a batch of terminal events is handled: the sessions whose layout is sent after it.
    deferred_layouts: Option<Vec<SessionId>>,
    next_event_seq: u64,
    dirty_panes: HashSet<PaneId>,
    dirty_scratch: Vec<PaneId>,
    client_msgs_scratch: Vec<(ClientMsg, usize)>,
    key_encode_scratch: Vec<u8>,
    targets_scratch: Vec<ClientId>,
    /// Number of [`ClientConn::scrolled`] entries over all clients, so a frame for a pane nobody
    /// scrolled costs one comparison to find that out.
    scrolled_views: usize,
    /// Messages wait for the caller to flush them, so that they arrive together.
    hold_flushes: bool,
    next_session_id: u64,
    next_tab_id: u64,
    next_pane_id: u64,
    next_client_id: u64,
    read_buf: Vec<u8>,
    shell_override: Option<String>,
    debug_render: bool,
    debug_osc: bool,
    debug_ipc: IpcDebug,
    editor_tx: Option<mpsc::SyncSender<EditorJob>>,
    /// Child PIDs of closed/killed panes still waiting for asynchronous `waitpid(WNOHANG)` reaping.
    reap_pids: Vec<libc::pid_t>,
    start_time: Instant,
    last_reap_check: Instant,
    last_agent_check: Instant,
    last_cwd_check: Instant,
    /// See [`ServerOptions::stderr_log`].
    stderr_log: Option<StderrLog>,
    last_log_check: Instant,
}

/// `ISKRA_DEBUG_IPC` line for a message the server sent.
fn log_sent(client_id: ClientId, msg: &ServerMsg, len: usize) {
    match msg.debug_detail() {
        Some(detail) => log_line!(
            "[iskra:ipc] srv client={client_id} send {} bytes={len} {detail}",
            msg.name()
        ),
        None => log_line!(
            "[iskra:ipc] srv client={client_id} send {} bytes={len}",
            msg.name()
        ),
    }
}

impl ServerState {
    fn new(
        loop_handle: LoopHandle<'static, ServerState>,
        socket_path: PathBuf,
        options: ServerOptions,
    ) -> Self {
        let ServerOptions {
            shell_override,
            config_path,
            runtime_dir,
            home,
            stderr_log,
            saved_sessions,
            history,
        } = options;
        let debug_render = std::env::var("ISKRA_DEBUG_RENDER")
            .map(|v| !v.is_empty() && v != "0")
            .unwrap_or(false);
        let debug_osc = std::env::var("ISKRA_DEBUG_OSC")
            .map(|v| !v.is_empty() && v != "0")
            .unwrap_or(false);
        let mut config_file = ConfigFile::new(config_path);
        config_file.mark_seen();
        let read = match &config_file.path() {
            // The daemon never runs Lua (ADR-0022): the client that evaluates it sends its
            // settings with `ApplyServerConfig`.
            Some(path) if is_lua(path) => {
                log_line!(
                    "iskra-server: {} is evaluated by iskra-gui and `iskra`, which send its \
                     settings here; defaults apply until then",
                    path.display()
                );
                None
            }
            Some(path) => match Config::load_from_path(path) {
                Ok((c, warnings)) => {
                    for w in warnings {
                        log_line!("iskra-server config warning ({}): {w}", path.display());
                    }
                    Some(c)
                }
                Err(err) => {
                    log_line!("iskra-server config error ({}): {err}", path.display());
                    None
                }
            },
            None => Some(Config::default()),
        };
        let config_read = read.is_some();
        let cfg = read.unwrap_or_default();
        let theme = wire_theme_to_vt(&cfg.wire_theme());
        let scrollback_lines = cfg.terminal.scrollback_lines;
        let config_shell = cfg.terminal.shell;
        let shell_integration = cfg.terminal.shell_integration;
        let restore_sessions = cfg.terminal.restore_sessions;
        let session_store = saved_sessions.map(|file| SessionStore::new(file, socket_path.clone()));
        let shell_files = ShellFiles::beside(&socket_path);
        // Otherwise what is not to be recorded is not known yet.
        let history_settings = config_read.then_some(cfg.history);
        let recorder = history.and_then(|database| {
            start_recorder(&loop_handle, &socket_path, database, history_settings)
                .inspect_err(|e| log_line!("iskra-server: no command history: {e}"))
                .ok()
        });
        let new_tab_cwd = cfg.terminal.new_tab_cwd;
        let renumber_tabs = cfg.terminal.renumber_tabs;
        let graphics = graphics_options(&cfg.graphics);
        let stall_after = cfg.agents.stall_after;
        Self {
            loop_handle,
            socket_path,
            config_file,
            config_read,
            runtime_dir,
            home,
            theme,
            scrollback_lines,
            config_shell,
            shell_integration,
            restore_sessions,
            session_store,
            kept_panes: KeptPanes::default(),
            shell_files,
            recorder,
            new_tab_cwd,
            renumber_tabs,
            graphics,
            stall_after,
            sessions: HashMap::new(),
            panes: HashMap::new(),
            clients: HashMap::new(),
            waiters: Vec::new(),
            ui_prompts: Vec::new(),
            host_requests: Vec::new(),
            open_asks: Vec::new(),
            next_open_ask_id: 1,
            inbox: InboxStore::default(),
            pane_caps: PaneCapsStore::default(),
            next_ui_prompt_id: 1,
            next_host_request_id: 1,
            next_focus_seq: 1,
            next_note_id: 1,
            next_attach_seq: 1,
            event_subscriber_count: 0,
            unwritable_clients: Vec::new(),
            deferred_layouts: None,
            next_event_seq: 1,
            dirty_panes: HashSet::new(),
            dirty_scratch: Vec::new(),
            client_msgs_scratch: Vec::with_capacity(8),
            key_encode_scratch: Vec::with_capacity(128),
            targets_scratch: Vec::with_capacity(4),
            scrolled_views: 0,
            hold_flushes: false,
            next_session_id: 1,
            next_tab_id: 1,
            next_pane_id: 1,
            next_client_id: 1,
            read_buf: Vec::with_capacity(64 * 1024),
            shell_override,
            debug_render,
            debug_osc,
            debug_ipc: IpcDebug::from_env(),
            editor_tx: None,
            reap_pids: Vec::new(),
            start_time: Instant::now(),
            last_reap_check: Instant::now(),
            last_agent_check: Instant::now(),
            last_cwd_check: Instant::now(),
            stderr_log,
            last_log_check: Instant::now(),
        }
    }

    fn accept_client(&mut self, stream: UnixStream) -> io::Result<()> {
        iskra_proto::peer::check_client(&stream)?;
        stream.set_nonblocking(true)?;
        tune_unix_socket_buffers(stream.as_raw_fd());
        let client_id = self.next_client_id;
        self.next_client_id += 1;

        let stream = Rc::new(stream);
        let source = Generic::new(Rc::clone(&stream), Interest::BOTH, Mode::Edge);

        let token = self
            .loop_handle
            .insert_source(source, move |readiness, _, state: &mut ServerState| {
                if readiness.writable {
                    state.handle_client_writable(client_id);
                }
                if readiness.readable
                    && let Err(reason) = state.handle_client_readable(client_id)
                {
                    state.disconnect_client(client_id, &reason);
                    return Ok(PostAction::Remove);
                }
                Ok(PostAction::Continue)
            })
            .map_err(|e| io::Error::other(e.to_string()))?;

        self.clients.insert(
            client_id,
            ClientConn {
                stream,
                reader: FrameReader::new(),
                writer: FrameWriter::new(),
                handshaked: false,
                attached_session: None,
                viewport: None,
                follows_notes: false,
                is_window: false,
                raises_agent_notices: true,
                takes_host_requests: false,
                window_focused: true,
                focus_moved: None,
                last_focus_seq: 0,
                subscribed_overview: false,
                event_sub: None,
                watched: Vec::new(),
                scrolled: HashMap::new(),
                returning_enter: None,
                listed_outputs: HashMap::new(),
                in_flight_frame: None,
                blocked_since: None,
                missed: Vec::new(),
                write_failed: None,
                images_pending: Vec::new(),
                views_due: Vec::new(),
                due_view_sent: false,
                next_frame_seq: 1,
                images: ClientImages::default(),
                frame_interval: None,
                token: Some(token),
            },
        );
        if self.debug_ipc.enabled() {
            log_line!("[iskra:ipc] srv client={client_id} connected");
        }
        Ok(())
    }

    /// Flush queued output.
    fn handle_client_writable(&mut self, client_id: ClientId) {
        let Some(client) = self.clients.get_mut(&client_id) else {
            return;
        };
        if !client.writer.is_empty()
            && let Err(e) = client.writer.flush_nonblocking(&mut &*client.stream)
        {
            self.client_write_failed(client_id, format!("write failed: {e}"));
        }
    }

    /// The client does not take output any more. It may have sent something before it went away,
    /// a last answer say, so [`Self::drop_unwritable_clients`] looks for that before it goes.
    fn client_write_failed(&mut self, client_id: ClientId, reason: String) {
        if let Some(client) = self.clients.get_mut(&client_id)
            && client.write_failed.is_none()
        {
            client.write_failed = Some(reason);
            client.writer = FrameWriter::new();
            self.unwritable_clients.push(client_id);
        }
    }

    /// Handle what is left to read from clients whose output failed, then drop them.
    fn drop_unwritable_clients(&mut self) {
        // Dropping one can write to others, and that can fail as well.
        while let Some(client_id) = self.unwritable_clients.pop() {
            let _ = self.handle_client_readable(client_id);
            let Some(client) = self.clients.get_mut(&client_id) else {
                continue;
            };
            let reason = client.write_failed.take().unwrap_or_default();
            self.disconnect_client(client_id, &reason);
        }
    }

    /// Read and handle every complete message. `Err` carries the reason to drop the client.
    fn handle_client_readable(&mut self, client_id: ClientId) -> Result<(), String> {
        loop {
            let mut msgs = std::mem::take(&mut self.client_msgs_scratch);
            msgs.clear();
            let mut undecodable = None;
            let status = {
                let Some(client) = self.clients.get_mut(&client_id) else {
                    self.client_msgs_scratch = msgs;
                    return Err("unknown client".to_string());
                };
                let status = match client.reader.read_step(&mut &*client.stream) {
                    Ok(s) => s,
                    Err(e) => {
                        self.client_msgs_scratch = msgs;
                        return Err(format!("read failed: {e}"));
                    }
                };
                loop {
                    match client.reader.next_message_sized::<ClientMsg>() {
                        Ok(Some((msg, len))) => msgs.push((msg, len)),
                        Ok(None) => break,
                        // What came before it is answered first: a `Hello` of another version
                        // is followed by frames of that version.
                        Err(e) => {
                            undecodable = Some(format!("undecodable frame: {e}"));
                            break;
                        }
                    }
                }
                status
            };

            let mut disconnect_reason: Option<String> = None;
            for (msg, len) in msgs.drain(..) {
                let debug_ipc = self.debug_ipc;
                if debug_ipc.enabled() && debug_ipc.logs(msg.is_high_frequency()) {
                    if matches!(msg, ClientMsg::RespondUiPrompt { .. }) {
                        log_line!("[iskra:ipc] srv client={client_id} recv {}", msg.name());
                    } else if let Some(detail) = msg.debug_detail() {
                        log_line!(
                            "[iskra:ipc] srv client={client_id} recv {} bytes={len} {detail}",
                            msg.name()
                        );
                    } else {
                        log_line!(
                            "[iskra:ipc] srv client={client_id} recv {} bytes={len}",
                            msg.name()
                        );
                    }
                }
                let name = if debug_ipc.enabled() { msg.name() } else { "" };
                if !self.handle_client_msg(client_id, msg) {
                    disconnect_reason = Some(format!("{name} ended the connection"));
                    break;
                }
            }
            self.client_msgs_scratch = msgs;
            if let Some(reason) = disconnect_reason.or(undecodable) {
                return Err(reason);
            }
            match status {
                ReadStatus::WouldBlock => return Ok(()),
                ReadStatus::BufferFull => continue,
                ReadStatus::Eof => return Err("closed by client".to_string()),
            }
        }
    }

    fn disconnect_client(&mut self, client_id: ClientId, reason: &str) {
        if self.debug_ipc.enabled() && self.clients.contains_key(&client_id) {
            log_line!("[iskra:ipc] srv client={client_id} disconnected reason={reason:?}");
        }
        self.waiters.retain(|w| w.client_id != client_id);
        self.cancel_ui_prompts_for_client(client_id, false);
        self.cancel_host_requests_for_client(client_id);
        self.cancel_open_asks_for_client(client_id);
        self.cleanup_inbox_for_client(client_id);
        self.cleanup_pane_caps_for_client(client_id);
        let detached_session = if let Some(client) = self.clients.remove(&client_id) {
            if client.event_sub.is_some() {
                self.event_subscriber_count = self.event_subscriber_count.saturating_sub(1);
            }
            if let Some(token) = client.token {
                self.loop_handle.remove(token);
            }
            self.scrolled_views = self.scrolled_views.saturating_sub(client.scrolled.len());
            for (pane_id, mut view) in client.scrolled {
                if let Some(p) = self.panes.get_mut(&pane_id) {
                    view.release(&mut p.terminal);
                }
            }
            for (pane_id, mut listed) in client.listed_outputs {
                if let Some(p) = self.panes.get_mut(&pane_id) {
                    listed.release(&mut p.terminal);
                }
            }
            client.attached_session
        } else {
            None
        };
        self.pick_window_for_agent_notices();
        if let Some(sid) = detached_session
            && self.sessions.contains_key(&sid)
        {
            self.fit_to_window_left(sid);
            self.sync_session_window_focus(sid);
            let attached_clients = self.attached_client_count(sid);
            self.emit_session_event(sid, || WireEventKind::ClientDetached { attached_clients });
            self.broadcast_overview_if_needed();
        }
    }

    /// A window went away from `sid`: lay the session out for the one used last of those that
    /// still show it.
    fn fit_to_window_left(&mut self, sid: SessionId) {
        let left = self.most_recent_client(Some(sid));
        let Some(viewport) = left.and_then(|cid| self.clients.get(&cid)?.viewport) else {
            return;
        };
        let stale = |s: &Session| !s.size_pinned && s.viewport != viewport;
        if self.sessions.get(&sid).is_some_and(stale) {
            self.resize_session_viewport(sid, viewport);
            self.broadcast_layout_and_frames(sid, true);
        }
    }

    /// Keep `session.window_focused` equal to `any(client.window_focused)` across all clients
    /// attached to `sid`, sending a focus event to the focused pane on transitions.
    fn sync_session_window_focus(&mut self, sid: SessionId) {
        let any_focused = self
            .clients
            .values()
            .any(|c| c.attached_session == Some(sid) && c.window_focused);
        let changed_pane = self.sessions.get_mut(&sid).and_then(|s| {
            if s.window_focused == any_focused {
                None
            } else {
                s.window_focused = any_focused;
                Some(s.focused_pane())
            }
        });
        if let Some(pid) = changed_pane {
            self.send_focus_event(pid, any_focused);
        }
    }

    fn mark_session_attached(&mut self, session_id: SessionId) {
        let seq = self.next_attach_seq;
        self.next_attach_seq = self.next_attach_seq.wrapping_add(1).max(1);
        if let Some(s) = self.sessions.get_mut(&session_id) {
            s.last_attached = seq;
        }
    }

    /// Move an attached client live to `session_id` (which must exist) and send it the session.
    /// `viewport: None` keeps the session's size; the client resends its own on `Attached`.
    fn switch_client_session(
        &mut self,
        client_id: ClientId,
        session_id: SessionId,
        viewport: Option<WireViewport>,
    ) {
        if !self.clients.contains_key(&client_id) {
            return;
        }
        let Some((session_name, session_cwd, tab_id, focused_pane)) =
            self.sessions.get(&session_id).map(|s| {
                (
                    s.name.clone(),
                    s.cwd.clone(),
                    s.active_tab().id,
                    s.focused_pane(),
                )
            })
        else {
            return;
        };
        let prev_session = self
            .clients
            .get(&client_id)
            .and_then(|c| c.attached_session);
        if let Some(client) = self.clients.get_mut(&client_id) {
            client.attached_session = Some(session_id);
            client.viewport = viewport.or(client.viewport);
            client.is_window = true;
            client.in_flight_frame = None;
            client.images.retain_panes(&client.watched);
        }
        self.mark_session_attached(session_id);
        if prev_session != Some(session_id) {
            if let Some(old_sid) = prev_session
                && self.sessions.contains_key(&old_sid)
            {
                self.fit_to_window_left(old_sid);
                self.sync_session_window_focus(old_sid);
                let attached_clients = self.attached_client_count(old_sid);
                self.emit_session_event(old_sid, || WireEventKind::ClientDetached {
                    attached_clients,
                });
            }
            let attached_clients = self.attached_client_count(session_id);
            self.emit_session_event(session_id, || WireEventKind::ClientAttached {
                attached_clients,
            });
        }
        self.sync_session_window_focus(session_id);

        if let Some(viewport) = viewport {
            self.resize_session_viewport(session_id, viewport);
        }

        self.send_to_client(
            client_id,
            &ServerMsg::Attached {
                session: session_id,
                session_name,
                session_cwd,
                tab: tab_id,
                pane: focused_pane,
            },
        );
        self.send_all_notes_once(client_id);
        // To every attached client, not only this one: its size may have resized the
        // session under the others.
        self.broadcast_layout_and_frames(session_id, true);
    }

    /// Where a client attached to a session that just closed goes next: the most recently
    /// attached session that isn't hidden, else the oldest one.
    fn fallback_session(&self) -> Option<SessionId> {
        self.sessions
            .values()
            .filter(|s| !s.hidden)
            .max_by_key(|s| (s.last_attached, std::cmp::Reverse(s.id.0)))
            .map(|s| s.id)
    }

    /// Stop showing a client its attached session (`Detach`, `Leave`): its UI prompts are
    /// cancelled and the session hears that one window fewer shows it.
    fn leave_session(&mut self, client_id: ClientId) {
        self.cancel_ui_prompts_for_client(client_id, true);
        let prev_session = self
            .clients
            .get_mut(&client_id)
            .and_then(|c| c.attached_session.take());
        if let Some(sid) = prev_session
            && self.sessions.contains_key(&sid)
        {
            self.fit_to_window_left(sid);
            self.sync_session_window_focus(sid);
            let attached_clients = self.attached_client_count(sid);
            self.emit_session_event(sid, || WireEventKind::ClientDetached { attached_clients });
            self.broadcast_overview_if_needed();
        }
    }

    fn bump_client_focus_seq(&mut self, client_id: ClientId, focused: bool) {
        let seq = self.next_focus_seq;
        self.next_focus_seq = self.next_focus_seq.wrapping_add(1).max(1);
        if let Some(client) = self.clients.get_mut(&client_id) {
            client.window_focused = focused;
            if focused {
                client.last_focus_seq = seq;
            }
        }
        self.pick_window_for_agent_notices();
    }

    /// Of several windows, only the one used last tells the user about agents. When that one has
    /// the focus the user is told by what is on screen, and by no other window either.
    fn pick_window_for_agent_notices(&mut self) {
        let subscribed = |c: &ClientConn| c.is_window && c.event_sub.is_some();
        let windows = self.clients.iter().filter(|(_, c)| subscribed(c));
        let chosen = windows
            .max_by_key(|&(&cid, c)| (c.window_focused, c.last_focus_seq, cid))
            .map(|(&cid, _)| cid);
        let mut changed = Vec::new();
        for (&cid, client) in self.clients.iter_mut().filter(|(_, c)| subscribed(c)) {
            let here = chosen == Some(cid);
            if std::mem::replace(&mut client.raises_agent_notices, here) != here {
                changed.push((cid, here));
            }
        }
        for (cid, here) in changed {
            self.send_to_client(cid, &ServerMsg::AgentNotices { here });
        }
    }

    /// The most recently used window attached to `session`, or to any session when `None`: a
    /// focused one first, then the one focused last.
    fn most_recent_client(&self, session: Option<SessionId>) -> Option<ClientId> {
        self.clients
            .iter()
            .filter_map(|(&cid, c)| {
                let sid = c.attached_session?;
                if session.is_some_and(|want| want != sid) {
                    return None;
                }
                Some((cid, (c.window_focused, c.last_focus_seq, cid)))
            })
            .max_by_key(|(_, rank)| *rank)
            .map(|(cid, _)| cid)
    }

    fn pick_ui_prompt_gui(&self, session: Option<&str>) -> Option<ClientId> {
        let target_sid = if let Some(req) = session {
            Some(
                self.sessions
                    .values()
                    .find(|s| s.name == req || s.id.0.to_string() == req)?
                    .id,
            )
        } else {
            None
        };
        self.most_recent_client(target_sid)
    }

    fn dispatch_next_ui_prompt_for_gui(&mut self, gui_id: ClientId) {
        if self
            .ui_prompts
            .iter()
            .any(|p| p.gui_id == gui_id && p.dispatched)
        {
            return;
        }
        let next = self
            .ui_prompts
            .iter_mut()
            .find(|p| p.gui_id == gui_id && !p.dispatched)
            .map(|p| {
                p.dispatched = true;
                (p.id, p.prompt.clone())
            });
        if let Some((id, prompt)) = next {
            self.send_to_client(gui_id, &ServerMsg::UiPromptRequest { id, prompt });
        }
    }

    fn cancel_ui_prompts_for_client(&mut self, client_id: ClientId, detached_only: bool) {
        if self.ui_prompts.is_empty() {
            return;
        }
        let caller = PromptCaller::Client(client_id);
        let mut notify_callers: Vec<(PromptCaller, UiPromptId)> = Vec::new();
        let mut cancel_guis: Vec<(ClientId, UiPromptId)> = Vec::new();
        let mut remaining = Vec::with_capacity(self.ui_prompts.len());
        for p in self.ui_prompts.drain(..) {
            if p.gui_id == client_id {
                if p.caller != caller {
                    notify_callers.push((p.caller, p.id));
                }
            } else if !detached_only && p.caller == caller {
                if p.dispatched {
                    cancel_guis.push((p.gui_id, p.id));
                }
            } else {
                remaining.push(p);
            }
        }
        self.ui_prompts = remaining;

        for (caller, id) in notify_callers {
            let result = WireUiPromptResult::Cancelled {
                reason: "client_disconnected".to_string(),
            };
            self.answer_ui_prompt(caller, id, result);
        }
        for (gui_id, id) in cancel_guis {
            self.send_to_client(gui_id, &ServerMsg::UiPromptCancel { id });
            self.dispatch_next_ui_prompt_for_gui(gui_id);
        }
    }

    fn answer_ui_prompt(
        &mut self,
        caller: PromptCaller,
        id: UiPromptId,
        result: WireUiPromptResult,
    ) {
        match caller {
            PromptCaller::Client(client) => {
                self.send_to_client(client, &ServerMsg::UiPromptResponse { id, result });
            }
            PromptCaller::Shell(shell) => {
                let picked = match result {
                    WireUiPromptResult::Submitted { values, .. } => values.into_iter().next(),
                    WireUiPromptResult::Cancelled { .. } => None,
                };
                let answer = picked.map_or(ShellAnswer::Cancelled, ShellAnswer::Take);
                if let Some(recorder) = &self.recorder {
                    recorder.answer_shell(shell, answer);
                }
            }
        }
    }

    fn queue_ui_prompt(
        &mut self,
        caller: PromptCaller,
        gui_id: ClientId,
        prompt: WireUiPromptKind,
    ) {
        let id = UiPromptId(self.next_ui_prompt_id);
        self.next_ui_prompt_id = self.next_ui_prompt_id.wrapping_add(1).max(1);
        self.ui_prompts.push(PendingUiPrompt {
            id,
            caller,
            gui_id,
            prompt,
            dispatched: false,
            shell_told: false,
        });
        self.dispatch_next_ui_prompt_for_gui(gui_id);
    }

    /// The shell of a pane asks for a command of the history: show the search in the window
    /// someone sits at.
    fn on_shell_search(&mut self, shell: ShellId, search: ShellSearch) {
        let Some(recorder) = self.recorder.as_ref() else {
            return;
        };
        let session = self
            .panes
            .get(&search.pane)
            .and_then(|p| self.sessions.get(&p.session_id))
            .map(|s| s.name.clone());
        let window = session
            .as_deref()
            .filter(|_| recorder.enabled())
            .and_then(|name| self.pick_ui_prompt_gui(Some(name)));
        let (Some(session), Some(window)) = (session, window) else {
            recorder.answer_shell(shell, ShellAnswer::Nobody);
            return;
        };
        let prompt = WireUiPromptKind::History {
            pane: search.pane,
            session,
            dir: search.dir,
            project: search.project,
            words: search.line,
        };
        self.queue_ui_prompt(PromptCaller::Shell(shell), window, prompt);
    }

    /// The window `gui_id` searches the history, which it does as soon as it shows the search of a
    /// shell. From then on it has the keys. Those typed before are in the pane, and the shell drops
    /// them up to the NUL. Later ones are for its line again.
    fn on_search_shown(&mut self, gui_id: ClientId) {
        let shown = self.ui_prompts.iter_mut().find_map(|p| {
            let (PromptCaller::Shell(shell), WireUiPromptKind::History { pane, .. }) =
                (p.caller, &p.prompt)
            else {
                return None;
            };
            let first = p.gui_id == gui_id && p.dispatched && !p.shell_told;
            first.then(|| {
                p.shell_told = true;
                (shell, *pane)
            })
        });
        if let (Some((shell, pane)), Some(recorder)) = (shown, &self.recorder) {
            if let Some(p) = self.panes.get_mut(&pane) {
                p.pty.queue_write(b"\0");
            }
            recorder.search_is_open(shell);
        }
    }

    /// The shell waits no longer: the search was interrupted, or its pane closed.
    fn on_shell_search_dropped(&mut self, shell: ShellId) {
        let caller = PromptCaller::Shell(shell);
        if let Some(pos) = self.ui_prompts.iter().position(|p| p.caller == caller) {
            let prompt = self.ui_prompts.remove(pos);
            if prompt.dispatched {
                let id = prompt.id;
                self.send_to_client(prompt.gui_id, &ServerMsg::UiPromptCancel { id });
                self.dispatch_next_ui_prompt_for_gui(prompt.gui_id);
            }
        }
    }

    /// Say of each entry where the output of its run still is.
    fn with_outputs(
        &self,
        found: Vec<(WireHistoryEntry, Option<String>)>,
    ) -> Vec<WireHistoryEntry> {
        let mut outputs: HashMap<&str, Option<WireRunOutput>> = found
            .iter()
            .filter_map(|(_, run)| Some((run.as_deref()?, None)))
            .collect();
        if !outputs.is_empty() {
            for (&pane, p) in &self.panes {
                for (run, row) in p.commands.runs(&p.terminal) {
                    if let Some(output) = outputs.get_mut(run)
                        && row().is_some()
                        && let Some(session) = self.sessions.get(&p.session_id)
                    {
                        *output = Some(WireRunOutput {
                            session: session.name.clone(),
                            pane,
                            run: run.to_string(),
                        });
                    }
                }
            }
        }
        let outputs: Vec<Option<WireRunOutput>> = found
            .iter()
            .map(|(_, run)| outputs.get(run.as_deref()?).cloned().flatten())
            .collect();
        found
            .into_iter()
            .zip(outputs)
            .map(|((entry, _), output)| WireHistoryEntry { output, ..entry })
            .collect()
    }

    /// Pass a host request to the most recently used window that takes them, attached here or
    /// showing another host.
    fn request_host(&mut self, caller_id: ClientId, host: String, op: WireHostOp) {
        let window = self
            .clients
            .iter()
            .filter(|(_, c)| c.takes_host_requests)
            .max_by_key(|&(&cid, c)| (c.window_focused, c.last_focus_seq, cid))
            .map(|(&cid, _)| cid);
        let Some(window_id) = window else {
            self.send_to_client(
                caller_id,
                &ServerMsg::Error {
                    message: "no iskra window of this machine is open".to_string(),
                },
            );
            return;
        };
        let id = HostRequestId(self.next_host_request_id);
        self.next_host_request_id = self.next_host_request_id.wrapping_add(1).max(1);
        self.host_requests.push(PendingHostRequest {
            id,
            caller_id,
            window_id,
        });
        self.send_to_client(window_id, &ServerMsg::HostRequest { id, host, op });
    }

    /// Forget the requests a client that is gone made, and fail the ones it was to carry out.
    fn cancel_host_requests_for_client(&mut self, client_id: ClientId) {
        self.host_requests.retain(|r| r.caller_id != client_id);
        let orphaned: Vec<ClientId> = self
            .host_requests
            .extract_if(.., |r| r.window_id == client_id)
            .map(|r| r.caller_id)
            .collect();
        for caller_id in orphaned {
            self.send_to_client(
                caller_id,
                &ServerMsg::Error {
                    message: "the window closed before it answered".to_string(),
                },
            );
        }
    }

    /// Pass a target `iskra open` resolved to the window that shows its pane's session, the one
    /// used last of those, to route by that window's `[open]` rules (ADR-0039). With no such
    /// window the asker is told at once, and routes it by its own machine's rules. It is told the
    /// same when the window does not take the ask in time.
    fn ask_window_to_open(&mut self, caller_id: ClientId, request_id: RequestId, ask: WireOpenAsk) {
        // A pane that is gone is in no session a window shows.
        let window = self
            .panes
            .get(&ask.pane)
            .and_then(|p| self.most_recent_client(Some(p.session_id)));
        let Some(window_id) = window else {
            let reply = WireReply::Opened(WireOpenAnswer::NoWindow);
            let id = request_id;
            self.send_to_client(caller_id, &ServerMsg::Reply { id, reply });
            return;
        };
        let id = OpenAskId(self.next_open_ask_id);
        self.next_open_ask_id = self.next_open_ask_id.wrapping_add(1).max(1);
        self.open_asks.push(PendingOpenAsk {
            id,
            caller_id,
            request_id,
            window_id,
            taken: false,
        });
        self.send_to_client(window_id, &ServerMsg::OpenAsk { id, ask });
        self.give_up_open_ask_after(id, Duration::from_millis(OPEN_ASK_TAKEN_WITHIN_MS));
    }

    /// Tell the asker of open `id` that no window is there when `patience` passes and the window
    /// has not taken the ask: it is attached, but may be on a machine that is suspended or
    /// behind a link that is down, and the asker would wait until the connection breaks. The
    /// window finds the ask gone when it takes it late, and opens nothing.
    fn give_up_open_ask_after(&mut self, id: OpenAskId, patience: Duration) {
        let timer = Timer::from_duration(patience);
        let armed = self
            .loop_handle
            .insert_source(timer, move |_, _, state: &mut ServerState| {
                let ignored = |a: &PendingOpenAsk| a.id == id && !a.taken;
                if let Some(pos) = state.open_asks.iter().position(ignored) {
                    let ask = state.open_asks.remove(pos);
                    let reply = WireReply::Opened(WireOpenAnswer::NoWindow);
                    let id = ask.request_id;
                    state.send_to_client(ask.caller_id, &ServerMsg::Reply { id, reply });
                }
                TimeoutAction::Drop
            });
        if let Err(e) = armed {
            log_line!("[iskra-server] no deadline for an open: {e}");
        }
    }

    /// The window asked takes open `id`: whether its asker still waits. Only then does the
    /// window open anything, so an ask the asker gave up on is never carried out as well.
    fn take_open_ask(&mut self, window_id: ClientId, id: OpenAskId) -> bool {
        let asked = |a: &&mut PendingOpenAsk| a.id == id && a.window_id == window_id;
        match self.open_asks.iter_mut().find(asked) {
            Some(ask) => {
                ask.taken = true;
                true
            }
            None => false,
        }
    }

    /// The window asked answered: its answer is the asker's reply. An answer from any other
    /// client, or to an ask whose asker is gone, is dropped.
    fn answer_open_ask(&mut self, window_id: ClientId, id: OpenAskId, answer: WireOpenAnswer) {
        let asked = |a: &PendingOpenAsk| a.id == id && a.window_id == window_id;
        let Some(pos) = self.open_asks.iter().position(asked) else {
            return;
        };
        let ask = self.open_asks.remove(pos);
        self.send_to_client(
            ask.caller_id,
            &ServerMsg::Reply {
                id: ask.request_id,
                reply: WireReply::Opened(answer),
            },
        );
    }

    /// Forget the opens a client that is gone asked for, and fail the ones it was to route. They
    /// are not routed again by the asker: the window may have opened the target already.
    fn cancel_open_asks_for_client(&mut self, client_id: ClientId) {
        self.open_asks.retain(|a| a.caller_id != client_id);
        let orphaned: Vec<PendingOpenAsk> = self
            .open_asks
            .extract_if(.., |a| a.window_id == client_id)
            .collect();
        for ask in orphaned {
            // A window opens nothing before it took the ask, so the asker may still route it
            // itself. One that took it has maybe opened the target already.
            let reply = if ask.taken {
                WireReply::Error {
                    message: "the window closed before it answered".to_string(),
                }
            } else {
                WireReply::Opened(WireOpenAnswer::NoWindow)
            };
            let id = ask.request_id;
            self.send_to_client(ask.caller_id, &ServerMsg::Reply { id, reply });
        }
    }

    /// For methods that return `io::Result`: a session that vanished is an error, not a panic.
    fn session_mut(&mut self, id: SessionId) -> io::Result<&mut Session> {
        self.sessions
            .get_mut(&id)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "session no longer exists"))
    }

    fn attached_client_count(&self, session_id: SessionId) -> u32 {
        self.clients
            .values()
            .filter(|c| c.attached_session == Some(session_id))
            .count() as u32
    }

    /// Broadcast a structured server event to matching subscribers.
    ///
    /// Zero-overhead fast path when no client is subscribed (`event_subscriber_count == 0`):
    /// `build` is never invoked and no timestamp/allocations occur.
    fn emit_event_raw<F>(&mut self, session: Option<(SessionId, String, bool)>, build: F)
    where
        F: FnOnce() -> WireEventKind,
    {
        if self.event_subscriber_count == 0 {
            return;
        }
        let kind = build();
        let seq = self.next_event_seq;
        self.next_event_seq = self.next_event_seq.wrapping_add(1).max(1);
        let (sid, sname, hidden) = match session {
            Some((id, name, hidden)) => (Some(id), Some(name), hidden),
            None => (None, None, false),
        };
        let ev = WireEvent {
            seq,
            timestamp_ms: Self::unix_now_ms(),
            session: sid,
            session_name: sname,
            session_hidden: hidden,
            kind,
        };
        let targets: Vec<ClientId> = self
            .clients
            .iter()
            .filter_map(|(&cid, c)| {
                c.event_sub
                    .as_ref()
                    .is_some_and(|sub| sub.matches(&ev))
                    .then_some(cid)
            })
            .collect();
        if targets.is_empty() {
            return;
        }
        let msg = ServerMsg::Event(Box::new(ev));
        for cid in targets {
            let overloaded = self.clients.get(&cid).is_some_and(|c| {
                !c.is_window && c.writer.pending_bytes() >= MAX_EVENT_SUBSCRIBER_BUFFER_BYTES
            });
            if overloaded {
                self.disconnect_client(cid, "event subscriber fell behind");
            } else {
                self.send_to_client(cid, &msg);
            }
        }
    }

    fn emit_session_event<F>(&mut self, session_id: SessionId, build: F)
    where
        F: FnOnce() -> WireEventKind,
    {
        if self.event_subscriber_count == 0 {
            return;
        }
        let Some((name, hidden)) = self
            .sessions
            .get(&session_id)
            .map(|s| (s.name.clone(), s.hidden))
        else {
            return;
        };
        self.emit_event_raw(Some((session_id, name, hidden)), build);
    }

    fn emit_pane_focused(&mut self, session_id: SessionId, prev: Option<PaneId>, next: PaneId) {
        if prev == Some(next) || self.event_subscriber_count == 0 {
            return;
        }
        let floating = self
            .sessions
            .get(&session_id)
            .is_some_and(|s| s.floating.as_ref().is_some_and(|f| f.pane_id == next));
        let tab = self.panes.get(&next).and_then(|p| p.tab_id);
        self.emit_session_event(session_id, || WireEventKind::PaneFocused {
            tab,
            pane: next,
            previous_pane: prev,
            floating,
        });
    }

    fn emit_layout_changed(&mut self, session_id: SessionId, tab_id: TabId) {
        if self.event_subscriber_count == 0 {
            return;
        }
        let Some((zoomed, pane_count)) = self.sessions.get(&session_id).and_then(|s| {
            s.tabs
                .iter()
                .find(|t| t.id == tab_id)
                .map(|t| (t.zoomed && t.tree.pane_count() > 1, t.tree.pane_count()))
        }) else {
            return;
        };
        self.emit_session_event(session_id, || WireEventKind::LayoutChanged {
            tab: tab_id,
            zoomed,
            pane_count,
        });
    }

    fn send_to_client(&mut self, client_id: ClientId, msg: &ServerMsg) {
        let Some(client) = self.clients.get_mut(&client_id) else {
            return;
        };
        if client.write_failed.is_some() {
            return;
        }
        let hold = self.hold_flushes;
        if !hold
            && !client.writer.is_empty()
            && let Err(e) = client.writer.flush_nonblocking(&mut &*client.stream)
        {
            self.client_write_failed(client_id, format!("write failed: {e}"));
            return;
        }
        if client.writer.pending_bytes() > MAX_CLIENT_OUTBOUND_BUFFER_BYTES {
            self.disconnect_client(client_id, "client outbound buffer exceeded limit");
            return;
        }
        let result = enqueue_or_say_why(&mut client.writer, client_id, msg).and_then(|len| {
            if hold {
                return Ok(len);
            }
            client
                .writer
                .flush_nonblocking(&mut &*client.stream)
                .map(|()| len)
        });
        match result {
            Ok(len) => {
                if self.debug_ipc.enabled() && self.debug_ipc.logs(msg.is_high_frequency()) {
                    log_sent(client_id, msg, len);
                }
                if self
                    .clients
                    .get(&client_id)
                    .is_some_and(|c| c.writer.pending_bytes() > MAX_CLIENT_OUTBOUND_BUFFER_BYTES)
                {
                    self.disconnect_client(client_id, "client outbound buffer exceeded limit");
                }
            }
            Err(e) => self.client_write_failed(client_id, format!("write failed: {e}")),
        }
    }

    fn flush_all_clients(&mut self) {
        let mut failed: Option<Vec<(ClientId, io::Error)>> = None;
        for (&id, client) in &mut self.clients {
            if !client.writer.is_empty()
                && let Err(e) = client.writer.flush_nonblocking(&mut &*client.stream)
            {
                failed.get_or_insert_with(Vec::new).push((id, e));
            }
        }
        if let Some(failed) = failed {
            for (id, e) in failed {
                self.client_write_failed(id, format!("write failed: {e}"));
            }
        }
    }

    /// Why `pane` cannot be moved or resized among the splits of a tab, if it cannot.
    fn not_in_a_split(&self, pane: PaneId) -> Option<String> {
        let Some(p) = self.panes.get(&pane) else {
            return Some(format!("pane {} not found", pane.0));
        };
        (self.sessions.get(&p.session_id)?.popup() == Some(pane))
            .then(|| format!("pane {} is a popup, not a split of a tab", pane.0))
    }

    fn resolve_session(&self, client_id: ClientId, requested: Option<&str>) -> Option<SessionId> {
        if let Some(name) = requested {
            return self
                .sessions
                .values()
                .find(|s| s.name == name || s.id.0.to_string() == name)
                .map(|s| s.id);
        }
        if let Some(sid) = self
            .clients
            .get(&client_id)
            .and_then(|c| c.attached_session)
        {
            return Some(sid);
        }
        // Fallback for CLI commands without `--session`: prefer `"main"` or lowest session ID.
        self.sessions
            .values()
            .find(|s| s.name == "main")
            .or_else(|| self.sessions.values().min_by_key(|s| s.id.0))
            .map(|s| s.id)
    }

    fn send_focus_event(&mut self, pane_id: PaneId, focused: bool) {
        if let Some(pane) = self.panes.get_mut(&pane_id)
            && let Some(seq) = pane.terminal.encode_focus(focused)
        {
            pane.pty.queue_write(&seq);
        }
    }

    /// Route `FocusLost` to `prev` and `FocusGained` to `next` when focus transitions inside a
    /// focused session.
    fn transition_focus(&mut self, session_id: SessionId, prev: Option<PaneId>, next: PaneId) {
        if prev == Some(next) {
            return;
        }
        self.emit_pane_focused(session_id, prev, next);
        let window_focused = self
            .sessions
            .get(&session_id)
            .is_some_and(|s| s.window_focused);
        if !window_focused {
            return;
        }
        if let Some(old) = prev {
            self.send_focus_event(old, false);
        }
        self.send_focus_event(next, true);
    }

    /// Carry out `msg`. `false` ends the connection.
    fn handle_client_msg(&mut self, client_id: ClientId, msg: ClientMsg) -> bool {
        let before = self.focus_of_window(client_id);
        let go_on = self.carry_out(client_id, msg);
        let after = self.focus_of_window(client_id);
        if before != after
            && let Some(client) = self.clients.get_mut(&client_id)
        {
            client.focus_moved = match (before, after) {
                (Some((session, left)), Some((shown, to))) if session == shown => {
                    let mut moved = client.focus_moved.take().unwrap_or_default();
                    if !moved.from.contains(&left) {
                        moved.from.push(left);
                    }
                    moved.to = Some(to);
                    Some(moved)
                }
                _ => None,
            };
        }
        go_on
    }

    /// The session and pane that a window with a person at it is on.
    fn focus_of_window(&self, client_id: ClientId) -> Option<(SessionId, PaneId)> {
        let client = self.clients.get(&client_id).filter(|c| c.is_window)?;
        let session = self.sessions.get(&client.attached_session?)?;
        Some((session.id, session.focused_pane()))
    }

    /// The pane a key is for that names `pane`. A window names the pane it shows as focused, and
    /// hears of a move it asked for one round trip later: the keys typed since are for where the
    /// focus went, not for the pane left.
    fn typed_into(&mut self, client_id: ClientId, pane: PaneId) -> PaneId {
        let focused = self.focus_of_window(client_id).map(|(_, focused)| focused);
        let Some(client) = self.clients.get_mut(&client_id) else {
            return pane;
        };
        let Some(moved) = &client.focus_moved else {
            return pane;
        };
        if focused == Some(pane) && moved.from.contains(&pane) {
            return pane;
        }
        match moved.to.filter(|to| self.panes.contains_key(to)) {
            Some(to) if moved.from.contains(&pane) => to,
            // The window has caught up.
            _ => {
                client.focus_moved = None;
                pane
            }
        }
    }

    fn carry_out(&mut self, client_id: ClientId, msg: ClientMsg) -> bool {
        if !matches!(msg, ClientMsg::Hello { .. } | ClientMsg::Inventory)
            && !self.clients.get(&client_id).is_some_and(|c| c.handshaked)
        {
            self.send_to_client(
                client_id,
                &ServerMsg::Error {
                    message: "protocol error: expected ClientMsg::Hello handshake first"
                        .to_string(),
                },
            );
            return false;
        }
        match msg {
            ClientMsg::Hello { protocol_version } => {
                if protocol_version != PROTOCOL_VERSION {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: format!(
                                "protocol mismatch: client v{protocol_version}, server v{PROTOCOL_VERSION}"
                            ),
                        },
                    );
                    return false;
                }
                if let Some(client) = self.clients.get_mut(&client_id) {
                    client.handshaked = true;
                }
                self.send_to_client(
                    client_id,
                    &ServerMsg::Welcome {
                        protocol_version: PROTOCOL_VERSION,
                    },
                );
            }
            // Frozen and version-independent (ADR-0016): any client may ask, handshake or not.
            ClientMsg::Inventory => {
                let mut sessions: Vec<&Session> = self.sessions.values().collect();
                sessions.sort_by_key(|s| s.id.0);
                let sessions = sessions
                    .into_iter()
                    .map(|s| InventorySession {
                        name: s.name.clone(),
                        tabs: s.tabs.len() as u32,
                        panes: u32::from(s.pane_count()),
                        attached_clients: self.attached_client_count(s.id),
                    })
                    .collect();
                self.send_to_client(
                    client_id,
                    &ServerMsg::Inventory(Inventory {
                        protocol_version: PROTOCOL_VERSION,
                        sessions,
                    }),
                );
            }
            ClientMsg::Attach { session, viewport } => {
                let target_name = session.unwrap_or_else(|| "main".to_string());
                let viewport = viewport.sanitized();

                let existing = self
                    .sessions
                    .values()
                    .find(|s| s.name == target_name)
                    .map(|s| s.id);

                let session_id = match existing {
                    Some(sid) => sid,
                    None => {
                        if let Err(message) = validate_session_name(&target_name) {
                            self.send_to_client(client_id, &ServerMsg::Error { message });
                            return true;
                        }
                        match self.create_session(target_name, viewport) {
                            Ok(sid) => sid,
                            Err(e) => {
                                self.send_to_client(
                                    client_id,
                                    &ServerMsg::Error {
                                        message: format!("failed to spawn session: {e}"),
                                    },
                                );
                                return true;
                            }
                        }
                    }
                };

                let prev_session = self
                    .clients
                    .get(&client_id)
                    .and_then(|c| c.attached_session);
                if let Some(client) = self.clients.get_mut(&client_id) {
                    client.attached_session = Some(session_id);
                    client.viewport = Some(viewport);
                    client.is_window = true;
                    client.in_flight_frame = None;
                    // The GUI drops session textures on `Attached`; preserve watched panes.
                    client.images.retain_panes(&client.watched);
                }
                self.mark_session_attached(session_id);
                self.bump_client_focus_seq(client_id, true);
                if prev_session != Some(session_id) {
                    if let Some(old_sid) = prev_session
                        && self.sessions.contains_key(&old_sid)
                    {
                        self.fit_to_window_left(old_sid);
                        self.sync_session_window_focus(old_sid);
                        let attached_clients = self.attached_client_count(old_sid);
                        self.emit_session_event(old_sid, || WireEventKind::ClientDetached {
                            attached_clients,
                        });
                    }
                    let attached_clients = self.attached_client_count(session_id);
                    self.emit_session_event(session_id, || WireEventKind::ClientAttached {
                        attached_clients,
                    });
                }
                self.sync_session_window_focus(session_id);

                self.resize_session_viewport(session_id, viewport);

                let (session_name, session_cwd, tab_id, focused_pane) = {
                    let s = &self.sessions[&session_id];
                    (
                        s.name.clone(),
                        s.cwd.clone(),
                        s.active_tab().id,
                        s.focused_pane(),
                    )
                };
                self.send_to_client(
                    client_id,
                    &ServerMsg::Attached {
                        session: session_id,
                        session_name,
                        session_cwd,
                        tab: tab_id,
                        pane: focused_pane,
                    },
                );
                self.send_all_notes_once(client_id);
                // To every attached client, not only this one: its size may have resized the
                // session under the others.
                self.broadcast_layout_and_frames(session_id, true);
            }
            ClientMsg::Detach => {
                self.leave_session(client_id);
                self.send_to_client(client_id, &ServerMsg::Ok);
                return false;
            }
            ClientMsg::Leave => {
                self.leave_session(client_id);
                if let Some(client) = self.clients.get_mut(&client_id) {
                    client.follows_notes = false;
                    client.in_flight_frame = None;
                }
                self.send_to_client(client_id, &ServerMsg::Ok);
            }
            ClientMsg::IdentifyWindow => {
                if let Some(client) = self.clients.get_mut(&client_id) {
                    client.is_window = true;
                }
                self.pick_window_for_agent_notices();
                // The windows open while the config changed handed over what it says; there may
                // have been none.
                match self.config_file.read_if_changed() {
                    Some(Ok((cfg, _))) => self.apply_server_settings(cfg.server_settings()),
                    Some(Err(e)) => log_line!("iskra-server config error: {e}"),
                    None => {}
                }
            }
            ClientMsg::ResizeViewport { viewport } => {
                let viewport = viewport.sanitized();
                if let Some(client) = self.clients.get_mut(&client_id)
                    && let Some(sid) = client.attached_session
                {
                    client.viewport = Some(viewport);
                    self.resize_session_viewport(sid, viewport);
                    self.broadcast_layout_and_frames(sid, true);
                }
            }
            ClientMsg::KeyInput { pane, event } => {
                let pane = self.typed_into(client_id, pane);
                let input = wire_to_key_input(&event);
                if !self.enter_only_returns(client_id, pane, &input) {
                    self.write_key(client_id, pane, &input);
                }
            }
            ClientMsg::SendKeys { pane, keys } => {
                let reply = match self.send_keys(client_id, pane, &keys) {
                    Ok(()) => ServerMsg::Ok,
                    Err(message) => ServerMsg::Error { message },
                };
                self.send_to_client(client_id, &reply);
            }
            ClientMsg::MouseInput { pane, event } => {
                if let Some(p) = self.panes.get_mut(&pane) {
                    let input = wire_to_mouse_input(&event);
                    p.terminal
                        .encode_mouse_into(&input, &mut self.key_encode_scratch);
                    if !self.key_encode_scratch.is_empty() {
                        p.pty.queue_write(&self.key_encode_scratch);
                        p.immediate_flush_requested = true;
                    }
                }
            }
            ClientMsg::DisplayRefresh { millihertz } => {
                if let Some(client) = self.clients.get_mut(&client_id) {
                    client.frame_interval = Some(frame_interval_for_refresh(millihertz));
                    if self.debug_render {
                        log_line!(
                            "[iskra:srv] client={} display refresh={:.2}Hz frame_interval={:?}",
                            client_id,
                            f64::from(millihertz) / 1000.0,
                            client.frame_interval
                        );
                    }
                }
            }
            ClientMsg::WindowFocus { focused } => {
                self.bump_client_focus_seq(client_id, focused);
                if let Some(sid) = self
                    .clients
                    .get(&client_id)
                    .and_then(|c| c.attached_session)
                {
                    self.sync_session_window_focus(sid);
                }
            }
            ClientMsg::Paste { pane, text } => {
                // Whoever pastes wants to see where it lands.
                self.scroll_client_view(client_id, pane, ScrollTo::Bottom);
                if let Some(p) = self.panes.get_mut(&pane) {
                    let encoded = p.terminal.encode_paste(&text);
                    if !encoded.is_empty() {
                        if !p.pty.queue_write(&encoded) {
                            let message = format!("pane {} input buffer is full", pane.0);
                            self.send_to_client(client_id, &ServerMsg::Error { message });
                            return true;
                        }
                        p.note_input(&encoded);
                        p.immediate_flush_requested = true;
                    }
                }
            }
            ClientMsg::Scroll { pane, delta } => {
                self.scroll_client_view(client_id, pane, ScrollTo::Delta(delta));
            }
            ClientMsg::Wheel { pane, lines } => {
                let arrows = self
                    .panes
                    .get(&pane)
                    .is_some_and(|p| p.terminal.wheel_presses_arrows());
                if arrows {
                    let name = if lines < 0 { "Up" } else { "Down" };
                    for _ in 0..lines.unsigned_abs().min(MAX_WHEEL_ARROWS) {
                        self.press_named_key(client_id, pane, name);
                    }
                } else {
                    self.scroll_client_view(client_id, pane, ScrollTo::Delta(lines));
                }
            }
            ClientMsg::ScrollTop { pane } => {
                self.scroll_client_view(client_id, pane, ScrollTo::Top);
            }
            ClientMsg::ScrollBottom { pane } => {
                self.scroll_client_view(client_id, pane, ScrollTo::Bottom);
            }
            ClientMsg::ScrollToRun { pane, run } => {
                let row = self.panes.get(&pane).and_then(|p| {
                    let mut runs = p.commands.runs(&p.terminal);
                    runs.find_map(|(id, row)| (id == run).then(row))?
                });
                if let Some(row) = row {
                    self.scroll_client_view(client_id, pane, ScrollTo::Row(row));
                }
            }
            ClientMsg::ScrollToRow { pane, row } => {
                self.scroll_client_view(client_id, pane, ScrollTo::Row(row));
            }
            ClientMsg::HoldView { pane, hold } => {
                self.hold_client_view(client_id, pane, hold);
            }
            ClientMsg::SearchScrollback {
                pane,
                query,
                case_sensitive,
                around,
            } => {
                const MAX_SEARCH_MATCHES: usize = 4096;
                let around = (self.row_of_client(client_id, pane, around.0), around.1);
                // The rows in the answer count from where the client then knows them to be.
                self.refresh_client_view(client_id, pane);
                if let Some(p) = self.panes.get_mut(&pane) {
                    let (matches, truncated) = p.terminal.search_scrollback(
                        &query,
                        case_sensitive,
                        around,
                        MAX_SEARCH_MATCHES,
                    );
                    let wire_matches = matches.into_iter().map(search_match_to_wire).collect();
                    self.send_to_client(
                        client_id,
                        &ServerMsg::SearchResults {
                            pane,
                            query,
                            matches: wire_matches,
                            truncated,
                        },
                    );
                } else {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: format!("pane {} not found", pane.0),
                        },
                    );
                }
            }
            ClientMsg::ExtractRange {
                pane,
                start_row,
                start_col,
                end_row,
                end_col,
                mode,
            } => self.answer_bare(
                client_id,
                WireRequest::ExtractRange {
                    pane,
                    start_row,
                    start_col,
                    end_row,
                    end_col,
                    mode,
                },
            ),
            ClientMsg::SendText {
                pane,
                text,
                refuse_if_waiting,
                bracketed,
                require_bracketed,
                require_agent,
            } => self.answer_bare(
                client_id,
                WireRequest::SendText {
                    pane,
                    text,
                    refuse_if_waiting,
                    bracketed,
                    require_bracketed,
                    require_agent,
                },
            ),
            // Answered from a worker thread: it looks at the filesystem.
            ClientMsg::Request {
                id,
                request: WireRequest::LocatePath { pane, location },
            } => self.dispatch_locate_path(client_id, id, pane, &location),
            ClientMsg::Request {
                id,
                request:
                    WireRequest::OpenInEditor {
                        pane,
                        path,
                        line,
                        col,
                        cd_pane,
                    },
            } => self.dispatch_open_in_editor(client_id, id, pane, (&path, line, col), cd_pane),
            ClientMsg::Request {
                id,
                request:
                    WireRequest::CallPaneMethod {
                        pane,
                        method,
                        params_json,
                        timeout_ms,
                    },
            } => {
                let timeout = timeout_ms.map(|ms| Duration::from_millis(ms.into()));
                self.dispatch_call_pane_method(client_id, id, pane, method, params_json, timeout);
            }
            ClientMsg::Request {
                id,
                request: WireRequest::OpenInWindow(ask),
            } => self.ask_window_to_open(client_id, id, ask),
            ClientMsg::AnswerOpenAsk { id, answer } => self.answer_open_ask(client_id, id, answer),
            ClientMsg::Request {
                id,
                request:
                    request @ (WireRequest::SearchHistory(_)
                    | WireRequest::ImportHistory { .. }
                    | WireRequest::DeleteFromHistory { .. }),
            } => {
                let asker = Asker {
                    client: client_id,
                    request: id,
                };
                if let WireRequest::DeleteFromHistory { text } = &request {
                    // One that still runs is not named when it ends.
                    for p in self.panes.values_mut() {
                        p.reported.retain(|(_, reported)| reported != text);
                    }
                }
                self.on_search_shown(client_id);
                let asked = match &mut self.recorder {
                    Some(recorder) => recorder.ask(asker, request),
                    None => Err("this daemon keeps no history of commands".to_string()),
                };
                if let Err(message) = asked {
                    let reply = WireReply::Error { message };
                    self.send_to_client(client_id, &ServerMsg::Reply { id, reply });
                }
            }
            ClientMsg::Request { id, request } => {
                let (reply, after) = self.answer_request(client_id, request);
                self.send_to_client(client_id, &ServerMsg::Reply { id, reply });
                self.finish_request(after);
            }
            ClientMsg::JumpTo { pane, stop, delta } => {
                let moved = self.scroll_client_view(client_id, pane, ScrollTo::Stop(stop, delta));
                if self.debug_osc {
                    log_line!(
                        "[iskra:osc] pane={} jump_to {stop:?} delta={delta} moved={moved}",
                        pane.0
                    );
                }
            }
            ClientMsg::QueryCommandOutput {
                pane,
                at_row,
                yank,
                source,
            } => {
                let at_row = at_row.map(|row| self.row_of_client(client_id, pane, row));
                self.refresh_client_view(client_id, pane);
                if let Some(p) = self.panes.get(&pane) {
                    let (range, text, turn) = resolve_block(p, at_row, yank, source);
                    if self.debug_osc {
                        log_line!(
                            "[iskra:osc] pane={} query_output at_row={at_row:?} yank={yank} source={source:?} turn={} range={range:?} bytes={}",
                            pane.0,
                            turn.is_some(),
                            text.as_ref().map_or(0, String::len)
                        );
                    }
                    self.send_to_client(
                        client_id,
                        &ServerMsg::CommandOutputRange {
                            pane,
                            range,
                            text,
                            turn,
                        },
                    );
                } else {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: format!("pane {} not found", pane.0),
                        },
                    );
                }
            }
            ClientMsg::QueryHyperlink {
                pane,
                row,
                col,
                open,
            } => {
                // `row` counts from the top of what this client is shown.
                let view = self
                    .clients
                    .get(&client_id)
                    .and_then(|c| c.scrolled.get(&pane));
                let uri = self.panes.get(&pane).and_then(|p| match view {
                    Some(view) => {
                        let top = view.top_for_query(&p.terminal)?;
                        p.terminal.hyperlink_at_screen(col, top + u64::from(row))
                    }
                    None => p.terminal.hyperlink_at_viewport(col, row),
                });
                if self.debug_osc {
                    log_line!(
                        "[iskra:osc] pane={} osc8 query ({row},{col}) open={open} uri={uri:?}",
                        pane.0
                    );
                }
                self.send_to_client(
                    client_id,
                    &ServerMsg::HyperlinkUri {
                        pane,
                        row,
                        col,
                        uri,
                        open,
                    },
                );
            }
            ClientMsg::FrameAck { seq } => {
                if let Some(client) = self.clients.get_mut(&client_id)
                    && let Some((in_flight, sent_at)) = client.in_flight_frame
                    && seq >= in_flight
                {
                    if self.debug_render {
                        let rtt = sent_at.elapsed().as_secs_f64() * 1000.0;
                        if rtt >= 10.0 {
                            log_line!(
                                "[iskra:srv] +{}ms ack seq={seq} rtt={rtt:.2}ms",
                                self.start_time.elapsed().as_millis()
                            );
                        }
                    }
                    client.in_flight_frame = None;
                }
            }
            ClientMsg::RequestResync => {
                let Some(client) = self.clients.get_mut(&client_id) else {
                    return true;
                };
                client.in_flight_frame = None;
                let mut panes = client.watched.clone();
                if let Some(s) = client
                    .attached_session
                    .and_then(|sid| self.sessions.get(&sid))
                {
                    for (pid, _, _) in s.visible_pane_rects() {
                        if !panes.contains(&pid) {
                            panes.push(pid);
                        }
                    }
                }
                for pid in panes {
                    self.send_full_frame_to_viewers(pid);
                }
            }
            ClientMsg::ListSessions => {
                let mut list: Vec<SessionInfo> = self
                    .sessions
                    .values()
                    .map(|s| {
                        let focused = s.focused_pane();
                        let title = self
                            .panes
                            .get(&focused)
                            .map(|p| p.title.clone())
                            .unwrap_or_default();
                        let attached = self
                            .clients
                            .values()
                            .filter(|c| c.attached_session == Some(s.id))
                            .count() as u32;
                        let (cols, rows) = s.full_grid();
                        SessionInfo {
                            id: s.id,
                            name: s.name.clone(),
                            active_tab: s.active_tab().id,
                            focused_pane: focused,
                            tab_count: s.tabs.len() as u16,
                            pane_count: s.pane_count(),
                            cols,
                            rows,
                            attached_clients: attached,
                            title,
                        }
                    })
                    .collect();
                list.sort_by_key(|s| s.id.0);
                self.send_to_client(client_id, &ServerMsg::Sessions(list));
            }
            ClientMsg::KillSession { target } => {
                let target_id = self
                    .sessions
                    .values()
                    .find(|s| s.name == target || s.id.0.to_string() == target)
                    .map(|s| s.id);
                if let Some(sid) = target_id {
                    self.remove_session(sid);
                    self.send_to_client(client_id, &ServerMsg::Ok);
                } else {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: format!("session not found: {target}"),
                        },
                    );
                }
            }
            ClientMsg::GetLayout { session } => {
                if let Some(sid) = self.resolve_session(client_id, session.as_deref())
                    && let Some(layout) = self.build_layout_snapshot(sid)
                {
                    self.send_to_client(client_id, &ServerMsg::LayoutUpdate(layout));
                } else {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: "no matching session".to_string(),
                        },
                    );
                }
            }
            ClientMsg::NewSession {
                name,
                cols,
                rows,
                cwd,
                command,
                pinned,
                hidden,
            } => self.answer_bare(
                client_id,
                WireRequest::NewSession {
                    name,
                    cols,
                    rows,
                    cwd,
                    start_cwd: None,
                    command,
                    env: Vec::new(),
                    pinned,
                    hidden,
                },
            ),
            ClientMsg::NewTab {
                session,
                name,
                cwd,
                command,
                focus,
            } => self.answer_bare(
                client_id,
                WireRequest::NewTab {
                    session,
                    name,
                    cwd,
                    command,
                    env: Vec::new(),
                    focus,
                },
            ),
            ClientMsg::SelectTab {
                session,
                index,
                create_if_missing,
            } => {
                let Some(sid) = self.resolve_session(client_id, session.as_deref()) else {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: "no matching session".to_string(),
                        },
                    );
                    return true;
                };
                if index == 0 {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: "tab index is 1-based".to_string(),
                        },
                    );
                    return true;
                }
                let existing_pos = self.sessions[&sid]
                    .tabs
                    .iter()
                    .position(|t| t.slot == index);
                if let Some(pos) = existing_pos {
                    let prev_tab = self.sessions[&sid].active_tab().id;
                    let prev = self.sessions[&sid].focused_pane();
                    if let Some(s) = self.sessions.get_mut(&sid) {
                        s.active_tab_idx = pos;
                    }
                    let (new_tab_id, new_slot, new_name, next) = {
                        let s = &self.sessions[&sid];
                        let t = s.active_tab();
                        (t.id, t.slot, t.name.clone(), s.focused_pane())
                    };
                    if new_tab_id != prev_tab {
                        self.emit_session_event(sid, || WireEventKind::TabSelected {
                            tab: new_tab_id,
                            slot: new_slot,
                            name: new_name,
                        });
                    }
                    self.transition_focus(sid, Some(prev), next);
                    self.apply_session_layout_sizes(sid);
                    self.broadcast_layout_and_frames(sid, true);
                    self.send_to_client(client_id, &ServerMsg::Ok);
                } else if create_if_missing {
                    match self.add_tab(sid, Some(index), None, PaneSpawn::default(), true) {
                        Ok((tab_id, pane_id)) => {
                            self.send_to_client(
                                client_id,
                                &ServerMsg::PaneCreated {
                                    session: sid,
                                    tab: tab_id,
                                    pane: pane_id,
                                },
                            );
                            self.broadcast_layout_and_frames(sid, true);
                        }
                        Err(e) => {
                            self.send_to_client(
                                client_id,
                                &ServerMsg::Error {
                                    message: format!("failed to create tab: {e}"),
                                },
                            );
                        }
                    }
                } else {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: format!("tab {index} not found"),
                        },
                    );
                }
            }
            ClientMsg::RenameTab { tab, name } => {
                self.answer_bare(client_id, WireRequest::RenameTab { tab, name });
            }
            ClientMsg::SplitPane {
                session,
                pane,
                axis,
                ratio,
                cwd,
                command,
                focus,
            } => self.answer_bare(
                client_id,
                WireRequest::SplitPane {
                    session,
                    pane,
                    axis,
                    ratio,
                    cwd,
                    command,
                    env: Vec::new(),
                    focus,
                },
            ),
            ClientMsg::ClosePane { session, pane } => {
                self.answer_bare(
                    client_id,
                    WireRequest::ClosePane {
                        session,
                        pane,
                        if_idle: false,
                    },
                );
            }
            ClientMsg::ToggleZoom { session } => {
                let Some(sid) = self.resolve_session(client_id, session.as_deref()) else {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: "no matching session".to_string(),
                        },
                    );
                    return true;
                };
                let zoom_changed_tab = self.sessions.get_mut(&sid).and_then(|s| {
                    let tab = s.active_tab_mut();
                    let prev_zoomed = tab.zoomed;
                    if tab.tree.pane_count() > 1 {
                        tab.zoomed = !tab.zoomed;
                    } else {
                        tab.zoomed = false;
                    }
                    (tab.zoomed != prev_zoomed).then_some(tab.id)
                });
                self.apply_session_layout_sizes(sid);
                if let Some(tab_id) = zoom_changed_tab {
                    self.emit_layout_changed(sid, tab_id);
                }
                self.broadcast_layout_and_frames(sid, true);
                self.send_to_client(client_id, &ServerMsg::Ok);
            }
            ClientMsg::FocusDirection {
                session,
                dir,
                passthrough,
            } => {
                let Some(sid) = self.resolve_session(client_id, session.as_deref()) else {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: "no matching session".to_string(),
                        },
                    );
                    return true;
                };
                if let Some(cur) = self.sessions.get(&sid).map(|s| s.focused_pane())
                    && self.pass_key_through(client_id, cur, passthrough.as_ref())
                {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::FocusMoved {
                            moved: false,
                            pane: cur,
                            forwarded: true,
                        },
                    );
                    return true;
                }
                let held = passthrough
                    .as_ref()
                    .is_some_and(|pt| pt.key.action == iskra_proto::WireKeyAction::Repeat);
                let mut at_edge = false;
                let (prev, next, moved, unzoomed) = {
                    let Some(s) = self.sessions.get_mut(&sid) else {
                        return true;
                    };
                    let cur = s.focused_pane();
                    if s.floating.is_some() || held {
                        (cur, cur, false, false)
                    } else {
                        let bounds = s.viewport_bounds();
                        let tab = s.active_tab_mut();
                        if let Some(neighbor) = tab.tree.find_neighbor(bounds, tab.active_pane, dir)
                        {
                            let was_zoomed = tab.zoomed;
                            tab.zoomed = false;
                            tab.active_pane = neighbor;
                            (cur, neighbor, true, was_zoomed)
                        } else {
                            at_edge = true;
                            (cur, cur, false, false)
                        }
                    }
                };
                if moved {
                    self.sync_active_tab_name(sid);
                    self.transition_focus(sid, Some(prev), next);
                    if unzoomed {
                        let tab_id = self.sessions[&sid].active_tab().id;
                        self.apply_session_layout_sizes(sid);
                        self.emit_layout_changed(sid, tab_id);
                    }
                    self.broadcast_layout_and_frames(sid, unzoomed);
                }
                // A window learns of the edge from its own reply; a CLI request has to be
                // passed on to the window showing the session.
                let from_window = self
                    .clients
                    .get(&client_id)
                    .is_some_and(|c| c.attached_session.is_some());
                if at_edge
                    && !from_window
                    && let Some(window) = self.most_recent_client(Some(sid))
                {
                    self.send_to_client(window, &ServerMsg::FocusEdge { dir });
                }
                self.send_to_client(
                    client_id,
                    &ServerMsg::FocusMoved {
                        moved,
                        pane: next,
                        forwarded: false,
                    },
                );
            }
            ClientMsg::FocusPane { pane } => match self.focus_pane(pane) {
                Ok((prev, next)) => self.send_to_client(
                    client_id,
                    &ServerMsg::FocusMoved {
                        moved: prev != next,
                        pane: next,
                        forwarded: false,
                    },
                ),
                Err(message) => self.send_to_client(client_id, &ServerMsg::Error { message }),
            },
            ClientMsg::ResizePane {
                session,
                pane,
                dir,
                delta,
                passthrough,
            } => {
                if !delta.is_finite() {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: "invalid resize delta: must be finite".to_string(),
                        },
                    );
                    return true;
                }
                let target_sid = pane
                    .and_then(|pid| self.panes.get(&pid).map(|p| p.session_id))
                    .or_else(|| self.resolve_session(client_id, session.as_deref()));
                let Some(sid) = target_sid else {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: "no matching session".to_string(),
                        },
                    );
                    return true;
                };
                let target = pane.unwrap_or_else(|| self.sessions[&sid].focused_pane());
                if self.pass_key_through(client_id, target, passthrough.as_ref()) {
                    self.send_to_client(client_id, &ServerMsg::Ok);
                    return true;
                }
                if pane.is_none() && self.sessions[&sid].floating.is_some() {
                    self.send_to_client(client_id, &ServerMsg::Ok);
                    return true;
                }
                if let Some(message) = pane.and_then(|pid| self.not_in_a_split(pid)) {
                    self.send_to_client(client_id, &ServerMsg::Error { message });
                    return true;
                }
                let resized_tab = self.sessions.get_mut(&sid).and_then(|s| {
                    let tab_idx = s
                        .tabs
                        .iter()
                        .position(|t| t.tree.contains(target))
                        .unwrap_or(s.active_tab_idx);
                    if s.tabs[tab_idx].tree.resize_pane(target, dir, delta) {
                        Some((tab_idx, s.tabs[tab_idx].id, tab_idx == s.active_tab_idx))
                    } else {
                        None
                    }
                });
                if let Some((tab_idx, tab_id, is_active)) = resized_tab {
                    self.apply_tab_layout_sizes(sid, tab_idx);
                    self.emit_layout_changed(sid, tab_id);
                    if is_active {
                        self.broadcast_layout_and_frames(sid, true);
                    }
                }
                self.send_to_client(client_id, &ServerMsg::Ok);
            }
            ClientMsg::OpenPopup {
                session,
                width_pct,
                height_pct,
                cwd,
                command,
            } => self.answer_bare(
                client_id,
                WireRequest::OpenPopup {
                    session,
                    width_pct,
                    height_pct,
                    cwd,
                    command,
                    env: Vec::new(),
                },
            ),
            ClientMsg::ClosePopup { session } => {
                self.answer_bare(client_id, WireRequest::ClosePopup { session });
            }
            ClientMsg::SwitchSession {
                session,
                create_if_missing,
                cwd,
                viewport,
            } => {
                let viewport = viewport.sanitized();
                match self.resolve_or_create_switch_session(
                    session,
                    create_if_missing,
                    cwd,
                    viewport,
                ) {
                    Ok(session_id) => {
                        self.switch_client_session(client_id, session_id, Some(viewport));
                    }
                    Err(message) => {
                        self.send_to_client(client_id, &ServerMsg::Error { message });
                    }
                }
            }
            ClientMsg::GetOverview => self.answer_bare(client_id, WireRequest::GetOverview),
            ClientMsg::SubscribeOverview { enabled } => {
                if let Some(client) = self.clients.get_mut(&client_id) {
                    client.subscribed_overview = enabled;
                }
                if enabled {
                    let overview = self.build_overview();
                    self.send_to_client(client_id, &ServerMsg::OverviewUpdate(overview));
                }
            }
            ClientMsg::SubscribeEvents {
                enabled,
                session,
                filters,
            } => {
                if !enabled {
                    if let Some(client) = self.clients.get_mut(&client_id)
                        && client.event_sub.take().is_some()
                    {
                        self.event_subscriber_count = self.event_subscriber_count.saturating_sub(1);
                    }
                    self.send_to_client(client_id, &ServerMsg::Ok);
                } else {
                    let mut normalized = Vec::with_capacity(filters.len());
                    let mut bad_filter = None;
                    for raw in &filters {
                        match WireEventKind::normalize_filter(raw) {
                            Some(norm) => {
                                if !normalized.contains(&norm) {
                                    normalized.push(norm);
                                }
                            }
                            None => {
                                bad_filter = Some(raw.clone());
                                break;
                            }
                        }
                    }
                    if let Some(bad) = bad_filter {
                        self.send_to_client(
                            client_id,
                            &ServerMsg::Error {
                                message: format!(
                                    "unknown event filter `{}` (valid categories: {}; run `iskra events --list-types` for all event names)",
                                    iskra_proto::truncate_for_error(&bad, 64),
                                    WireEventKind::ALL_CATEGORIES.join(", ")
                                ),
                            },
                        );
                    } else {
                        if let Some(client) = self.clients.get_mut(&client_id) {
                            let was_sub = client.event_sub.is_some();
                            client.event_sub = Some(EventSubscription {
                                session_filter: session.filter(|s| !s.is_empty()),
                                filters: normalized,
                            });
                            if !was_sub {
                                self.event_subscriber_count += 1;
                            }
                        }
                        self.send_to_client(client_id, &ServerMsg::Ok);
                        self.pick_window_for_agent_notices();
                    }
                }
            }
            ClientMsg::SetAgentStatus {
                pane,
                id,
                state,
                kind,
                progress,
                app,
                title,
                message,
            } => {
                if !self.panes.contains_key(&pane) {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: format!("pane {} not found", pane.0),
                        },
                    );
                } else if let Some(ref record_id) = id
                    && !iskra_vt::osc7501::is_valid_id(record_id)
                {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: format!(
                                "invalid status id `{}`",
                                iskra_proto::truncate_for_error(record_id, 64)
                            ),
                        },
                    );
                } else if let Some(ref app_name) = app
                    && !iskra_vt::osc7501::is_valid_app(app_name)
                {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: format!(
                                "invalid status app `{}`",
                                iskra_proto::truncate_for_error(app_name, 64)
                            ),
                        },
                    );
                } else if let Some(pct) = progress
                    && pct > 100
                {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: format!("invalid progress `{pct}` (expected 0..=100)"),
                        },
                    );
                } else if let Some(ref t) = title
                    && (t.len() > iskra_vt::osc7501::MAX_TITLE_DECODED_BYTES
                        || has_disallowed_control_chars(t))
                {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: format!(
                                "invalid status title (max {} bytes, no control characters)",
                                iskra_vt::osc7501::MAX_TITLE_DECODED_BYTES
                            ),
                        },
                    );
                } else if message.len() > iskra_vt::osc7501::MAX_MSG_DECODED_BYTES
                    || has_disallowed_control_chars(&message)
                {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: format!(
                                "invalid status message (max {} bytes, no control characters)",
                                iskra_vt::osc7501::MAX_MSG_DECODED_BYTES
                            ),
                        },
                    );
                } else {
                    self.set_pane_agent_status(
                        pane, id, state, kind, progress, app, title, message,
                    );
                    self.send_to_client(client_id, &ServerMsg::Ok);
                }
            }
            ClientMsg::SetTurn { pane, op } => {
                let app = match &op {
                    WireTurnOp::Begin { app, .. } | WireTurnOp::End { app, .. } => app.as_deref(),
                    WireTurnOp::Abort => None,
                };
                let message = if app.is_some_and(|a| !iskra_vt::osc7501::is_valid_app(a)) {
                    Some(format!(
                        "invalid agent app `{}`",
                        iskra_proto::truncate_for_error(app.unwrap_or_default(), 64)
                    ))
                } else if !self.panes.contains_key(&pane) {
                    Some(format!("pane {} not found", pane.0))
                } else {
                    None
                };
                match message {
                    Some(message) => self.send_to_client(client_id, &ServerMsg::Error { message }),
                    None => {
                        self.set_turn_ipc(pane, op);
                        self.send_to_client(client_id, &ServerMsg::Ok);
                    }
                }
            }
            ClientMsg::SetAgentSession {
                pane,
                report,
                owner,
            } => {
                let reply = match self.report_agent_session(pane, report, owner) {
                    Ok(()) => ServerMsg::Ok,
                    Err(message) => ServerMsg::Error { message },
                };
                self.send_to_client(client_id, &reply);
            }
            ClientMsg::WaitForStatus {
                targets,
                states,
                stalled,
                any,
                newer_than_ms,
            } => {
                if states.is_empty() && stalled && self.stall_after.is_none() {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: STALL_OFF_WAIT_ERROR.to_string(),
                        },
                    );
                } else if targets.is_empty() || (states.is_empty() && !stalled) {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::WaitResult {
                            matched: Vec::new(),
                            gone: Vec::new(),
                        },
                    );
                } else {
                    self.waiters.push(StatusWaiter {
                        client_id,
                        targets,
                        states,
                        stalled,
                        any,
                        newer_than_ms,
                    });
                    self.resolve_waiters();
                }
            }
            ClientMsg::CloseTab { session, tab } => {
                self.answer_bare(
                    client_id,
                    WireRequest::CloseTab {
                        session,
                        tab,
                        if_idle: false,
                    },
                );
            }
            ClientMsg::SelectTabById { session, tab } => {
                let target = self.sessions.iter().find_map(|(&sid, s)| {
                    if let Some(ref req) = session
                        && s.name != *req
                        && s.id.0.to_string() != *req
                    {
                        return None;
                    }
                    s.tabs
                        .iter()
                        .position(|t| t.id == tab)
                        .map(|pos| (sid, pos))
                });
                if let Some((sid, pos)) = target {
                    let prev_tab = self.sessions[&sid].active_tab().id;
                    let prev = self.sessions[&sid].focused_pane();
                    if let Some(s) = self.sessions.get_mut(&sid) {
                        s.active_tab_idx = pos;
                    }
                    let (new_tab_id, new_slot, new_name, next) = {
                        let s = &self.sessions[&sid];
                        let t = s.active_tab();
                        (t.id, t.slot, t.name.clone(), s.focused_pane())
                    };
                    if new_tab_id != prev_tab {
                        self.emit_session_event(sid, || WireEventKind::TabSelected {
                            tab: new_tab_id,
                            slot: new_slot,
                            name: new_name,
                        });
                    }
                    self.transition_focus(sid, Some(prev), next);
                    self.apply_session_layout_sizes(sid);
                    self.broadcast_layout_and_frames(sid, true);
                    self.send_to_client(client_id, &ServerMsg::Ok);
                } else {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: format!("tab {} not found", tab.0),
                        },
                    );
                }
            }
            ClientMsg::MoveTab {
                session,
                tab,
                new_slot,
            } => {
                if new_slot == 0 {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: "tab slot must be >= 1".to_string(),
                        },
                    );
                    return true;
                }
                let sid_opt = self.sessions.iter().find_map(|(&sid, s)| {
                    if let Some(ref req) = session
                        && s.name != *req
                        && s.id.0.to_string() != *req
                    {
                        return None;
                    }
                    s.tabs.iter().any(|t| t.id == tab).then_some(sid)
                });
                let Some(sid) = sid_opt else {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: format!("tab {} not found", tab.0),
                        },
                    );
                    return true;
                };
                let mut moved = Vec::new();
                if let Some(s) = self.sessions.get_mut(&sid) {
                    let active_id = s.active_tab().id;
                    let old_slot = s.tabs.iter().find(|t| t.id == tab).map(|t| t.slot);
                    if let Some(old_slot) = old_slot {
                        if old_slot != new_slot {
                            moved.push((tab, old_slot, new_slot));
                            if let Some(other) = s.tabs.iter_mut().find(|t| t.slot == new_slot) {
                                other.slot = old_slot;
                                moved.push((other.id, new_slot, old_slot));
                            }
                        }
                        if let Some(t) = s.tabs.iter_mut().find(|t| t.id == tab) {
                            t.slot = new_slot;
                        }
                        s.tabs.sort_by_key(|t| t.slot);
                        if let Some(new_active) = s.tabs.iter().position(|t| t.id == active_id) {
                            s.active_tab_idx = new_active;
                        }
                    }
                }
                for (tab, old_slot, new_slot) in moved {
                    self.emit_session_event(sid, || WireEventKind::TabMoved {
                        tab,
                        old_slot,
                        new_slot,
                    });
                }
                self.broadcast_layout_and_frames(sid, false);
                self.send_to_client(client_id, &ServerMsg::Ok);
            }
            ClientMsg::SwapPane { session, pane, dir } => {
                if let Some(message) = pane.and_then(|pid| self.not_in_a_split(pid)) {
                    self.send_to_client(client_id, &ServerMsg::Error { message });
                    return true;
                }
                let target_sid = pane
                    .and_then(|pid| self.panes.get(&pid).map(|p| p.session_id))
                    .or_else(|| self.resolve_session(client_id, session.as_deref()));
                let Some(sid) = target_sid else {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: "no matching session".to_string(),
                        },
                    );
                    return true;
                };
                let swapped_tab = {
                    let Some(s) = self.sessions.get_mut(&sid) else {
                        return true;
                    };
                    let bounds = s.viewport_bounds();
                    let tab_idx = pane
                        .and_then(|pid| s.tabs.iter().position(|t| t.tree.contains(pid)))
                        .unwrap_or(s.active_tab_idx);
                    let tab = &mut s.tabs[tab_idx];
                    let src = pane.unwrap_or(tab.active_pane);
                    if let Some(neighbor) = tab.tree.find_neighbor(bounds, src, dir)
                        && tab.tree.swap(src, neighbor)
                    {
                        Some((tab_idx, tab.id, tab_idx == s.active_tab_idx))
                    } else {
                        None
                    }
                };
                if let Some((tab_idx, tab_id, is_active)) = swapped_tab {
                    self.apply_tab_layout_sizes(sid, tab_idx);
                    self.emit_layout_changed(sid, tab_id);
                    if is_active {
                        self.broadcast_layout_and_frames(sid, true);
                    } else {
                        self.broadcast_overview_if_needed();
                    }
                }
                self.send_to_client(client_id, &ServerMsg::Ok);
            }
            ClientMsg::SwapPanes { a, b } => {
                let located = self.panes.get(&a).map(|p| p.session_id).and_then(|sid| {
                    self.sessions[&sid]
                        .tabs
                        .iter()
                        .position(|t| t.tree.contains(a) && t.tree.contains(b))
                        .map(|idx| (sid, idx))
                });
                let Some((sid, tab_idx)) = located else {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: format!("panes {} and {} are not in the same tab", a.0, b.0),
                        },
                    );
                    return true;
                };
                let is_active_tab = self.sessions[&sid].active_tab_idx == tab_idx;
                let Some(tab) = self
                    .sessions
                    .get_mut(&sid)
                    .and_then(|s| s.tabs.get_mut(tab_idx))
                else {
                    return true;
                };
                let tab_id = tab.id;
                if tab.tree.swap(a, b) {
                    self.apply_tab_layout_sizes(sid, tab_idx);
                    self.emit_layout_changed(sid, tab_id);
                    if is_active_tab {
                        self.broadcast_layout_and_frames(sid, true);
                    } else {
                        self.broadcast_overview_if_needed();
                    }
                }
                self.send_to_client(client_id, &ServerMsg::Ok);
            }
            ClientMsg::MovePane { pane, place } => {
                let located = self.panes.get(&pane).map(|p| p.session_id).and_then(|sid| {
                    self.sessions
                        .get(&sid)?
                        .tabs
                        .iter()
                        .position(|t| {
                            if !t.tree.contains(pane) {
                                return false;
                            }
                            match place {
                                WirePanePlace::Beside { target, .. } => {
                                    target != pane && t.tree.contains(target)
                                }
                                WirePanePlace::Edge { .. } => t.tree.pane_count() >= 2,
                            }
                        })
                        .map(|idx| (sid, idx))
                });
                let Some((sid, tab_idx)) = located else {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: format!("cannot move pane {} to {place:?}", pane.0),
                        },
                    );
                    return true;
                };
                let is_active_tab = self
                    .sessions
                    .get(&sid)
                    .is_some_and(|s| s.active_tab_idx == tab_idx);
                let Some(tab) = self
                    .sessions
                    .get_mut(&sid)
                    .and_then(|s| s.tabs.get_mut(tab_idx))
                else {
                    return true;
                };
                let tab_id = tab.id;
                let moved = match place {
                    WirePanePlace::Beside { target, side } => {
                        tab.tree.move_beside(pane, target, side)
                    }
                    WirePanePlace::Edge { side } => tab.tree.move_to_edge(pane, side),
                };
                if moved {
                    self.apply_tab_layout_sizes(sid, tab_idx);
                    self.emit_layout_changed(sid, tab_id);
                    if is_active_tab {
                        self.broadcast_layout_and_frames(sid, true);
                    } else {
                        self.broadcast_overview_if_needed();
                    }
                }
                self.send_to_client(client_id, &ServerMsg::Ok);
            }
            ClientMsg::EqualizePanes { session, tab } => {
                let Some(sid) = self.resolve_session(client_id, session.as_deref()) else {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: "no matching session".to_string(),
                        },
                    );
                    return true;
                };
                let Some(s) = self.sessions.get_mut(&sid) else {
                    return true;
                };
                let tab_idx = match tab {
                    None => Some(s.active_tab_idx),
                    Some(id) => s.tabs.iter().position(|t| t.id == id),
                };
                let Some(tab_idx) = tab_idx else {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: "no matching tab".to_string(),
                        },
                    );
                    return true;
                };
                let is_active_tab = tab_idx == s.active_tab_idx;
                let t = &mut s.tabs[tab_idx];
                let tab_id = t.id;
                if t.tree.equalize() {
                    self.apply_tab_layout_sizes(sid, tab_idx);
                    self.emit_layout_changed(sid, tab_id);
                    if is_active_tab {
                        self.broadcast_layout_and_frames(sid, true);
                    } else {
                        self.broadcast_overview_if_needed();
                    }
                }
                self.send_to_client(client_id, &ServerMsg::Ok);
            }
            ClientMsg::FindEditor { pane } => {
                self.handle_find_editor(client_id, pane);
            }
            ClientMsg::QueryAttention => {
                let queue = self.build_attention_queue();
                self.send_to_client(client_id, &ServerMsg::AttentionQueue(queue));
            }
            ClientMsg::ReplyToWaiting {
                pane,
                event,
                expected_state_since_ms,
                expected_kind,
            } => {
                if event.utf8.as_deref().is_some_and(|s| s.len() > 64) {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: "reply key event payload too large".to_string(),
                        },
                    );
                    return true;
                }
                let Some(p) = self.panes.get_mut(&pane) else {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: format!("pane {} not found", pane.0),
                        },
                    );
                    return true;
                };
                let Some(st) = p
                    .status_store
                    .effective_status()
                    .filter(|st| st.state == WireAgentState::Waiting)
                else {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::SendRefused {
                            pane,
                            reason: "agent_not_waiting".to_string(),
                        },
                    );
                    return true;
                };
                if expected_state_since_ms.is_some_and(|ms| st.state_since_ms != ms)
                    || expected_kind.is_some_and(|kind| st.kind != Some(kind))
                {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::SendRefused {
                            pane,
                            reason: "agent_prompt_changed".to_string(),
                        },
                    );
                    return true;
                }
                let bytes = p.terminal.encode_key(&wire_to_key_input(&event));
                if !bytes.is_empty() {
                    p.note_input(&bytes);
                    if !p.pty.queue_write(&bytes) {
                        self.send_to_client(
                            client_id,
                            &ServerMsg::Error {
                                message: format!("pane {} input buffer is full", pane.0),
                            },
                        );
                        return true;
                    }
                    p.immediate_flush_requested = true;
                }
                self.send_to_client(client_id, &ServerMsg::Ok);
            }
            ClientMsg::CapturePane { pane, lines } => {
                self.answer_bare(client_id, WireRequest::CapturePane { pane, lines });
            }
            ClientMsg::SetTheme { session, theme } => {
                self.answer_bare(client_id, WireRequest::SetTheme { session, theme });
            }
            ClientMsg::SetSessionCwd { session, cwd } => {
                self.answer_bare(client_id, WireRequest::SetSessionCwd { session, cwd });
            }
            ClientMsg::ReloadConfig => {
                let path = self
                    .config_file
                    .path()
                    .unwrap_or_else(iskra_config::default_config_path);
                match Config::load_from_path(&path) {
                    Ok((cfg, warnings)) => {
                        for w in warnings {
                            log_line!("iskra-server config warning ({}): {w}", path.display());
                        }
                        self.apply_server_settings(cfg.server_settings());
                        self.announce_config_reloaded();
                        self.send_to_client(client_id, &ServerMsg::Ok);
                    }
                    Err(message) => {
                        self.send_to_client(client_id, &ServerMsg::Error { message });
                    }
                }
            }
            ClientMsg::ApplyServerConfig { config, announce } => {
                self.apply_server_settings(ServerSettings::from_wire(&config));
                if announce {
                    self.announce_config_reloaded();
                }
                self.send_to_client(client_id, &ServerMsg::Ok);
            }
            ClientMsg::RequestUiPrompt { session, prompt } => {
                let Some(gui_id) = self.pick_ui_prompt_gui(session.as_deref()) else {
                    let target = session.as_deref().unwrap_or("any session");
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: format!(
                                "no attached GUI client available for `{}` to display UI prompt",
                                iskra_proto::truncate_for_error(target, 64)
                            ),
                        },
                    );
                    return true;
                };
                self.queue_ui_prompt(PromptCaller::Client(client_id), gui_id, prompt);
            }
            ClientMsg::RespondUiPrompt { id, result } => {
                if let Some(pos) = self
                    .ui_prompts
                    .iter()
                    .position(|p| p.id == id && p.gui_id == client_id)
                {
                    let pending = self.ui_prompts.remove(pos);
                    self.answer_ui_prompt(pending.caller, id, result);
                    self.dispatch_next_ui_prompt_for_gui(client_id);
                }
            }
            ClientMsg::TakeHostRequests => {
                if let Some(client) = self.clients.get_mut(&client_id) {
                    client.takes_host_requests = true;
                }
            }
            ClientMsg::RequestHost { host, op } => self.request_host(client_id, host, op),
            ClientMsg::HostRequestDone { id, error } => {
                if let Some(pos) = self
                    .host_requests
                    .iter()
                    .position(|r| r.id == id && r.window_id == client_id)
                {
                    let caller_id = self.host_requests.remove(pos).caller_id;
                    let reply = match error {
                        None => ServerMsg::Ok,
                        Some(message) => ServerMsg::Error { message },
                    };
                    self.send_to_client(caller_id, &reply);
                }
            }
            ClientMsg::SetImageEncoding { encoding } => {
                if let Some(client) = self.clients.get_mut(&client_id) {
                    client.images.set_encoding(encoding);
                }
            }
            ClientMsg::ResendImages => {
                if let Some(client) = self.clients.get_mut(&client_id) {
                    for pane in client.images.forget_all() {
                        if !client.images_pending.contains(&pane) {
                            client.images_pending.push(pane);
                        }
                    }
                }
            }
            ClientMsg::WatchPane { pane, enabled } => {
                if enabled && !self.panes.contains_key(&pane) {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: format!("pane {} not found", pane.0),
                        },
                    );
                    return true;
                }
                let still_shown_via_session = !enabled
                    && self.panes.get(&pane).is_some_and(|p| {
                        let shown = self.is_pane_visible(p.session_id, pane);
                        self.clients
                            .get(&client_id)
                            .is_some_and(|c| c.attached_session == Some(p.session_id) && shown)
                    });
                let mut dropped_view = None;
                if let Some(client) = self.clients.get_mut(&client_id) {
                    client.watched.retain(|p| *p != pane);
                    if enabled {
                        client.watched.push(pane);
                    } else if !still_shown_via_session {
                        let _ = client.images.forget_pane(pane);
                        dropped_view = client.scrolled.remove(&pane);
                    }
                }
                if let Some(mut view) = dropped_view {
                    if let Some(p) = self.panes.get_mut(&pane) {
                        view.release(&mut p.terminal);
                    }
                    self.scrolled_views = self.scrolled_views.saturating_sub(1);
                }
                self.send_to_client(client_id, &ServerMsg::Ok);
                if enabled {
                    self.send_full_frame_to_viewers(pane);
                }
            }
            ClientMsg::ResizeSession { session, viewport } => {
                let Some(sid) = self.resolve_session(client_id, Some(&session)) else {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: format!(
                                "session not found: {}",
                                iskra_proto::truncate_for_error(&session, 64)
                            ),
                        },
                    );
                    return true;
                };
                self.set_session_viewport(sid, viewport.sanitized());
                self.send_to_client(client_id, &ServerMsg::Ok);
                self.broadcast_layout_and_frames(sid, true);
            }
            ClientMsg::AskHuman {
                pane,
                app,
                title,
                question,
                options,
                allow_custom,
            } => {
                self.handle_ask_human(client_id, pane, app, title, question, options, allow_custom);
            }
            // The pane that was asked ended before this came, and did not reply.
            ClientMsg::WaitMailReply { id }
                if self.inbox.existing_reply(id).is_none()
                    && self
                        .inbox
                        .get_mail(id)
                        .and_then(|asked| asked.to_pane)
                        .is_some_and(|pane| !self.panes.contains_key(&pane)) =>
            {
                self.send_to_client(
                    client_id,
                    &ServerMsg::MailReply {
                        id,
                        reply: None,
                        gone: true,
                    },
                );
            }
            ClientMsg::WaitMailReply { id } => match self.inbox.add_mail_waiter(client_id, id) {
                Ok(Some(reply)) => {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::MailReply {
                            id,
                            reply: Some(reply),
                            gone: false,
                        },
                    );
                }
                Ok(None) => {}
                Err(message) => {
                    self.send_to_client(client_id, &ServerMsg::Error { message });
                }
            },
            ClientMsg::RespondPaneRpc { id, result } => {
                self.handle_respond_pane_rpc(client_id, id, result);
            }
        }
        true
    }

    /// Tell every window the notes `pane` has now.
    fn broadcast_notes(&mut self, pane: PaneId) {
        let Some(notes) = self.panes.get(&pane).map(|p| p.notes.clone()) else {
            return;
        };
        let windows: Vec<ClientId> = self
            .clients
            .iter()
            .filter_map(|(&cid, c)| c.follows_notes.then_some(cid))
            .collect();
        let msg = ServerMsg::PaneNotes { pane, notes };
        for cid in windows {
            self.send_to_client(cid, &msg);
        }
    }

    /// Send a newly attached window the notes there are. It hears of changes from then on.
    fn send_all_notes_once(&mut self, client_id: ClientId) {
        match self.clients.get_mut(&client_id) {
            Some(c) if !c.follows_notes => c.follows_notes = true,
            _ => return,
        }
        let noted: Vec<ServerMsg> = self
            .panes
            .iter()
            .filter(|(_, p)| !p.notes.is_empty())
            .map(|(&pane, p)| ServerMsg::PaneNotes {
                pane,
                notes: p.notes.clone(),
            })
            .collect();
        for msg in noted {
            self.send_to_client(client_id, &msg);
        }
    }

    /// Answer a bare message that does what `request` does, with the matching bare reply.
    fn answer_bare(&mut self, client_id: ClientId, request: WireRequest) {
        let (reply, after) = self.answer_request(client_id, request);
        self.send_to_client(client_id, &reply.into_server_msg());
        self.finish_request(after);
    }

    fn resolve_or_create_switch_session(
        &mut self,
        session: String,
        create_if_missing: bool,
        cwd: Option<String>,
        viewport: WireViewport,
    ) -> Result<SessionId, String> {
        if let Some(sid) = self
            .sessions
            .values()
            .find(|s| s.name == session || s.id.0.to_string() == session)
            .map(|s| s.id)
        {
            return Ok(sid);
        }
        if !create_if_missing {
            return Err(format!(
                "session not found: {}",
                iskra_proto::truncate_for_error(&session, 64)
            ));
        }
        validate_session_name(&session)?;
        let cwd = sanitize_session_cwd(cwd)?;
        let spawn = SessionSpawn {
            cwd,
            ..SessionSpawn::default()
        };
        self.create_session_with(session, viewport, spawn)
            .map_err(|e| format!("failed to spawn session: {e}"))
    }

    fn finish_request(&mut self, after: AfterReply) {
        match after {
            AfterReply::Nothing => {}
            AfterReply::Layout {
                session,
                full_frames,
            } => self.broadcast_layout_and_frames(session, full_frames),
            AfterReply::Overview => self.broadcast_overview_if_needed(),
            AfterReply::SwitchSession {
                client_id,
                session,
                viewport,
            } => self.switch_client_session(client_id, session, Some(viewport)),
        }
    }

    /// The answer to a request, shared by both bare messages and `ClientMsg::Request`, and what
    /// is left to do once it has been sent (see [`AfterReply`]).
    fn answer_request(
        &mut self,
        client_id: ClientId,
        request: WireRequest,
    ) -> (WireReply, AfterReply) {
        let error = |message: String| (WireReply::Error { message }, AfterReply::Nothing);
        let no_session = || error("no matching session".to_string());
        match request {
            WireRequest::NewSession {
                name,
                cols,
                rows,
                cwd,
                start_cwd,
                command,
                env,
                pinned,
                hidden,
            } => {
                if let Err(message) =
                    validate_session_name(&name).and_then(|()| check_pane_env(&env))
                {
                    return error(message);
                }
                if self.sessions.values().any(|s| s.name == name) {
                    return error(format!(
                        "session `{}` already exists",
                        iskra_proto::truncate_for_error(&name, 64)
                    ));
                }
                let dirs = sanitize_session_cwd(cwd)
                    .and_then(|cwd| Ok((cwd, sanitize_session_cwd(start_cwd)?)));
                let (cwd, start_cwd) = match dirs {
                    Ok(dirs) => dirs,
                    Err(message) => return error(message),
                };
                let spawn = SessionSpawn {
                    cwd,
                    start_cwd,
                    command: (!command.is_empty()).then_some(command),
                    env,
                    pinned,
                    hidden,
                };
                // Client-less sessions have no cell metrics; 8×16 px keeps pixel-size
                // reports (`CSI 14 t`, kitty graphics) plausible.
                let (cols, rows) = clamp_term_size(cols, rows);
                let viewport = WireViewport::for_grid(cols, rows, 8, 16);
                match self.create_session_with(name, viewport, spawn) {
                    Ok(sid) => {
                        let s = &self.sessions[&sid];
                        let reply = WireReply::PaneCreated {
                            session: sid,
                            tab: s.active_tab().id,
                            pane: s.focused_pane(),
                        };
                        (reply, AfterReply::Overview)
                    }
                    Err(e) => error(format!("failed to spawn session: {e}")),
                }
            }
            WireRequest::NewTab {
                session,
                name,
                cwd,
                command,
                env,
                focus,
            } => {
                if let Some(ref tab_name) = name
                    && !is_valid_name(tab_name)
                {
                    return error(
                        "invalid tab name (max 256 bytes, no control characters)".to_string(),
                    );
                }
                if let Err(message) = check_pane_cwd(cwd.as_deref()) {
                    return error(message);
                }
                if let Err(message) = check_pane_env(&env) {
                    return error(message);
                }
                let Some(sid) = self.resolve_session(client_id, session.as_deref()) else {
                    return no_session();
                };
                let opened = self.add_tab(
                    sid,
                    None,
                    name,
                    PaneSpawn {
                        cwd: cwd.as_deref(),
                        command: command.as_deref(),
                        env: &env,
                        ..PaneSpawn::default()
                    },
                    focus,
                );
                match opened {
                    Ok((tab, pane)) => (
                        WireReply::PaneCreated {
                            session: sid,
                            tab,
                            pane,
                        },
                        AfterReply::Layout {
                            session: sid,
                            full_frames: true,
                        },
                    ),
                    Err(e) => error(format!("failed to create tab: {e}")),
                }
            }
            WireRequest::RenameTab { tab, name } => {
                if !is_valid_name(&name) {
                    return error(
                        "invalid tab name (max 256 bytes, no control characters)".to_string(),
                    );
                }
                let mut found = None;
                for s in self.sessions.values_mut() {
                    if let Some(t) = s.tabs.iter_mut().find(|t| t.id == tab) {
                        t.name = name.clone();
                        t.custom_name = true;
                        found = Some((s.id, t.slot));
                        break;
                    }
                }
                let Some((sid, slot)) = found else {
                    return error(format!("tab {} not found", tab.0));
                };
                self.emit_session_event(sid, || WireEventKind::TabRenamed {
                    tab,
                    slot,
                    name,
                    custom: true,
                });
                (
                    WireReply::Ok,
                    AfterReply::Layout {
                        session: sid,
                        full_frames: false,
                    },
                )
            }
            WireRequest::CloseTab {
                session,
                tab,
                if_idle,
            } => {
                let target = if let Some(tid) = tab {
                    // Ids are the daemon's, not a session's: one of another session is a mistake.
                    let named = |s: &&Session| {
                        session
                            .as_deref()
                            .is_none_or(|name| s.name == name || s.id.0.to_string() == name)
                    };
                    self.sessions.values().filter(named).find_map(|s| {
                        s.tabs.iter().find(|t| t.id == tid).map(|t| {
                            let extra_floating = (s.tabs.len() == 1)
                                .then(|| s.floating.as_ref().map(|f| f.pane_id))
                                .flatten();
                            (t.tree.panes(), extra_floating)
                        })
                    })
                } else if let Some(sid) = self.resolve_session(client_id, session.as_deref()) {
                    self.sessions.get(&sid).map(|s| {
                        let extra_floating = (s.tabs.len() == 1)
                            .then(|| s.floating.as_ref().map(|f| f.pane_id))
                            .flatten();
                        (s.active_tab().tree.panes(), extra_floating)
                    })
                } else {
                    None
                };
                let Some((pane_ids, extra_floating)) = target else {
                    return error("no matching tab to close".to_string());
                };
                if if_idle {
                    let mut check = pane_ids.clone();
                    if let Some(fl) = extra_floating {
                        check.push(fl);
                    }
                    let running = self.running_programs(&check);
                    if !running.is_empty() {
                        return (WireReply::CloseBlocked { running }, AfterReply::Nothing);
                    }
                }
                for pid in pane_ids {
                    self.handle_pane_exited(pid);
                }
                (WireReply::Ok, AfterReply::Nothing)
            }
            WireRequest::SplitPane {
                session,
                pane,
                axis,
                ratio,
                cwd,
                command,
                env,
                focus,
            } => {
                if !ratio.is_finite() {
                    return error("invalid split ratio: must be finite".to_string());
                }
                if let Err(message) = check_pane_cwd(cwd.as_deref()) {
                    return error(message);
                }
                if let Err(message) = check_pane_env(&env) {
                    return error(message);
                }
                let target_sid = pane
                    .and_then(|pid| self.panes.get(&pid).map(|p| p.session_id))
                    .or_else(|| self.resolve_session(client_id, session.as_deref()));
                let Some(sid) = target_sid else {
                    return no_session();
                };
                // From a popup, the tab under it is split, in the popup's directory.
                let popup = pane.filter(|&pid| self.sessions[&sid].popup() == Some(pid));
                let cwd = cwd.or_else(|| self.pane_cwd(popup?));
                let target_pane = pane
                    .filter(|_| popup.is_none())
                    .unwrap_or_else(|| self.sessions[&sid].active_tab().active_pane);
                let split = self.split_pane(
                    sid,
                    target_pane,
                    axis,
                    ratio,
                    PaneSpawn {
                        cwd: cwd.as_deref(),
                        command: command.as_deref(),
                        env: &env,
                        ..PaneSpawn::default()
                    },
                    focus,
                );
                match split {
                    Ok((tab, new_pane)) => (
                        WireReply::PaneCreated {
                            session: sid,
                            tab,
                            pane: new_pane,
                        },
                        AfterReply::Layout {
                            session: sid,
                            full_frames: true,
                        },
                    ),
                    Err(e) => error(format!("failed to split pane: {e}")),
                }
            }
            WireRequest::ClosePane {
                session,
                pane,
                if_idle,
            } => {
                let target_pane = pane.or_else(|| {
                    self.resolve_session(client_id, session.as_deref())
                        .map(|sid| self.sessions[&sid].focused_pane())
                });
                let Some(pid) = target_pane else {
                    return error("no pane to close".to_string());
                };
                if !self.panes.contains_key(&pid) {
                    return error(format!("pane {} not found", pid.0));
                }
                if if_idle {
                    let running = self.running_programs(&[pid]);
                    if !running.is_empty() {
                        return (WireReply::CloseBlocked { running }, AfterReply::Nothing);
                    }
                }
                self.handle_pane_exited(pid);
                (WireReply::Ok, AfterReply::Nothing)
            }
            WireRequest::FocusPane { pane } => match self.focus_pane(pane) {
                Ok(_) => (WireReply::Ok, AfterReply::Nothing),
                Err(message) => error(message),
            },
            WireRequest::OpenPopup {
                session,
                width_pct,
                height_pct,
                cwd,
                command,
                env,
            } => {
                if let Err(message) = check_pane_cwd(cwd.as_deref()) {
                    return error(message);
                }
                if let Err(message) = check_pane_env(&env) {
                    return error(message);
                }
                let Some(sid) = self.resolve_session(client_id, session.as_deref()) else {
                    return no_session();
                };
                let opened = self.open_popup(
                    sid,
                    width_pct,
                    height_pct,
                    PaneSpawn {
                        cwd: cwd.as_deref(),
                        command: command.as_deref(),
                        env: &env,
                        ..PaneSpawn::default()
                    },
                );
                match opened {
                    Ok(pane) => (
                        WireReply::PaneCreated {
                            session: sid,
                            tab: self.sessions[&sid].active_tab().id,
                            pane,
                        },
                        AfterReply::Layout {
                            session: sid,
                            full_frames: true,
                        },
                    ),
                    Err(e) => error(format!("failed to open popup: {e}")),
                }
            }
            WireRequest::ClosePopup { session } => {
                if let Some(sid) = self.resolve_session(client_id, session.as_deref())
                    && let Some(popup_pane) =
                        self.sessions[&sid].floating.as_ref().map(|f| f.pane_id)
                {
                    self.handle_pane_exited(popup_pane);
                }
                (WireReply::Ok, AfterReply::Nothing)
            }
            WireRequest::CapturePane { pane, lines } => match self.panes.get_mut(&pane) {
                Some(p) => {
                    let text = p.terminal.capture_plain_lines(lines);
                    (WireReply::CapturedText { pane, text }, AfterReply::Nothing)
                }
                None => error(format!("pane {} not found", pane.0)),
            },
            WireRequest::GetOverview => (
                WireReply::Overview(self.build_overview()),
                AfterReply::Nothing,
            ),
            // The overview is what the window routes with: one answer says the ask stands and
            // gives it what it needs.
            WireRequest::TakeOpenAsk { id } => {
                if self.take_open_ask(client_id, id) {
                    (
                        WireReply::Overview(self.build_overview()),
                        AfterReply::Nothing,
                    )
                } else {
                    error("the open is not asked for any more".to_string())
                }
            }
            WireRequest::SetTheme { session, theme } => match session {
                Some(target) => {
                    let Some(sid) = self.resolve_session(client_id, Some(&target)) else {
                        return no_session();
                    };
                    self.apply_theme_to_session(sid, theme.map(|t| wire_theme_to_vt(&t)));
                    (WireReply::Ok, AfterReply::Nothing)
                }
                None => {
                    match theme {
                        Some(t) => self.apply_theme_to_all_panes(wire_theme_to_vt(&t)),
                        None => self.clear_all_session_theme_overrides(),
                    }
                    (WireReply::Ok, AfterReply::Nothing)
                }
            },
            WireRequest::SetSessionCwd { session, cwd } => {
                let Some(sid) = self.resolve_session(client_id, session.as_deref()) else {
                    return no_session();
                };
                let next_cwd = match cwd {
                    WireSessionCwd::Clear => None,
                    WireSessionCwd::Set(dir) => match sanitize_session_cwd(Some(dir)) {
                        Ok(c) => c,
                        Err(message) => return error(message),
                    },
                    WireSessionCwd::FromPane(pane) => {
                        let target_pane =
                            pane.unwrap_or_else(|| self.sessions[&sid].focused_pane());
                        let Some(live_cwd) = self.pane_cwd(target_pane) else {
                            return error("focused pane directory is unknown".to_string());
                        };
                        match sanitize_session_cwd(Some(live_cwd)) {
                            Ok(c) => c,
                            Err(message) => return error(message),
                        }
                    }
                };
                if let Some(s) = self.sessions.get_mut(&sid) {
                    s.cwd = next_cwd;
                }
                (
                    WireReply::Ok,
                    AfterReply::Layout {
                        session: sid,
                        full_frames: false,
                    },
                )
            }
            WireRequest::QueryInbox => {
                let snapshot = WireInboxSnapshot {
                    attention: self.build_attention_queue(),
                    questions: self.inbox.pending_questions(),
                    mail: self.inbox.active_inbox_mail(),
                };
                (WireReply::Inbox(snapshot), AfterReply::Nothing)
            }
            WireRequest::AnswerHumanQuestion {
                id,
                value,
                option_index,
            } => {
                let verified = self.clients.get(&client_id).is_some_and(|c| c.is_window);
                match self
                    .inbox
                    .answer_question(id, value, option_index, verified)
                {
                    Ok((caller_id, q, answer)) => {
                        self.send_to_client(
                            caller_id,
                            &ServerMsg::HumanQuestionAnswered { id, answer },
                        );
                        self.emit_inbox_event(q.session, || WireEventKind::HumanQuestionResolved {
                            pane: q.pane,
                            id,
                            answered: true,
                            verified,
                        });
                        (WireReply::Ok, AfterReply::Nothing)
                    }
                    Err(message) => error(message),
                }
            }
            WireRequest::DismissHumanQuestion { id, reason } => {
                match self.inbox.dismiss_question(id, reason) {
                    Ok((caller_id, q, answer)) => {
                        self.send_to_client(
                            caller_id,
                            &ServerMsg::HumanQuestionAnswered { id, answer },
                        );
                        self.emit_inbox_event(q.session, || WireEventKind::HumanQuestionResolved {
                            pane: q.pane,
                            id,
                            answered: false,
                            verified: false,
                        });
                        (WireReply::Ok, AfterReply::Nothing)
                    }
                    Err(message) => error(message),
                }
            }
            WireRequest::SendMail {
                from_pane,
                from_app,
                to_pane,
                kind,
                subject,
                body,
                reply_to,
                deliver_to_pty,
            } => match self.handle_send_mail(
                client_id,
                from_pane,
                from_app,
                to_pane,
                kind,
                subject,
                body,
                reply_to,
                deliver_to_pty,
            ) {
                Ok(msg) => (WireReply::MailSent(msg), AfterReply::Nothing),
                Err(message) => error(message),
            },
            WireRequest::ListMail {
                pane,
                unread_only,
                include_dismissed,
            } => (
                WireReply::MailList(self.inbox.list_mail(pane, unread_only, include_dismissed)),
                AfterReply::Nothing,
            ),
            WireRequest::ReadMail { id, mark_read } => match self.inbox.read_mail(id, mark_read) {
                Ok((msg, changed)) => {
                    if changed {
                        let sid = msg
                            .to_pane
                            .or(msg.from_pane)
                            .and_then(|p| self.panes.get(&p).map(|p| p.session_id));
                        self.emit_inbox_event(sid, || WireEventKind::MailUpdated {
                            id,
                            read: msg.read,
                            dismissed: msg.dismissed,
                        });
                    }
                    (WireReply::MailMessage(msg), AfterReply::Nothing)
                }
                Err(message) => error(message),
            },
            WireRequest::DismissMail { id } => match self.inbox.dismiss_mail(id) {
                Ok((msg, changed)) => {
                    if changed {
                        let sid = msg
                            .to_pane
                            .or(msg.from_pane)
                            .and_then(|p| self.panes.get(&p).map(|p| p.session_id));
                        self.emit_inbox_event(sid, || WireEventKind::MailUpdated {
                            id,
                            read: msg.read,
                            dismissed: msg.dismissed,
                        });
                    }
                    (WireReply::Ok, AfterReply::Nothing)
                }
                Err(message) => error(message),
            },
            WireRequest::SwitchSession {
                session,
                create_if_missing,
                cwd,
                viewport,
            } => {
                let viewport = viewport.sanitized();
                match self.resolve_or_create_switch_session(
                    session,
                    create_if_missing,
                    cwd,
                    viewport,
                ) {
                    Ok(session_id) => (
                        WireReply::Ok,
                        AfterReply::SwitchSession {
                            client_id,
                            session: session_id,
                            viewport,
                        },
                    ),
                    Err(message) => error(message),
                }
            }
            pane_request @ (WireRequest::ExtractRange { .. }
            | WireRequest::SendText { .. }
            | WireRequest::ListCommandOutputs { .. }
            | WireRequest::ExtractCommandOutput { .. }
            | WireRequest::FindStop { .. }
            | WireRequest::AddNote { .. }
            | WireRequest::DropNotes { .. }) => (
                self.answer_pane_request(client_id, pane_request),
                AfterReply::Nothing,
            ),
            WireRequest::SetPaneState {
                pane,
                entries,
                replace,
            } => {
                let Some((sid, tab)) = self.panes.get(&pane).map(|p| (p.session_id, p.tab_id))
                else {
                    return error(format!("pane {} not found", pane.0));
                };
                let now_ms = Self::unix_now_ms();
                match self.pane_caps.set_state(pane, entries, replace, now_ms) {
                    Ok(update) => {
                        if !update.changed.is_empty() || !update.removed.is_empty() {
                            let changed = update.changed;
                            let removed = update.removed;
                            self.emit_session_event(sid, || WireEventKind::PaneStateChanged {
                                tab,
                                pane,
                                changed,
                                removed,
                            });
                        }
                        let after = if update.keys_changed {
                            AfterReply::Overview
                        } else {
                            AfterReply::Nothing
                        };
                        (WireReply::Ok, after)
                    }
                    Err(message) => error(message),
                }
            }
            WireRequest::GetPaneCaps { pane, state_keys } => {
                if !self.panes.contains_key(&pane) {
                    return error(format!("pane {} not found", pane.0));
                }
                for key in &state_keys {
                    if let Err(message) =
                        iskra_proto::pane_caps::validate_cap_name("state key", key)
                    {
                        return error(message);
                    }
                }
                (
                    WireReply::PaneCaps(self.pane_caps.get_caps(pane, &state_keys)),
                    AfterReply::Nothing,
                )
            }
            WireRequest::RegisterPaneMethods { pane, methods } => {
                let Some((sid, tab)) = self.panes.get(&pane).map(|p| (p.session_id, p.tab_id))
                else {
                    return error(format!("pane {} not found", pane.0));
                };
                match self.pane_caps.register_methods(client_id, pane, methods) {
                    Ok(registered) => {
                        self.emit_session_event(sid, || WireEventKind::PaneCapabilitiesChanged {
                            tab,
                            pane,
                            methods: registered,
                        });
                        (WireReply::Ok, AfterReply::Overview)
                    }
                    Err(message) => error(message),
                }
            }
            WireRequest::UnregisterPaneMethods { pane, names } => {
                let Some((sid, tab)) = self.panes.get(&pane).map(|p| (p.session_id, p.tab_id))
                else {
                    return error(format!("pane {} not found", pane.0));
                };
                match self.pane_caps.unregister_methods(client_id, pane, &names) {
                    Ok(outcome) => {
                        for (caller_id, caller_req_id, message) in outcome.failed_calls {
                            self.send_to_client(
                                caller_id,
                                &ServerMsg::Reply {
                                    id: caller_req_id,
                                    reply: WireReply::Error { message },
                                },
                            );
                        }
                        if outcome.changed {
                            let methods = outcome.methods;
                            self.emit_session_event(sid, || {
                                WireEventKind::PaneCapabilitiesChanged { tab, pane, methods }
                            });
                            (WireReply::Ok, AfterReply::Overview)
                        } else {
                            (WireReply::Ok, AfterReply::Nothing)
                        }
                    }
                    Err(message) => error(message),
                }
            }
            WireRequest::TakeRestoredAgentSession { pane } => match self.panes.get_mut(&pane) {
                Some(p) => (
                    WireReply::AgentSession(p.conversation.take_restored()),
                    AfterReply::Nothing,
                ),
                None => error(format!("pane {} not found", pane.0)),
            },
            WireRequest::LocatePath { .. }
            | WireRequest::OpenInEditor { .. }
            | WireRequest::CallPaneMethod { .. }
            | WireRequest::SearchHistory(_)
            | WireRequest::ImportHistory { .. }
            | WireRequest::DeleteFromHistory { .. }
            | WireRequest::OpenInWindow(_) => {
                error("only answered as a request of its own".to_string())
            }
        }
    }

    /// Focus `pane`, selecting its tab, and show the session's windows. Returns the panes
    /// focused before and after.
    fn focus_pane(&mut self, pane: PaneId) -> Result<(PaneId, PaneId), String> {
        let Some(sid) = self.panes.get(&pane).map(|p| p.session_id) else {
            return Err(format!("pane {} not found", pane.0));
        };
        let prev = self.sessions[&sid].focused_pane();
        let prev_tab = self.sessions[&sid].active_tab().id;
        let mut found = false;
        if let Some(s) = self.sessions.get_mut(&sid) {
            if let Some((idx, tab)) = s
                .tabs
                .iter_mut()
                .enumerate()
                .find(|(_, t)| t.tree.contains(pane))
            {
                tab.active_pane = pane;
                s.active_tab_idx = idx;
                found = true;
            } else if s.floating.as_ref().is_some_and(|f| f.pane_id == pane) {
                found = true;
            }
        }
        if !found {
            return Err(format!("pane {} is in no tab", pane.0));
        }
        self.sync_active_tab_name(sid);
        let (new_tab_id, new_slot, new_name, next) = {
            let s = &self.sessions[&sid];
            let t = s.active_tab();
            (t.id, t.slot, t.name.clone(), s.focused_pane())
        };
        if new_tab_id != prev_tab {
            self.emit_session_event(sid, || WireEventKind::TabSelected {
                tab: new_tab_id,
                slot: new_slot,
                name: new_name,
            });
        }
        self.transition_focus(sid, Some(prev), next);
        self.apply_session_layout_sizes(sid);
        self.broadcast_layout_and_frames(sid, true);
        Ok((prev, next))
    }

    /// The answer to a request about one pane's content.
    fn answer_pane_request(&mut self, client_id: ClientId, request: WireRequest) -> WireReply {
        let not_found = |pane: PaneId| WireReply::Error {
            message: format!("pane {} not found", pane.0),
        };
        match request {
            WireRequest::NewSession { .. }
            | WireRequest::NewTab { .. }
            | WireRequest::RenameTab { .. }
            | WireRequest::CloseTab { .. }
            | WireRequest::SplitPane { .. }
            | WireRequest::ClosePane { .. }
            | WireRequest::FocusPane { .. }
            | WireRequest::OpenPopup { .. }
            | WireRequest::ClosePopup { .. }
            | WireRequest::CapturePane { .. }
            | WireRequest::GetOverview
            | WireRequest::SetTheme { .. }
            | WireRequest::SetSessionCwd { .. }
            | WireRequest::QueryInbox
            | WireRequest::AnswerHumanQuestion { .. }
            | WireRequest::DismissHumanQuestion { .. }
            | WireRequest::SendMail { .. }
            | WireRequest::ListMail { .. }
            | WireRequest::ReadMail { .. }
            | WireRequest::DismissMail { .. }
            | WireRequest::LocatePath { .. }
            | WireRequest::OpenInEditor { .. }
            | WireRequest::SwitchSession { .. }
            | WireRequest::SetPaneState { .. }
            | WireRequest::GetPaneCaps { .. }
            | WireRequest::RegisterPaneMethods { .. }
            | WireRequest::UnregisterPaneMethods { .. }
            | WireRequest::CallPaneMethod { .. }
            | WireRequest::TakeRestoredAgentSession { .. }
            | WireRequest::SearchHistory(_)
            | WireRequest::ImportHistory { .. }
            | WireRequest::DeleteFromHistory { .. }
            | WireRequest::OpenInWindow(_)
            | WireRequest::TakeOpenAsk { .. } => WireReply::Error {
                message: "not a request about a pane's content".to_string(),
            },
            WireRequest::ExtractRange {
                pane,
                start_row,
                start_col,
                end_row,
                end_col,
                mode,
            } => match self.panes.get(&pane) {
                Some(p) => {
                    let text = p.terminal.extract_screen_range(
                        self.row_of_client(client_id, pane, start_row),
                        start_col,
                        self.row_of_client(client_id, pane, end_row),
                        end_col,
                        wire_selection_mode_to_extract(mode),
                    );
                    WireReply::ExtractedText { pane, text }
                }
                None => not_found(pane),
            },
            WireRequest::SendText {
                pane,
                text,
                refuse_if_waiting,
                bracketed,
                require_bracketed,
                require_agent,
            } => {
                let Some(p) = self.panes.get_mut(&pane) else {
                    return not_found(pane);
                };
                if refuse_if_waiting
                    && p.status_store
                        .effective_status()
                        .is_some_and(|st| st.state == WireAgentState::Waiting)
                {
                    return WireReply::SendRefused {
                        pane,
                        reason: "agent_waiting".to_string(),
                    };
                }
                if require_agent && !p.agent_reads_keys() {
                    return WireReply::SendRefused {
                        pane,
                        reason: "no_agent".to_string(),
                    };
                }
                if require_bracketed && !p.terminal.bracketed_paste_enabled() {
                    return WireReply::SendRefused {
                        pane,
                        reason: "bracketed_paste_disabled".to_string(),
                    };
                }
                let encoded = if bracketed || require_bracketed {
                    // Same encoding as a GUI paste: DEC 2004 markers when the app asked.
                    p.terminal.encode_paste(&text)
                } else {
                    text.into_bytes()
                };
                p.note_input(&encoded);
                let queued = p.pty.queue_write(&encoded);
                if !queued {
                    return WireReply::Error {
                        message: format!("pane {} input buffer is full", pane.0),
                    };
                }
                p.immediate_flush_requested = true;
                WireReply::Ok
            }
            WireRequest::FindStop {
                pane,
                stop,
                from_row,
                delta,
            } => match self.panes.get(&pane) {
                Some(p) => WireReply::StopRow {
                    pane,
                    row: p.stop_from(stop, from_row, delta),
                },
                None => not_found(pane),
            },
            WireRequest::AddNote { pane, quote, note } => {
                let id = self.next_note_id;
                let Some(p) = self.panes.get_mut(&pane) else {
                    return not_found(pane);
                };
                if p.notes.len() >= MAX_PANE_NOTES_COUNT {
                    return WireReply::Error {
                        message: format!(
                            "this pane already has the maximum of {MAX_PANE_NOTES_COUNT} notes"
                        ),
                    };
                }
                let held: usize = p.notes.iter().map(|n| n.quote.len() + n.note.len()).sum();
                if held + quote.len() + note.len() > MAX_PANE_NOTES_BYTES {
                    return WireReply::Error {
                        message: "the notes on this pane would be over 1 MiB".to_string(),
                    };
                }
                p.notes.push(WireNote { id, quote, note });
                self.next_note_id += 1;
                self.broadcast_notes(pane);
                WireReply::Ok
            }
            WireRequest::DropNotes { pane, ids } => {
                let Some(p) = self.panes.get_mut(&pane) else {
                    return not_found(pane);
                };
                let before = p.notes.len();
                p.notes.retain(|n| !ids.contains(&n.id));
                if p.notes.len() != before {
                    self.broadcast_notes(pane);
                }
                WireReply::Ok
            }
            WireRequest::ListCommandOutputs { pane } => {
                match (self.panes.get_mut(&pane), self.clients.get_mut(&client_id)) {
                    (Some(p), Some(c)) => {
                        let mut slot = c.listed_outputs.remove(&pane);
                        let reply = outputs::list(
                            pane,
                            &mut p.terminal,
                            p.turns.as_deref(),
                            p.cols,
                            &mut slot,
                        );
                        if let Some(listed) = slot {
                            c.listed_outputs.insert(pane, listed);
                        }
                        reply
                    }
                    (None, _) => not_found(pane),
                    (_, None) => WireReply::Error {
                        message: "unknown client".to_string(),
                    },
                }
            }
            WireRequest::ExtractCommandOutput { pane, list, index } => {
                match self.panes.get(&pane) {
                    Some(p) => outputs::extract(
                        pane,
                        &p.terminal,
                        p.turns.as_deref(),
                        p.cols,
                        self.clients
                            .get(&client_id)
                            .and_then(|c| c.listed_outputs.get(&pane)),
                        list,
                        index,
                    ),
                    None => not_found(pane),
                }
            }
        }
    }

    /// Whether `input` is an Enter that only takes `client_id` back to the bottom of `pane`,
    /// and is not sent to it. That is Enter alone from a client reading the pane's history:
    /// it was not shown the prompt, so what is on it is not for sending. Every other key is
    /// typing, Enter with a modifier too, and goes to the pane (`write_key`). The repeats and
    /// the release of an Enter that was kept are kept as well: held down, it would be sent as
    /// soon as the client is at the bottom.
    fn enter_only_returns(
        &mut self,
        client_id: ClientId,
        pane: PaneId,
        input: &KeyInput<'_>,
    ) -> bool {
        const TYPING_MODS: u16 = Mods::SHIFT.0 | Mods::CTRL.0 | Mods::ALT.0 | Mods::SUPER.0;
        let Some(client) = self.clients.get_mut(&client_id) else {
            return false;
        };
        if input.action != KeyAction::Press {
            if client.returning_enter != Some(input.key) {
                return false;
            }
            if input.action == KeyAction::Release {
                client.returning_enter = None;
            }
            return true;
        }
        client.returning_enter = None;
        let enter_alone = matches!(input.key, Key::Enter | Key::NumpadEnter)
            && input.mods.0 & TYPING_MODS == 0
            && !input.composing;
        if !enter_alone || !self.reads_history(client_id, pane) {
            return false;
        }
        self.scroll_client_view(client_id, pane, ScrollTo::Bottom);
        if let Some(client) = self.clients.get_mut(&client_id) {
            client.returning_enter = Some(input.key);
        }
        true
    }

    /// Whether `client_id` is shown rows above the live screen of `pane_id`: it scrolled there
    /// and there is still history to be in. A view held for copy mode does not count.
    fn reads_history(&mut self, client_id: ClientId, pane_id: PaneId) -> bool {
        if self.scrolled_views == 0 {
            return false;
        }
        let (Some(pane), Some(client)) = (
            self.panes.get_mut(&pane_id),
            self.clients.get_mut(&client_id),
        ) else {
            return false;
        };
        client.scrolled.get_mut(&pane_id).is_some_and(|view| {
            view.hold == Hold::Free && view.place(&mut pane.terminal) != ViewPlace::Gone
        })
    }

    /// Encode `event` with `pane`'s live keyboard modes and write it to the PTY. `client_id`,
    /// who pressed the key, is taken back to the bottom of the pane; nobody else is. A key the
    /// pane is not sent, such as a lone Ctrl that starts a binding, moves nobody.
    /// Whether the pane took it. A key that means nothing to its program counts as taken.
    fn write_key(&mut self, client_id: ClientId, pane: PaneId, input: &KeyInput<'_>) -> bool {
        let Some(p) = self.panes.get_mut(&pane) else {
            return false;
        };
        p.terminal
            .encode_key_into(input, &mut self.key_encode_scratch);
        if self.key_encode_scratch.is_empty() {
            return true;
        }
        // Before the write: the way back sends a frame, which would clear the flush request
        // that echoes this key at once.
        if self.scrolled_views > 0 && matches!(input.action, KeyAction::Press | KeyAction::Repeat) {
            self.scroll_client_view(client_id, pane, ScrollTo::Bottom);
        }
        let Some(p) = self.panes.get_mut(&pane) else {
            return false;
        };
        let queued = p.pty.queue_write(&self.key_encode_scratch);
        p.note_input(&self.key_encode_scratch);
        p.immediate_flush_requested = true;
        if self.debug_render {
            p.perf.key_inputs += 1;
        }
        queued
    }

    /// Press and release the key called `name`. `None` when there is none, else whether the pane
    /// took it.
    fn press_named_key(&mut self, client_id: ClientId, pane: PaneId, name: &str) -> Option<bool> {
        let key = NamedKey::parse(name)?;
        // The release is for programs that asked to be told of it.
        Some(
            self.write_key(client_id, pane, &key.input(KeyAction::Press))
                && self.write_key(client_id, pane, &key.input(KeyAction::Release)),
        )
    }

    /// `iskra send-keys`: press the named keys, and type what names none.
    fn send_keys(
        &mut self,
        client_id: ClientId,
        pane: PaneId,
        keys: &[String],
    ) -> Result<(), String> {
        for name in keys {
            let queued = if let Some(queued) = self.press_named_key(client_id, pane, name) {
                queued
            } else if let Some(p) = self.panes.get_mut(&pane) {
                p.note_input(name.as_bytes());
                p.immediate_flush_requested = true;
                p.pty.queue_write(name.as_bytes())
            } else {
                false
            };
            if !self.panes.contains_key(&pane) {
                return Err(format!("pane {} not found", pane.0));
            }
            if !queued {
                return Err(format!("pane {} input buffer is full", pane.0));
            }
        }
        Ok(())
    }

    /// Move `client_id`'s view of `pane_id`, and send that client what the view now shows.
    /// Other clients keep their own position (ADR-0027). Returns whether the view moved.
    fn scroll_client_view(&mut self, client_id: ClientId, pane_id: PaneId, to: ScrollTo) -> bool {
        let viewing = self.panes.get(&pane_id).is_some_and(|p| {
            let shown = self.is_pane_visible(p.session_id, pane_id);
            self.clients
                .get(&client_id)
                .is_some_and(|c| c.views(pane_id, p.session_id, shown))
        });
        let (Some(pane), Some(client)) = (
            self.panes.get_mut(&pane_id),
            self.clients.get_mut(&client_id),
        ) else {
            return false;
        };
        let sb = pane.terminal.scrollbar();
        let bottom = sb.total.saturating_sub(sb.len);
        let mut view = client.scrolled.get_mut(&pane_id);
        let placed = view.as_mut().map(|v| v.place(&mut pane.terminal));
        // A view with no history left to be in is at the bottom, whatever it was asked before.
        let from = match placed {
            Some(ViewPlace::Kept { .. } | ViewPlace::Moved) => {
                view.as_ref().map_or(bottom, |v| v.top(&pane.terminal))
            }
            Some(ViewPlace::Gone) | None => bottom,
        };
        let target = match to {
            ScrollTo::Delta(delta) => from.saturating_add_signed(delta as i64),
            ScrollTo::Top => 0,
            ScrollTo::Bottom => bottom,
            ScrollTo::Row(row) => view.as_ref().map_or(row, |v| {
                row.saturating_add_signed(v.unseen_move(&pane.terminal))
            }),
            ScrollTo::Stop(stop, delta) => pane
                .terminal
                .jump_target_among(from, delta, |row| pane.stop_from(stop, row, delta))
                .unwrap_or(from),
        }
        .min(bottom);
        let hold = view.as_ref().map_or(Hold::Free, |v| v.hold);

        if target >= bottom && hold == Hold::Free {
            // Back to following the pane. A client that does not view it is sent every row
            // when it starts to.
            let Some(view) = client.scrolled.remove(&pane_id) else {
                return false;
            };
            self.scrolled_views = self.scrolled_views.saturating_sub(1);
            self.drop_client_view(client_id, pane_id, view, viewing);
            return true;
        }

        // Rows discarded from under the view put other rows in it, even if it is not asked to
        // go anywhere now.
        let mut stale = placed == Some(ViewPlace::Moved);
        let moved = match view {
            Some(view) => {
                let moved = target != from;
                if moved {
                    view.set_top(&mut pane.terminal, target);
                }
                if hold != Hold::Free {
                    // A held view stays at the bottom when it goes there.
                    view.hold = if target >= bottom {
                        Hold::FromBottom
                    } else {
                        Hold::Scrolled
                    };
                }
                moved
            }
            None => {
                // A viewer was sent the pane's shared frames until now, so it holds the rows
                // and placements those describe. Anyone else holds nothing.
                let (shadow, kitty, times) = pane.held_by_client(viewing);
                let view = ScrolledView::new(&mut pane.terminal, target, shadow, kitty, times);
                client.scrolled.insert(pane_id, view);
                self.scrolled_views += 1;
                true
            }
        };
        stale |= moved;
        // A client that does not view the pane is sent every row of the view when it starts to.
        if stale && viewing {
            self.send_view_frame(client_id, pane_id, ViewRefresh::Moved);
        }
        moved
    }

    /// Hold `client_id`'s view of `pane_id` where it is, or let go of it (`ClientMsg::HoldView`).
    ///
    /// A client that follows the pane is given a view on the live screen, which output then
    /// leaves behind: the client is sent what that view shows, as when it scrolls. Let go, a view
    /// held from the bottom follows the pane again; one the client scrolled stays.
    fn hold_client_view(&mut self, client_id: ClientId, pane_id: PaneId, hold: bool) {
        let viewing = self.panes.get(&pane_id).is_some_and(|p| {
            let shown = self.is_pane_visible(p.session_id, pane_id);
            self.clients
                .get(&client_id)
                .is_some_and(|c| c.views(pane_id, p.session_id, shown))
        });
        let (Some(pane), Some(client)) = (
            self.panes.get_mut(&pane_id),
            self.clients.get_mut(&client_id),
        ) else {
            return;
        };
        if !hold {
            pane.terminal.forget_search();
            let Some(view) = client.scrolled.get_mut(&pane_id) else {
                return;
            };
            let was = std::mem::replace(&mut view.hold, Hold::Free);
            let place = view.place(&mut pane.terminal);
            if was == Hold::FromBottom || place == ViewPlace::Gone {
                if let Some(view) = client.scrolled.remove(&pane_id) {
                    self.scrolled_views = self.scrolled_views.saturating_sub(1);
                    self.drop_client_view(client_id, pane_id, view, viewing);
                }
            } else if place == ViewPlace::Moved && viewing {
                self.send_view_frame(client_id, pane_id, ViewRefresh::Moved);
            }
            return;
        }
        let sb = pane.terminal.scrollbar();
        let bottom = sb.total.saturating_sub(sb.len);
        if let Some(view) = client.scrolled.get_mut(&pane_id) {
            if view.hold == Hold::Free {
                view.hold = if view.top(&pane.terminal) >= bottom {
                    Hold::FromBottom
                } else {
                    Hold::Scrolled
                };
            }
            return;
        }
        // A viewer was sent the pane's shared frames until now, so it holds the rows and
        // placements those describe. Anyone else holds nothing.
        let (shadow, kitty, times) = pane.held_by_client(viewing);
        let mut view = ScrolledView::new(&mut pane.terminal, bottom, shadow, kitty, times);
        view.hold = Hold::FromBottom;
        client.scrolled.insert(pane_id, view);
        self.scrolled_views += 1;
        // Brings the client up to the rows under the view, and gives the view a frame to
        // send later scrollbar changes against.
        if viewing {
            self.send_view_frame(client_id, pane_id, ViewRefresh::Moved);
        }
    }

    /// Let go of `client_id`'s scrolled `view` of `pane_id`, already taken out of the client's
    /// views: the client follows the pane again. A client that does not view the pane is sent
    /// every row when it starts to.
    fn drop_client_view(
        &mut self,
        client_id: ClientId,
        pane_id: PaneId,
        mut view: ScrolledView,
        viewing: bool,
    ) {
        if let Some(pane) = self.panes.get_mut(&pane_id) {
            view.release(&mut pane.terminal);
        }
        if viewing {
            self.rejoin_followers(client_id, pane_id, view);
        }
    }

    /// Make `client_id`, whose scrolled `view` of `pane_id` was just dropped, one of the pane's
    /// followers again: clients that hold the rows in the pane's shared `RowShadow`.
    ///
    /// The shared rows are first brought up to the terminal, which the other followers see as
    /// the frame they were due anyway. The client is then sent those rows as a diff against the
    /// ones its view left it with, so scrolling back down a few lines is row copies and nobody
    /// else is sent anything on its account.
    fn rejoin_followers(&mut self, client_id: ClientId, pane_id: PaneId, mut view: ScrolledView) {
        let mut others = std::mem::take(&mut self.targets_scratch);
        others.clear();
        self.collect_pane_viewers(pane_id, &mut others);
        others.retain(|cid| {
            *cid != client_id
                && self.clients.get(cid).is_some_and(|c| {
                    !c.scrolled.contains_key(&pane_id) && !c.missed.contains(&pane_id)
                })
        });
        if others.is_empty() {
            // Nobody to send a frame: only the shared rows change, and the client's frame
            // below carries what did.
            if let Some(pane) = self.panes.get_mut(&pane_id)
                && let Some(change) = pane.snapshot_live(!pane.row_shadow.is_complete())
            {
                pane.row_shadow.commit_owned(change.dirty);
                self.note_pane_frame_sent(pane_id);
            }
        } else if let Some(update) = self.build_frame_update(pane_id, FrameSnapshotMode::Dirty) {
            self.send_pane_frame_to_clients(&others, update);
            self.note_pane_frame_sent(pane_id);
        }

        let update = self.panes.get_mut(&pane_id).and_then(|pane| {
            let header = pane.terminal.snapshot_header();
            let mut rows = pane.row_shadow.published(header)?;
            view.shadow.plan(&mut rows, false);
            let mut wire = dirty_frame_to_wire(
                pane_id,
                &rows,
                pane.terminal.scrollbar(),
                pane.terminal.kitty_keyboard_flags(),
                pane.terminal.mouse_tracking_enabled(),
                (!pane.title.is_empty()).then(|| pane.title.clone()),
                Some(pane.kitty.placements().to_vec()),
            );
            wire.command_times = Some(pane.commands.sent.times().to_vec());
            Some(wire)
        });
        match update {
            Some(update) => {
                self.send_pane_frame_to_client(client_id, update);
            }
            // The shared rows are not all known, so there is nothing to diff against: every
            // follower is sent a full frame, as when a client starts viewing the pane.
            None => {
                others.push(client_id);
                if let Some(update) =
                    self.build_frame_update(pane_id, FrameSnapshotMode::ForcedFull)
                {
                    self.send_pane_frame_to_clients(&others, update);
                }
            }
        }
        others.clear();
        self.targets_scratch = others;
    }

    /// Send one frame to each of `targets`.
    fn send_pane_frame_to_clients(
        &mut self,
        targets: &[ClientId],
        update: iskra_proto::WireFrameUpdate,
    ) {
        let mut update = Some(update);
        let last_idx = targets.len().saturating_sub(1);
        for (idx, &cid) in targets.iter().enumerate() {
            // Clone for all but the last client, which takes the original.
            let msg = if idx == last_idx {
                update.take()
            } else {
                update.clone()
            };
            let Some(msg) = msg else { break };
            self.send_pane_frame_to_client(cid, msg);
        }
    }

    /// A frame of `pane_id`'s output was just sent: the pacing of its next one starts here.
    fn note_pane_frame_sent(&mut self, pane_id: PaneId) {
        if let Some(pane) = self.panes.get_mut(&pane_id) {
            pane.last_frame_sent_at = Some(Instant::now());
            pane.immediate_flush_requested = false;
            pane.output_settle_at = None;
            pane.output_pending_since = None;
        }
    }

    /// Send `client_id` what its scrolled view of `pane_id` shows, if it lacks any of it.
    fn send_view_frame(
        &mut self,
        client_id: ClientId,
        pane_id: PaneId,
        refresh: ViewRefresh,
    ) -> ViewOutcome {
        let (Some(pane), Some(client)) = (
            self.panes.get_mut(&pane_id),
            self.clients.get_mut(&client_id),
        ) else {
            return ViewOutcome::Follows;
        };
        let Some(view) = client.scrolled.get_mut(&pane_id) else {
            return ViewOutcome::Follows;
        };
        let rows_changed = match view.place(&mut pane.terminal) {
            ViewPlace::Gone => {
                if let Some(mut view) = client.scrolled.remove(&pane_id) {
                    view.release(&mut pane.terminal);
                }
                self.scrolled_views = self.scrolled_views.saturating_sub(1);
                return ViewOutcome::Follows;
            }
            ViewPlace::Moved => true,
            ViewPlace::Kept { rows_can_differ } => {
                rows_can_differ
                    || refresh != ViewRefresh::PaneChanged
                    || view.kitty.generation_changed(&pane.terminal)
                    || view.times.outdated(&pane.commands)
            }
        };
        let kitty_flags = pane.terminal.kitty_keyboard_flags();
        let mouse_tracking = pane.terminal.mouse_tracking_enabled();
        let title = (!pane.title.is_empty()).then(|| pane.title.clone());
        let mut update = if rows_changed {
            let forced = refresh == ViewRefresh::Forced;
            view.sends_rows(&pane.terminal);
            let top = view.top(&pane.terminal);
            let kitty = &mut view.kitty;
            let commands = &pane.commands;
            let (dirty, scrollbar, placements, visible) =
                pane.terminal.with_viewport_at(top, |term| {
                    let dirty = term.snapshot_dirty(true);
                    let placements = kitty.refresh(term, true, forced);
                    (dirty, term.scrollbar(), placements, commands.visible(term))
                });
            let command_times = view.times.update(visible, forced);
            pane.live_stale = true;
            let Some(mut dirty) = dirty else {
                return ViewOutcome::UpToDate;
            };
            view.shadow.plan(&mut dirty, forced);
            if !forced
                && !dirty.full
                && dirty.dirty_rows.is_empty()
                && dirty.row_copies.is_empty()
                && placements.is_none()
                && command_times.is_none()
                && view.header_matches(&dirty, scrollbar, kitty_flags, mouse_tracking, &pane.title)
            {
                view.shadow.commit_owned(dirty);
                return ViewOutcome::UpToDate;
            }
            view.sent_rows(&dirty, scrollbar, kitty_flags, mouse_tracking, &pane.title);
            let mut wire = dirty_frame_to_wire(
                pane_id,
                &dirty,
                scrollbar,
                kitty_flags,
                mouse_tracking,
                title,
                placements,
            );
            wire.command_times = command_times;
            view.shadow.commit_owned(dirty);
            wire
        } else {
            let total = pane.terminal.scrollbar().total;
            let Some((header, scrollbar)) =
                view.header_update(total, kitty_flags, mouse_tracking, &pane.title)
            else {
                return ViewOutcome::UpToDate;
            };
            dirty_frame_to_wire(
                pane_id,
                &header,
                scrollbar,
                kitty_flags,
                mouse_tracking,
                title,
                None,
            )
        };
        update.rows_moved = view.take_moved();
        self.send_pane_frame_to_client(client_id, update);
        ViewOutcome::Sent
    }

    /// Send the clients in `targets` that scrolled `pane_id` what their views need, and take
    /// them out of `targets`: what is left are the pane's followers. Returns whether a view
    /// frame was sent, and whether one of the followers was scrolled until now and so needs a
    /// full frame. A client that is still busy with its last frame is sent this one later
    /// ([`ClientConn::views_due`]).
    fn send_view_frames(
        &mut self,
        pane_id: PaneId,
        targets: &mut Vec<ClientId>,
        refresh: ViewRefresh,
    ) -> (bool, bool) {
        let (mut sent, mut unscrolled) = (false, false);
        let now = Instant::now();
        let mut i = 0;
        while let Some(&cid) = targets.get(i) {
            let scrolled = self
                .clients
                .get_mut(&cid)
                .filter(|c| c.scrolled.contains_key(&pane_id));
            let Some(client) = scrolled else {
                i += 1;
                continue;
            };
            if refresh == ViewRefresh::PaneChanged && client.busy(now) {
                if !client.views_due.contains(&pane_id) {
                    client.views_due.push(pane_id);
                }
                targets.swap_remove(i);
                continue;
            }
            match self.send_view_frame(cid, pane_id, refresh) {
                ViewOutcome::Sent => {
                    sent = true;
                    targets.swap_remove(i);
                }
                ViewOutcome::UpToDate => {
                    targets.swap_remove(i);
                }
                ViewOutcome::Follows => {
                    unscrolled = true;
                    i += 1;
                }
            }
        }
        (sent, unscrolled)
    }

    /// Send the clients that are ready for a frame one of the views they are due. With `in_turn`,
    /// not those whose last frame was one: a pane that keeps changing must not hold back the
    /// panes they follow.
    fn send_due_views(&mut self, now: Instant, in_turn: bool) {
        if self.scrolled_views == 0 {
            return;
        }
        let due: Vec<(ClientId, PaneId)> = self
            .clients
            .iter_mut()
            .filter(|(_, c)| !c.views_due.is_empty() && !c.busy(now))
            .filter(|(_, c)| !(in_turn && c.due_view_sent))
            .map(|(&cid, c)| (cid, c.views_due.remove(0)))
            .collect();
        for (cid, pane_id) in due {
            self.refresh_client_view(cid, pane_id);
            if let Some(c) = self.clients.get_mut(&cid) {
                c.due_view_sent = true;
            }
        }
    }

    /// Bring what `client_id` was sent for its scrolled view of `pane_id` up to date, if it has one
    /// and is shown it.
    fn refresh_client_view(&mut self, client_id: ClientId, pane_id: PaneId) {
        let Some(sid) = self.panes.get(&pane_id).map(|p| p.session_id) else {
            return;
        };
        let shown = self.is_pane_visible(sid, pane_id);
        let has_view = self.clients.get(&client_id).is_some_and(|c| {
            c.views(pane_id, sid, shown)
                && c.scrolled.contains_key(&pane_id)
                && !c.missed.contains(&pane_id)
        });
        if has_view
            && self.send_view_frame(client_id, pane_id, ViewRefresh::PaneChanged)
                == ViewOutcome::Follows
        {
            self.send_full_frame_to_viewers(pane_id);
        }
    }

    /// Absolute screen row of what `client_id` knows as row `row` of `pane_id`.
    fn row_of_client(&self, client_id: ClientId, pane_id: PaneId, row: u64) -> u64 {
        let view = self
            .clients
            .get(&client_id)
            .and_then(|c| c.scrolled.get(&pane_id));
        match (view, self.panes.get(&pane_id)) {
            (Some(view), Some(pane)) => row.saturating_add_signed(view.unseen_move(&pane.terminal)),
            _ => row,
        }
    }

    /// Forget every client's scrolled view of a pane that is gone.
    fn drop_views_of_pane(&mut self, pane_id: PaneId) {
        if self.scrolled_views == 0 {
            return;
        }
        for c in self.clients.values_mut() {
            if c.scrolled.remove(&pane_id).is_some() {
                self.scrolled_views = self.scrolled_views.saturating_sub(1);
            }
        }
    }

    /// Write the passthrough key to `pane` when its foreground program is one the client named
    /// (ADR-0020). Reads `/proc` only for requests that carry a passthrough key.
    fn pass_key_through(
        &mut self,
        client_id: ClientId,
        pane: PaneId,
        passthrough: Option<&WirePassthrough>,
    ) -> bool {
        let Some(pt) = passthrough.filter(|pt| !pt.programs.is_empty()) else {
            return false;
        };
        let wants_key = self.panes.get(&pane).is_some_and(|p| {
            p.pty
                .runs_in_foreground(|name| runs_program(name, &pt.programs))
        });
        if wants_key {
            self.write_key(client_id, pane, &wire_to_key_input(&pt.key));
        }
        wants_key
    }

    /// Take a config's daemon settings, from the daemon's own file or from a client.
    fn apply_server_settings(&mut self, settings: ServerSettings) {
        self.config_file.mark_seen();
        let ServerSettings {
            theme,
            scrollback_lines,
            shell,
            shell_integration,
            restore_sessions,
            new_tab_cwd,
            renumber_tabs,
            graphics,
            stall_after,
            history,
        } = settings;
        self.config_shell = shell;
        self.shell_integration = shell_integration;
        self.restore_sessions = restore_sessions;
        self.new_tab_cwd = new_tab_cwd;
        self.renumber_tabs = renumber_tabs;
        self.set_stall_after(stall_after);
        if let Some(recorder) = &mut self.recorder {
            recorder.set_settings(history);
        }
        let graphics = graphics_options(&graphics);
        let graphics_changed = graphics != self.graphics;
        let scrollback_changed = scrollback_lines != self.scrollback_lines;
        self.graphics = graphics;
        self.scrollback_lines = scrollback_lines;
        if graphics_changed || scrollback_changed {
            for pane in self.panes.values_mut() {
                if scrollback_changed {
                    pane.terminal.set_scrollback_lines(scrollback_lines);
                }
                if graphics_changed {
                    pane.terminal.set_kitty_graphics(&graphics);
                }
            }
            if graphics_changed {
                self.dirty_panes.extend(self.panes.keys());
            }
        }
        if let Some(theme) = theme {
            self.apply_theme_to_all_panes(wire_theme_to_vt(&theme));
        }
    }

    /// Tell the clients showing panes to reload their own config, and event subscribers.
    fn announce_config_reloaded(&mut self) {
        let viewing: Vec<ClientId> = self
            .clients
            .iter()
            .filter_map(|(&cid, c)| {
                (c.attached_session.is_some() || !c.watched.is_empty()).then_some(cid)
            })
            .collect();
        for cid in viewing {
            self.send_to_client(cid, &ServerMsg::ConfigReloaded);
        }
        self.emit_event_raw(None, || WireEventKind::ConfigReloaded);
    }

    fn session_theme(&self, session_id: SessionId) -> &Theme {
        self.sessions
            .get(&session_id)
            .and_then(|s| s.theme_override.as_ref())
            .unwrap_or(&self.theme)
    }

    fn apply_theme_to_all_panes(&mut self, theme: Theme) {
        self.theme = theme;
        let pane_ids: Vec<PaneId> = self
            .panes
            .iter()
            .filter_map(|(&pid, p)| {
                let overridden = self
                    .sessions
                    .get(&p.session_id)
                    .is_some_and(|s| s.theme_override.is_some());
                (!overridden).then_some(pid)
            })
            .collect();
        for pid in &pane_ids {
            if let Some(pane) = self.panes.get_mut(pid) {
                pane.set_theme(&self.theme);
            }
        }
        for pid in pane_ids {
            self.broadcast_pane_frame(pid, FrameSnapshotMode::ForcedFull);
        }
    }

    fn apply_theme_to_session(&mut self, session_id: SessionId, theme: Option<Theme>) {
        if let Some(session) = self.sessions.get_mut(&session_id) {
            if session.theme_override.is_none() && theme.is_none() {
                return;
            }
            session.theme_override = theme;
        } else {
            return;
        }
        let effective = self.session_theme(session_id).clone();
        let pane_ids: Vec<PaneId> = self
            .panes
            .iter()
            .filter_map(|(&pid, p)| (p.session_id == session_id).then_some(pid))
            .collect();
        for pid in &pane_ids {
            if let Some(pane) = self.panes.get_mut(pid) {
                pane.set_theme(&effective);
            }
        }
        for pid in pane_ids {
            self.broadcast_pane_frame(pid, FrameSnapshotMode::ForcedFull);
        }
    }

    fn clear_all_session_theme_overrides(&mut self) {
        let overridden: Vec<SessionId> = self
            .sessions
            .values()
            .filter(|s| s.theme_override.is_some())
            .map(|s| s.id)
            .collect();
        for sid in overridden {
            self.apply_theme_to_session(sid, None);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_pane(
        &mut self,
        session_id: SessionId,
        session_name: &str,
        tab_id: Option<TabId>,
        cols: u16,
        rows: u16,
        cell_width_px: u32,
        cell_height_px: u32,
        spawn: PaneSpawn<'_>,
    ) -> io::Result<PaneId> {
        let PaneSpawn {
            cwd,
            or_cwd,
            command,
            env,
            resume,
            hidden,
        } = spawn;
        if self.panes.len() >= MAX_PANES {
            return Err(io::Error::other(format!(
                "pane limit ({MAX_PANES}) reached"
            )));
        }
        let pane_id = PaneId(self.next_pane_id);
        self.next_pane_id += 1;

        let (cols, rows) = clamp_term_size(cols, rows);
        let theme = self.session_theme(session_id);
        let mut terminal = Terminal::new_with_config(
            cols,
            rows,
            cell_width_px,
            cell_height_px,
            theme,
            self.scrollback_lines,
        )
        .map_err(|rc| io::Error::other(format!("libghostty-vt init failed: {rc}")))?;
        terminal.set_kitty_graphics(&self.graphics);

        let pixel_w = (cols as u32 * cell_width_px).min(u16::MAX as u32) as u16;
        let pixel_h = (rows as u32 * cell_height_px).min(u16::MAX as u32) as u16;

        let (prog_owned, args_owned): (Option<String>, Vec<String>) = match command {
            Some(cmd) if !cmd.is_empty() => (Some(cmd[0].clone()), cmd[1..].to_vec()),
            _ => (
                self.shell_override
                    .clone()
                    .or_else(|| self.config_shell.clone()),
                Vec::new(),
            ),
        };

        // The request's variables first: iskra's own are set after them, so they always win.
        let mut env: Vec<(&str, String)> = env
            .iter()
            .map(|(name, value)| (name.as_str(), value.clone()))
            .collect();
        env.extend([
            (
                "ISKRA_SOCKET",
                self.socket_path.to_string_lossy().into_owned(),
            ),
            ("ISKRA_SESSION", session_name.to_string()),
            ("ISKRA_PANE", pane_id.0.to_string()),
        ]);
        // Set in any case: the daemon may have inherited that of another one.
        let hidden = hidden || self.sessions.get(&session_id).is_some_and(|s| s.hidden);
        let reports_to = self.recorder.as_ref().filter(|_| !hidden);
        env.push((
            "ISKRA_HISTORY",
            reports_to
                .map(|r| r.socket().to_string_lossy().into_owned())
                .unwrap_or_default(),
        ));
        if let Some(tid) = tab_id {
            env.push(("ISKRA_TAB", tid.0.to_string()));
        }
        let started_as_shell = command.is_none_or(<[String]>::is_empty);
        if started_as_shell && self.shell_integration {
            let login_shell = std::env::var("SHELL").ok();
            if let Some(shell) = prog_owned.as_deref().or(login_shell.as_deref()) {
                let added = self.shell_files.env_for(shell, &env);
                if resume.is_some() && !added.is_empty() {
                    env.push(("ISKRA_RESUME", "1".to_string()));
                }
                env.extend(added);
            }
        }

        let home = self.home.as_ref().and_then(|h| h.to_str());
        let or_cwd: Vec<String> = or_cwd.into_iter().chain(home.map(str::to_string)).collect();
        let pty = Pty::spawn(&PtySpawnConfig {
            cols,
            rows,
            pixel_w,
            pixel_h,
            program: prog_owned.as_deref(),
            args: &args_owned,
            cwd,
            or_cwd: &or_cwd,
            extra_env: &env,
            is_shell: started_as_shell,
        })?;

        let source = Generic::new(pty.master_fd(), Interest::READ, Mode::Level);
        let token = self
            .loop_handle
            .insert_source(source, move |_, _, state: &mut ServerState| {
                if state.handle_pty_readable(pane_id) {
                    Ok(PostAction::Continue)
                } else {
                    state.handle_pane_ended(pane_id);
                    Ok(PostAction::Remove)
                }
            })
            .map_err(|e| io::Error::other(e.to_string()))?;

        if let Some(dir) = cwd {
            self.kept_panes.opened(pane_id, dir.to_string());
        }
        self.panes.insert(
            pane_id,
            Pane {
                id: pane_id,
                session_id,
                tab_id,
                pty,
                started_as_shell,
                terminal,
                cols,
                rows,
                cell_width_px,
                cell_height_px,
                title: String::new(),
                pwd: None,
                cwd_dirty: false,
                status_store: ProgramStatusStore::default(),
                conversation: Conversation::restored(resume),
                turns: None,
                notes: Vec::new(),
                live_stale: false,
                sync_deferred_since: None,
                last_frame_sent_at: None,
                output_settle_at: None,
                output_pending_since: None,
                immediate_flush_requested: false,
                kitty: PaneKitty::default(),
                row_shadow: RowShadow::default(),
                sent_modes: (0, false),
                sent_title: String::new(),
                pty_token: Some(token),
                stall_timer: None,
                last_status_report: None,
                command_started: None,
                reported: VecDeque::new(),
                last_input: None,
                typed_line: TypedLine::Empty,
                commands: PaneCommands::default(),
                perf: PanePerf::default(),
            },
        );
        Ok(pane_id)
    }

    /// Resolve the best-known working directory for a pane (preferring OSC 7, falling back to `/proc/<pid>/cwd`).
    /// Does not call `stat(2)`/`is_dir()` so hung NFS/FUSE mounts can never stall the event loop.
    fn pane_cwd(&self, pane_id: PaneId) -> Option<String> {
        let pane = self.panes.get(&pane_id)?;
        if let Some(ref pwd) = pane.pwd
            && std::path::Path::new(pwd).is_absolute()
        {
            return Some(pwd.clone());
        }
        if let Some(pwd) = pane.terminal.pwd()
            && std::path::Path::new(&pwd).is_absolute()
        {
            return Some(pwd);
        }
        pane.pty.current_cwd()
    }

    fn sync_tab_name_for_pane(&mut self, pane_id: PaneId) -> Option<SessionId> {
        let (sid, tid) = self
            .panes
            .get(&pane_id)
            .and_then(|p| Some((p.session_id, p.tab_id?)))?;
        let is_auto_active = self.sessions.get(&sid).is_some_and(|s| {
            s.tabs
                .iter()
                .any(|t| t.id == tid && !t.custom_name && t.active_pane == pane_id)
        });
        if !is_auto_active {
            return None;
        }
        let new_name = self
            .pane_cwd(pane_id)
            .as_deref()
            .and_then(tab_name_from_cwd)?;
        let tab = self
            .sessions
            .get_mut(&sid)?
            .tabs
            .iter_mut()
            .find(|t| t.id == tid)?;
        if tab.name != new_name {
            tab.name = new_name.clone();
            let slot = tab.slot;
            self.emit_session_event(sid, || WireEventKind::TabRenamed {
                tab: tid,
                slot,
                name: new_name,
                custom: false,
            });
            Some(sid)
        } else {
            None
        }
    }

    fn sync_active_tab_name(&mut self, session_id: SessionId) -> bool {
        let active_pane = match self.sessions.get(&session_id) {
            Some(s) if !s.active_tab().custom_name => s.active_tab().active_pane,
            _ => return false,
        };
        self.sync_tab_name_for_pane(active_pane).is_some()
    }

    fn create_session(&mut self, name: String, viewport: WireViewport) -> io::Result<SessionId> {
        self.create_session_with(name, viewport, SessionSpawn::default())
    }

    fn create_session_with(
        &mut self,
        name: String,
        viewport: WireViewport,
        spawn: SessionSpawn,
    ) -> io::Result<SessionId> {
        if self.sessions.len() >= MAX_SESSIONS {
            return Err(io::Error::other(format!(
                "session limit ({MAX_SESSIONS}) reached"
            )));
        }
        let (cols, rows) = viewport.grid(viewport.bounds());
        let (cols, rows) = clamp_term_size(cols, rows);
        let (cell_width_px, cell_height_px) = viewport.cell_px();
        let session_id = SessionId(self.next_session_id);
        self.next_session_id += 1;
        let tab_id = TabId(self.next_tab_id);
        self.next_tab_id += 1;

        // Not the daemon's own directory, which is that of whatever started it.
        let home = self.home.as_ref().map(|h| h.to_string_lossy().into_owned());
        let start = spawn.start_cwd.as_deref().or(spawn.cwd.as_deref());
        let start = start.or(home.as_deref());
        let pane_id = self.spawn_pane(
            session_id,
            &name,
            Some(tab_id),
            cols,
            rows,
            cell_width_px,
            cell_height_px,
            PaneSpawn {
                cwd: start,
                command: spawn.command.as_deref(),
                env: &spawn.env,
                hidden: spawn.hidden,
                ..PaneSpawn::default()
            },
        )?;

        let initial_name = self
            .pane_cwd(pane_id)
            .as_deref()
            .and_then(tab_name_from_cwd)
            .or_else(|| start.and_then(tab_name_from_cwd))
            .unwrap_or_else(|| "1".to_string());

        let initial_cwd = self.pane_cwd(pane_id);
        let tab = Tab {
            id: tab_id,
            slot: 1,
            name: initial_name.clone(),
            custom_name: false,
            tree: SplitNode::leaf(pane_id),
            active_pane: pane_id,
            zoomed: false,
        };
        let session_cwd = spawn.cwd.clone();
        self.sessions.insert(
            session_id,
            Session {
                id: session_id,
                name,
                cwd: session_cwd.clone(),
                tabs: vec![tab],
                active_tab_idx: 0,
                floating: None,
                viewport,
                window_focused: true,
                size_pinned: spawn.pinned,
                hidden: spawn.hidden,
                last_attached: 0,
                theme_override: None,
            },
        );
        self.emit_session_event(session_id, || WireEventKind::SessionCreated {
            cwd: session_cwd.clone(),
        });
        self.emit_session_event(session_id, || WireEventKind::TabCreated {
            tab: tab_id,
            slot: 1,
            name: initial_name,
            pane: pane_id,
        });
        self.emit_session_event(session_id, || WireEventKind::PaneCreated {
            tab: Some(tab_id),
            pane: pane_id,
            floating: false,
            cwd: initial_cwd,
        });
        Ok(session_id)
    }

    /// The sessions as [`Self::restore_sessions`] opens them again. Hidden ones belong to whoever
    /// started them, and a popup is over with its program.
    fn sessions_to_save(&mut self, now: Instant) -> Vec<SavedSession> {
        if !self.restore_sessions {
            return Vec::new();
        }
        let open = self.sessions.values().filter(|s| !s.hidden);
        let open = open.map(Session::layout_to_save).collect();
        let mut kept = std::mem::take(&mut self.kept_panes);
        let sessions = kept.describe(open, |pane| self.pane_to_save(pane), now);
        self.kept_panes = kept;
        sessions
    }

    fn pane_to_save(&self, pane: PaneId) -> SavedPane {
        SavedPane {
            cwd: self.pane_cwd(pane),
            agent: self
                .panes
                .get(&pane)
                .and_then(|p| p.conversation.to_save(p.last_input.is_some()))
                .map(SavedAgent::from),
        }
    }

    fn on_shell_report(&mut self, report: Report) {
        let session = match &report {
            Report::Started { pane, .. } => pane
                .and_then(|pane| self.panes.get(&pane))
                .and_then(|p| self.sessions.get(&p.session_id)),
            Report::Ended { .. } => None,
        };
        if session.is_some_and(|s| s.hidden) {
            return;
        }
        let session = session.map(|s| s.name.clone());
        if let Report::Started {
            pane: Some(pane),
            id,
            text,
            ..
        } = &report
            && self.recorder.as_ref().is_some_and(|r| r.may_keep(text))
            && let Some(p) = self.panes.get_mut(pane)
        {
            if p.reported.len() == MAX_REPORTED {
                p.reported.pop_front();
            }
            p.reported.push_back((id.clone(), text.clone()));
        }
        if let Some(recorder) = &mut self.recorder {
            recorder.record(report, session);
        }
    }

    fn save_sessions(&mut self, now: Instant) {
        if self.session_store.as_ref().is_some_and(|s| s.is_due(now)) {
            self.save_sessions_now(now);
        }
    }

    fn save_sessions_now(&mut self, now: Instant) {
        let sessions = self.sessions_to_save(now);
        let shell = SavedShell {
            program: self.config_shell.clone(),
            integration: self.shell_integration,
        };
        if let Some(store) = &mut self.session_store {
            store.save(shell, sessions, now);
        }
    }

    /// The daemon is about to end.
    fn save_sessions_last(&mut self) {
        self.save_sessions_now(Instant::now());
        if let Some(store) = &mut self.session_store {
            store.finish();
        }
    }

    /// Open the sessions saved by the last daemon again (ADR-0036).
    fn restore_sessions(&mut self) {
        let Some(store) = &mut self.session_store else {
            return;
        };
        if !self.restore_sessions {
            store.forget();
            return;
        }
        let (shell, sessions) = store.load();
        if let Some(shell) = shell.filter(|_| !self.config_read) {
            self.config_shell = shell.program;
            self.shell_integration = shell.integration;
        }
        let mut resumed = HashSet::new();
        for mut saved in sessions {
            let name = saved.name.clone();
            // Two daemons can have had one of the same name: after an upgrade a window opens a
            // `main` of its own while the old daemon still has the user's.
            let taken = |name: &str| self.sessions.values().any(|s| s.name == name);
            if taken(&name) {
                let mut numbered = (2..).map(|n| format!("{name}-{n}"));
                saved.name = numbered.find(|name| !taken(name)).unwrap_or_default();
                log_line!(
                    "iskra-server: there were two sessions `{name}`; the older one is now `{}`",
                    saved.name
                );
            }
            if let Err(e) = self.restore_session(saved, &mut resumed) {
                log_line!("iskra-server: session `{name}` not restored: {e}");
            }
        }
    }

    fn restore_session(
        &mut self,
        saved: SavedSession,
        resumed: &mut HashSet<(String, String)>,
    ) -> io::Result<()> {
        validate_session_name(&saved.name).map_err(io::Error::other)?;
        if self.sessions.len() >= MAX_SESSIONS {
            return Err(io::Error::other(format!(
                "session limit ({MAX_SESSIONS}) reached"
            )));
        }
        let viewport = WireViewport::from(saved.viewport);
        let session_id = SessionId(self.next_session_id);
        self.next_session_id += 1;
        let mut tabs: Vec<Tab> = Vec::new();
        let mut active_tab_idx = 0;
        for (i, saved_tab) in saved.tabs.iter().enumerate() {
            let lowest = tabs.last().map_or(1, |t: &Tab| t.slot + 1);
            // Far below where adding to it overflows, whatever the file has.
            let slot = saved_tab.slot.min(u32::MAX as usize).max(lowest);
            if let Some(tab) =
                self.restore_tab(session_id, &saved.name, viewport, saved_tab, slot, resumed)
            {
                if i <= saved.active_tab {
                    active_tab_idx = tabs.len();
                }
                tabs.push(tab);
            }
        }
        if tabs.is_empty() {
            return Err(io::Error::other("none of its panes could be opened"));
        }
        self.next_attach_seq = self
            .next_attach_seq
            .max(saved.last_attached.saturating_add(1));
        self.sessions.insert(
            session_id,
            Session {
                id: session_id,
                name: saved.name,
                cwd: sanitize_session_cwd(saved.cwd).unwrap_or_default(),
                tabs,
                active_tab_idx,
                floating: None,
                viewport,
                window_focused: true,
                size_pinned: saved.size_pinned,
                hidden: false,
                last_attached: saved.last_attached,
                theme_override: None,
            },
        );
        Ok(())
    }

    /// The conversation to resume in one pane; `resumed` holds the agent and id of those that other
    /// panes got already.
    fn agent_to_resume(
        &self,
        saved: &SavedAgent,
        resumed: &mut HashSet<(String, String)>,
    ) -> Option<WireAgentSession> {
        let session = saved
            .session()
            .inspect_err(|e| log_line!("iskra-server: a conversation is not resumed: {e}"))
            .ok()?;
        resumed
            .insert((session.app.clone(), session.id.clone()))
            .then_some(session)
    }

    /// A tab with a shell in each of its panes, or `None` when none could be started.
    fn restore_tab(
        &mut self,
        session_id: SessionId,
        session_name: &str,
        viewport: WireViewport,
        saved: &SavedTab,
        slot: usize,
        resumed: &mut HashSet<(String, String)>,
    ) -> Option<Tab> {
        let tab_id = TabId(self.next_tab_id);
        self.next_tab_id += 1;
        // Where each pane goes, numbered in the order they are opened in.
        let mut count = 0;
        let numbered = saved.layout.build(&mut |_| {
            count += 1;
            Some(PaneId(count - 1))
        })?;
        let bounds = viewport.bounds();
        let mut areas: HashMap<PaneId, PxRect> =
            numbered.compute_rects(bounds).into_iter().collect();
        if saved.zoomed {
            areas.insert(PaneId(saved.active_pane as u64), bounds);
        }
        let (cell_width_px, cell_height_px) = viewport.cell_px();

        let mut opened: Vec<Option<PaneId>> = Vec::new();
        let tree = saved.layout.build(&mut |saved_pane| {
            let area = areas.get(&PaneId(opened.len() as u64)).copied();
            let (cols, rows) = viewport.grid(area.unwrap_or(bounds));
            let pane = self
                .spawn_pane(
                    session_id,
                    session_name,
                    Some(tab_id),
                    cols,
                    rows,
                    cell_width_px,
                    cell_height_px,
                    PaneSpawn {
                        cwd: saved_pane.cwd.as_deref(),
                        resume: saved_pane
                            .agent
                            .as_ref()
                            .and_then(|agent| self.agent_to_resume(agent, resumed)),
                        ..PaneSpawn::default()
                    },
                )
                .inspect_err(|e| log_line!("iskra-server: a pane was not restored: {e}"))
                .ok();
            opened.push(pane);
            pane
        })?;
        let active_pane = opened
            .get(saved.active_pane)
            .copied()
            .flatten()
            .unwrap_or_else(|| tree.first_pane());
        let custom_name = saved.name.clone().filter(|n| is_valid_name(n));
        Some(Tab {
            id: tab_id,
            slot,
            custom_name: custom_name.is_some(),
            name: custom_name
                .or_else(|| tab_name_from_cwd(&self.pane_cwd(active_pane)?))
                .unwrap_or_else(|| slot.to_string()),
            zoomed: saved.zoomed && tree.pane_count() > 1,
            tree,
            active_pane,
        })
    }

    fn add_tab(
        &mut self,
        session_id: SessionId,
        slot: Option<usize>,
        name: Option<String>,
        spawn: PaneSpawn<'_>,
        focus: bool,
    ) -> io::Result<(TabId, PaneId)> {
        let cwd = spawn.cwd;
        let (sname, session_cwd, cols, rows, cw, ch, target_slot, prev_focused) = {
            let s = &self.sessions[&session_id];
            let target_slot = slot.unwrap_or_else(|| s.lowest_free_slot()).max(1);
            let (cols, rows) = s.full_grid();
            let (cw, ch) = s.viewport.cell_px();
            (
                s.name.clone(),
                s.cwd.clone(),
                cols,
                rows,
                cw,
                ch,
                target_slot,
                s.focused_pane(),
            )
        };
        let inherited_cwd = if cwd.is_none() {
            match self.new_tab_cwd {
                NewTabCwd::Session => {
                    session_cwd.or_else(|| self.pane_cwd(prev_focused).map(main_checkout_or))
                }
                NewTabCwd::Pane => self.pane_cwd(prev_focused).or(session_cwd),
                NewTabCwd::Home => self
                    .home
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned())
                    .or_else(|| std::env::var("HOME").ok().filter(|h| !h.is_empty())),
            }
        } else {
            None
        };
        let effective_cwd = cwd.or(inherited_cwd.as_deref());

        let or_cwd = self.pane_cwd(prev_focused);
        let tab_id = TabId(self.next_tab_id);
        self.next_tab_id += 1;
        let pane_id = self.spawn_pane(
            session_id,
            &sname,
            Some(tab_id),
            cols,
            rows,
            cw,
            ch,
            PaneSpawn {
                cwd: effective_cwd,
                or_cwd,
                ..spawn
            },
        )?;
        let explicit_name = name.filter(|n| !n.trim().is_empty());
        let (tab_name, custom_name) = match explicit_name {
            Some(n) => (n, true),
            None => {
                let auto = effective_cwd
                    .and_then(tab_name_from_cwd)
                    .or_else(|| {
                        self.pane_cwd(pane_id)
                            .as_deref()
                            .and_then(tab_name_from_cwd)
                    })
                    .or_else(|| {
                        std::env::current_dir()
                            .ok()
                            .and_then(|p| tab_name_from_cwd(&p.to_string_lossy()))
                    })
                    .unwrap_or_else(|| target_slot.to_string());
                (auto, false)
            }
        };
        let pane_cwd_owned = effective_cwd
            .map(str::to_string)
            .or_else(|| self.pane_cwd(pane_id));
        let tab = Tab {
            id: tab_id,
            slot: target_slot,
            name: tab_name.clone(),
            custom_name,
            tree: SplitNode::leaf(pane_id),
            active_pane: pane_id,
            zoomed: false,
        };
        let s = self.session_mut(session_id)?;
        let insert_pos = s.tabs.partition_point(|t| t.slot < target_slot);
        s.tabs.insert(insert_pos, tab);
        if focus {
            s.active_tab_idx = insert_pos;
        } else if insert_pos <= s.active_tab_idx {
            s.active_tab_idx += 1;
        }
        self.emit_session_event(session_id, || WireEventKind::TabCreated {
            tab: tab_id,
            slot: target_slot,
            name: tab_name.clone(),
            pane: pane_id,
        });
        self.emit_session_event(session_id, || WireEventKind::PaneCreated {
            tab: Some(tab_id),
            pane: pane_id,
            floating: false,
            cwd: pane_cwd_owned,
        });
        if focus {
            self.emit_session_event(session_id, || WireEventKind::TabSelected {
                tab: tab_id,
                slot: target_slot,
                name: tab_name,
            });
            let next_focused = self.sessions[&session_id].focused_pane();
            self.transition_focus(session_id, Some(prev_focused), next_focused);
        }
        Ok((tab_id, pane_id))
    }

    fn split_pane(
        &mut self,
        session_id: SessionId,
        target_pane: PaneId,
        axis: SplitAxis,
        ratio: f32,
        spawn: PaneSpawn<'_>,
        focus: bool,
    ) -> io::Result<(TabId, PaneId)> {
        let cwd = spawn.cwd;
        let (
            sname,
            session_cwd,
            tab_idx,
            tab_id,
            cols,
            rows,
            cw,
            ch,
            prev_focused,
            prev_active_tab_id,
        ) = {
            let s = &self.sessions[&session_id];
            let (idx, tab) = s
                .tabs
                .iter()
                .enumerate()
                .find(|(_, t)| t.tree.contains(target_pane))
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "target pane not in tab"))?;
            // Predict the new pane's split area so it spawns at its real PTY size immediately.
            let mut preview_tree = tab.tree.clone();
            let sentinel = PaneId(u64::MAX);
            preview_tree.split(target_pane, sentinel, axis, ratio);
            let split_area = preview_tree
                .compute_rects(s.viewport_bounds())
                .into_iter()
                .find_map(|(id, area)| (id == sentinel).then_some(area))
                .unwrap_or_else(|| s.viewport_bounds());
            let (cols, rows) = s.grid_in(split_area);
            let (cw, ch) = s.viewport.cell_px();
            (
                s.name.clone(),
                s.cwd.clone(),
                idx,
                tab.id,
                cols,
                rows,
                cw,
                ch,
                s.focused_pane(),
                s.active_tab().id,
            )
        };

        let inherited_cwd = if cwd.is_none() {
            self.pane_cwd(target_pane).or(session_cwd)
        } else {
            None
        };
        let effective_cwd = cwd.or(inherited_cwd.as_deref());

        let new_pane = self.spawn_pane(
            session_id,
            &sname,
            Some(tab_id),
            cols,
            rows,
            cw,
            ch,
            PaneSpawn {
                cwd: effective_cwd,
                ..spawn
            },
        )?;

        let tab_switched = {
            let s = self.session_mut(session_id)?;
            let tab = &mut s.tabs[tab_idx];
            tab.zoomed = false;
            tab.tree.split(target_pane, new_pane, axis, ratio);
            if focus {
                tab.active_pane = new_pane;
                s.active_tab_idx = tab_idx;
            }
            focus && tab.id != prev_active_tab_id
        };
        if focus {
            self.sync_tab_name_for_pane(new_pane);
        }
        self.apply_tab_layout_sizes(session_id, tab_idx);
        let pane_cwd_owned = effective_cwd
            .map(str::to_string)
            .or_else(|| self.pane_cwd(new_pane));
        self.emit_session_event(session_id, || WireEventKind::PaneCreated {
            tab: Some(tab_id),
            pane: new_pane,
            floating: false,
            cwd: pane_cwd_owned,
        });
        if tab_switched {
            let (slot, name) = {
                let t = &self.sessions[&session_id].tabs[tab_idx];
                (t.slot, t.name.clone())
            };
            self.emit_session_event(session_id, || WireEventKind::TabSelected {
                tab: tab_id,
                slot,
                name,
            });
        }
        self.emit_layout_changed(session_id, tab_id);
        let next_focused = self.sessions[&session_id].focused_pane();
        self.transition_focus(session_id, Some(prev_focused), next_focused);
        Ok((tab_id, new_pane))
    }

    fn open_popup(
        &mut self,
        session_id: SessionId,
        width_pct: u8,
        height_pct: u8,
        spawn: PaneSpawn<'_>,
    ) -> io::Result<PaneId> {
        let cwd = spawn.cwd;
        // Close any existing floating popup first.
        let replaced_popup = self.sessions[&session_id]
            .floating
            .as_ref()
            .map(|f| f.pane_id);
        if let Some(old_popup) = replaced_popup {
            self.handle_pane_exited(old_popup);
        }

        let (sname, session_cwd, popup_grid, cw, ch, prev_focused) = {
            let s = &self.sessions[&session_id];
            let (cols, rows) = s.grid_in(centered_popup_rect(
                s.viewport_bounds(),
                width_pct,
                height_pct,
            ));
            let (cw, ch) = s.viewport.cell_px();
            (
                s.name.clone(),
                s.cwd.clone(),
                (cols, rows),
                cw,
                ch,
                s.focused_pane(),
            )
        };

        let inherited_cwd = if cwd.is_none() {
            self.pane_cwd(prev_focused).or(session_cwd)
        } else {
            None
        };
        let effective_cwd = cwd.or(inherited_cwd.as_deref());
        // When replacing a popup, remap an `ISKRA_SOURCE_PANE` that still named the now-closed
        // popup to the underlying focused pane (matching `inherited_cwd`).
        let remapped_env: Option<Vec<(String, String)>> = replaced_popup.and_then(|old| {
            let old_str = old.0.to_string();
            spawn
                .env
                .iter()
                .any(|(k, v)| k == "ISKRA_SOURCE_PANE" && v == &old_str)
                .then(|| {
                    spawn
                        .env
                        .iter()
                        .map(|(k, v)| {
                            if k == "ISKRA_SOURCE_PANE" && v == &old_str {
                                (k.clone(), prev_focused.0.to_string())
                            } else {
                                (k.clone(), v.clone())
                            }
                        })
                        .collect()
                })
        });
        let spawn_env = remapped_env.as_deref().unwrap_or(spawn.env);

        let pane_id = self.spawn_pane(
            session_id,
            &sname,
            None,
            popup_grid.0,
            popup_grid.1,
            cw,
            ch,
            PaneSpawn {
                cwd: effective_cwd,
                env: spawn_env,
                ..spawn
            },
        )?;

        let popup_cwd_owned = effective_cwd
            .map(str::to_string)
            .or_else(|| self.pane_cwd(pane_id));
        self.session_mut(session_id)?.floating = Some(FloatingPane {
            pane_id,
            width_pct,
            height_pct,
        });
        self.emit_session_event(session_id, || WireEventKind::PaneCreated {
            tab: None,
            pane: pane_id,
            floating: true,
            cwd: popup_cwd_owned,
        });
        self.transition_focus(session_id, Some(prev_focused), pane_id);
        Ok(pane_id)
    }

    fn resize_session_viewport(&mut self, session_id: SessionId, viewport: WireViewport) {
        if self
            .sessions
            .get(&session_id)
            .is_some_and(|s| s.size_pinned)
        {
            return;
        }
        self.set_session_viewport(session_id, viewport);
    }

    /// Give a session's layout a new viewport and resize its visible panes to fit, pinned or not.
    fn set_session_viewport(&mut self, session_id: SessionId, viewport: WireViewport) {
        if let Some(s) = self.sessions.get_mut(&session_id) {
            s.viewport = viewport;
        }
        self.apply_session_layout_sizes(session_id);
    }

    fn apply_session_layout_sizes(&mut self, session_id: SessionId) {
        let Some(sizes) = self.sessions.get(&session_id).map(|s| {
            let (cw, ch) = s.viewport.cell_px();
            s.visible_pane_rects()
                .into_iter()
                .map(|(pid, area, _)| (pid, s.grid_in(area), cw, ch))
                .collect::<Vec<_>>()
        }) else {
            return;
        };
        for (pid, (cols, rows), cw, ch) in sizes {
            self.resize_pane(pid, cols, rows, cw, ch);
        }
    }

    fn apply_tab_layout_sizes(&mut self, session_id: SessionId, tab_idx: usize) {
        let Some(sizes) = self.sessions.get(&session_id).and_then(|s| {
            let tab = s.tabs.get(tab_idx)?;
            let bounds = s.viewport_bounds();
            let (cw, ch) = s.viewport.cell_px();
            let rects: Vec<(PaneId, PxRect)> = if tab.zoomed && tab.tree.pane_count() > 1 {
                vec![(tab.active_pane, bounds)]
            } else {
                tab.tree.compute_rects(bounds)
            };
            Some(
                rects
                    .into_iter()
                    .map(|(pid, area)| (pid, s.grid_in(area), cw, ch))
                    .collect::<Vec<_>>(),
            )
        }) else {
            return;
        };
        let is_active_tab = self
            .sessions
            .get(&session_id)
            .is_some_and(|s| s.active_tab_idx == tab_idx);
        for (pid, (cols, rows), cw, ch) in sizes {
            if self.resize_pane(pid, cols, rows, cw, ch)
                && !is_active_tab
                && self.clients.values().any(|c| c.watched.contains(&pid))
            {
                self.send_full_frame_to_viewers(pid);
            }
        }
    }

    fn resize_pane(
        &mut self,
        pane_id: PaneId,
        cols: u16,
        rows: u16,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> bool {
        if let Some(pane) = self.panes.get_mut(&pane_id) {
            let cols = cols.max(1);
            let rows = rows.max(1);
            if pane.cols == cols
                && pane.rows == rows
                && pane.cell_width_px == cell_width_px
                && pane.cell_height_px == cell_height_px
            {
                return false;
            }
            pane.cols = cols;
            pane.rows = rows;
            pane.cell_width_px = cell_width_px;
            pane.cell_height_px = cell_height_px;
            let pw = (cols as u32 * cell_width_px).min(u16::MAX as u32) as u16;
            let ph = (rows as u32 * cell_height_px).min(u16::MAX as u32) as u16;
            pane.pty.resize(cols, rows, pw, ph);
            pane.commands.check_prompt(&mut pane.terminal);
            pane.terminal
                .resize(cols, rows, cell_width_px, cell_height_px);
            pane.commands.resized(&mut pane.terminal);
            // An app in mode 2048 (Neovim) takes its size from the in-band report the resize
            // just produced and ignores SIGWINCH. It may never write again until it has the
            // report, so the report cannot wait for the next read of the PTY.
            for report in pane.terminal.take_pty_writes() {
                pane.pty.queue_write(&report);
            }
            return true;
        }
        false
    }

    fn handle_pty_readable(&mut self, pane_id: PaneId) -> bool {
        // Read and parse chunk by chunk (as foot does) so each chunk is parsed while still hot in
        // cache, instead of gathering up to 256 KiB first and then parsing it.
        let debug_render = self.debug_render;
        let read_res = {
            let Some(pane) = self.panes.get_mut(&pane_id) else {
                return false;
            };
            let mut total = 0usize;
            let mut res = Ok(Some(0));
            let mut saw_sync_on = pane.terminal.sync_output_enabled();
            let mut saw_sync_end = false;
            while total < PTY_READ_BUDGET {
                match pane.pty.read_chunk(&mut self.read_buf, PTY_READ_CHUNK) {
                    Ok(Some(n)) if n > 0 => {
                        total += n;
                        let vt_t0 = debug_render.then(Instant::now);
                        pane.terminal.vt_write(&self.read_buf);
                        if let Some(t0) = vt_t0 {
                            pane.perf.pty_bytes += n;
                            pane.perf.pty_reads += 1;
                            pane.perf.vt_ms += t0.elapsed().as_secs_f64() * 1000.0;
                        }
                        let sync_now = pane.terminal.sync_output_enabled();
                        if saw_sync_on && !sync_now {
                            saw_sync_end = true;
                        }
                        saw_sync_on = sync_now;
                    }
                    Ok(Some(_)) => break,
                    other => {
                        res = other;
                        break;
                    }
                }
            }
            if pane.terminal.take_saw_dec2026_end() {
                saw_sync_end = true;
            }
            match res {
                // Bytes already parsed take precedence; EOF/EIO is seen again on the next wakeup.
                _ if total > 0 => Ok(Some((total, saw_sync_end, saw_sync_on))),
                Ok(Some(_)) => Ok(Some((0, false, false))),
                Ok(None) => Ok(None),
                Err(e) => Err(e),
            }
        };

        match read_res {
            Ok(Some((n, saw_sync_end, sync_now))) if n > 0 => {
                let (session_id, tab_id, title_changed, events, defer_sync) = if let Some(pane) =
                    self.panes.get_mut(&pane_id)
                {
                    for resp in pane.terminal.take_pty_writes() {
                        pane.pty.queue_write(&resp);
                    }
                    let title_changed = if let Some(title) = pane.terminal.take_title_if_changed() {
                        if pane.title != title {
                            pane.title = title.clone();
                            Some(title)
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    pane.cwd_dirty = true;
                    let events = pane.terminal.take_events();
                    let defer = if sync_now {
                        pane.sync_deferred_since.get_or_insert_with(Instant::now);
                        if debug_render {
                            pane.perf.sync_defers += 1;
                        }
                        true
                    } else {
                        // An update the app bracketed with DEC 2026 is complete by definition
                        // (whether split across reads or self-contained within one read).
                        let sync_ended = pane.sync_deferred_since.take().is_some() || saw_sync_end;
                        let now = Instant::now();
                        pane.output_pending_since.get_or_insert(now);
                        pane.output_settle_at = (!sync_ended).then(|| now + OUTPUT_SETTLE);
                        false
                    };
                    (
                        Some(pane.session_id),
                        pane.tab_id,
                        title_changed,
                        events,
                        defer,
                    )
                } else {
                    (None, None, None, Vec::new(), false)
                };
                if let Some(sid) = session_id {
                    if let Some(title) = title_changed {
                        self.emit_session_event(sid, || WireEventKind::PaneTitleChanged {
                            tab: tab_id,
                            pane: pane_id,
                            title,
                        });
                    }
                    if !events.is_empty() {
                        self.dispatch_terminal_events(pane_id, sid, events);
                    }
                }
                if !defer_sync {
                    if debug_render && let Some(pane) = self.panes.get_mut(&pane_id) {
                        pane.perf.dirty_since.get_or_insert_with(Instant::now);
                    }
                    self.dirty_panes.insert(pane_id);
                }
                true
            }
            Ok(Some(_)) => true,
            Ok(None) | Err(_) => false,
        }
    }

    /// Send something `pane_id` raised (bell, progress) to the clients attached to
    /// its session, whatever tab they show, and to the clients watching the pane.
    fn broadcast_pane_notice(&mut self, session_id: SessionId, pane_id: PaneId, msg: &ServerMsg) {
        let targets: Vec<ClientId> = self
            .clients
            .iter()
            .filter_map(|(&cid, c)| c.views(pane_id, session_id, true).then_some(cid))
            .collect();
        for cid in targets {
            self.send_to_client(cid, msg);
        }
    }

    /// The programs running in `panes`, one name per pane that is not an idle shell.
    fn running_programs(&self, panes: &[PaneId]) -> Vec<String> {
        panes
            .iter()
            .filter_map(|pid| self.panes.get(pid)?.running_program())
            .collect()
    }

    /// Send a desktop notification `pane_id` raised to the most recently used window attached to
    /// its session, so two windows don't both show it, and to the clients watching the pane.
    fn send_pane_notification(&mut self, session_id: SessionId, pane_id: PaneId, msg: &ServerMsg) {
        let recent = self.most_recent_client(Some(session_id));
        let targets: Vec<ClientId> = self
            .clients
            .iter()
            .filter_map(|(&cid, c)| {
                (recent == Some(cid) || c.watched.contains(&pane_id)).then_some(cid)
            })
            .collect();
        for cid in targets {
            self.send_to_client(cid, msg);
        }
    }

    fn dispatch_terminal_events(
        &mut self,
        pane_id: PaneId,
        session_id: SessionId,
        events: Vec<TerminalEvent>,
    ) {
        // One read can hold thousands of reports, and a layout is far larger than a report.
        self.deferred_layouts = Some(Vec::new());
        self.handle_terminal_events(pane_id, session_id, events);
        for sid in self.deferred_layouts.take().unwrap_or_default() {
            self.broadcast_layout_and_frames(sid, false);
        }
    }

    fn handle_terminal_events(
        &mut self,
        pane_id: PaneId,
        session_id: SessionId,
        events: Vec<TerminalEvent>,
    ) {
        let tab_id = self.panes.get(&pane_id).and_then(|p| p.tab_id);
        for ev in events {
            match ev {
                TerminalEvent::PwdChanged(pwd) => {
                    if self.debug_osc {
                        log_line!("[iskra:osc] pane={} osc7 pwd={pwd:?}", pane_id.0);
                    }
                    let changed = if let Some(pane) = self.panes.get_mut(&pane_id) {
                        let diff = pane.pwd != pwd;
                        pane.pwd = pwd.clone();
                        pane.cwd_dirty = false;
                        diff
                    } else {
                        false
                    };
                    if changed {
                        self.emit_session_event(session_id, || WireEventKind::PanePwdChanged {
                            tab: tab_id,
                            pane: pane_id,
                            cwd: pwd,
                        });
                    }
                    if let Some(sid) = self.sync_tab_name_for_pane(pane_id) {
                        self.broadcast_layout_and_frames(sid, false);
                    }
                }
                TerminalEvent::ClipboardWrite { location, text } => {
                    if self.debug_osc {
                        log_line!(
                            "[iskra:osc] pane={} osc52 clipboard location={location:?} bytes={}",
                            pane_id.0,
                            text.len()
                        );
                    }
                    if !text.is_empty() {
                        // One window only, and never a passive watcher: several would fight
                        // over the clipboard.
                        if let Some(cid) = self.most_recent_client(Some(session_id)) {
                            self.send_to_client(
                                cid,
                                &ServerMsg::ClipboardSet {
                                    pane: pane_id,
                                    text,
                                },
                            );
                        }
                    }
                }
                TerminalEvent::DesktopNotification { title, body } => {
                    if self.debug_osc {
                        log_line!(
                            "[iskra:osc] pane={} notification title={title:?} body={body:?}",
                            pane_id.0
                        );
                    }
                    self.emit_session_event(session_id, || WireEventKind::PaneNotification {
                        tab: tab_id,
                        pane: pane_id,
                        title: title.clone(),
                        body: body.clone(),
                    });
                    self.send_pane_notification(
                        session_id,
                        pane_id,
                        &ServerMsg::DesktopNotification {
                            pane: pane_id,
                            tab: tab_id,
                            title,
                            body,
                        },
                    );
                }
                TerminalEvent::ProgressReport(report) => {
                    if self.debug_osc {
                        log_line!(
                            "[iskra:osc] pane={} osc9;4 progress state={:?} pct={:?}",
                            pane_id.0,
                            report.state,
                            report.progress
                        );
                    }
                    let wire_state = progress_state_to_wire(report.state);
                    self.emit_session_event(session_id, || WireEventKind::PaneProgress {
                        tab: tab_id,
                        pane: pane_id,
                        state: wire_state,
                        progress: report.progress,
                    });
                    self.broadcast_pane_notice(
                        session_id,
                        pane_id,
                        &ServerMsg::ProgressReport {
                            pane: pane_id,
                            state: wire_state,
                            progress: report.progress,
                        },
                    );
                }
                TerminalEvent::Bell => {
                    if self.debug_osc {
                        log_line!("[iskra:osc] pane={} bell", pane_id.0);
                    }
                    self.emit_session_event(session_id, || WireEventKind::PaneBell {
                        tab: tab_id,
                        pane: pane_id,
                    });
                    self.broadcast_pane_notice(
                        session_id,
                        pane_id,
                        &ServerMsg::Bell {
                            pane: pane_id,
                            tab: tab_id,
                        },
                    );
                }
                TerminalEvent::PromptStarted { mark } => {
                    if let Some(p) = self.panes.get_mut(&pane_id) {
                        if p.typed_line == TypedLine::Typed {
                            p.typed_line = TypedLine::BeforePrompt;
                        }
                        // Another shell took over (`exec bash`, `ssh`): the end it marks next is
                        // not that of the command which started it. Not a program on the
                        // alternate screen, which gets no mark.
                        if mark.is_some() {
                            p.command_started = None;
                        }
                        p.commands.prompt_started(&mut p.terminal, mark);
                    }
                }
                TerminalEvent::CommandStarted { mark, run } => {
                    if let Some(p) = self.panes.get_mut(&pane_id) {
                        p.command_started = Some((Instant::now(), run.clone()));
                        p.commands
                            .started(&mut p.terminal, mark, run, Self::unix_now_ms());
                    }
                }
                TerminalEvent::CommandFinished { exit_code } => {
                    // The shell is back: the program that reported itself busy or asking is not.
                    self.drop_statuses(pane_id, ProgramStatusStore::command_ended);
                    // A shell marks the end of a command it never marked the start of (an
                    // empty line, a shell without `OSC 133;C`): that one has no duration.
                    let (started, run) = self
                        .panes
                        .get_mut(&pane_id)
                        .and_then(|p| p.command_started.take())
                        .unzip();
                    let duration_ms = started
                        .map(|at| u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX));
                    if self.debug_osc {
                        log_line!(
                            "[iskra:osc] pane={} osc133 command_finished exit_code={exit_code:?} duration_ms={duration_ms:?}",
                            pane_id.0
                        );
                    }
                    self.emit_session_event(session_id, || WireEventKind::PaneCommandFinished {
                        tab: tab_id,
                        pane: pane_id,
                        exit_code,
                        duration_ms,
                    });
                    if let Some(duration_ms) = duration_ms {
                        let mut command = None;
                        if let Some(p) = self.panes.get_mut(&pane_id) {
                            p.commands.finished(exit_code, duration_ms);
                            let run = run.flatten();
                            let at = p
                                .reported
                                .iter()
                                .position(|(id, _)| Some(id) == run.as_ref());
                            command = at
                                .and_then(|at| p.reported.remove(at))
                                .map(|(_, text)| text)
                                .filter(|text| {
                                    self.recorder.as_ref().is_some_and(|r| r.keeps(text))
                                });
                        }
                        let mut finished = |notify: bool| ServerMsg::CommandFinished {
                            pane: pane_id,
                            tab: tab_id,
                            exit_code,
                            duration_ms,
                            command: command.take_if(|_| notify),
                            notify,
                        };
                        let attached: Vec<ClientId> = self
                            .clients
                            .iter()
                            .filter_map(|(&cid, c)| {
                                (c.attached_session == Some(session_id)).then_some(cid)
                            })
                            .collect();
                        if !attached.is_empty() {
                            let tells = self.most_recent_client(Some(session_id));
                            for cid in attached {
                                self.send_to_client(cid, &finished(tells == Some(cid)));
                            }
                        } else if !self.sessions.get(&session_id).is_some_and(|s| s.hidden)
                            && let Some(cid) = self.most_recent_client(None)
                        {
                            self.send_to_client(cid, &finished(true));
                        }
                    }
                }
                TerminalEvent::AgentTurn(msg) => self.on_agent_turn(pane_id, msg),
                TerminalEvent::TerminalReset => {
                    self.drop_statuses(pane_id, ProgramStatusStore::clear);
                    if let Some(p) = self.panes.get_mut(&pane_id) {
                        p.commands.clear(&mut p.terminal);
                    }
                    let mut released = Vec::new();
                    if let Some(p) = self.panes.get_mut(&pane_id)
                        && let Some(turns) = p.turns.as_mut()
                    {
                        turns.abort_open(&mut released);
                    }
                    if !released.is_empty() {
                        self.after_turn_change(pane_id, released, None);
                    }
                }
                TerminalEvent::ProgramStatus(rep) => {
                    let wire_state = program_status_state_to_wire(rep.state);
                    let wire_kind = rep.kind.map(blocked_kind_to_wire);
                    let message = rep.message.unwrap_or_default();
                    if self.debug_osc {
                        log_line!(
                            "[iskra:osc] pane={} osc7501 id={:?} state={:?} kind={:?} progress={:?} app={:?} title={:?} msg={message:?}",
                            pane_id.0,
                            rep.id,
                            rep.state,
                            wire_kind,
                            rep.progress,
                            rep.app,
                            rep.title
                        );
                    }
                    self.set_pane_agent_status(
                        pane_id,
                        rep.id,
                        wire_state,
                        wire_kind,
                        rep.progress,
                        rep.app,
                        rep.title,
                        message,
                    );
                }
            }
        }
    }

    fn unix_now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    /// Forget status records of `pane_id` that no program took back itself. `forget` says whether
    /// it changed anything.
    fn drop_statuses(&mut self, pane_id: PaneId, forget: fn(&mut ProgramStatusStore) -> bool) {
        let Some((sid, tab_id, effective)) = self.panes.get_mut(&pane_id).and_then(|p| {
            forget(&mut p.status_store)
                .then(|| (p.session_id, p.tab_id, p.status_store.effective_status()))
        }) else {
            return;
        };
        self.emit_session_event(sid, || WireEventKind::ProgramStatusChanged {
            tab: tab_id,
            pane: pane_id,
            record_id: None,
            cleared: true,
            status: None,
            effective: effective.map(Box::new),
        });
        self.broadcast_layout_and_frames(sid, false);
        self.resolve_waiters();
        self.flush_pending_mail_for_pane(pane_id);
    }

    #[allow(clippy::too_many_arguments)]
    fn set_pane_agent_status(
        &mut self,
        pane_id: PaneId,
        id: Option<String>,
        state: Option<WireAgentState>,
        kind: Option<WireBlockedKind>,
        progress: Option<u8>,
        app: Option<String>,
        title: Option<String>,
        message: String,
    ) {
        let now = Self::unix_now_ms();
        let cleared = state.is_none();
        let record_id_for_event = if self.event_subscriber_count > 0 {
            id.clone()
        } else {
            None
        };
        let Some((sid, tab_id, status_snapshot, effective_snapshot)) =
            self.panes.get_mut(&pane_id).map(|p| {
                p.status_store
                    .apply(id, state, kind, progress, app, title, message, now);
                p.last_status_report = Some(Instant::now());
                let (st, eff) = if self.event_subscriber_count > 0 {
                    (
                        p.status_store.status_for(record_id_for_event.as_deref()),
                        p.status_store.effective_status(),
                    )
                } else {
                    (None, None)
                };
                (p.session_id, p.tab_id, st, eff)
            })
        else {
            return;
        };
        self.emit_session_event(sid, || WireEventKind::ProgramStatusChanged {
            tab: tab_id,
            pane: pane_id,
            record_id: record_id_for_event,
            cleared,
            status: status_snapshot.map(Box::new),
            effective: effective_snapshot.map(Box::new),
        });
        self.arm_stall_timer(pane_id);
        self.broadcast_layout_and_frames(sid, false);
        self.resolve_waiters();
        self.flush_pending_mail_for_pane(pane_id);
    }

    /// Arm the pane's one-shot stall timer if it is `working`, not stalled, and none is armed.
    /// It fires at the stall deadline (`last_status_report + stall_after`, at once if that has
    /// passed). Re-reports while armed only move `last_status_report`; the timer re-arms itself to
    /// the new deadline (7D.1).
    fn arm_stall_timer(&mut self, pane_id: PaneId) {
        let Some(after) = self.stall_after else {
            return;
        };
        let Some(p) = self.panes.get_mut(&pane_id) else {
            return;
        };
        let Some(last) = p.last_status_report else {
            return;
        };
        if p.stall_timer.is_some()
            || p.status_store.is_stalled()
            || p.status_store.effective_state() != Some(WireAgentState::Working)
        {
            return;
        }
        let timer = Timer::from_duration(after.saturating_sub(last.elapsed()));
        p.stall_timer = self
            .loop_handle
            .insert_source(timer, move |_, _, state: &mut ServerState| {
                state.on_stall_timer(pane_id)
            })
            .ok();
    }

    fn on_stall_timer(&mut self, pane_id: PaneId) -> TimeoutAction {
        let after = self.stall_after;
        let want_event = self.event_subscriber_count > 0;
        let Some(p) = self.panes.get_mut(&pane_id) else {
            return TimeoutAction::Drop;
        };
        let (Some(after), Some(last), Some(WireAgentState::Working), false) = (
            after,
            p.last_status_report,
            p.status_store.effective_state(),
            p.status_store.is_stalled(),
        ) else {
            p.stall_timer = None;
            return TimeoutAction::Drop;
        };
        let quiet = last.elapsed();
        if quiet < after {
            return TimeoutAction::ToDuration(after - quiet);
        }
        p.stall_timer = None;
        p.status_store.mark_stalled();
        let (sid, tab) = (p.session_id, p.tab_id);
        let status = if want_event {
            p.status_store.effective_status()
        } else {
            None
        };
        if let Some(status) = status {
            self.emit_session_event(sid, || WireEventKind::ProgramStatusStalled {
                tab,
                pane: pane_id,
                status: Box::new(status),
            });
        }
        self.broadcast_layout_and_frames(sid, false);
        self.resolve_waiters();
        TimeoutAction::Drop
    }

    /// Apply a new `[agents] stall_after` to every pane: re-arm the timers to the new deadline,
    /// and clear stalls the new value no longer supports (off, or a longer threshold).
    fn set_stall_after(&mut self, after: Option<Duration>) {
        if after == self.stall_after {
            return;
        }
        self.stall_after = after;
        let want_event = self.event_subscriber_count > 0;
        let pane_ids: Vec<PaneId> = self.panes.keys().copied().collect();
        let mut sessions: Vec<SessionId> = Vec::new();
        for pane_id in pane_ids {
            let Some(p) = self.panes.get_mut(&pane_id) else {
                continue;
            };
            if let Some(token) = p.stall_timer.take() {
                self.loop_handle.remove(token);
            }
            let still_stalled = matches!(
                (after, p.last_status_report),
                (Some(a), Some(last)) if last.elapsed() >= a
            );
            if p.status_store.is_stalled() && !still_stalled {
                p.status_store.clear_stall();
                let (sid, tab) = (p.session_id, p.tab_id);
                let effective = if want_event {
                    p.status_store.effective_status()
                } else {
                    None
                };
                self.emit_session_event(sid, || WireEventKind::ProgramStatusChanged {
                    tab,
                    pane: pane_id,
                    record_id: None,
                    cleared: false,
                    status: None,
                    effective: effective.map(Box::new),
                });
                if !sessions.contains(&sid) {
                    sessions.push(sid);
                }
            }
            self.arm_stall_timer(pane_id);
        }
        if after.is_none() && !self.waiters.is_empty() {
            let mut rejected = Vec::new();
            let mut kept = Vec::with_capacity(self.waiters.len());
            for w in self.waiters.drain(..) {
                if w.states.is_empty() && w.stalled {
                    if self.clients.contains_key(&w.client_id) {
                        rejected.push(w.client_id);
                    }
                } else {
                    kept.push(w);
                }
            }
            self.waiters = kept;
            for cid in rejected {
                self.send_to_client(
                    cid,
                    &ServerMsg::Error {
                        message: STALL_OFF_WAIT_ERROR.to_string(),
                    },
                );
            }
        }
        if !sessions.is_empty() {
            for sid in sessions {
                self.broadcast_session_layout_and_frames(sid, false);
            }
            self.broadcast_overview_if_needed();
        }
    }

    /// An in-band `OSC 7502` message (independent of `OSC 7501`).
    fn on_agent_turn(&mut self, pane_id: PaneId, msg: TurnMessage) {
        let want_meta = self.event_subscriber_count > 0;
        let debug = self.debug_osc;
        let Some(p) = self.panes.get_mut(&pane_id) else {
            return;
        };
        if debug && !matches!(msg, TurnMessage::Data { .. }) {
            log_line!("[iskra:osc] pane={} osc7502 {msg:?}", pane_id.0);
        }
        let mut released = Vec::new();
        let turns = p.turns.get_or_insert_with(Default::default);
        let finished = match msg {
            TurnMessage::Begin {
                id,
                app,
                prompt,
                mark,
                ..
            } => {
                turns.begin(id, app, prompt, mark, &mut released);
                None
            }
            TurnMessage::Data { id, seq, data } => {
                turns.data(&id, seq, &data);
                None
            }
            TurnMessage::End { id, n, mark } => {
                let end = mark.or_else(|| p.terminal.mark_cursor_row());
                let now = Self::unix_now_ms();
                turns
                    .end(&id, n, end, now, &mut released)
                    .map(|t| finished_info(t, want_meta))
            }
            TurnMessage::Abort { id } => {
                turns.abort(&id, &mut released);
                None
            }
        };
        self.after_turn_change(pane_id, released, finished);
    }

    /// A turn step reported over IPC (`iskra set-turn`), for agents that don't emit `OSC 7502`.
    fn set_turn_ipc(&mut self, pane_id: PaneId, op: WireTurnOp) {
        let want_meta = self.event_subscriber_count > 0;
        let Some(p) = self.panes.get_mut(&pane_id) else {
            return;
        };
        if self.debug_osc {
            log_line!(
                "[iskra:osc] pane={} set_turn {}",
                pane_id.0,
                match &op {
                    WireTurnOp::Begin { .. } => "begin".to_string(),
                    WireTurnOp::End { text, .. } => format!("end bytes={}", text.len()),
                    WireTurnOp::Abort => "abort".to_string(),
                }
            );
        }
        let mut released = Vec::new();
        let finished = match op {
            WireTurnOp::Begin { app, prompt } => {
                let mark = mark_turn_start(&mut p.terminal, prompt.as_deref());
                let prompt = prompt.as_deref().and_then(|t| {
                    iskra_vt::osc7502::sanitize_preview(
                        t,
                        iskra_vt::osc7502::MAX_PROMPT_DECODED_BYTES,
                    )
                });
                p.turns.get_or_insert_with(Default::default).begin_ipc(
                    app,
                    prompt,
                    mark,
                    &mut released,
                );
                None
            }
            WireTurnOp::End { app, text } => {
                let end = p.terminal.mark_cursor_row();
                let now = Self::unix_now_ms();
                let turn = p.turns.get_or_insert_with(Default::default).end_ipc(
                    app,
                    text,
                    end,
                    now,
                    &mut released,
                );
                turn.map(|t| finished_info(t, want_meta))
            }
            WireTurnOp::Abort => {
                if let Some(t) = p.turns.as_mut() {
                    t.abort_ipc(&mut released);
                }
                None
            }
        };
        self.after_turn_change(pane_id, released, finished);
    }

    fn after_turn_change(
        &mut self,
        pane_id: PaneId,
        released: Vec<MarkId>,
        finished: Option<(u64, Option<WireTurnMeta>)>,
    ) {
        let Some(p) = self.panes.get_mut(&pane_id) else {
            return;
        };
        for m in released {
            p.terminal.release_mark(m);
        }
        let Some((bytes, meta)) = finished else {
            return;
        };
        let (sid, tab) = (p.session_id, p.tab_id);
        if self.debug_osc {
            log_line!("[iskra:osc] pane={} turn finished bytes={bytes}", pane_id.0);
        }
        if let Some(meta) = meta {
            self.emit_session_event(sid, || WireEventKind::AgentTurnFinished {
                tab,
                pane: pane_id,
                turn: Box::new(meta),
            });
        }
    }

    fn report_agent_session(
        &mut self,
        pane_id: PaneId,
        report: WireAgentReport,
        owner: Option<u32>,
    ) -> Result<(), String> {
        if let WireAgentReport::Started(session) = &report {
            session.validate()?;
        }
        let ended = matches!(report, WireAgentReport::Ended { .. });
        let p = self
            .panes
            .get_mut(&pane_id)
            .ok_or_else(|| format!("pane {} not found", pane_id.0))?;
        let owner = owner
            .map(|pid| Owner::in_pane(pid, p.pty.child_pid().unsigned_abs()))
            .transpose()?
            .flatten();
        if p.conversation.report(report, owner)? {
            // One the user ended must not come back, however soon the daemon stops.
            if ended && let Some(store) = &mut self.session_store {
                store.save_soon();
            }
            self.agent_session_changed(pane_id);
        }
        Ok(())
    }

    /// Forget the conversations of agents that ended without saying so.
    fn expire_agent_sessions(&mut self, now: Instant) {
        if now.duration_since(self.last_agent_check) < Duration::from_secs(1) {
            return;
        }
        self.last_agent_check = now;
        let expired: Vec<PaneId> = self
            .panes
            .iter_mut()
            .filter_map(|(&id, p)| p.conversation.expire(now).then_some(id))
            .collect();
        for pane in expired {
            self.agent_session_changed(pane);
        }
    }

    fn agent_session_changed(&mut self, pane_id: PaneId) {
        let Some(p) = self.panes.get(&pane_id) else {
            return;
        };
        let (sid, tab_id) = (p.session_id, p.tab_id);
        let snapshot = if self.event_subscriber_count > 0 {
            p.conversation.current().cloned().map(Box::new)
        } else {
            None
        };
        self.emit_session_event(sid, || WireEventKind::AgentSessionChanged {
            tab: tab_id,
            pane: pane_id,
            session: snapshot,
        });
        self.broadcast_overview_if_needed();
    }

    fn resolve_waiters(&mut self) {
        if self.waiters.is_empty() {
            return;
        }
        struct CompletedWait {
            client_id: ClientId,
            matched: Vec<(PaneId, WireAgentStatus)>,
            gone: Vec<PaneId>,
        }
        let mut completed: Vec<CompletedWait> = Vec::new();
        let mut remaining = Vec::with_capacity(self.waiters.len());
        for waiter in self.waiters.drain(..) {
            if !self.clients.contains_key(&waiter.client_id) {
                continue;
            }
            let mut matched = Vec::new();
            let mut gone = Vec::new();
            for &pid in &waiter.targets {
                match self.panes.get(&pid) {
                    None => gone.push(pid),
                    Some(pane) => {
                        let status = pane.status_store.effective_status().unwrap_or_else(|| {
                            WireAgentStatus::simple(WireAgentState::Idle, "", 0)
                        });
                        let new_enough = waiter
                            .newer_than_ms
                            .is_none_or(|ms| status.updated_at_ms > ms);
                        if (new_enough && waiter.states.contains(&status.state))
                            || (waiter.stalled && status.is_stalled())
                        {
                            matched.push((pid, status));
                        }
                    }
                }
            }
            let ready = if waiter.any {
                !matched.is_empty() || !gone.is_empty()
            } else {
                matched.len() == waiter.targets.len() || !gone.is_empty()
            };
            if ready {
                completed.push(CompletedWait {
                    client_id: waiter.client_id,
                    matched,
                    gone,
                });
            } else {
                remaining.push(waiter);
            }
        }
        self.waiters = remaining;
        for c in completed {
            self.send_to_client(
                c.client_id,
                &ServerMsg::WaitResult {
                    matched: c.matched,
                    gone: c.gone,
                },
            );
        }
    }

    fn tab_aggregate_agent_status(&self, tab: &Tab) -> Option<WireAgentStatus> {
        let mut best: Option<WireAgentStatus> = None;
        for pid in tab.tree.panes() {
            if let Some(st) = self
                .panes
                .get(&pid)
                .and_then(|p| p.status_store.effective_status())
            {
                let replace = match best.as_ref() {
                    None => true,
                    Some(cur) => {
                        // The report of a stalled agent is always the older one.
                        let rank = |s: &WireAgentStatus| {
                            (s.state.priority(), s.is_stalled(), s.updated_at_ms)
                        };
                        rank(&st) > rank(cur)
                    }
                };
                if replace {
                    best = Some(st);
                }
            }
        }
        best
    }

    /// Snapshot pane/tab metadata on the event loop and dispatch Neovim socket discovery + RPC
    /// to a bounded background worker so `/proc`, `std::fs::metadata` (potentially NFS/FUSE),
    /// `$XDG_RUNTIME_DIR` scans, and socket probes never touch the `calloop` thread.
    fn dispatch_open_in_editor(
        &mut self,
        client_id: ClientId,
        id: RequestId,
        pane: PaneId,
        (path, line, col): (&str, u32, u32),
        cd_pane: PaneId,
    ) {
        let queued = self
            .build_open_in_editor_request(pane, path, line, col)
            .zip(self.ensure_editor_worker())
            .is_some_and(|(req, tx)| {
                tx.try_send(EditorJob {
                    client_id,
                    task: EditorTask::Open { id, cd_pane },
                    req,
                })
                .is_ok()
            });
        if !queued {
            let reply = WireReply::OpenResult(WireOpenOutcome::NotOpened);
            self.send_to_client(client_id, &ServerMsg::Reply { id, reply });
        }
    }

    /// Have the worker find the file `location` names and answer request `id` with it.
    fn dispatch_locate_path(
        &mut self,
        client_id: ClientId,
        id: RequestId,
        pane: PaneId,
        location: &str,
    ) {
        let refused = match self.build_open_in_editor_request(pane, location, 0, 0) {
            None => Some("not a path in this pane"),
            Some(req) => {
                let job = EditorJob {
                    client_id,
                    task: EditorTask::Locate { id },
                    req,
                };
                let queued = self
                    .ensure_editor_worker()
                    .is_some_and(|tx| tx.try_send(job).is_ok());
                (!queued).then_some("too many files are being opened")
            }
        };
        if let Some(message) = refused {
            let reply = WireReply::Error {
                message: message.to_string(),
            };
            self.send_to_client(client_id, &ServerMsg::Reply { id, reply });
        }
    }

    /// Back on the event loop with what the worker found: enter a directory that was to be
    /// opened, then tell the client what happened.
    fn finish_editor_job(&mut self, done: EditorJobDone) {
        let msg = match done.outcome {
            EditorOutcome::Opened {
                id,
                cd_pane,
                target,
            } => ServerMsg::Reply {
                id,
                reply: WireReply::OpenResult(match target {
                    Some(crate::nvim::OpenTarget::Editor(pane)) => WireOpenOutcome::Editor(pane),
                    Some(crate::nvim::OpenTarget::Directory(dir)) => self.cd_pane(cd_pane, &dir),
                    None => WireOpenOutcome::NotOpened,
                }),
            },
            EditorOutcome::Located { id, found } => ServerMsg::Reply {
                id,
                reply: match found {
                    Ok(crate::nvim::Located {
                        path,
                        line,
                        col,
                        is_dir,
                    }) => WireReply::Located {
                        path,
                        line,
                        col,
                        is_dir,
                    },
                    Err(message) => WireReply::Error { message },
                },
            },
        };
        self.send_to_client(done.client_id, &msg);
    }

    /// Type `cd <dir>` and Enter into `pane`, if an empty shell prompt is what reads its keys:
    /// anywhere else the line would be some program's input, or the end of the command somebody
    /// is typing, which Enter would run.
    fn cd_pane(&mut self, pane: PaneId, dir: &Path) -> WireOpenOutcome {
        let Some(p) = self.panes.get_mut(&pane) else {
            return WireOpenOutcome::NotOpened;
        };
        let Some(command) = crate::nvim::cd_command(dir) else {
            return WireOpenOutcome::NotOpened;
        };
        if !p.shell_reads_keys() || p.terminal.is_alternate_screen() || !p.prompt_line_is_empty() {
            return WireOpenOutcome::ShellBusy;
        }
        if !p.pty.queue_write(command.as_bytes()) {
            return WireOpenOutcome::ShellBusy;
        }
        p.immediate_flush_requested = true;
        WireOpenOutcome::ChangedDir(pane)
    }

    /// Collect same-tab pane PID metadata on the event loop without touching `/proc` or sockets.
    fn same_tab_editor_candidates(&self, pane: PaneId) -> Option<SameTabEditors> {
        let src = self.panes.get(&pane)?;
        let session = self.sessions.get(&src.session_id)?;
        let home = session.tabs.iter().find(|t| t.tree.contains(pane));
        // A popup is over the active tab; the editor it runs comes first.
        let tab = home.unwrap_or_else(|| session.active_tab());
        let floating = home.is_none().then_some(pane);
        let candidates: Vec<WireEditorCandidate> = floating
            .into_iter()
            .chain(tab.tree.panes())
            .filter_map(|cand| {
                let p = self.panes.get(&cand)?;
                let fg_pgid = p.pty.foreground_pgid()?;
                Some(WireEditorCandidate {
                    pane: cand,
                    fg_pgid,
                    child_pid: p.pty.child_pid(),
                })
            })
            .collect();
        Some(SameTabEditors {
            source_osc7_cwd: src.pwd.clone().or_else(|| src.terminal.pwd()),
            source_fg_pgid: src.pty.foreground_pgid(),
            source_child_pid: src.pty.child_pid(),
            candidates,
        })
    }

    fn handle_find_editor(&mut self, client_id: ClientId, pane: PaneId) {
        let Some(found) = self.same_tab_editor_candidates(pane) else {
            self.send_to_client(
                client_id,
                &ServerMsg::Error {
                    message: format!("pane {} not found", pane.0),
                },
            );
            return;
        };
        self.send_to_client(
            client_id,
            &ServerMsg::EditorCandidates {
                source_osc7_cwd: found.source_osc7_cwd,
                source_fg_pgid: found.source_fg_pgid,
                source_child_pid: found.source_child_pid,
                candidates: found.candidates,
            },
        );
    }

    fn build_open_in_editor_request(
        &self,
        pane: PaneId,
        path: &str,
        line: u32,
        col: u32,
    ) -> Option<crate::nvim::OpenInEditorRequest> {
        if path.is_empty()
            || path.len() > crate::nvim::MAX_LOCATION_BYTES
            || path.bytes().any(|b| b < 0x20 || b == 0x7f)
        {
            return None;
        }
        let found = self.same_tab_editor_candidates(pane)?;
        let candidates: Vec<crate::nvim::CandidatePane> = found
            .candidates
            .into_iter()
            .map(|c| crate::nvim::CandidatePane {
                pane: c.pane,
                fg_pgid: c.fg_pgid,
                child_pid: c.child_pid,
            })
            .collect();
        Some(crate::nvim::OpenInEditorRequest {
            path: path.to_string(),
            line,
            col,
            runtime_dir: self.runtime_dir.clone(),
            home: self.home.clone(),
            // The worker reads `/proc`, which is the daemon's directory until the child has run
            // its program.
            source_osc7_cwd: found
                .source_osc7_cwd
                .or_else(|| self.panes.get(&pane)?.pty.starting_cwd()),
            source_fg_pgid: found.source_fg_pgid,
            source_child_pid: found.source_child_pid,
            candidates,
            debug_osc: self.debug_osc,
        })
    }

    fn ensure_editor_worker(&mut self) -> Option<mpsc::SyncSender<EditorJob>> {
        if let Some(ref tx) = self.editor_tx {
            return Some(tx.clone());
        }
        let (done_tx, done_rx) = loop_channel::channel::<EditorJobDone>();
        if self
            .loop_handle
            .insert_source(done_rx, |event, _, state: &mut ServerState| {
                if let loop_channel::Event::Msg(done) = event {
                    state.finish_editor_job(done);
                }
            })
            .is_err()
        {
            return None;
        }
        let (job_tx, job_rx) = mpsc::sync_channel::<EditorJob>(MAX_QUEUED_EDITOR_JOBS);
        let spawned = std::thread::Builder::new()
            .name("iskra-editor-open".to_string())
            .spawn(move || {
                while let Ok(job) = job_rx.recv() {
                    let outcome = match job.task {
                        EditorTask::Open { id, cd_pane } => EditorOutcome::Opened {
                            id,
                            cd_pane,
                            target: crate::nvim::run_open_in_editor(&job.req),
                        },
                        EditorTask::Locate { id } => EditorOutcome::Located {
                            id,
                            found: crate::nvim::run_locate(&job.req),
                        },
                    };
                    let client_id = job.client_id;
                    if done_tx.send(EditorJobDone { client_id, outcome }).is_err() {
                        break;
                    }
                }
            });
        if spawned.is_err() {
            return None;
        }
        self.editor_tx = Some(job_tx.clone());
        Some(job_tx)
    }

    /// Panes whose agent needs the user, most urgent first: `waiting`, `error`, stalled, `done`,
    /// and within each state the one that has been in it longest.
    fn build_attention_queue(&self) -> Vec<AttentionItem> {
        let mut items: Vec<AttentionItem> = Vec::new();
        for s in self.sessions.values().filter(|s| !s.hidden) {
            for t in &s.tabs {
                let floating = s.floating.as_ref().map(|f| f.pane_id);
                let panes = t.tree.panes().into_iter().chain(
                    // The floating popup belongs to the session; list it under the active tab.
                    floating.filter(|_| t.id == s.active_tab().id),
                );
                for pid in panes {
                    let Some(status) = self
                        .panes
                        .get(&pid)
                        .and_then(|p| p.status_store.effective_status())
                        .filter(|st| st.attention_rank().is_some())
                    else {
                        continue;
                    };
                    items.push(AttentionItem {
                        session: s.id,
                        session_name: s.name.clone(),
                        tab: t.id,
                        tab_slot: t.slot,
                        tab_name: t.name.clone(),
                        pane: pid,
                        status,
                    });
                }
            }
        }
        items.sort_by_key(|it| {
            (
                it.status.attention_rank(),
                it.status.age_since_ms(),
                it.session.0,
                it.pane.0,
            )
        });
        items
    }

    fn emit_inbox_event<F>(&mut self, session: Option<SessionId>, build: F)
    where
        F: FnOnce() -> WireEventKind,
    {
        if self.event_subscriber_count == 0 {
            return;
        }
        let meta = session.and_then(|sid| {
            self.sessions
                .get(&sid)
                .map(|s| (s.id, s.name.clone(), s.hidden))
        });
        self.emit_event_raw(meta, build);
    }

    /// Resolve `(session_id, session_name, tab_name, app)` for an existing pane.
    fn pane_inbox_meta(
        &self,
        pane_id: PaneId,
    ) -> Option<(SessionId, String, Option<String>, Option<String>)> {
        let p = self.panes.get(&pane_id)?;
        let s = self.sessions.get(&p.session_id)?;
        let tab_name = p
            .tab_id
            .and_then(|tid| s.tabs.iter().find(|t| t.id == tid))
            .map(|t| t.name.clone());
        let app = p
            .status_store
            .effective_status()
            .and_then(|st| st.app)
            .or_else(|| p.conversation.current().map(|a| a.app.clone()));
        Some((s.id, s.name.clone(), tab_name, app))
    }

    fn cleanup_inbox_for_client(&mut self, client_id: ClientId) {
        let dropped = self.inbox.remove_client(client_id);
        for q in dropped {
            self.emit_inbox_event(q.session, || WireEventKind::HumanQuestionResolved {
                pane: q.pane,
                id: q.id,
                answered: false,
                verified: false,
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_ask_human(
        &mut self,
        client_id: ClientId,
        pane: Option<PaneId>,
        app: Option<String>,
        title: Option<String>,
        question: String,
        options: Vec<iskra_proto::WirePickOption>,
        allow_custom: bool,
    ) {
        let (session, session_name, tab_name, pane_app) = match pane {
            Some(pid) => match self.pane_inbox_meta(pid) {
                Some((sid, sname, tname, papp)) => (Some(sid), Some(sname), tname, papp),
                None => {
                    self.send_to_client(
                        client_id,
                        &ServerMsg::Error {
                            message: format!("pane {} not found", pid.0),
                        },
                    );
                    return;
                }
            },
            None => (None, None, None, None),
        };
        let app = app.filter(|a| !a.trim().is_empty()).or(pane_app);
        let created_at_ms = Self::unix_now_ms();
        match self.inbox.add_question(NewQuestion {
            caller_id: client_id,
            pane,
            session,
            session_name,
            tab_name,
            app,
            title,
            question,
            options,
            allow_custom,
            created_at_ms,
        }) {
            Ok(wire) => {
                self.emit_inbox_event(wire.session, || WireEventKind::HumanQuestionAdded {
                    pane: wire.pane,
                    id: wire.id,
                    title: wire.title.clone(),
                    question: wire.question.clone(),
                });
            }
            Err(message) => {
                self.send_to_client(client_id, &ServerMsg::Error { message });
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_send_mail(
        &mut self,
        client_id: ClientId,
        from_pane: Option<PaneId>,
        from_app: Option<String>,
        to_pane: Option<PaneId>,
        kind: WireMailKind,
        subject: Option<String>,
        body: String,
        reply_to: Option<MailId>,
        deliver_to_pty: bool,
    ) -> Result<WireMailMessage, String> {
        let from_human = self.clients.get(&client_id).is_some_and(|c| c.is_window);
        let from_app = from_app.filter(|a| !a.trim().is_empty());
        if let Some(app) = from_app.as_deref()
            && (!iskra_vt::osc7501::is_valid_app(app) || app.eq_ignore_ascii_case("human"))
        {
            return Err(format!(
                "{app:?} cannot be the name of an app that sends mail"
            ));
        }

        let (to_sid, to_session_name, to_tab_name) = match to_pane {
            Some(pid) => match self.pane_inbox_meta(pid) {
                Some((sid, sname, tname, _)) => (Some(sid), Some(sname), tname),
                None => return Err(format!("pane {} not found", pid.0)),
            },
            None => (None, None, None),
        };

        let resolved_from_app = from_app
            .or_else(|| from_pane.and_then(|pid| self.pane_inbox_meta(pid).and_then(|m| m.3)));
        let from_label = if from_human {
            "human".to_string()
        } else {
            match (from_pane, resolved_from_app.as_deref()) {
                (Some(pid), Some(app)) => format!("pane %{} ({app})", pid.0),
                (Some(pid), None) => format!("pane %{}", pid.0),
                (None, Some(app)) => app.to_string(),
                (None, None) => "cli".to_string(),
            }
        };

        let initial_delivery = match (to_pane, deliver_to_pty) {
            (Some(_), true) => WireMailDelivery::Pending,
            _ => WireMailDelivery::MailboxOnly,
        };

        let created_at_ms = Self::unix_now_ms();
        let mut msg = self.inbox.add_mail(NewMail {
            from_pane,
            from_app: resolved_from_app,
            from_label,
            from_human,
            to_pane,
            to_session_name,
            to_tab_name,
            kind,
            subject,
            body,
            reply_to,
            delivery: initial_delivery,
            created_at_ms,
        })?;

        if let (Some(pid), true) = (to_pane, deliver_to_pty) {
            // `iskra mail ask` prints the reply itself; typed as well, it would reach the asker
            // twice, or the shell that runs the command.
            let handed_over = msg.kind == WireMailKind::Reply
                && msg
                    .reply_to
                    .is_some_and(|orig| self.inbox.has_reply_waiter(orig));
            let updated = if handed_over {
                self.inbox.mark_delivered(msg.id)
            } else {
                match self.deliver_mail_to_pty(pid, &msg) {
                    MailToPty::Written => self.inbox.mark_delivered(msg.id),
                    MailToPty::Refused(reason) => self.inbox.mark_failed(msg.id, reason),
                    MailToPty::Later => None,
                }
            };
            if let Some(updated) = updated {
                msg = updated;
            }
        }

        let event_sid =
            to_sid.or_else(|| from_pane.and_then(|pid| self.panes.get(&pid).map(|p| p.session_id)));
        self.emit_inbox_event(event_sid, || WireEventKind::MailSent {
            id: msg.id,
            kind: msg.kind,
            from_pane: msg.from_pane,
            to_pane: msg.to_pane,
            from_human: msg.from_human,
            delivery: msg.delivery.clone(),
        });

        // Wake any `WaitMailReply` waiters if this message replies to an earlier mail.
        if msg.kind == WireMailKind::Reply
            && let Some(orig_id) = msg.reply_to
        {
            let waiters = self.inbox.take_reply_waiters(orig_id);
            for waiter_cid in waiters {
                self.send_to_client(
                    waiter_cid,
                    &ServerMsg::MailReply {
                        id: orig_id,
                        reply: Some(msg.clone()),
                        gone: false,
                    },
                );
            }
        }

        Ok(msg)
    }

    /// Write one mailbox message to `pane`'s PTY as a bracketed paste + Enter, if an agent is there
    /// to read it. Anywhere else, a shell above all, the text would run as commands.
    fn deliver_mail_to_pty(&mut self, pane: PaneId, msg: &WireMailMessage) -> MailToPty {
        let Some(p) = self.panes.get_mut(&pane) else {
            return MailToPty::Refused("pane_exited");
        };
        if p.status_store.effective_state() == Some(WireAgentState::Waiting) {
            return MailToPty::Later;
        }
        if !p.agent_reads_keys() {
            return MailToPty::Refused("no_agent");
        }
        if !p.terminal.bracketed_paste_enabled() {
            return MailToPty::Refused("bracketed_paste_disabled");
        }
        let payload = format_mail_pty_payload(msg);
        let mut encoded = p.terminal.encode_paste(&payload);
        encoded.push(b'\r');
        if !p.pty.queue_write(&encoded) {
            return MailToPty::Later;
        }
        p.immediate_flush_requested = true;
        MailToPty::Written
    }

    fn flush_pending_mail_for_pane(&mut self, pane_id: PaneId) {
        if !self.inbox.has_pending_deliveries() {
            return;
        }
        let is_waiting = self.panes.get(&pane_id).is_some_and(|p| {
            p.status_store
                .effective_status()
                .is_some_and(|st| st.state == WireAgentState::Waiting)
        });
        if is_waiting {
            return;
        }
        let pending = self.inbox.pending_deliveries_for_pane(pane_id);
        if pending.is_empty() {
            return;
        }
        let sid = self.panes.get(&pane_id).map(|p| p.session_id);
        for msg in pending {
            match self.deliver_mail_to_pty(pane_id, &msg) {
                MailToPty::Written => {
                    self.inbox.mark_delivered(msg.id);
                    self.emit_inbox_event(sid, || WireEventKind::MailDelivered {
                        id: msg.id,
                        to_pane: pane_id,
                    });
                }
                MailToPty::Refused(reason) => {
                    if let Some(m) = self.inbox.mark_failed(msg.id, reason) {
                        self.emit_inbox_event(sid, || WireEventKind::MailUpdated {
                            id: m.id,
                            read: m.read,
                            dismissed: m.dismissed,
                        });
                    }
                }
                MailToPty::Later => break,
            }
        }
    }

    fn on_pane_exited_inbox(&mut self, pane_id: PaneId) {
        let (failed_ids, gone_waiters) = self.inbox.mark_pane_exited(pane_id);
        for id in failed_ids {
            self.emit_inbox_event(None, || WireEventKind::MailUpdated {
                id,
                read: false,
                dismissed: false,
            });
        }
        for (cid, id) in gone_waiters {
            self.send_to_client(
                cid,
                &ServerMsg::MailReply {
                    id,
                    reply: None,
                    gone: true,
                },
            );
        }
    }

    fn dispatch_call_pane_method(
        &mut self,
        caller_id: ClientId,
        request_id: RequestId,
        pane: PaneId,
        method: String,
        params_json: String,
        timeout: Option<Duration>,
    ) {
        if !self.panes.contains_key(&pane) {
            self.send_to_client(
                caller_id,
                &ServerMsg::Reply {
                    id: request_id,
                    reply: WireReply::Error {
                        message: format!("pane {} not found", pane.0),
                    },
                },
            );
            return;
        }
        match self
            .pane_caps
            .start_call(caller_id, request_id, pane, method, params_json)
        {
            Ok(started) => {
                self.send_to_client(
                    started.provider_id,
                    &ServerMsg::PaneRpcRequest {
                        id: started.rpc_id,
                        pane,
                        method: started.method,
                        params_json: started.params_json,
                    },
                );
                if let Some(timeout) = timeout {
                    self.end_pane_call_after(started.rpc_id, timeout);
                }
            }
            Err(message) => {
                self.send_to_client(
                    caller_id,
                    &ServerMsg::Reply {
                        id: request_id,
                        reply: WireReply::Error { message },
                    },
                );
            }
        }
    }

    /// Answer a call for its provider when `timeout` passes without one: the provider may be
    /// stopped, and its caller has something else to do then.
    fn end_pane_call_after(&mut self, rpc_id: PaneRpcId, timeout: Duration) {
        let timer = Timer::from_duration(timeout);
        let armed = self
            .loop_handle
            .insert_source(timer, move |_, _, state: &mut ServerState| {
                let Some((provider_id, finished)) = state.pane_caps.expire_call(rpc_id, timeout)
                else {
                    return TimeoutAction::Drop;
                };
                state.send_to_client(provider_id, &ServerMsg::PaneRpcCancel { id: rpc_id });
                state.answer_pane_call(finished);
                TimeoutAction::Drop
            });
        if let Err(e) = armed {
            log_line!("[iskra-server] no deadline for a pane call: {e}");
        }
    }

    fn answer_pane_call(&mut self, finished: FinishedCall) {
        self.send_to_client(
            finished.caller_id,
            &ServerMsg::Reply {
                id: finished.caller_request_id,
                reply: WireReply::PaneRpcResult(finished.result),
            },
        );
    }

    fn handle_respond_pane_rpc(
        &mut self,
        provider_id: ClientId,
        rpc_id: PaneRpcId,
        result: WirePaneRpcResult,
    ) {
        if let Some(finished) = self.pane_caps.finish_call(provider_id, rpc_id, result) {
            self.answer_pane_call(finished);
        }
    }

    fn cleanup_pane_caps_for_client(&mut self, client_id: ClientId) {
        let cleanup = self.pane_caps.remove_client(client_id);
        for (provider_id, rpc_id) in cleanup.cancelled_for_providers {
            self.send_to_client(provider_id, &ServerMsg::PaneRpcCancel { id: rpc_id });
        }
        for (caller_id, caller_req_id) in cleanup.failed_for_callers {
            self.send_to_client(
                caller_id,
                &ServerMsg::Reply {
                    id: caller_req_id,
                    reply: WireReply::Error {
                        message: "rpc provider disconnected".to_string(),
                    },
                },
            );
        }
        let any_changed = !cleanup.affected_panes.is_empty();
        for (pane, methods) in cleanup.affected_panes {
            if let Some((sid, tab)) = self.panes.get(&pane).map(|p| (p.session_id, p.tab_id)) {
                self.emit_session_event(sid, || WireEventKind::PaneCapabilitiesChanged {
                    tab,
                    pane,
                    methods,
                });
            }
        }
        if any_changed {
            self.broadcast_overview_if_needed();
        }
    }

    fn on_pane_exited_caps(&mut self, pane_id: PaneId) {
        let cleanup = self.pane_caps.remove_pane(pane_id);
        for (caller_id, caller_req_id) in cleanup.failed_for_callers {
            self.send_to_client(
                caller_id,
                &ServerMsg::Reply {
                    id: caller_req_id,
                    reply: WireReply::Error {
                        message: format!("pane {} exited", pane_id.0),
                    },
                },
            );
        }
        for provider_id in cleanup.ended_providers {
            self.send_to_client(provider_id, &ServerMsg::PaneRpcEnded { pane: pane_id });
        }
    }

    fn pane_overview(&self, pid: PaneId, focused: bool, floating: bool) -> PaneOverview {
        match self.panes.get(&pid) {
            Some(p) => PaneOverview {
                id: pid,
                title: p.title.clone(),
                cwd: self.pane_cwd(pid),
                process: p.pty.foreground_process(),
                focused,
                floating,
                agent: p.status_store.effective_status(),
                statuses: p.status_store.all_statuses(),
                agent_session: p.conversation.current().cloned(),
                state_keys: self.pane_caps.state_keys(pid),
                rpc_methods: self.pane_caps.method_names(pid),
            },
            None => PaneOverview {
                id: pid,
                title: String::new(),
                cwd: None,
                process: None,
                focused,
                floating,
                agent: None,
                statuses: Vec::new(),
                agent_session: None,
                state_keys: Vec::new(),
                rpc_methods: Vec::new(),
            },
        }
    }

    fn build_overview(&self) -> Vec<SessionOverview> {
        let last_used = self
            .most_recent_client(None)
            .and_then(|cid| self.clients.get(&cid)?.attached_session);
        let mut sessions: Vec<SessionOverview> = self
            .sessions
            .values()
            .map(|s| {
                let focused = s.focused_pane();
                let attached = self
                    .clients
                    .values()
                    .filter(|c| c.attached_session == Some(s.id))
                    .count() as u32;
                let tabs = s
                    .tabs
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        let panes = t
                            .tree
                            .panes()
                            .into_iter()
                            .map(|pid| self.pane_overview(pid, pid == focused, false))
                            .collect();
                        TabOverview {
                            id: t.id,
                            index: t.slot,
                            name: t.name.clone(),
                            active: i == s.active_tab_idx,
                            zoomed: t.zoomed && t.tree.pane_count() > 1,
                            active_pane: t.active_pane,
                            agent: self.tab_aggregate_agent_status(t),
                            panes,
                        }
                    })
                    .collect();
                let floating = s
                    .floating
                    .as_ref()
                    .map(|fl| self.pane_overview(fl.pane_id, fl.pane_id == focused, true));
                let (cols, rows) = s.full_grid();
                SessionOverview {
                    id: s.id,
                    name: s.name.clone(),
                    cwd: s.cwd.clone(),
                    active_tab: s.active_tab().id,
                    focused_pane: focused,
                    cols,
                    rows,
                    attached_clients: attached,
                    hidden: s.hidden,
                    last_used: last_used == Some(s.id),
                    tabs,
                    floating,
                }
            })
            .collect();
        sessions.sort_by_key(|s| s.id.0);
        sessions
    }

    fn broadcast_overview_if_needed(&mut self) {
        let subs: Vec<ClientId> = self
            .clients
            .iter()
            .filter_map(|(&cid, c)| c.subscribed_overview.then_some(cid))
            .collect();
        if subs.is_empty() {
            return;
        }
        let msg = ServerMsg::OverviewUpdate(self.build_overview());
        for cid in subs {
            self.send_to_client(cid, &msg);
        }
    }

    fn build_layout_snapshot(&self, session_id: SessionId) -> Option<LayoutSnapshot> {
        let s = self.sessions.get(&session_id)?;
        let focused = s.focused_pane();
        let tabs = s
            .tabs
            .iter()
            .enumerate()
            .map(|(i, t)| TabInfo {
                id: t.id,
                index: t.slot,
                name: t.name.clone(),
                active: i == s.active_tab_idx,
                zoomed: t.zoomed && t.tree.pane_count() > 1,
                pane_count: t.tree.pane_count(),
                active_pane: t.active_pane,
                agent: self.tab_aggregate_agent_status(t),
            })
            .collect();
        let active_zoomed = s.active_tab().zoomed && s.active_tab().tree.pane_count() > 1;
        let panes = s
            .visible_pane_rects()
            .into_iter()
            .map(|(pid, area, floating)| {
                let p = self.panes.get(&pid);
                let (cols, rows) = s.grid_in(area);
                PanePlacement {
                    pane: pid,
                    area,
                    cols,
                    rows,
                    focused: pid == focused,
                    floating,
                    title: p.map(|p| p.title.clone()).unwrap_or_default(),
                    cwd: self.pane_cwd(pid),
                    process: p.and_then(|p| p.pty.foreground_process()),
                    agent: p.and_then(|p| p.status_store.effective_status()),
                }
            })
            .collect();
        Some(LayoutSnapshot {
            session: s.id,
            session_name: s.name.clone(),
            session_cwd: s.cwd.clone(),
            viewport: s.viewport,
            tabs,
            active_tab: s.active_tab().id,
            focused_pane: focused,
            zoomed: active_zoomed,
            panes,
        })
    }

    fn build_frame_update(
        &mut self,
        pane_id: PaneId,
        mode: FrameSnapshotMode,
    ) -> Option<iskra_proto::WireFrameUpdate> {
        let pane = self.panes.get_mut(&pane_id)?;
        let LiveChange {
            dirty,
            placements,
            command_times,
        } = pane.snapshot_live(mode == FrameSnapshotMode::ForcedFull)?;
        let scrollbar = pane.terminal.scrollbar();
        let kitty_flags = pane.terminal.kitty_keyboard_flags();
        let mouse_tracking = pane.terminal.mouse_tracking_enabled();
        let title = if pane.title.is_empty() {
            None
        } else {
            Some(pane.title.clone())
        };
        let mut wire = dirty_frame_to_wire(
            pane.id,
            &dirty,
            scrollbar,
            kitty_flags,
            mouse_tracking,
            title,
            placements,
        );
        wire.command_times = command_times;
        pane.row_shadow.commit_owned(dirty);
        Some(wire)
    }

    /// Deliver any Kitty images `update` may reference (and drops for images no
    /// longer referenced) to `client_id`, then the frame itself, preserving the
    /// "image data before first reference" ordering on the client's stream.
    fn send_pane_frame_to_client(
        &mut self,
        client_id: ClientId,
        update: iskra_proto::WireFrameUpdate,
    ) -> u64 {
        let pane_id = update.pane;
        self.sync_images(client_id, pane_id);
        self.send_frame_to_client(client_id, update)
    }

    /// Go on with the images that did not fit before, for clients that have read everything.
    fn send_pending_images(&mut self) {
        let ready: Vec<ClientId> = self
            .clients
            .iter()
            .filter(|(_, c)| !c.images_pending.is_empty() && c.writer.is_empty())
            .map(|(&cid, _)| cid)
            .collect();
        for cid in ready {
            let panes = self
                .clients
                .get_mut(&cid)
                .map(|c| std::mem::take(&mut c.images_pending))
                .unwrap_or_default();
            for pane in panes {
                self.sync_images(cid, pane);
            }
        }
    }

    /// Send `client_id` the images `pane_id` shows and it lacks, as far as it reads them. The rest
    /// is noted in [`ClientConn::images_pending`]; a placement is drawn once its image is there.
    fn sync_images(&mut self, client_id: ClientId, pane_id: PaneId) {
        let t0 = self.debug_render.then(Instant::now);
        let mut sync_failed: Option<String> = None;
        let mut stats = crate::kitty::SyncStats::default();
        if let (Some(pane), Some(client)) =
            (self.panes.get(&pane_id), self.clients.get_mut(&client_id))
            && client.write_failed.is_none()
        {
            let stream = Rc::clone(&client.stream);
            // A scrolled view references the images under it, not the ones on the active area.
            let kitty = client
                .scrolled
                .get(&pane_id)
                .map_or(&pane.kitty, |view| &view.kitty);
            match client.images.sync_pane_into_writer(
                pane_id,
                kitty,
                &pane.terminal,
                &mut client.writer,
                |writer| {
                    writer.flush_nonblocking(&mut &*stream)?;
                    Ok(writer.pending_bytes() <= MAX_IMAGE_BACKLOG_BYTES)
                },
            ) {
                Ok(s) => {
                    stats = s;
                    if stats.more && !client.images_pending.contains(&pane_id) {
                        client.images_pending.push(pane_id);
                    }
                }
                Err(e) => sync_failed = Some(format!("kitty sync failed: {e}")),
            }
        }
        if let Some(reason) = sync_failed {
            self.client_write_failed(client_id, reason);
            return;
        }
        if stats.msgs > 0
            && let Some(t0) = t0
        {
            log_line!(
                "[iskra:srv] +{}ms pane={} kitty msgs={} image_bytes={} wire_bytes={} enqueue={:.2}ms",
                self.start_time.elapsed().as_millis(),
                pane_id.0,
                stats.msgs,
                stats.pixel_bytes,
                stats.wire_bytes,
                t0.elapsed().as_secs_f64() * 1000.0,
            );
        }
    }

    fn send_frame_to_client(
        &mut self,
        client_id: ClientId,
        mut update: iskra_proto::WireFrameUpdate,
    ) -> u64 {
        let Some(seq) = self.clients.get_mut(&client_id).map(|c| {
            let s = c.next_frame_seq;
            c.next_frame_seq = c.next_frame_seq.wrapping_add(1).max(1);
            c.in_flight_frame = Some((s, Instant::now()));
            c.due_view_sent = false;
            s
        }) else {
            return 0;
        };
        update.seq = seq;
        self.send_to_client(client_id, &ServerMsg::FrameUpdate(update));
        seq
    }

    /// The clients that are sent `pane_id`'s frames (see [`ClientConn::views`]), appended to `out`.
    /// While some of them keep up, the ones that do not are left out and noted in
    /// [`ClientConn::missed`].
    fn collect_pane_viewers(&mut self, pane_id: PaneId, out: &mut Vec<ClientId>) {
        let Some(sid) = self.panes.get(&pane_id).map(|p| p.session_id) else {
            return;
        };
        let shown = self.is_pane_visible(sid, pane_id);
        let now = Instant::now();
        let (mut lagging, mut keeping_up) = (false, false);
        for (&cid, c) in &self.clients {
            if c.views(pane_id, sid, shown) {
                out.push(cid);
                let lags = c.lags(pane_id, now);
                lagging |= lags;
                keeping_up |= !lags;
            }
        }
        if lagging && keeping_up {
            let clients = &mut self.clients;
            out.retain(|cid| {
                let Some(c) = clients.get_mut(cid) else {
                    return false;
                };
                let lags = c.lags(pane_id, now);
                if lags && !c.missed.contains(&pane_id) {
                    c.missed.push(pane_id);
                }
                !lags
            });
        }
    }

    /// `targets` are about to be sent a full frame of `pane_id`. Returns whether one of them
    /// needed it because it had missed frames.
    fn forget_missed(&mut self, pane_id: PaneId, targets: &[ClientId]) -> bool {
        let mut had_missed = false;
        for cid in targets {
            if let Some(c) = self.clients.get_mut(cid) {
                let before = c.missed.len();
                c.missed.retain(|p| *p != pane_id);
                had_missed |= c.missed.len() != before;
            }
        }
        had_missed
    }

    /// Note which clients do not read what they are sent, and send those that caught up a full
    /// frame of every pane they missed frames of.
    fn update_lagging_clients(&mut self, now: Instant) {
        let mut caught_up: Vec<PaneId> = Vec::new();
        for c in self.clients.values_mut() {
            if !c.writer.is_empty() {
                c.blocked_since.get_or_insert(now);
                continue;
            }
            c.blocked_since = None;
            for pane in c.missed.drain(..) {
                if !caught_up.contains(&pane) {
                    caught_up.push(pane);
                }
            }
        }
        for pane in caught_up {
            self.send_full_frame_to_viewers(pane);
        }
    }

    /// Pacing for `pane_id`'s next unprompted frame; `None` when no client views the pane.
    /// When followers exist, scrolled viewers don't stall them (they don't share `pane.row_shadow`).
    /// Neither does a viewer that lags behind ([`ClientConn::lags`]) while another keeps up.
    fn pane_viewer_pacing(
        &self,
        pane_id: PaneId,
        sid: SessionId,
        now: Instant,
    ) -> Option<ViewerPacing> {
        let shown = self.is_pane_visible(sid, pane_id);
        let mut followers: Option<ViewerPacing> = None;
        let mut any: Option<ViewerPacing> = None;
        let mut lagging: Option<ViewerPacing> = None;
        for c in self.clients.values() {
            if !c.views(pane_id, sid, shown) {
                continue;
            }
            let interval = c.frame_interval.unwrap_or(BURST_FRAME_MIN_INTERVAL);
            let busy = c.busy(now);
            let merge = |prev: Option<ViewerPacing>| match prev {
                Some(p) => ViewerPacing {
                    interval: p.interval.min(interval),
                    busy: p.busy || busy,
                },
                None => ViewerPacing { interval, busy },
            };
            if c.lags(pane_id, now) {
                lagging = Some(merge(lagging));
                continue;
            }
            any = Some(merge(any));
            if !c.scrolled.contains_key(&pane_id) {
                followers = Some(merge(followers));
            }
        }
        followers.or(any).or(lagging)
    }

    /// Build a forced full frame for `pane_id` and send it to every client that views the pane.
    ///
    /// A pane's dirty flags and `RowShadow` are shared by its followers, so the full frame one
    /// new viewer needs goes to all of them (ADR-0015). Sent to that client alone, the others
    /// would miss the rows this snapshot marks clean and later apply `row_copies` to rows they
    /// never received. A viewer that scrolled is sent every row of its own view instead
    /// (ADR-0027). Leaves the pane's pacing state alone.
    fn send_full_frame_to_viewers(&mut self, pane_id: PaneId) {
        let mut targets = std::mem::take(&mut self.targets_scratch);
        targets.clear();
        self.collect_pane_viewers(pane_id, &mut targets);
        self.forget_missed(pane_id, &targets);
        if self.scrolled_views > 0 {
            self.send_view_frames(pane_id, &mut targets, ViewRefresh::Forced);
        }
        if !targets.is_empty()
            && let Some(update) = self.build_frame_update(pane_id, FrameSnapshotMode::ForcedFull)
        {
            self.send_pane_frame_to_clients(&targets, update);
        }
        targets.clear();
        self.targets_scratch = targets;
    }

    /// Full frames for every pane `session_id`'s layout shows, to all of each pane's viewers.
    fn send_full_visible_frames(&mut self, session_id: SessionId) {
        let visible: Vec<PaneId> = self
            .sessions
            .get(&session_id)
            .map(|s| {
                s.visible_pane_rects()
                    .into_iter()
                    .map(|(pid, _, _)| pid)
                    .collect()
            })
            .unwrap_or_default();
        for pid in visible {
            self.send_full_frame_to_viewers(pid);
        }
    }

    /// Tell every client whose watch on `pane_id` just ended because the pane is gone.
    fn end_watches(&mut self, pane_id: PaneId) {
        let mut watchers: Vec<ClientId> = Vec::new();
        for (&cid, c) in &mut self.clients {
            let before = c.watched.len();
            c.watched.retain(|p| *p != pane_id);
            if c.watched.len() != before {
                watchers.push(cid);
            }
        }
        for cid in watchers {
            self.send_to_client(cid, &ServerMsg::WatchEnded { pane: pane_id });
        }
    }

    fn broadcast_layout_and_frames(&mut self, session_id: SessionId, force_full_frames: bool) {
        if !force_full_frames && let Some(deferred) = &mut self.deferred_layouts {
            if !deferred.contains(&session_id) {
                deferred.push(session_id);
            }
            return;
        }
        self.broadcast_overview_if_needed();
        self.broadcast_session_layout_and_frames(session_id, force_full_frames);
    }

    fn broadcast_session_layout_and_frames(
        &mut self,
        session_id: SessionId,
        force_full_frames: bool,
    ) {
        let clients: Vec<ClientId> = self
            .clients
            .iter()
            .filter_map(|(&cid, c)| (c.attached_session == Some(session_id)).then_some(cid))
            .collect();
        // A window draws what it has read, so a layout that comes alone shows empty panes.
        self.hold_flushes = force_full_frames;
        if !clients.is_empty()
            && let Some(layout) = self.build_layout_snapshot(session_id)
        {
            let msg = ServerMsg::LayoutUpdate(layout);
            for &cid in &clients {
                self.send_to_client(cid, &msg);
            }
        }
        if force_full_frames {
            self.send_full_visible_frames(session_id);
            self.hold_flushes = false;
            self.flush_all_clients();
        }
    }

    /// Whether `sid`'s layout currently shows `pane_id` (active tab, zoom and popup applied).
    fn is_pane_visible(&self, sid: SessionId, pane_id: PaneId) -> bool {
        self.sessions.get(&sid).is_some_and(|s| {
            s.floating.as_ref().is_some_and(|f| f.pane_id == pane_id)
                || if s.active_tab().zoomed && s.active_tab().tree.pane_count() > 1 {
                    s.active_tab().active_pane == pane_id
                } else {
                    s.active_tab().tree.contains(pane_id)
                }
        })
    }

    fn broadcast_pane_frame(&mut self, pane_id: PaneId, mode: FrameSnapshotMode) {
        // Only the pane's viewers get frames: clients whose layout shows it, and its watchers.
        let mut targets = std::mem::take(&mut self.targets_scratch);
        targets.clear();
        self.collect_pane_viewers(pane_id, &mut targets);
        if targets.is_empty() {
            self.targets_scratch = targets;
            return;
        }
        let snap_t0 = self.debug_render.then(Instant::now);
        // Viewers that scrolled are sent their own views; the rest follow the pane and share
        // one frame of its active area (ADR-0027).
        let mut mode = mode;
        if self.forget_missed(pane_id, &targets) {
            mode = FrameSnapshotMode::ForcedFull;
        }
        let mut view_sent = false;
        if self.scrolled_views > 0 {
            let refresh = if mode == FrameSnapshotMode::ForcedFull {
                ViewRefresh::Forced
            } else {
                ViewRefresh::PaneChanged
            };
            let (sent, unscrolled) = self.send_view_frames(pane_id, &mut targets, refresh);
            view_sent = sent;
            if unscrolled {
                mode = FrameSnapshotMode::ForcedFull;
            }
        }
        let update = if targets.is_empty() {
            None
        } else {
            self.build_frame_update(pane_id, mode)
        };
        let Some(update) = update else {
            // With nobody following, every scrolled viewer has been checked (and updated if
            // needed), so reset pacing timers even when all parked viewers were `UpToDate`.
            if targets.is_empty() {
                if view_sent {
                    self.note_pane_frame_sent(pane_id);
                } else if let Some(pane) = self.panes.get_mut(&pane_id) {
                    pane.immediate_flush_requested = false;
                    pane.output_settle_at = None;
                    pane.output_pending_since = None;
                }
            }
            targets.clear();
            self.targets_scratch = targets;
            return;
        };
        self.note_pane_frame_sent(pane_id);
        let snap_ms = snap_t0.map(|t| t.elapsed().as_secs_f64() * 1000.0);
        let (dirty_rows, total_rows, run_count) = if snap_ms.is_some() {
            (
                update.dirty_row_count as usize,
                update.rows,
                iskra_proto::rows_blob::count_runs(&update.rows_blob),
            )
        } else {
            (0, 0, 0)
        };

        let mut update = Some(update);
        let last_idx = targets.len().saturating_sub(1);
        for (idx, &cid) in targets.iter().enumerate() {
            // Clone for all but the last client, which takes the original.
            let frame_msg = if idx == last_idx {
                update.take()
            } else {
                update.clone()
            };
            let Some(frame_msg) = frame_msg else { break };
            let seq = self.send_pane_frame_to_client(cid, frame_msg);
            if let Some(sms) = snap_ms
                && let Some(pane) = self.panes.get_mut(&pane_id)
            {
                let perf = std::mem::take(&mut pane.perf);
                let wait_ms = perf
                    .dirty_since
                    .map(|t| t.elapsed().as_secs_f64() * 1000.0)
                    .unwrap_or(0.0);
                log_line!(
                    "[iskra:srv] +{}ms seq={seq} pane={} pty={}B({}rd) vt={:.2}ms snap={sms:.2}ms wait={wait_ms:.2}ms rows={dirty_rows}/{total_rows} runs={run_count} keys={} sync_def={} pty_q={}",
                    self.start_time.elapsed().as_millis(),
                    pane_id.0,
                    perf.pty_bytes,
                    perf.pty_reads,
                    perf.vt_ms,
                    perf.key_inputs,
                    perf.sync_defers,
                    u8::from(pane.pty.has_pending_writes()),
                );
            }
        }
        targets.clear();
        self.targets_scratch = targets;
    }

    /// A pane's program ended by itself, as opposed to a pane somebody closed.
    fn handle_pane_ended(&mut self, pane_id: PaneId) {
        // Kept by the pane, for the event that says it ended.
        let status = self
            .panes
            .get_mut(&pane_id)
            .and_then(|pane| pane.pty.reap_soon());
        if self.session_store.is_some()
            && let Some(pane) = self.panes.get(&pane_id)
            && pane.tab_id.is_some()
            && let Some(session) = self.sessions.get(&pane.session_id)
            // Those are not saved.
            && !session.hidden
        {
            let left_by_user = pane.started_as_shell && status.is_some_and(shell_was_left);
            if !left_by_user {
                let layout = session.layout_to_save();
                let saved = self.pane_to_save(pane_id);
                self.kept_panes
                    .killed(layout, pane_id, saved, Instant::now());
                self.remove_pane(pane_id);
                return;
            }
        }
        self.handle_pane_exited(pane_id);
    }

    /// Somebody closed a pane, or left the shell in it.
    fn handle_pane_exited(&mut self, pane_id: PaneId) {
        if let Some(pane) = self.panes.get(&pane_id) {
            self.kept_panes.closed(pane.session_id, pane_id);
        }
        self.remove_pane(pane_id);
    }

    /// Take a pane out of the daemon and tell everyone who still counted on it. Every way a pane
    /// goes away runs this; its place in the layout and the events are the caller's.
    fn teardown_pane(&mut self, pane_id: PaneId) -> Option<(Pane, Option<PtyExitStatus>)> {
        self.dirty_panes.remove(&pane_id);
        let mut pane = self.panes.remove(&pane_id)?;
        if let Some(store) = &mut self.session_store {
            store.save_soon();
        }
        self.drop_views_of_pane(pane_id);
        for client in self.clients.values_mut() {
            client.listed_outputs.remove(&pane_id);
        }
        if !pane.notes.is_empty() {
            let msg = ServerMsg::PaneNotes {
                pane: pane_id,
                notes: Vec::new(),
            };
            let followers: Vec<ClientId> = self
                .clients
                .iter()
                .filter_map(|(&cid, c)| c.follows_notes.then_some(cid))
                .collect();
            for cid in followers {
                self.send_to_client(cid, &msg);
            }
        }
        let client_ids: Vec<ClientId> = self.clients.keys().copied().collect();
        for cid in client_ids {
            let dropped = self
                .clients
                .get_mut(&cid)
                .map(|c| c.images.forget_pane(pane_id))
                .unwrap_or_default();
            for image_id in dropped {
                self.send_to_client(
                    cid,
                    &ServerMsg::ImageDrop {
                        pane: pane_id,
                        image_id,
                    },
                );
            }
        }
        self.end_watches(pane_id);
        self.on_pane_exited_inbox(pane_id);
        self.on_pane_exited_caps(pane_id);
        let exit_status = pane.pty.try_reap();
        if let Some(unreaped) = pane.pty.terminate_and_take_unreaped_pid() {
            self.reap_pids.push(unreaped);
        }
        if let Some(token) = pane.pty_token {
            self.loop_handle.remove(token);
        }
        if let Some(token) = pane.stall_timer {
            self.loop_handle.remove(token);
        }
        Some((pane, exit_status))
    }

    fn remove_pane(&mut self, pane_id: PaneId) {
        if self.dirty_panes.remove(&pane_id) {
            self.broadcast_pane_frame(pane_id, FrameSnapshotMode::Dirty);
        }
        let Some((pane, exit_status)) = self.teardown_pane(pane_id) else {
            return;
        };
        let sid = pane.session_id;
        let Some((prev_focused, prev_active_tab_id)) = self
            .sessions
            .get(&sid)
            .map(|s| (s.focused_pane(), s.active_tab().id))
        else {
            return;
        };

        let mut session_empty = false;
        let mut was_floating = false;
        let mut closed_tab: Option<(TabId, usize, String)> = None;
        let mut renumbered: Vec<(TabId, usize, usize)> = Vec::new();
        let mut layout_changed_tab: Option<TabId> = None;
        let renumber_tabs = self.renumber_tabs;
        let record_renumbers = self.event_subscriber_count > 0;
        if let Some(s) = self.sessions.get_mut(&sid) {
            if s.floating.as_ref().is_some_and(|f| f.pane_id == pane_id) {
                s.floating = None;
                was_floating = true;
            } else if let Some(tid) = pane.tab_id
                && let Some(tab_idx) = s.tabs.iter().position(|t| t.id == tid)
            {
                match s.tabs[tab_idx].tree.remove(pane_id) {
                    RemoveOutcome::Empty => {
                        let removed = s.tabs.remove(tab_idx);
                        closed_tab = Some((removed.id, removed.slot, removed.name));
                        if renumber_tabs {
                            renumbered = s.close_slot_gaps(record_renumbers);
                        }
                        if s.tabs.is_empty() {
                            session_empty = true;
                        } else if tab_idx <= s.active_tab_idx {
                            // A tab before the active one shifts it left. The active tab itself
                            // gives way to the tab before it, or to the one after it when it
                            // was the first.
                            s.active_tab_idx = s.active_tab_idx.saturating_sub(1);
                        }
                    }
                    RemoveOutcome::Removed { next_focus } => {
                        if s.tabs[tab_idx].tree.pane_count() <= 1
                            || s.tabs[tab_idx].active_pane == pane_id
                        {
                            s.tabs[tab_idx].zoomed = false;
                        }
                        if s.tabs[tab_idx].active_pane == pane_id {
                            s.tabs[tab_idx].active_pane = next_focus;
                        }
                        layout_changed_tab = Some(tid);
                    }
                    RemoveOutcome::NotFound => {}
                }
            }
        }

        if session_empty {
            // Pull the session out of `self.sessions` BEFORE emitting any events: writing to a
            // dead subscriber calls `disconnect_client` -> `build_overview()`, which assumes every
            // session in `self.sessions` still has at least one tab.
            let removed_session = self.sessions.remove(&sid);
            let session_meta = removed_session
                .as_ref()
                .map(|s| (s.id, s.name.clone(), s.hidden));
            self.emit_event_raw(session_meta.clone(), || WireEventKind::PaneExited {
                tab: pane.tab_id,
                pane: pane_id,
                floating: was_floating,
                exit_code: exit_status.and_then(|e| e.exit_code),
                signal: exit_status.and_then(|e| e.signal),
            });
            if let Some((tid, slot, name)) = closed_tab {
                self.emit_event_raw(session_meta, || WireEventKind::TabClosed {
                    tab: tid,
                    slot,
                    name,
                });
            }
            if let Some(session) = removed_session {
                self.finish_remove_session(session);
            }
            return;
        }

        self.emit_session_event(sid, || WireEventKind::PaneExited {
            tab: pane.tab_id,
            pane: pane_id,
            floating: was_floating,
            exit_code: exit_status.and_then(|e| e.exit_code),
            signal: exit_status.and_then(|e| e.signal),
        });
        if let Some((tid, slot, name)) = closed_tab {
            self.emit_session_event(sid, || WireEventKind::TabClosed {
                tab: tid,
                slot,
                name,
            });
        }
        for (tab, old_slot, new_slot) in renumbered {
            self.emit_session_event(sid, || WireEventKind::TabMoved {
                tab,
                old_slot,
                new_slot,
            });
        }

        if let Some(next_focused) = self.sessions.get(&sid).map(|s| s.focused_pane()) {
            let active_tab_changed = self.sessions[&sid].active_tab().id != prev_active_tab_id;
            let visible_layout_changed = was_floating
                || active_tab_changed
                || layout_changed_tab == Some(prev_active_tab_id);
            if let Some(tid) = layout_changed_tab {
                self.emit_layout_changed(sid, tid);
            } else if !was_floating && active_tab_changed {
                let (new_tab_id, new_slot, new_name) = {
                    let t = self.sessions[&sid].active_tab();
                    (t.id, t.slot, t.name.clone())
                };
                self.emit_session_event(sid, || WireEventKind::TabSelected {
                    tab: new_tab_id,
                    slot: new_slot,
                    name: new_name,
                });
            }
            if prev_focused == pane_id {
                self.emit_pane_focused(sid, Some(prev_focused), next_focused);
                // Previous pane is already gone; send FocusGained to the newly active pane if changed.
                if self.sessions[&sid].window_focused {
                    self.send_focus_event(next_focused, true);
                }
            }
            if let Some(tid) = pane.tab_id
                && let Some(active_pane) = self
                    .sessions
                    .get(&sid)
                    .and_then(|s| s.tabs.iter().find(|t| t.id == tid))
                    .map(|t| t.active_pane)
            {
                self.sync_tab_name_for_pane(active_pane);
            }
            if let Some(tid) = layout_changed_tab
                && let Some(tidx) = self.sessions[&sid].tabs.iter().position(|t| t.id == tid)
            {
                self.apply_tab_layout_sizes(sid, tidx);
            }
            if visible_layout_changed {
                self.apply_session_layout_sizes(sid);
            }
            self.broadcast_layout_and_frames(sid, visible_layout_changed);
        }
        self.resolve_waiters();
    }

    fn remove_session(&mut self, session_id: SessionId) {
        let Some(session) = self.sessions.remove(&session_id) else {
            return;
        };
        self.kept_panes.session_closed(session_id);
        self.finish_remove_session(session);
    }

    fn finish_remove_session(&mut self, session: Session) {
        let session_id = session.id;
        let session_name = session.name;
        let session_hidden = session.hidden;
        let session_viewport = (!session.size_pinned).then_some(session.viewport);
        let mut remaining_panes: Vec<(Option<TabId>, PaneId, bool)> = session
            .tabs
            .iter()
            .flat_map(|t| {
                t.tree
                    .panes()
                    .into_iter()
                    .map(move |pid| (Some(t.id), pid, false))
            })
            .collect();
        if let Some(fl) = session.floating {
            remaining_panes.push((None, fl.pane_id, true));
        }
        for (tab_id, pid, floating) in remaining_panes {
            let exit_status = self.teardown_pane(pid).and_then(|(_, status)| status);
            self.emit_event_raw(
                Some((session_id, session_name.clone(), session_hidden)),
                || WireEventKind::PaneExited {
                    tab: tab_id,
                    pane: pid,
                    floating,
                    exit_code: exit_status.and_then(|e| e.exit_code),
                    signal: exit_status.and_then(|e| e.signal),
                },
            );
        }
        for tab in session.tabs {
            self.emit_event_raw(
                Some((session_id, session_name.clone(), session_hidden)),
                || WireEventKind::TabClosed {
                    tab: tab.id,
                    slot: tab.slot,
                    name: tab.name,
                },
            );
        }

        let targets: Vec<ClientId> = self
            .clients
            .iter()
            .filter_map(|(&cid, c)| (c.attached_session == Some(session_id)).then_some(cid))
            .collect();
        for &cid in &targets {
            if let Some(client) = self.clients.get_mut(&cid) {
                client.attached_session = None;
            }
        }
        self.emit_event_raw(Some((session_id, session_name, session_hidden)), || {
            WireEventKind::SessionClosed
        });
        // Its clients move on to another session; only with none left do they get
        // `SessionClosed` (and a GUI closes its window).
        for cid in targets {
            match self.fallback_session() {
                Some(next) => self.switch_client_session(cid, next, session_viewport),
                None => self.send_to_client(
                    cid,
                    &ServerMsg::SessionClosed {
                        session: session_id,
                    },
                ),
            }
        }
        self.broadcast_overview_if_needed();
        self.resolve_waiters();
    }

    fn flush_all_ptys_and_reap(&mut self, now: Instant) {
        // Throttle periodic `waitpid(WNOHANG)` polling so single-keystroke turns avoid extra
        // syscalls (normal shell exits still trigger immediately via PTY EOF/EIO readability).
        let check_reap = now.duration_since(self.last_reap_check) >= Duration::from_millis(100);
        if check_reap {
            self.last_reap_check = now;
            if !self.reap_pids.is_empty() {
                self.reap_pids.retain(|&pid| {
                    let mut status: libc::c_int = 0;
                    let r = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
                    r == 0
                });
            }
        }
        // Rate-limit `/proc/<pid>/cwd` fallback polling to 500 ms so active output bursts
        // without OSC 7 don't run synchronous `readlink`/`stat` every 100 ms on the event loop.
        let check_cwd = now.duration_since(self.last_cwd_check) >= Duration::from_millis(500);
        if check_cwd {
            self.last_cwd_check = now;
        }
        // A daemon runs for weeks without its log being reopened, so the size limit is applied
        // here (ADR-0021). After a dispatch only: an idle daemon writes nothing.
        if let Some(log) = &self.stderr_log
            && now.duration_since(self.last_log_check) >= logs::CHECK_INTERVAL
        {
            self.last_log_check = now;
            log.maintain();
        }
        let mut sync_timed_out = Vec::new();
        let mut exited = Vec::new();
        let mut cwd_check_panes = Vec::new();
        for (&pid, pane) in &mut self.panes {
            if pane.pty.has_pending_writes() {
                let _ = pane.pty.flush_writes();
            }
            if pane
                .sync_deferred_since
                .is_some_and(|t| now.duration_since(t) >= Duration::from_millis(32))
            {
                pane.sync_deferred_since = None;
                sync_timed_out.push(pid);
            }
            if check_reap && pane.pty.child_exited() {
                exited.push(pid);
            } else if check_cwd && pane.cwd_dirty && pane.pwd.is_none() {
                pane.cwd_dirty = false;
                cwd_check_panes.push(pid);
            }
        }
        for pid in sync_timed_out {
            self.dirty_panes.insert(pid);
        }
        for pid in exited {
            // Drain any remaining bytes buffered in the PTY master before tearing down the pane,
            // and keep `dirty_panes` intact so `handle_pane_exited` flushes the final frame.
            if self.panes.contains_key(&pid) {
                let _ = self.handle_pty_readable(pid);
            }
            self.handle_pane_ended(pid);
        }
        if !cwd_check_panes.is_empty() {
            let mut changed_sessions = HashSet::new();
            for pid in cwd_check_panes {
                if let Some(sid) = self.sync_tab_name_for_pane(pid) {
                    changed_sessions.insert(sid);
                }
            }
            for sid in changed_sessions {
                self.broadcast_layout_and_frames(sid, false);
            }
        }
    }

    /// Broadcast coalesced dirty panes once per event-loop turn, applying 1-in-flight `FrameAck`
    /// backpressure and a burst frame-rate cap (the attached displays' refresh rate, or ~250 fps
    /// when unknown) so sustained PTY floods never starve VT parsing while idle panes and
    /// interactive input still flush with 0 ms delay.
    fn broadcast_dirty_panes(&mut self, now: Instant) {
        if self.dirty_panes.is_empty() {
            return;
        }
        let mut pending = std::mem::take(&mut self.dirty_scratch);
        pending.clear();
        pending.extend(self.dirty_panes.drain());
        // A client takes one frame at a time. Whichever pane waited longest is first in line for
        // it, or one that never stops printing could keep the others from ever being sent.
        pending.sort_by_key(|pid| self.panes.get(pid).and_then(|p| p.last_frame_sent_at));
        for &pid in &pending {
            let Some((sid, immediate, last_sent, settle_at, pending_since)) =
                self.panes.get(&pid).map(|p| {
                    (
                        p.session_id,
                        p.immediate_flush_requested,
                        p.last_frame_sent_at,
                        p.output_settle_at,
                        p.output_pending_since,
                    )
                })
            else {
                continue;
            };
            // Half of an update: the rest, or the end of the wait for it, queues the pane again.
            if self
                .panes
                .get(&pid)
                .is_some_and(|p| p.sync_deferred_since.is_some())
            {
                continue;
            }
            // Drop dirty/settle state for panes nobody views immediately so they never hold
            // `dirty_panes` open or wake the event loop every 500 µs.
            let Some(ViewerPacing { interval, busy }) = self.pane_viewer_pacing(pid, sid, now)
            else {
                if let Some(p) = self.panes.get_mut(&pid) {
                    p.immediate_flush_requested = false;
                    p.output_settle_at = None;
                    p.output_pending_since = None;
                }
                continue;
            };
            let burst_throttled = !immediate
                && last_sent.is_some_and(|sent_at| now.duration_since(sent_at) < interval);
            let settling =
                !immediate && output_still_settling(now, settle_at, pending_since, interval);
            if burst_throttled || settling || busy {
                // Keep dirty so the latest frame is sent once the pacing window opens / client acks.
                self.dirty_panes.insert(pid);
                continue;
            }
            self.broadcast_pane_frame(pid, FrameSnapshotMode::Dirty);
        }
        pending.clear();
        self.dirty_scratch = pending;
    }

    fn next_dispatch_timeout(&self, now: Instant) -> Duration {
        let has_pending_pty_writes = self.panes.values().any(|p| p.pty.wants_quick_flush(now));
        let has_sync_deferred = self.panes.values().any(|p| p.sync_deferred_since.is_some());
        if self.dirty_panes.is_empty() && !has_sync_deferred {
            return if has_pending_pty_writes {
                Duration::from_millis(1)
            } else {
                Duration::from_millis(50)
            };
        }
        let mut timeout = if has_pending_pty_writes {
            Duration::from_millis(1)
        } else if has_sync_deferred {
            Duration::from_millis(4)
        } else {
            Duration::from_millis(50)
        };
        for pid in &self.dirty_panes {
            let Some(pane) = self.panes.get(pid) else {
                continue;
            };
            let shown = self.is_pane_visible(pane.session_id, *pid);
            // Account for the 50 ms `in_flight_frame` watchdog on every viewer (attached or
            // `WatchPane`, ADR-0015) so a deferred dirty pane never oversleeps past it.
            for c in self.clients.values() {
                if c.views(*pid, pane.session_id, shown)
                    && let Some((_, sent_at)) = c.in_flight_frame
                {
                    let watchdog_rem = FRAME_WATCHDOG.saturating_sub(now.duration_since(sent_at));
                    // Past it, a client that still has not read the frame is waited for through
                    // its socket.
                    if !watchdog_rem.is_zero() || c.writer.is_empty() {
                        timeout = timeout.min(watchdog_rem.max(Duration::from_millis(1)));
                    }
                }
            }
            if pane.immediate_flush_requested {
                continue;
            }
            let interval = self
                .pane_viewer_pacing(*pid, pane.session_id, now)
                .map_or(BURST_FRAME_MIN_INTERVAL, |p| p.interval);
            if let Some(rem) = pane_wait_duration(
                now,
                pane.last_frame_sent_at,
                pane.output_settle_at,
                pane.output_pending_since,
                interval,
            ) {
                timeout = timeout.min(rem);
            }
        }
        timeout
    }
}

/// Whether a foreground process named `comm` is one of `programs`. A Nix `wrapProgram` binary
/// shows up as `.nvim-wrapped`, so that counts as `nvim`.
fn runs_program(comm: &str, programs: &[String]) -> bool {
    /// What Linux keeps of a process name.
    const COMM_LEN: usize = 15;
    let is = |name: &str| {
        let kept = &name.as_bytes()[..name.len().min(COMM_LEN)];
        name == comm || String::from_utf8_lossy(kept) == comm
    };
    programs
        .iter()
        .any(|p| is(p) || is(&format!(".{p}-wrapped")))
}

fn has_disallowed_control_chars(s: &str) -> bool {
    s.chars().any(|c| c.is_control())
}

/// Whether a tab or a session can have this name.
fn is_valid_name(name: &str) -> bool {
    name.len() <= 256 && !has_disallowed_control_chars(name)
}

/// Validate a session name before creating a new session.
/// Rejects empty/whitespace-only names, purely numeric names (which shadow `SessionId` lookup), and
/// what the environment of a pane or a line of a listing cannot hold.
fn validate_session_name(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("session name cannot be empty".to_string());
    }
    if !is_valid_name(name) {
        return Err("invalid session name (max 256 bytes, no control characters)".to_string());
    }
    // Most likely a flag meant for the command that names the session.
    if name.starts_with('-') {
        return Err(format!(
            "session name `{}` cannot start with `-`",
            iskra_proto::truncate_for_error(name, 64)
        ));
    }
    if name.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!(
            "session name `{}` cannot be purely numeric",
            iskra_proto::truncate_for_error(name, 64)
        ));
    }
    Ok(())
}

/// Refuse a pane directory relative to nothing the client knows: the daemon has a working
/// directory of its own.
fn check_pane_cwd(cwd: Option<&str>) -> Result<(), String> {
    match cwd {
        Some(dir) if !Path::new(dir).is_absolute() => Err(format!(
            "cwd must be an absolute path: `{}`",
            iskra_proto::truncate_for_error(dir, 64)
        )),
        _ => Ok(()),
    }
}

/// Validate an optional session root working directory.
/// Rejects NUL/control characters and relative paths; normalizes empty strings to `None`.
fn sanitize_session_cwd(cwd: Option<String>) -> Result<Option<String>, String> {
    let Some(raw) = cwd else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > 4096 || trimmed.chars().any(char::is_control) {
        return Err("invalid session cwd (max 4096 bytes, no control characters)".to_string());
    }
    if !Path::new(trimmed).is_absolute() {
        return Err(format!(
            "session cwd must be an absolute path: `{}`",
            iskra_proto::truncate_for_error(trimmed, 64)
        ));
    }
    Ok(Some(trimmed.to_string()))
}

/// Fast ESC-skipping scan for DEC Mode 2026 end (`CSI ? 2026 l`), so a self-contained synchronized
/// redraw arriving inside a single PTY read skips the 500 µs `OUTPUT_SETTLE` delay.
#[cfg(test)]
#[inline]
fn has_dec2026_end(bytes: &[u8]) -> bool {
    const SEQ: &[u8] = b"\x1b[?2026l";
    let mut i = 0;
    while let Some(rel) = bytes[i..].iter().position(|&b| b == 0x1b) {
        let pos = i + rel;
        if bytes[pos..].starts_with(SEQ) {
            return true;
        }
        i = pos + 1;
    }
    false
}

/// Extract the display name for an automatic tab from a directory path's last segment
/// (e.g. `"/home/user/workspace/iskra"` -> `"iskra"`, `"/"` -> `"/"`).
fn tab_name_from_cwd(cwd: &str) -> Option<String> {
    let trimmed = cwd.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = Path::new(trimmed);
    if let Some(name) = path.file_name() {
        let s = name.to_string_lossy();
        if !s.is_empty() {
            return Some(s.into_owned());
        }
    }
    if trimmed.starts_with('/') {
        Some("/".to_string())
    } else {
        None
    }
}

fn tune_unix_socket_buffers(fd: std::os::fd::RawFd) {
    let size: libc::c_int = 1024 * 1024;
    unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&size as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            (&size as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

/// What the daemon would otherwise take from its process environment, so that several servers
/// in one process (tests, benchmarks) don't share it.
#[derive(Debug, Clone, Default)]
pub struct ServerOptions {
    /// Shell for new panes, ahead of the config file and `$SHELL`.
    pub shell_override: Option<String>,
    /// Config file for the initial theme, scrollback limit, shell and `ClientMsg::ReloadConfig`.
    pub config_path: Option<PathBuf>,
    /// Directory scanned for Neovim sockets when opening a location in an editor. `None`
    /// disables that lookup.
    pub runtime_dir: Option<PathBuf>,
    /// Home directory used to expand `~` in editor locations.
    pub home: Option<PathBuf>,
    /// The log file this process's `stderr` is, when its starter gave it one (ADR-0021). The
    /// daemon keeps it bounded while it runs. `None`: `stderr` is left alone.
    pub stderr_log: Option<StderrLog>,
    /// The file to save the sessions in, and to restore them from. `None`: neither.
    pub saved_sessions: Option<PathBuf>,
    /// The database to keep the history of shell commands in. `None`: none is kept.
    pub history: Option<PathBuf>,
}

impl ServerOptions {
    /// `runtime_dir` from the environment and `home` from `$HOME`; no shell or config
    /// override, no log to look after, and neither sessions nor history saved.
    pub fn from_env() -> Self {
        Self {
            shell_override: None,
            config_path: None,
            runtime_dir: iskra_nvim::runtime_dir_from_env(),
            home: std::env::var_os("HOME").map(PathBuf::from),
            stderr_log: None,
            saved_sessions: None,
            history: None,
        }
    }
}

/// Bind `socket_path` (cleaning up a stale socket if no live server responds) and run the daemon
/// until `shutdown` becomes `true`, using default configuration (deterministic for tests/benchmarks).
pub fn run_server(
    socket_path: &Path,
    shutdown: Arc<AtomicBool>,
    shell_override: Option<String>,
) -> io::Result<()> {
    run_server_with_config(socket_path, shutdown, shell_override, None)
}

fn start_recorder(
    loop_handle: &LoopHandle<'static, ServerState>,
    socket: &Path,
    database: PathBuf,
    settings: Option<HistoryConfig>,
) -> io::Result<Recorder> {
    let (tx, rx) = calloop::channel::channel();
    loop_handle
        .insert_source(rx, |event, _, state: &mut ServerState| match event {
            calloop::channel::Event::Msg(FromThread::Report(report)) => {
                state.on_shell_report(report);
            }
            calloop::channel::Event::Msg(FromThread::Answer(asker, reply)) => {
                let id = asker.request;
                state.send_to_client(asker.client, &ServerMsg::Reply { id, reply });
            }
            calloop::channel::Event::Msg(FromThread::Found(asker, answer)) => {
                let id = asker.request;
                let reply = WireReply::History {
                    found: state.with_outputs(answer.found),
                    cut: answer.cut,
                };
                state.send_to_client(asker.client, &ServerMsg::Reply { id, reply });
            }
            calloop::channel::Event::Msg(FromThread::Pick(shell, search)) => {
                state.on_shell_search(shell, search);
            }
            calloop::channel::Event::Msg(FromThread::PickDropped(shell)) => {
                state.on_shell_search_dropped(shell);
            }
            calloop::channel::Event::Closed => {}
        })
        .map_err(|e| io::Error::other(e.to_string()))?;
    Recorder::start(socket, database, settings, tx)
}

/// Bind `socket_path` and run the daemon with an optional `config_path` for initial theme,
/// scrollback limit, shell, and `ClientMsg::ReloadConfig`.
pub fn run_server_with_config(
    socket_path: &Path,
    shutdown: Arc<AtomicBool>,
    shell_override: Option<String>,
    config_path: Option<PathBuf>,
) -> io::Result<()> {
    run_server_with_options(
        socket_path,
        shutdown,
        ServerOptions {
            shell_override,
            config_path,
            ..ServerOptions::from_env()
        },
    )
}

/// Bind `socket_path` and run the daemon until `shutdown` becomes `true`, with everything in
/// [`ServerOptions`] given by the caller instead of read from the process environment.
pub fn run_server_with_options(
    socket_path: &Path,
    shutdown: Arc<AtomicBool>,
    options: ServerOptions,
) -> io::Result<()> {
    if let Some(parent) = socket_path.parent() {
        iskra_proto::peer::private_dir(parent)?;
    }

    // Serialize daemon startup for `socket_path` via an exclusive non-blocking `flock` so two
    // concurrently auto-spawned servers never unlink each other's newly bound socket.
    let lock_path = PathBuf::from(format!("{}.lock", socket_path.display()));
    let lock_file = {
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
        let f = opts.open(&lock_path)?;
        let euid = iskra_os::current_uid();
        let meta = f.metadata()?;
        if !meta.file_type().is_file() || meta.uid() != euid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "socket lock {} is not a private regular file",
                    lock_path.display()
                ),
            ));
        }
        let rc = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::WouldBlock {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("iskra-server already running at {}", socket_path.display()),
                ));
            }
            return Err(err);
        }
        f
    };

    if let Ok(meta) = std::fs::symlink_metadata(socket_path) {
        if !meta.file_type().is_socket() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} is not a socket", socket_path.display()),
            ));
        }
        if UnixStream::connect(socket_path).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("iskra-server already running at {}", socket_path.display()),
            ));
        }
        let _ = std::fs::remove_file(socket_path);
    }

    let listener = UnixListener::bind(socket_path)?;
    std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;

    let mut event_loop: EventLoop<ServerState> =
        EventLoop::try_new().map_err(|e| io::Error::other(e.to_string()))?;
    let loop_handle = event_loop.handle();

    let listener = Rc::new(listener);
    let listener_source = Generic::new(Rc::clone(&listener), Interest::READ, Mode::Level);

    let _socket_guard = SocketGuard {
        path: socket_path.to_path_buf(),
        _lock_file: lock_file,
    };

    loop_handle
        .insert_source(listener_source, move |_, _, state: &mut ServerState| {
            loop {
                match listener.accept() {
                    Ok((stream, _addr)) => {
                        let _ = state.accept_client(stream);
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
            Ok(PostAction::Continue)
        })
        .map_err(|e| io::Error::other(e.to_string()))?;

    let mut state = ServerState::new(loop_handle, socket_path.to_path_buf(), options);
    // Before the first client is answered: it finds the session it attaches to.
    state.restore_sessions();

    while !shutdown.load(Ordering::Relaxed) {
        let timeout = state.next_dispatch_timeout(Instant::now());
        if let Err(e) = event_loop.dispatch(timeout, &mut state) {
            // The signal that set `shutdown` can also interrupt the wait.
            if shutdown.load(Ordering::Relaxed) {
                break;
            }
            return Err(io::Error::other(e.to_string()));
        }
        if shutdown.load(Ordering::Relaxed) {
            break;
        }
        let now = Instant::now();
        state.flush_all_ptys_and_reap(now);
        state.flush_all_clients();
        state.update_lagging_clients(now);
        state.send_due_views(now, true);
        state.broadcast_dirty_panes(now);
        state.send_due_views(now, false);
        state.send_pending_images();
        state.drop_unwritable_clients();
        state.expire_agent_sessions(now);
        state.save_sessions(now);
    }
    state.save_sessions_last();

    Ok(())
}

struct SocketGuard {
    path: PathBuf,
    _lock_file: std::fs::File,
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Byte count (for logs) and, when someone subscribes to events, the metadata of a finished turn.
fn finished_info(turn: &DoneTurn, want_meta: bool) -> (u64, Option<WireTurnMeta>) {
    (turn.meta.bytes, want_meta.then(|| turn.meta.clone()))
}

/// Mark where a turn reported over IPC starts. A TUI agent echoes the prompt near the cursor,
/// usually a few rows above it, and a hook can't know where. So look bottom-up from the cursor row
/// to the top of the active area for the prompt's first line, falling back to the cursor row.
fn mark_turn_start(term: &mut Terminal, prompt: Option<&str>) -> Option<MarkId> {
    let cursor = term.cursor_active_row()?;
    let needle: Option<String> = prompt
        .and_then(|p| p.lines().map(str::trim).find(|l| !l.is_empty()))
        .map(|l| l.chars().take(32).collect())
        .filter(|n: &String| n.chars().count() >= 3);
    if let Some(needle) = needle {
        let sb = term.scrollbar();
        let top = sb.total.saturating_sub(sb.len);
        for y in (0..=cursor).rev() {
            let row = top + u64::from(y);
            let text = term.extract_screen_range(row, 0, row, u16::MAX, ExtractMode::Line);
            if text.contains(&needle) {
                return term.mark_active_row(y);
            }
        }
    }
    term.mark_active_row(cursor)
}

type Block = (Option<(u64, u64)>, Option<String>, Option<WireTurnMeta>);

/// The OSC 133 output block or agent turn a `QueryCommandOutput` targets (see its docs).
fn resolve_block(p: &Pane, at_row: Option<u64>, yank: bool, source: WireBlockSource) -> Block {
    let term = &p.terminal;
    let command = || -> Block {
        if yank {
            match term.extract_command_output(at_row) {
                Some((sr, er, txt)) => (Some((sr, er)), Some(txt), None),
                None => (None, None, None),
            }
        } else {
            (term.command_output_range(at_row), None, None)
        }
    };
    if source == WireBlockSource::Command {
        return command();
    }
    let row_of = |m: MarkId| term.mark_row(m);
    let turns = p.turns.as_deref();
    let turn_block = |t: &DoneTurn| -> Block {
        let begin = turns.and_then(|all| all.start_row(t, row_of));
        let end = t.end.and_then(row_of);
        let range = begin.map(|b| (b, end.filter(|&e| e >= b).unwrap_or(b)));
        (
            range,
            yank.then(|| t.text.to_string()),
            Some(t.meta.clone()),
        )
    };
    let last_done = turns.and_then(|t| t.last_done());

    // The turn the query lands on, and the row its start mark is on (`None` without a mark).
    let (turn, turn_start): (Option<&DoneTurn>, Option<u64>) = match (turns, at_row) {
        (None, _) => (None, None),
        (Some(t), Some(row)) => match t.turn_at(row, row_of) {
            Some(TurnAt::Done(i, start)) => (t.done(i), Some(start)),
            // Still in progress: fall back to the previous completed turn, as an idle prompt
            // falls back to the previous command.
            Some(TurnAt::Open(start)) => (t.last_done_index().and_then(|i| t.done(i)), Some(start)),
            None => (None, None),
        },
        (Some(_), None) => (
            last_done,
            last_done.and_then(|t| t.begin.and_then(row_of).or_else(|| t.end.and_then(row_of))),
        ),
    };
    if source == WireBlockSource::Turn {
        return turn.map(turn_block).unwrap_or((None, None, None));
    }
    let Some(turn) = turn else {
        return command();
    };
    let use_turn = match at_row {
        // Whichever anchor is nearer above the row: a shell prompt or a turn start.
        // Only scan the rows strictly between `t` and `row` instead of walking all scrollback.
        Some(row) => {
            turn_start.is_some_and(|t| term.prompt_row_in_range(t.saturating_add(1), row).is_none())
        }
        // The newer of the last command output and the last turn. A turn without marks wins
        // while the pane runs a reported agent.
        None => match (turn_start, term.command_output_range(None)) {
            // A turn starting on the command's first output row (the agent's own command)
            // is the turn.
            (Some(t), Some((sr, _))) => t >= sr,
            (Some(_), None) => true,
            (None, cmd) => cmd.is_none() || p.status_store.has_app(),
        },
    };
    if use_turn {
        turn_block(turn)
    } else {
        command()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_settles_briefly_but_never_past_one_frame_interval() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let cap = ms(4);
        // Fresh output: wait for the quiet period.
        assert!(output_still_settling(
            t0,
            Some(t0 + OUTPUT_SETTLE),
            Some(t0),
            cap
        ));
        // Quiet period over.
        assert!(!output_still_settling(
            t0 + ms(1),
            Some(t0 + OUTPUT_SETTLE),
            Some(t0),
            cap
        ));
        // Output keeps trickling in (deadline keeps moving), but the cap is reached.
        let later = t0 + ms(5);
        assert!(!output_still_settling(
            later,
            Some(later + OUTPUT_SETTLE),
            Some(t0),
            cap
        ));
        // Synchronized update just ended / non-PTY dirty: no wait.
        assert!(!output_still_settling(t0, None, Some(t0), cap));
    }

    #[test]
    fn pane_wait_duration_combines_burst_and_clamped_settle() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let us = Duration::from_micros;
        let interval = ms(15);

        // Burst-throttled (14 ms left) + settling (0.5 ms left): wait full 14 ms, not 0.5 ms.
        let now = t0 + ms(1);
        assert_eq!(
            pane_wait_duration(
                now,
                Some(t0),
                Some(now + OUTPUT_SETTLE),
                Some(now),
                interval
            ),
            Some(ms(14))
        );

        // Idle pane settling near the `pending_since + interval` cap: clamp to remaining cap.
        let near_cap = t0 + ms(15) - us(120);
        assert_eq!(
            pane_wait_duration(
                near_cap,
                None,
                Some(near_cap + OUTPUT_SETTLE),
                Some(t0),
                interval
            ),
            Some(us(120))
        );

        // Neither burst-throttled nor settling -> None.
        assert_eq!(
            pane_wait_duration(t0 + ms(20), Some(t0), None, None, interval),
            None
        );
    }

    #[test]
    fn frame_interval_tracks_display_refresh() {
        assert_eq!(frame_interval_for_refresh(0), BURST_FRAME_MIN_INTERVAL);
        assert_eq!(
            frame_interval_for_refresh(60_000),
            Duration::from_micros(14_999)
        );
        assert_eq!(
            frame_interval_for_refresh(144_000),
            Duration::from_micros(6_249)
        );
        // Very fast displays never go below the original 250 fps cap...
        assert_eq!(
            frame_interval_for_refresh(500_000),
            BURST_FRAME_MIN_INTERVAL
        );
        // ...and bogus slow reports never stall a pane longer than ~30 fps.
        assert_eq!(frame_interval_for_refresh(1_000), BURST_FRAME_MAX_INTERVAL);
    }
    use crate::testing::{TestServer, frame_text};
    use iskra_proto::framing::{read_frame_blocking, write_frame_blocking};
    use iskra_proto::rows_blob::{BorrowedRun, RowBlobIter};
    use iskra_proto::{Direction, RequestId, WireKeyAction, WireKeyEvent};
    use iskra_vt::Key;
    use std::time::Instant;

    #[test]
    fn new_session_pins_size_and_hides_from_attention() {
        let srv = TestServer::start();

        let mut ctl = srv.connect();
        let new_session = |name: &str| ClientMsg::NewSession {
            name: name.to_string(),
            cols: 100,
            rows: 30,
            cwd: None,
            command: vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                "echo size=$(stty size); printf '\\033]7501;state=done\\033\\\\'; exec sleep 30"
                    .to_string(),
            ],
            pinned: true,
            hidden: true,
        };
        write_frame_blocking(&mut ctl, &new_session("harness")).unwrap();
        let pane = match read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap() {
            Some(ServerMsg::PaneCreated { pane, .. }) => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        };
        // The PTY was spawned at the requested size.
        srv.wait_capture_contains(pane, "size=30 100");

        // Same name again is refused.
        write_frame_blocking(&mut ctl, &new_session("harness")).unwrap();
        match read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap() {
            Some(ServerMsg::Error { message }) => assert!(message.contains("already exists")),
            other => panic!("expected Error, got {other:?}"),
        }

        // A GUI attaching with a different size doesn't resize a pinned session.
        let mut gui = srv.connect();
        write_frame_blocking(
            &mut gui,
            &ClientMsg::Attach {
                session: Some("harness".to_string()),
                viewport: WireViewport::for_grid(200, 50, 10, 20),
            },
        )
        .unwrap();
        match read_frame_blocking::<_, ServerMsg>(&mut gui).unwrap() {
            Some(ServerMsg::Attached { pane: p, .. }) => assert_eq!(p, pane),
            other => panic!("expected Attached, got {other:?}"),
        }

        // Overview marks it hidden at 100x30 once the program reports `done`...
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            write_frame_blocking(&mut ctl, &ClientMsg::GetOverview).unwrap();
            let Some(ServerMsg::OverviewUpdate(ov)) =
                read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap()
            else {
                panic!("expected OverviewUpdate");
            };
            let s = ov.iter().find(|s| s.name == "harness").unwrap();
            assert!(s.hidden);
            assert_eq!((s.cols, s.rows), (100, 30));
            if s.tabs[0]
                .agent
                .as_ref()
                .is_some_and(|a| a.state == iskra_proto::WireAgentState::Done)
            {
                break;
            }
            assert!(Instant::now() < deadline, "status never reached done");
            std::thread::sleep(Duration::from_millis(20));
        }
        // ...but the attention queue leaves it out.
        write_frame_blocking(&mut ctl, &ClientMsg::QueryAttention).unwrap();
        match read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap() {
            Some(ServerMsg::AttentionQueue(items)) => {
                assert!(items.iter().all(|it| it.pane != pane), "{items:?}");
            }
            other => panic!("expected AttentionQueue, got {other:?}"),
        }
    }

    #[test]
    fn a_paste_is_written_whole_or_not_at_all() {
        let srv = TestServer::start();
        let mut c = srv.connect();
        let mut ask = |msg: &ClientMsg| {
            write_frame_blocking(&mut c, msg).unwrap();
            read_frame_blocking::<_, ServerMsg>(&mut c).unwrap()
        };
        let created = ask(&ClientMsg::NewSession {
            name: "work".to_string(),
            cols: 80,
            rows: 24,
            cwd: None,
            command: vec!["cat".to_string()],
            pinned: false,
            hidden: false,
        });
        let Some(ServerMsg::PaneCreated { pane, .. }) = created else {
            panic!("expected PaneCreated, got {created:?}");
        };
        let refused = ask(&ClientMsg::Paste {
            pane,
            text: "x".repeat(17 * 1024 * 1024),
        });
        assert_eq!(
            refused,
            Some(ServerMsg::Error {
                message: format!("pane {} input buffer is full", pane.0),
            })
        );
        write_frame_blocking(
            &mut c,
            &ClientMsg::Paste {
                pane,
                text: "short\r".to_string(),
            },
        )
        .unwrap();
        let screen = srv.wait_capture_contains(pane, "short");
        assert!(!screen.contains('x'), "{screen}");
    }

    #[test]
    fn detach_and_reattach_preserves_terminal_state() {
        let srv = TestServer::start();

        let mut c1 = srv.connect();
        write_frame_blocking(
            &mut c1,
            &ClientMsg::Attach {
                session: Some("work".to_string()),
                viewport: WireViewport::for_grid(80, 24, 10, 20),
            },
        )
        .unwrap();
        let pane_id = match read_frame_blocking::<_, ServerMsg>(&mut c1).unwrap() {
            Some(ServerMsg::Attached { pane, .. }) => pane,
            other => panic!("expected Attached, got {other:?}"),
        };

        write_frame_blocking(
            &mut c1,
            &ClientMsg::Paste {
                pane: pane_id,
                text: "echo slice1_ok".to_string(),
            },
        )
        .unwrap();
        write_frame_blocking(
            &mut c1,
            &ClientMsg::KeyInput {
                pane: pane_id,
                event: WireKeyEvent {
                    action: WireKeyAction::Press,
                    key: Key::Enter as i32,
                    mods: 0,
                    consumed_mods: 0,
                    composing: false,
                    utf8: None,
                    unshifted_codepoint: 0,
                },
            },
        )
        .unwrap();

        srv.wait_capture_contains(pane_id, "slice1_ok");

        write_frame_blocking(&mut c1, &ClientMsg::Detach).unwrap();
        drop(c1);

        let mut c2 = srv.connect();
        write_frame_blocking(
            &mut c2,
            &ClientMsg::Attach {
                session: Some("work".to_string()),
                viewport: WireViewport::for_grid(80, 24, 10, 20),
            },
        )
        .unwrap();
        match read_frame_blocking::<_, ServerMsg>(&mut c2).unwrap() {
            Some(ServerMsg::Attached {
                pane, session_name, ..
            }) => {
                assert_eq!(pane, pane_id);
                assert_eq!(session_name, "work");
            }
            other => panic!("expected Attached, got {other:?}"),
        }
        // Next message is LayoutUpdate, followed by full FrameUpdate.
        let layout = match read_frame_blocking::<_, ServerMsg>(&mut c2).unwrap() {
            Some(ServerMsg::LayoutUpdate(l)) => l,
            other => panic!("expected LayoutUpdate, got {other:?}"),
        };
        assert_eq!(layout.panes.len(), 1);
        match read_frame_blocking::<_, ServerMsg>(&mut c2).unwrap() {
            Some(ServerMsg::FrameUpdate(upd)) => {
                assert!(upd.full);
                assert!(frame_text(&upd).contains("slice1_ok"));
            }
            other => panic!("expected FrameUpdate, got {other:?}"),
        }
    }

    #[test]
    fn send_text_bracketed_follows_dec_2004() {
        let srv = TestServer::start();
        let mut ctl = srv.connect();
        let mut spawn = |name: &str, script: &str| -> PaneId {
            write_frame_blocking(
                &mut ctl,
                &ClientMsg::NewSession {
                    name: name.to_string(),
                    cols: 80,
                    rows: 24,
                    cwd: None,
                    command: vec!["/bin/sh".into(), "-c".into(), script.into()],
                    pinned: true,
                    hidden: true,
                },
            )
            .unwrap();
            match read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap() {
                Some(ServerMsg::PaneCreated { pane, .. }) => pane,
                other => panic!("expected PaneCreated, got {other:?}"),
            }
        };
        let with_2004 = spawn("on", "printf '\\033[?2004h'; echo ready; exec cat -v");
        let without = spawn("off", "echo ready; exec cat -v");
        srv.wait_capture_contains(with_2004, "ready");
        srv.wait_capture_contains(without, "ready");

        let mut ctl = srv.connect();
        // `require_bracketed: true` refuses panes without DEC 2004 instead of executing raw lines.
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::SendText {
                pane: without,
                text: "echo nope\n".to_string(),
                refuse_if_waiting: true,
                bracketed: true,
                require_bracketed: true,
                require_agent: false,
            },
        )
        .unwrap();
        assert!(matches!(
            read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap(),
            Some(ServerMsg::SendRefused { pane, reason })
                if pane == without && reason == "bracketed_paste_disabled"
        ));

        for (pane, require_bracketed) in [(with_2004, true), (without, false)] {
            write_frame_blocking(
                &mut ctl,
                &ClientMsg::SendText {
                    pane,
                    text: "hi\n".to_string(),
                    refuse_if_waiting: true,
                    bracketed: true,
                    require_bracketed,
                    require_agent: false,
                },
            )
            .unwrap();
            assert_eq!(
                read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap(),
                Some(ServerMsg::Ok)
            );
        }
        let on = srv.wait_capture_contains(with_2004, "201~");
        assert!(on.contains("[200~hi"), "{on}");
        // Without DEC 2004 the paste arrives as plain text, followed by an Enter we add.
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::SendText {
                pane: without,
                text: "\n".to_string(),
                refuse_if_waiting: false,
                bracketed: false,
                require_bracketed: false,
                require_agent: false,
            },
        )
        .unwrap();
        let _ = read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap();
        let off = srv.wait_capture_contains(without, "hi");
        assert!(!off.contains("200~"), "{off}");
    }

    #[test]
    fn split_routes_focus_events_and_broadcasts_layout() {
        let srv = TestServer::start();

        let mut ctl = srv.connect();
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::Attach {
                session: Some("dev".to_string()),
                viewport: WireViewport::for_grid(100, 40, 10, 20),
            },
        )
        .unwrap();
        let pane1 = match read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap() {
            Some(ServerMsg::Attached { pane, .. }) => pane,
            other => panic!("expected Attached, got {other:?}"),
        };

        // Enable DEC focus reporting (mode 1004) in pane 1 and echo raw stdin via `cat -v`
        // so FocusLost (`^[[O`) and FocusGained (`^[[I`) become visible in the pane!
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::SendText {
                pane: pane1,
                text: "printf '\\033[?1004h'; cat -v\n".to_string(),
                refuse_if_waiting: false,
                bracketed: false,
                require_bracketed: false,
                require_agent: false,
            },
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(120));

        // Split horizontally → pane2 takes focus, so pane1 must receive FocusLost (`^[[O`).
        let mut c2 = srv.connect();
        write_frame_blocking(
            &mut c2,
            &ClientMsg::SplitPane {
                session: Some("dev".to_string()),
                pane: Some(pane1),
                axis: SplitAxis::Horizontal,
                ratio: 0.5,
                cwd: None,
                command: None,
                focus: true,
            },
        )
        .unwrap();
        let pane2 = match read_frame_blocking::<_, ServerMsg>(&mut c2).unwrap() {
            Some(ServerMsg::PaneCreated { pane, .. }) => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        };
        assert_ne!(pane1, pane2);

        // Verify layout has 2 side-by-side panes (50 + 50 cols of 10 px) and pane2 is focused.
        write_frame_blocking(
            &mut c2,
            &ClientMsg::GetLayout {
                session: Some("dev".to_string()),
            },
        )
        .unwrap();
        let layout = match read_frame_blocking::<_, ServerMsg>(&mut c2).unwrap() {
            Some(ServerMsg::LayoutUpdate(l)) => l,
            other => panic!("expected LayoutUpdate, got {other:?}"),
        };
        assert_eq!(layout.panes.len(), 2);
        assert_eq!(layout.focused_pane, pane2);
        assert_eq!(layout.panes[0].cols, 50);
        assert_eq!(layout.panes[1].area.x, 500);
        assert_eq!(layout.panes[1].cols, 50);

        // Pane 1 must have received FocusLost (`^[[O`).
        srv.wait_capture_contains(pane1, "^[[O");

        // Move focus Left back to pane 1 → pane 1 must receive FocusGained (`^[[I`).
        write_frame_blocking(
            &mut c2,
            &ClientMsg::FocusDirection {
                session: Some("dev".to_string()),
                dir: Direction::Left,
                passthrough: None,
            },
        )
        .unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut c2).unwrap(),
            Some(ServerMsg::FocusMoved {
                moved: true,
                pane: pane1,
                forwarded: false,
            })
        );
        srv.wait_capture_contains(pane1, "^[[I");
    }

    #[test]
    fn a_located_path_says_whether_it_is_a_directory() {
        let srv = TestServer::start();
        let root = srv.dir().join("located");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(root.join("log-10:30:05"), "x\n").unwrap();
        let root = root.canonicalize().unwrap().to_string_lossy().into_owned();
        let mut ctl = srv.connect();
        let mut rpc = |msg: ClientMsg| {
            write_frame_blocking(&mut ctl, &msg).unwrap();
            read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap()
        };
        let pane = match rpc(ClientMsg::NewSession {
            name: "loc".into(),
            cols: 80,
            rows: 24,
            cwd: Some(root.clone()),
            command: Vec::new(),
            pinned: false,
            hidden: true,
        }) {
            Some(ServerMsg::PaneCreated { pane, .. }) => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        };
        let mut locate = |location: &str| match rpc(ClientMsg::Request {
            id: RequestId(7),
            request: WireRequest::LocatePath {
                pane,
                location: location.to_string(),
            },
        }) {
            Some(ServerMsg::Reply { id, reply }) => {
                assert_eq!(id, RequestId(7));
                reply
            }
            other => panic!("expected a reply, got {other:?}"),
        };
        assert_eq!(
            locate("./src"),
            WireReply::Located {
                path: format!("{root}/src"),
                line: 0,
                col: 0,
                is_dir: true,
            }
        );
        assert_eq!(
            locate("src/main.rs:3:2"),
            WireReply::Located {
                path: format!("{root}/src/main.rs"),
                line: 3,
                col: 2,
                is_dir: false,
            }
        );
        assert!(matches!(locate("src/nope.rs"), WireReply::Error { .. }));
        // A name that reads like a location.
        assert_eq!(
            locate("log-10:30:05"),
            WireReply::Located {
                path: format!("{root}/log-10:30:05"),
                line: 0,
                col: 0,
                is_dir: false,
            }
        );
    }

    #[test]
    fn a_hinted_directory_is_only_entered_at_a_shell_prompt() {
        let srv = TestServer::start();
        let mut ctl = srv.connect();
        let mut rpc = |msg: ClientMsg| {
            write_frame_blocking(&mut ctl, &msg).unwrap();
            read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap()
        };
        let shell = match rpc(ClientMsg::NewSession {
            name: "cd".into(),
            cols: 100,
            rows: 30,
            cwd: None,
            command: Vec::new(),
            pinned: false,
            hidden: true,
        }) {
            Some(ServerMsg::PaneCreated { pane, .. }) => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        };
        // A pane started with a command: `cat` is its first process, as a shell would be.
        let program = match rpc(ClientMsg::SplitPane {
            session: Some("cd".into()),
            pane: Some(shell),
            axis: SplitAxis::Horizontal,
            ratio: 0.5,
            cwd: None,
            command: Some(vec!["cat".into()]),
            focus: false,
        }) {
            Some(ServerMsg::PaneCreated { pane, .. }) => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        };
        // A directory neither pane starts in, by the path `/proc` gives a process that is there.
        let dir = srv.dir().join("entered");
        std::fs::create_dir(&dir).unwrap();
        let dir = dir.canonicalize().unwrap().to_string_lossy().into_owned();
        /// Poll the session's layout until `pane` is as `ready` wants it.
        fn wait_pane(
            rpc: &mut dyn FnMut(ClientMsg) -> Option<ServerMsg>,
            what: &str,
            pane: PaneId,
            ready: impl Fn(&PanePlacement) -> bool,
        ) {
            crate::testing::wait_until(what, || {
                match rpc(ClientMsg::GetLayout {
                    session: Some("cd".into()),
                }) {
                    Some(ServerMsg::LayoutUpdate(l)) => l
                        .panes
                        .iter()
                        .any(|p| p.pane == pane && ready(p))
                        .then_some(()),
                    other => panic!("expected LayoutUpdate, got {other:?}"),
                }
            });
        }
        let open_dir_in = |rpc: &mut dyn FnMut(ClientMsg) -> Option<ServerMsg>, cd_pane| match rpc(
            ClientMsg::Request {
                id: RequestId(1),
                request: WireRequest::OpenInEditor {
                    pane: shell,
                    path: dir.clone(),
                    line: 0,
                    col: 0,
                    cd_pane,
                },
            },
        ) {
            Some(ServerMsg::Reply {
                reply: WireReply::OpenResult(outcome),
                ..
            }) => outcome,
            other => panic!("expected OpenResult, got {other:?}"),
        };

        assert_eq!(
            open_dir_in(&mut rpc, program),
            WireOpenOutcome::ShellBusy,
            "a program a pane was started with is not a shell prompt"
        );
        // Until the pane's child has become the shell there is no prompt to type at.
        wait_pane(&mut rpc, "the shell to start", shell, |p| {
            p.process.as_deref() == Some("sh")
        });
        assert_eq!(
            open_dir_in(&mut rpc, shell),
            WireOpenOutcome::ChangedDir(shell)
        );
        // The shell went there. What it echoes is not looked at: the line wraps in a narrow pane.
        wait_pane(&mut rpc, "the shell to enter the directory", shell, |p| {
            p.cwd.as_deref() == Some(dir.as_str())
        });

        // The shell replaces itself with `cat`: same process, no longer a shell.
        let mut typist = srv.connect();
        let mut half_typed = |text: &str| {
            let request = WireRequest::SendText {
                pane: shell,
                text: text.into(),
                refuse_if_waiting: false,
                bracketed: false,
                require_bracketed: false,
                require_agent: false,
            };
            let id = RequestId(1);
            write_frame_blocking(&mut typist, &ClientMsg::Request { id, request }).unwrap();
            assert!(matches!(
                read_frame_blocking::<_, ServerMsg>(&mut typist).unwrap(),
                Some(ServerMsg::Reply {
                    reply: WireReply::Ok,
                    ..
                })
            ));
        };
        half_typed("echo ");
        assert_eq!(
            open_dir_in(&mut rpc, shell),
            WireOpenOutcome::ShellBusy,
            "Enter would run what is on the line"
        );
        half_typed("\x03");
        assert_eq!(
            open_dir_in(&mut rpc, shell),
            WireOpenOutcome::ChangedDir(shell)
        );
        half_typed("exec cat");
        write_frame_blocking(
            &mut typist,
            &ClientMsg::KeyInput {
                pane: shell,
                event: WireKeyEvent {
                    action: WireKeyAction::Press,
                    key: Key::Enter as i32,
                    mods: 0,
                    consumed_mods: 0,
                    composing: false,
                    utf8: None,
                    unshifted_codepoint: 0,
                },
            },
        )
        .unwrap();
        wait_pane(&mut rpc, "the shell to become cat", shell, |p| {
            p.process.as_deref() == Some("cat")
        });
        assert_eq!(open_dir_in(&mut rpc, shell), WireOpenOutcome::ShellBusy);
    }

    #[test]
    fn focus_and_resize_keys_pass_through_to_a_listed_program() {
        let srv = TestServer::start();
        let mut ctl = srv.connect();
        let mut rpc = |msg: ClientMsg| {
            write_frame_blocking(&mut ctl, &msg).unwrap();
            read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap()
        };
        let left = match rpc(ClientMsg::NewSession {
            name: "pt".into(),
            cols: 100,
            rows: 30,
            cwd: None,
            command: Vec::new(),
            pinned: false,
            hidden: true,
        }) {
            Some(ServerMsg::PaneCreated { pane, .. }) => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        };
        // The focused right pane runs `cat -v` under a process named like a Nix `wrapProgram`
        // binary (`.cat-wrapped`); the tty echoes a key written to it as `^[[…`.
        let wrapped = crate::testing::program_named(srv.dir(), ".cat-wrapped");
        let right = match rpc(ClientMsg::SplitPane {
            session: Some("pt".into()),
            pane: Some(left),
            axis: SplitAxis::Horizontal,
            ratio: 0.5,
            cwd: None,
            command: Some(vec![
                wrapped.to_string_lossy().into_owned(),
                "-c".into(),
                "echo ready; cat -v; :".into(),
            ]),
            focus: true,
        }) {
            Some(ServerMsg::PaneCreated { pane, .. }) => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        };
        let key = |mods: iskra_vt::Mods| WireKeyEvent {
            action: WireKeyAction::Press,
            key: Key::ArrowLeft as i32,
            mods: mods.0,
            consumed_mods: 0,
            composing: false,
            utf8: None,
            unshifted_codepoint: 0,
        };
        let passthrough = |mods, programs: &[&str]| {
            Some(WirePassthrough {
                key: key(mods),
                programs: programs.iter().map(|p| p.to_string()).collect(),
            })
        };
        let widths =
            |rpc: &mut dyn FnMut(ClientMsg) -> Option<ServerMsg>| match rpc(ClientMsg::GetLayout {
                session: Some("pt".into()),
            }) {
                Some(ServerMsg::LayoutUpdate(l)) => (
                    l.focused_pane,
                    l.panes.iter().map(|p| p.cols).collect::<Vec<_>>(),
                ),
                other => panic!("expected LayoutUpdate, got {other:?}"),
            };
        srv.wait_capture_contains(right, "ready");
        let before = widths(&mut rpc);
        assert_eq!(before.0, right);

        // `cat` is listed: Alt+Left goes to it and focus stays.
        assert_eq!(
            rpc(ClientMsg::FocusDirection {
                session: Some("pt".into()),
                dir: Direction::Left,
                passthrough: passthrough(iskra_vt::Mods::ALT, &["nvim", "cat"]),
            }),
            Some(ServerMsg::FocusMoved {
                moved: false,
                pane: right,
                forwarded: true,
            })
        );
        srv.wait_capture_contains(right, "^[[1;3D");

        // Ctrl+Left goes to it too, and the panes keep their size.
        assert_eq!(
            rpc(ClientMsg::ResizePane {
                session: Some("pt".into()),
                pane: None,
                dir: Direction::Left,
                delta: 0.05,
                passthrough: passthrough(iskra_vt::Mods::CTRL, &["cat"]),
            }),
            Some(ServerMsg::Ok)
        );
        srv.wait_capture_contains(right, "^[[1;5D");
        assert_eq!(widths(&mut rpc), before);

        // Not listed: iskra moves focus as usual.
        assert_eq!(
            rpc(ClientMsg::FocusDirection {
                session: Some("pt".into()),
                dir: Direction::Left,
                passthrough: passthrough(iskra_vt::Mods::ALT, &["nvim"]),
            }),
            Some(ServerMsg::FocusMoved {
                moved: true,
                pane: left,
                forwarded: false,
            })
        );
    }

    #[test]
    fn keys_pass_through_to_a_listed_program_with_a_long_name() {
        let srv = TestServer::start();
        let mut ctl = srv.connect();
        for name in ["lazygit", "editor-with-a-long-name"] {
            for file in [name.to_string(), format!(".{name}-wrapped")] {
                let program = crate::testing::program_named(srv.dir(), &file);
                let session = file.trim_start_matches('.').to_string();
                let created = rpc(
                    &mut ctl,
                    &ClientMsg::NewSession {
                        name: session.clone(),
                        cols: 80,
                        rows: 24,
                        cwd: None,
                        command: vec![
                            program.display().to_string(),
                            "-c".into(),
                            "echo ready; cat -v; :".into(),
                        ],
                        pinned: false,
                        hidden: true,
                    },
                );
                let ServerMsg::PaneCreated { pane, .. } = created else {
                    panic!("expected PaneCreated, got {created:?}");
                };
                srv.wait_capture_contains(pane, "ready");
                let moved = rpc(
                    &mut ctl,
                    &ClientMsg::FocusDirection {
                        session: Some(session),
                        dir: Direction::Left,
                        passthrough: Some(WirePassthrough {
                            key: WireKeyEvent {
                                action: WireKeyAction::Press,
                                key: Key::ArrowLeft as i32,
                                mods: iskra_vt::Mods::ALT.0,
                                consumed_mods: 0,
                                composing: false,
                                utf8: None,
                                unshifted_codepoint: 0,
                            },
                            programs: vec![name.to_string()],
                        }),
                    },
                );
                let forwarded = ServerMsg::FocusMoved {
                    moved: false,
                    pane,
                    forwarded: true,
                };
                assert_eq!(moved, forwarded, "{file}");
            }
        }
    }

    #[test]
    fn env_vars_and_floating_popup_lifecycle() {
        let srv = TestServer::start();

        let mut ctl = srv.connect();
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::Attach {
                session: Some("envtest".to_string()),
                viewport: WireViewport::for_grid(100, 40, 10, 20),
            },
        )
        .unwrap();
        let (tab1, pane1) = match read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap() {
            Some(ServerMsg::Attached { tab, pane, .. }) => (tab, pane),
            other => panic!("expected Attached, got {other:?}"),
        };

        // Verify ISKRA_* env vars are present inside the spawned shell.
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::SendText {
                pane: pane1,
                text: "echo ENV:$ISKRA_SESSION:$ISKRA_TAB:$ISKRA_PANE\n".to_string(),
                refuse_if_waiting: false,
                bracketed: false,
                require_bracketed: false,
                require_agent: false,
            },
        )
        .unwrap();
        let expected = format!("ENV:envtest:{}:{}", tab1.0, pane1.0);
        srv.wait_capture_contains(pane1, &expected);

        // Open a floating popup running a shell, verify layout & focus, then close it.
        let mut c2 = srv.connect();
        write_frame_blocking(
            &mut c2,
            &ClientMsg::OpenPopup {
                session: Some("envtest".to_string()),
                width_pct: 80,
                height_pct: 70,
                cwd: None,
                command: None,
            },
        )
        .unwrap();
        let popup_pane = match read_frame_blocking::<_, ServerMsg>(&mut c2).unwrap() {
            Some(ServerMsg::PaneCreated { pane, .. }) => pane,
            other => panic!("expected PaneCreated for popup, got {other:?}"),
        };

        write_frame_blocking(
            &mut c2,
            &ClientMsg::GetLayout {
                session: Some("envtest".to_string()),
            },
        )
        .unwrap();
        let layout = match read_frame_blocking::<_, ServerMsg>(&mut c2).unwrap() {
            Some(ServerMsg::LayoutUpdate(l)) => l,
            other => panic!("expected LayoutUpdate, got {other:?}"),
        };
        assert_eq!(layout.focused_pane, popup_pane);
        assert_eq!(layout.panes.len(), 2);
        assert!(layout.panes[1].floating);
        assert_eq!(layout.panes[1].cols, 80);
        assert_eq!(layout.panes[1].rows, 28);

        // Close popup → focus returns to pane1.
        write_frame_blocking(
            &mut c2,
            &ClientMsg::ClosePopup {
                session: Some("envtest".to_string()),
            },
        )
        .unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut c2).unwrap(),
            Some(ServerMsg::Ok)
        );

        write_frame_blocking(
            &mut c2,
            &ClientMsg::GetLayout {
                session: Some("envtest".to_string()),
            },
        )
        .unwrap();
        let after = match read_frame_blocking::<_, ServerMsg>(&mut c2).unwrap() {
            Some(ServerMsg::LayoutUpdate(l)) => l,
            other => panic!("expected LayoutUpdate, got {other:?}"),
        };
        assert_eq!(after.focused_pane, pane1);
        assert_eq!(after.panes.len(), 1);
        assert!(!after.panes[0].floating);
    }

    #[test]
    fn sparse_stable_tab_slots_preserve_order_and_numbers() {
        let srv = TestServer::start_with_config("[terminal]\nrenumber_tabs = false\n");

        let mut ctl = srv.connect();
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::Attach {
                session: Some("sparse".to_string()),
                viewport: WireViewport::for_grid(80, 24, 10, 20),
            },
        )
        .unwrap();
        match read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap() {
            Some(ServerMsg::Attached { .. }) => {}
            other => panic!("expected Attached, got {other:?}"),
        }

        let mut c2 = srv.connect();
        let get_slots = |conn: &mut UnixStream| -> (Vec<usize>, usize) {
            write_frame_blocking(
                conn,
                &ClientMsg::GetLayout {
                    session: Some("sparse".to_string()),
                },
            )
            .unwrap();
            match read_frame_blocking::<_, ServerMsg>(conn).unwrap() {
                Some(ServerMsg::LayoutUpdate(l)) => {
                    let active = l.tabs.iter().find(|t| t.active).unwrap().index;
                    let slots = l.tabs.iter().map(|t| t.index).collect();
                    (slots, active)
                }
                other => panic!("expected LayoutUpdate, got {other:?}"),
            }
        };

        assert_eq!(get_slots(&mut c2), (vec![1], 1));

        // Open slot 5 directly -> only [1, 5] exist, active = 5.
        write_frame_blocking(
            &mut c2,
            &ClientMsg::SelectTab {
                session: Some("sparse".to_string()),
                index: 5,
                create_if_missing: true,
            },
        )
        .unwrap();
        match read_frame_blocking::<_, ServerMsg>(&mut c2).unwrap() {
            Some(ServerMsg::PaneCreated { .. }) => {}
            other => panic!("expected PaneCreated, got {other:?}"),
        }
        assert_eq!(get_slots(&mut c2), (vec![1, 5], 5));

        // Open slot 2 -> inserted in sorted order between 1 and 5: [1, 2, 5].
        write_frame_blocking(
            &mut c2,
            &ClientMsg::SelectTab {
                session: Some("sparse".to_string()),
                index: 2,
                create_if_missing: true,
            },
        )
        .unwrap();
        let pane_slot_2 = match read_frame_blocking::<_, ServerMsg>(&mut c2).unwrap() {
            Some(ServerMsg::PaneCreated { pane, .. }) => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        };
        assert_eq!(get_slots(&mut c2), (vec![1, 2, 5], 2));

        // Open slot 10 (`Ctrl+Alt+0`) -> [1, 2, 5, 10].
        write_frame_blocking(
            &mut c2,
            &ClientMsg::SelectTab {
                session: Some("sparse".to_string()),
                index: 10,
                create_if_missing: true,
            },
        )
        .unwrap();
        match read_frame_blocking::<_, ServerMsg>(&mut c2).unwrap() {
            Some(ServerMsg::PaneCreated { .. }) => {}
            other => panic!("expected PaneCreated, got {other:?}"),
        }
        assert_eq!(get_slots(&mut c2), (vec![1, 2, 5, 10], 10));

        // Close slot 2 -> slots 5 and 10 keep their numbers, and active stays 10!
        write_frame_blocking(
            &mut c2,
            &ClientMsg::ClosePane {
                session: Some("sparse".to_string()),
                pane: Some(pane_slot_2),
            },
        )
        .unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut c2).unwrap(),
            Some(ServerMsg::Ok)
        );
        assert_eq!(get_slots(&mut c2), (vec![1, 5, 10], 10));

        // `NewTab` without an explicit slot fills the lowest free slot (2).
        write_frame_blocking(
            &mut c2,
            &ClientMsg::NewTab {
                session: Some("sparse".to_string()),
                name: None,
                cwd: None,
                command: None,
                focus: true,
            },
        )
        .unwrap();
        match read_frame_blocking::<_, ServerMsg>(&mut c2).unwrap() {
            Some(ServerMsg::PaneCreated { .. }) => {}
            other => panic!("expected PaneCreated, got {other:?}"),
        }
        assert_eq!(get_slots(&mut c2), (vec![1, 2, 5, 10], 2));
    }

    #[test]
    fn closing_a_tab_renumbers_the_tabs_left_unless_turned_off() {
        let srv = TestServer::start();
        let session = || Some("renum".to_string());

        let mut gui = srv.connect();
        assert!(matches!(
            rpc(
                &mut gui,
                &ClientMsg::Attach {
                    session: session(),
                    viewport: WireViewport::for_grid(80, 24, 10, 20),
                },
            ),
            ServerMsg::Attached { .. }
        ));
        let mut sub = srv.connect();
        assert_eq!(
            rpc(
                &mut sub,
                &ClientMsg::SubscribeEvents {
                    enabled: true,
                    session: None,
                    filters: vec!["tab.moved".to_string()],
                },
            ),
            ServerMsg::Ok
        );
        let mut moved = move || match read_frame_blocking::<_, ServerMsg>(&mut sub).unwrap() {
            Some(ServerMsg::Event(ev)) => match ev.kind {
                WireEventKind::TabMoved {
                    tab,
                    old_slot,
                    new_slot,
                } => (tab, old_slot, new_slot),
                other => panic!("expected TabMoved, got {other:?}"),
            },
            other => panic!("expected an event, got {other:?}"),
        };

        let mut ctl = srv.connect();
        // Every tab's id and slot, in order, and the active tab's slot.
        let tabs = |conn: &mut UnixStream| -> (Vec<(TabId, usize)>, usize) {
            match rpc(conn, &ClientMsg::GetLayout { session: session() }) {
                ServerMsg::LayoutUpdate(l) => (
                    l.tabs.iter().map(|t| (t.id, t.index)).collect(),
                    l.tabs.iter().find(|t| t.active).unwrap().index,
                ),
                other => panic!("expected LayoutUpdate, got {other:?}"),
            }
        };
        let open_slot = |conn: &mut UnixStream, index: usize| -> PaneId {
            match rpc(
                conn,
                &ClientMsg::SelectTab {
                    session: session(),
                    index,
                    create_if_missing: true,
                },
            ) {
                ServerMsg::PaneCreated { pane, .. } => pane,
                other => panic!("expected PaneCreated, got {other:?}"),
            }
        };
        let close = |conn: &mut UnixStream, pane: PaneId| {
            assert_eq!(
                rpc(
                    conn,
                    &ClientMsg::ClosePane {
                        session: session(),
                        pane: Some(pane),
                    },
                ),
                ServerMsg::Ok
            );
        };
        let renumber = |conn: &mut UnixStream, on: bool| {
            let mut cfg = Config::default();
            cfg.terminal.renumber_tabs = on;
            assert_eq!(
                rpc(
                    conn,
                    &ClientMsg::ApplyServerConfig {
                        config: cfg.server_settings().to_wire(),
                        announce: false,
                    },
                ),
                ServerMsg::Ok
            );
        };

        // Tabs 1, 2, 5 and 10, with 10 on screen.
        let pane_2 = open_slot(&mut ctl, 2);
        open_slot(&mut ctl, 5);
        let pane_10 = open_slot(&mut ctl, 10);
        let (before, active) = tabs(&mut ctl);
        let [first, _, fifth, tenth] = before[..] else {
            panic!("expected four tabs, got {before:?}");
        };
        assert_eq!(
            (before.iter().map(|t| t.1).collect::<Vec<_>>(), active),
            (vec![1, 2, 5, 10], 10)
        );

        // Closing 2 leaves 1, 2, 3: the same tabs in the same order, the same one on screen.
        close(&mut ctl, pane_2);
        assert_eq!(
            tabs(&mut ctl),
            (vec![(first.0, 1), (fifth.0, 2), (tenth.0, 3)], 3)
        );
        assert_eq!(moved(), (fifth.0, 5, 2));
        assert_eq!(moved(), (tenth.0, 10, 3));

        // A tab that takes the slot of another swaps with it, and both are told of.
        for (tab, from, to, other) in [(tenth.0, 3, 1, first.0), (first.0, 3, 1, tenth.0)] {
            let swap = ClientMsg::MoveTab {
                session: session(),
                tab,
                new_slot: to,
            };
            assert_eq!(rpc(&mut ctl, &swap), ServerMsg::Ok);
            assert_eq!(moved(), (tab, from, to));
            assert_eq!(moved(), (other, to, from));
        }

        // Turned off, a closed tab leaves its gap.
        renumber(&mut ctl, false);
        let pane_4 = open_slot(&mut ctl, 4);
        open_slot(&mut ctl, 7);
        close(&mut ctl, pane_4);
        let slots =
            |conn: &mut UnixStream| -> Vec<usize> { tabs(conn).0.iter().map(|t| t.1).collect() };
        assert_eq!(slots(&mut ctl), vec![1, 2, 3, 7]);

        // Turned on again, the next close takes the gaps out.
        renumber(&mut ctl, true);
        close(&mut ctl, pane_10);
        assert_eq!(slots(&mut ctl), vec![1, 2, 3]);
        let (tab, old_slot, new_slot) = moved();
        assert_eq!((old_slot, new_slot), (7, 3));
        assert_ne!(tab, tenth.0);
    }

    /// Wait until the server says that `pane` is in `dir`. Until its program is known to run, a pane
    /// is where it was to start, and a process another test forks at the same time can hold that
    /// back.
    fn wait_cwd(ctl: &mut UnixStream, pane: PaneId, dir: &str) {
        crate::testing::wait_until("the pane's directory", || {
            let ServerMsg::OverviewUpdate(sessions) = rpc(ctl, &ClientMsg::GetOverview) else {
                return None;
            };
            let mut panes = sessions.iter().flat_map(|s| &s.tabs).flat_map(|t| &t.panes);
            let pane = panes.find(|p| p.id == pane)?;
            (pane.cwd.as_deref() == Some(dir)).then_some(())
        });
    }

    #[test]
    fn zoom_cwd_inheritance_and_sgr_mouse_work() {
        let srv = TestServer::start();

        let mut ctl = srv.connect();
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::Attach {
                session: Some("ux".to_string()),
                viewport: WireViewport::for_grid(100, 40, 10, 20),
            },
        )
        .unwrap();
        let pane1 = match read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap() {
            Some(ServerMsg::Attached { pane, .. }) => pane,
            other => panic!("expected Attached, got {other:?}"),
        };

        // Change working directory in pane1 to `/tmp`, verify inherited CWD on split!
        // Use `printf 'CD_%s\n' DONE` so the marker cannot match the echoed input line before `cd` runs.
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::SendText {
                pane: pane1,
                text: "cd /tmp && printf 'CD_%s\\n' DONE\n".to_string(),
                refuse_if_waiting: false,
                bracketed: false,
                require_bracketed: false,
                require_agent: false,
            },
        )
        .unwrap();
        srv.wait_capture_contains(pane1, "CD_DONE");

        let mut c2 = srv.connect();
        // A link to `/private/tmp` on macOS.
        let tmp = std::fs::canonicalize("/tmp").unwrap();
        wait_cwd(&mut c2, pane1, tmp.to_str().unwrap());
        write_frame_blocking(
            &mut c2,
            &ClientMsg::SplitPane {
                session: Some("ux".to_string()),
                pane: Some(pane1),
                axis: SplitAxis::Horizontal,
                ratio: 0.5,
                cwd: None,
                command: None,
                focus: true,
            },
        )
        .unwrap();
        let pane2 = match read_frame_blocking::<_, ServerMsg>(&mut c2).unwrap() {
            Some(ServerMsg::PaneCreated { pane, .. }) => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        };

        write_frame_blocking(
            &mut c2,
            &ClientMsg::SendText {
                pane: pane2,
                text: "pwd\n".to_string(),
                refuse_if_waiting: false,
                bracketed: false,
                require_bracketed: false,
                require_agent: false,
            },
        )
        .unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut c2).unwrap(),
            Some(ServerMsg::Ok)
        );
        srv.wait_capture_contains(pane2, "/tmp");

        // ToggleZoom -> pane2 takes the full 100x40 viewport!
        write_frame_blocking(
            &mut c2,
            &ClientMsg::ToggleZoom {
                session: Some("ux".to_string()),
            },
        )
        .unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut c2).unwrap(),
            Some(ServerMsg::Ok)
        );
        write_frame_blocking(
            &mut c2,
            &ClientMsg::GetLayout {
                session: Some("ux".to_string()),
            },
        )
        .unwrap();
        let zoomed = match read_frame_blocking::<_, ServerMsg>(&mut c2).unwrap() {
            Some(ServerMsg::LayoutUpdate(l)) => l,
            other => panic!("expected LayoutUpdate, got {other:?}"),
        };
        assert!(zoomed.zoomed);
        assert_eq!(zoomed.panes.len(), 1);
        assert_eq!(zoomed.panes[0].pane, pane2);
        assert_eq!(zoomed.panes[0].cols, 100);
        assert_eq!(zoomed.panes[0].rows, 40);

        // ToggleZoom again -> restores both panes at 50 cols each.
        write_frame_blocking(
            &mut c2,
            &ClientMsg::ToggleZoom {
                session: Some("ux".to_string()),
            },
        )
        .unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut c2).unwrap(),
            Some(ServerMsg::Ok)
        );
        write_frame_blocking(
            &mut c2,
            &ClientMsg::GetLayout {
                session: Some("ux".to_string()),
            },
        )
        .unwrap();
        let unzoomed = match read_frame_blocking::<_, ServerMsg>(&mut c2).unwrap() {
            Some(ServerMsg::LayoutUpdate(l)) => l,
            other => panic!("expected LayoutUpdate, got {other:?}"),
        };
        assert!(!unzoomed.zoomed);
        assert_eq!(unzoomed.panes.len(), 2);

        // Enable SGR mouse reporting in pane2 and verify MouseInput encodes `\x1b[<0;2;3M`.
        write_frame_blocking(
            &mut c2,
            &ClientMsg::SendText {
                pane: pane2,
                text: "printf '\\033[?1000h\\033[?1006h'; stty raw -echo; cat -v\n".to_string(),
                refuse_if_waiting: false,
                bracketed: false,
                require_bracketed: false,
                require_agent: false,
            },
        )
        .unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut c2).unwrap(),
            Some(ServerMsg::Ok)
        );
        std::thread::sleep(Duration::from_millis(120));
        write_frame_blocking(
            &mut c2,
            &ClientMsg::MouseInput {
                pane: pane2,
                event: iskra_proto::WireMouseEvent {
                    action: iskra_proto::WireMouseAction::Press,
                    button: Some(iskra_proto::WireMouseButton::Left),
                    mods: 0,
                    x_px: 15.0,
                    y_px: 45.0,
                    any_button_pressed: true,
                },
            },
        )
        .unwrap();
        srv.wait_capture_contains(pane2, "^[[<0;2;3M");
    }

    #[test]
    fn a_tab_switched_to_comes_with_its_contents() {
        let srv = TestServer::start();
        let mut ctl = srv.connect();
        let quiet = || Some(vec!["sleep".to_string(), "600".to_string()]);
        for tab in 0..2 {
            let msg = if tab == 0 {
                ClientMsg::NewSession {
                    name: "tabs".to_string(),
                    cols: 80,
                    rows: 24,
                    cwd: None,
                    command: quiet().unwrap(),
                    pinned: false,
                    hidden: false,
                }
            } else {
                ClientMsg::NewTab {
                    session: Some("tabs".to_string()),
                    name: None,
                    cwd: None,
                    command: quiet(),
                    focus: true,
                }
            };
            assert!(matches!(rpc(&mut ctl, &msg), ServerMsg::PaneCreated { .. }));
        }
        let mut window = srv.connect();
        let attach = ClientMsg::Attach {
            session: Some("tabs".to_string()),
            viewport: WireViewport::for_grid(80, 24, 10, 20),
        };
        write_frame_blocking(&mut window, &attach).unwrap();
        // What one read finds, as a window's loop does.
        let mut read_once = || {
            let mut buf = vec![0; 1 << 20];
            let n = std::io::Read::read(&mut window, &mut buf).unwrap();
            let mut rest = &buf[..n];
            let mut msgs = Vec::new();
            while let Ok(Some(msg)) = read_frame_blocking::<_, ServerMsg>(&mut rest) {
                msgs.push(msg);
            }
            msgs
        };
        let is_frame = |m: &ServerMsg| matches!(m, ServerMsg::FrameUpdate(_));
        while !read_once().iter().any(is_frame) {}
        for switch in 0..40 {
            let select = ClientMsg::SelectTab {
                session: Some("tabs".to_string()),
                index: switch % 2 + 1,
                create_if_missing: false,
            };
            // The answer is left for later: the window has to read as soon as there is something.
            write_frame_blocking(&mut ctl, &select).unwrap();
            let msgs = loop {
                let msgs = read_once();
                if msgs.iter().any(|m| matches!(m, ServerMsg::LayoutUpdate(_))) {
                    break msgs;
                }
            };
            assert!(msgs.iter().any(is_frame), "switch {switch}: {msgs:?}");
            let done: Option<ServerMsg> = read_frame_blocking(&mut ctl).unwrap();
            assert_eq!(done, Some(ServerMsg::Ok));
        }
    }

    #[test]
    fn swap_panes_by_id_and_equalize() {
        let srv = TestServer::start();

        let mut ctl = srv.connect();
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::Attach {
                session: Some("sw".to_string()),
                viewport: WireViewport::for_grid(120, 40, 10, 20),
            },
        )
        .unwrap();
        let pane1 = match read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap() {
            Some(ServerMsg::Attached { pane, .. }) => pane,
            other => panic!("expected Attached, got {other:?}"),
        };

        let mut c2 = srv.connect();
        let mut rpc = |msg: ClientMsg| -> ServerMsg {
            write_frame_blocking(&mut c2, &msg).unwrap();
            read_frame_blocking::<_, ServerMsg>(&mut c2)
                .unwrap()
                .unwrap()
        };
        let split = |rpc: &mut dyn FnMut(ClientMsg) -> ServerMsg, target: PaneId| match rpc(
            ClientMsg::SplitPane {
                session: Some("sw".to_string()),
                pane: Some(target),
                axis: SplitAxis::Horizontal,
                ratio: 0.5,
                cwd: None,
                command: None,
                focus: false,
            },
        ) {
            ServerMsg::PaneCreated { pane, .. } => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        };
        // `1 | 2 | 3` with widths 60 / 30 / 30 columns of 10 px.
        let pane2 = split(&mut rpc, pane1);
        let pane3 = split(&mut rpc, pane2);
        let layout = |rpc: &mut dyn FnMut(ClientMsg) -> ServerMsg| -> Vec<(PaneId, u32, u16)> {
            match rpc(ClientMsg::GetLayout {
                session: Some("sw".to_string()),
            }) {
                ServerMsg::LayoutUpdate(l) => {
                    l.panes.iter().map(|p| (p.pane, p.area.x, p.cols)).collect()
                }
                other => panic!("expected LayoutUpdate, got {other:?}"),
            }
        };
        assert_eq!(
            layout(&mut rpc),
            vec![(pane1, 0, 60), (pane2, 600, 30), (pane3, 900, 30)]
        );

        // Non-adjacent swap: pane3 takes pane1's slot (and size) and vice versa.
        assert_eq!(
            rpc(ClientMsg::SwapPanes { a: pane1, b: pane3 }),
            ServerMsg::Ok
        );
        assert_eq!(
            layout(&mut rpc),
            vec![(pane3, 0, 60), (pane2, 600, 30), (pane1, 900, 30)]
        );

        assert_eq!(
            rpc(ClientMsg::EqualizePanes {
                session: Some("sw".to_string()),
                tab: None,
            }),
            ServerMsg::Ok
        );
        assert_eq!(
            layout(&mut rpc),
            vec![(pane3, 0, 40), (pane2, 400, 40), (pane1, 800, 40)]
        );

        // Unknown pane: refused, layout untouched.
        assert!(matches!(
            rpc(ClientMsg::SwapPanes {
                a: pane1,
                b: PaneId(9999),
            }),
            ServerMsg::Error { .. }
        ));

        // MovePane: dock pane1 underneath pane2 (`3 | (2 / 1)`), then span pane1 along the bottom.
        assert_eq!(
            rpc(ClientMsg::MovePane {
                pane: pane1,
                place: WirePanePlace::Beside {
                    target: pane2,
                    side: iskra_proto::Direction::Down,
                },
            }),
            ServerMsg::Ok
        );
        let rects = match rpc(ClientMsg::GetLayout {
            session: Some("sw".to_string()),
        }) {
            ServerMsg::LayoutUpdate(l) => l
                .panes
                .iter()
                .map(|p| (p.pane, p.area.x, p.area.y, p.area.w, p.area.h))
                .collect::<Vec<_>>(),
            other => panic!("expected LayoutUpdate, got {other:?}"),
        };
        assert_eq!(rects.len(), 3);
        let p2 = rects.iter().find(|r| r.0 == pane2).unwrap();
        let p1 = rects.iter().find(|r| r.0 == pane1).unwrap();
        assert_eq!(p1.1, p2.1);
        assert_eq!(p1.2, p2.2 + p2.4);

        assert_eq!(
            rpc(ClientMsg::MovePane {
                pane: pane1,
                place: WirePanePlace::Edge {
                    side: iskra_proto::Direction::Down,
                },
            }),
            ServerMsg::Ok
        );
        let after_edge = match rpc(ClientMsg::GetLayout {
            session: Some("sw".to_string()),
        }) {
            ServerMsg::LayoutUpdate(l) => l.panes,
            other => panic!("expected LayoutUpdate, got {other:?}"),
        };
        let bottom = after_edge.iter().find(|p| p.pane == pane1).unwrap();
        assert_eq!(bottom.area.x, 0);
        assert_eq!(bottom.area.w, 1200);
        assert_eq!(bottom.area.y, 400);

        // Moving onto self or an unknown pane is refused.
        assert!(matches!(
            rpc(ClientMsg::MovePane {
                pane: pane1,
                place: WirePanePlace::Beside {
                    target: pane1,
                    side: iskra_proto::Direction::Left,
                },
            }),
            ServerMsg::Error { .. }
        ));
    }

    #[test]
    fn osc_events_and_hyperlink_query_flow_over_ipc() {
        let srv = TestServer::start();

        let mut gui = srv.connect();
        write_frame_blocking(
            &mut gui,
            &ClientMsg::Attach {
                session: Some("osc".to_string()),
                viewport: WireViewport::for_grid(80, 24, 10, 20),
            },
        )
        .unwrap();
        let pane = match read_frame_blocking::<_, ServerMsg>(&mut gui).unwrap() {
            Some(ServerMsg::Attached { pane, .. }) => pane,
            other => panic!("expected Attached, got {other:?}"),
        };

        // Emit OSC 52 ("iskra-osc52" = aXNrcmEtb3NjNTI=), OSC 777 notification, OSC 9;4 progress,
        // and an OSC 8 hyperlink on row 0 after clearing the screen.
        let mut ctl = srv.connect();
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::SendText {
                pane,
                text: concat!(
                    "printf '\\033[2J\\033[H",
                    "\\033]52;c;aXNrcmEtb3NjNTI=\\007",
                    "\\033]777;notify;build;ok\\007",
                    "\\033]9;4;1;75\\007",
                    "\\033]8;;https://nixos.org\\007NIXOS\\033]8;;\\007'\n",
                )
                .to_string(),
                refuse_if_waiting: false,
                bracketed: false,
                require_bracketed: false,
                require_agent: false,
            },
        )
        .unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap(),
            Some(ServerMsg::Ok)
        );

        let mut got_clip = false;
        let mut got_notif = false;
        let mut got_prog = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while !(got_clip && got_notif && got_prog) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for OSC events (clip={got_clip}, notif={got_notif}, prog={got_prog})"
            );
            match read_frame_blocking::<_, ServerMsg>(&mut gui).unwrap() {
                Some(ServerMsg::ClipboardSet { text, .. }) if text == "iskra-osc52" => {
                    got_clip = true;
                }
                Some(ServerMsg::DesktopNotification { title, body, .. })
                    if title == "build" && body == "ok" =>
                {
                    got_notif = true;
                }
                Some(ServerMsg::ProgressReport {
                    state: iskra_proto::WireProgressState::Set,
                    progress: Some(75),
                    ..
                }) => {
                    got_prog = true;
                }
                Some(_) => {}
                None => panic!("server disconnected unexpectedly"),
            }
        }

        // Wait until the OSC 8 hyperlink text is visible, then query row 0 col 1 via IPC.
        srv.wait_capture_contains(pane, "NIXOS");
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::QueryHyperlink {
                pane,
                row: 0,
                col: 1,
                open: true,
            },
        )
        .unwrap();
        match read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap() {
            Some(ServerMsg::HyperlinkUri {
                uri, open: true, ..
            }) => {
                assert_eq!(uri.as_deref(), Some("https://nixos.org"));
            }
            other => panic!("expected HyperlinkUri, got {other:?}"),
        }
    }

    /// Read until a `FrameUpdate` for `pane` whose placements reference `image_id`,
    /// asserting the matching `ImageData` arrived on the stream first.
    fn wait_image_frame(stream: &mut UnixStream, pane: PaneId, image_id: u32) -> u64 {
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut delivered: Option<u64> = None;
        loop {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for image {image_id} frame"
            );
            match read_frame_blocking::<_, ServerMsg>(stream).unwrap() {
                Some(ServerMsg::ImageData(c)) if c.pane == pane && c.image_id == image_id => {
                    assert_eq!(c.width, 2);
                    assert_eq!(c.format, iskra_proto::WireImageFormat::Rgba);
                    assert_eq!(c.bytes.len(), 16);
                    delivered = Some(c.generation);
                }
                Some(ServerMsg::FrameUpdate(upd)) if upd.pane == pane => {
                    let Some(p) = upd
                        .placements
                        .as_ref()
                        .and_then(|ps| ps.iter().find(|p| p.image_id == image_id))
                    else {
                        continue;
                    };
                    assert_eq!(
                        delivered,
                        Some(p.image_generation),
                        "ImageData must precede the FrameUpdate that references it"
                    );
                    write_frame_blocking(stream, &ClientMsg::FrameAck { seq: upd.seq }).unwrap();
                    return p.image_generation;
                }
                Some(ServerMsg::FrameUpdate(upd)) => {
                    write_frame_blocking(stream, &ClientMsg::FrameAck { seq: upd.seq }).unwrap();
                }
                Some(_) => {}
                None => panic!("server disconnected unexpectedly"),
            }
        }
    }

    #[test]
    fn kitty_images_are_delivered_before_frames_and_to_late_clients() {
        let srv = TestServer::start();

        let attach = |name: &str| {
            let mut gui = srv.connect();
            write_frame_blocking(
                &mut gui,
                &ClientMsg::Attach {
                    session: Some(name.to_string()),
                    viewport: WireViewport::for_grid(80, 24, 10, 20),
                },
            )
            .unwrap();
            let pane = match read_frame_blocking::<_, ServerMsg>(&mut gui).unwrap() {
                Some(ServerMsg::Attached { pane, .. }) => pane,
                other => panic!("expected Attached, got {other:?}"),
            };
            (gui, pane)
        };
        let (mut gui_a, pane) = attach("kitty");

        // 2x2 RGBA image id 77, transmitted and placed by a real PTY child.
        let mut ctl = srv.connect();
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::SendText {
                pane,
                text:
                    "printf '\\033_Ga=T,f=32,s=2,v=2,i=77,q=2;/wAA/wD/AP8AAP//////gA==\\033\\\\'\n"
                        .to_string(),
                refuse_if_waiting: false,
                bracketed: false,
                require_bracketed: false,
                require_agent: false,
            },
        )
        .unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap(),
            Some(ServerMsg::Ok)
        );
        let generation_a = wait_image_frame(&mut gui_a, pane, 77);

        // A second client attaching later receives the stored image with its first full frame.
        let (mut gui_b, pane_b) = attach("kitty");
        assert_eq!(pane_b, pane);
        assert_eq!(wait_image_frame(&mut gui_b, pane, 77), generation_a);
    }

    /// Read until the first `ImageData` chunk of `image_id`, acknowledging frames on the way.
    fn wait_image_chunk(stream: &mut UnixStream, image_id: u32) -> iskra_proto::WireImageChunk {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for image {image_id}"
            );
            match read_frame_blocking::<_, ServerMsg>(stream).unwrap() {
                Some(ServerMsg::ImageData(c)) if c.image_id == image_id => return c,
                Some(ServerMsg::FrameUpdate(upd)) => {
                    write_frame_blocking(stream, &ClientMsg::FrameAck { seq: upd.seq }).unwrap();
                }
                Some(_) => {}
                None => panic!("server disconnected unexpectedly"),
            }
        }
    }

    #[test]
    fn each_client_gets_image_chunks_in_the_encoding_it_asked_for() {
        let srv = TestServer::start();
        let attach = |encoding: Option<iskra_proto::WireImageEncoding>| {
            let mut gui = srv.connect();
            if let Some(encoding) = encoding {
                write_frame_blocking(&mut gui, &ClientMsg::SetImageEncoding { encoding }).unwrap();
            }
            write_frame_blocking(
                &mut gui,
                &ClientMsg::Attach {
                    session: Some("pixels".to_string()),
                    viewport: WireViewport::for_grid(80, 24, 10, 20),
                },
            )
            .unwrap();
            let pane = match read_frame_blocking::<_, ServerMsg>(&mut gui).unwrap() {
                Some(ServerMsg::Attached { pane, .. }) => pane,
                other => panic!("expected Attached, got {other:?}"),
            };
            (gui, pane)
        };
        let (mut remote, pane) = attach(Some(iskra_proto::WireImageEncoding::Zstd));
        let (mut local, _) = attach(None);

        // A 64x64 transparent image (16 KiB of zero bytes, base64 `AAAA...`), sent in 4096-byte
        // chunks by a real PTY child.
        let payload = format!("{}AA==", "AAAA".repeat(16384 / 3));
        let mut apc = String::new();
        let parts: Vec<&str> = payload
            .as_bytes()
            .chunks(4096)
            .map(|c| std::str::from_utf8(c).unwrap())
            .collect();
        for (i, part) in parts.iter().enumerate() {
            let more = u8::from(i + 1 < parts.len());
            let ctrl = if i == 0 {
                format!("a=T,f=32,s=64,v=64,i=88,q=2,m={more}")
            } else {
                format!("m={more}")
            };
            apc.push_str(&format!("\x1b_G{ctrl};{part}\x1b\\"));
        }
        let file = srv.dir().join("image.apc");
        std::fs::write(&file, apc).unwrap();
        let mut ctl = srv.connect();
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::SendText {
                pane,
                text: format!("cat '{}'\n", file.display()),
                refuse_if_waiting: false,
                bracketed: false,
                require_bracketed: false,
                require_agent: false,
            },
        )
        .unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap(),
            Some(ServerMsg::Ok)
        );

        let zstd = wait_image_chunk(&mut remote, 88);
        assert_eq!(zstd.encoding, iskra_proto::WireImageEncoding::Zstd);
        assert!(
            zstd.bytes.len() < 100,
            "16 KiB of zeros compress to {}",
            zstd.bytes.len()
        );
        assert_eq!(
            zstd::bulk::decompress(&zstd.bytes, 16384).unwrap(),
            vec![0u8; 16384]
        );
        let raw = wait_image_chunk(&mut local, 88);
        assert_eq!(raw.encoding, iskra_proto::WireImageEncoding::Raw);
        assert_eq!(raw.bytes, vec![0u8; 16384]);
        assert_eq!((raw.total_len, raw.offset), (zstd.total_len, zstd.offset));
    }

    #[test]
    fn a_window_finds_the_settings_of_a_config_that_changed_while_none_was_open() {
        let srv = TestServer::start_with_config("[theme]\nname = \"tokyo-night\"\n");
        let background = |identify: bool| {
            let mut gui = srv.connect();
            if identify {
                write_frame_blocking(&mut gui, &ClientMsg::IdentifyWindow).unwrap();
            }
            let attach = ClientMsg::Attach {
                session: Some("cfg".to_string()),
                viewport: WireViewport::for_grid(60, 16, 10, 20),
            };
            write_frame_blocking(&mut gui, &attach).unwrap();
            loop {
                match read_frame_blocking(&mut gui).unwrap() {
                    Some(ServerMsg::FrameUpdate(upd)) => return upd.default_bg,
                    Some(_) => {}
                    None => panic!("server disconnected unexpectedly"),
                }
            }
        };
        let nord = iskra_config::ThemePalette::nord().background;
        assert_ne!(background(true), nord);
        std::fs::write(srv.config_path(), "[theme]\nname = \"nord\"\n").unwrap();
        assert_eq!(background(true), nord);

        // `iskra theme <name>` lasts: the file says nothing new.
        let mut ctl = srv.connect();
        let gruvbox = iskra_config::ThemePalette::gruvbox_dark();
        let set = ClientMsg::SetTheme {
            session: None,
            theme: Some(gruvbox.to_wire()),
        };
        write_frame_blocking(&mut ctl, &set).unwrap();
        assert_eq!(read_frame_blocking(&mut ctl).unwrap(), Some(ServerMsg::Ok));
        assert_eq!(background(true), gruvbox.background);
        // So do the settings when the file is broken, or gone.
        std::fs::write(srv.config_path(), "[theme\n").unwrap();
        assert_eq!(background(true), gruvbox.background);
        std::fs::remove_file(srv.config_path()).unwrap();
        assert_eq!(background(true), gruvbox.background);
    }

    #[test]
    fn a_config_toml_that_replaced_a_config_lua_is_reloaded() {
        let srv = TestServer::start_with_lua_config("return {}\n");
        let reload = || {
            let mut ctl = srv.connect();
            write_frame_blocking(&mut ctl, &ClientMsg::ReloadConfig).unwrap();
            read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap()
        };
        std::fs::write(srv.config_path(), "").unwrap();
        assert!(
            matches!(reload(), Some(ServerMsg::Error { .. })),
            "Lua is in use"
        );
        std::fs::remove_file(srv.lua_config_path()).unwrap();
        assert_eq!(reload(), Some(ServerMsg::Ok));
    }

    #[test]
    fn live_set_theme_and_reload_config_update_attached_clients() {
        let srv = TestServer::start_with_config("[theme]\nname = \"tokyo-night\"\n");
        let cfg_path = srv.config_path();

        let mut gui = srv.connect();
        write_frame_blocking(
            &mut gui,
            &ClientMsg::Attach {
                session: Some("cfg".to_string()),
                viewport: WireViewport::for_grid(60, 16, 10, 20),
            },
        )
        .unwrap();

        // Expect initial frame to use Tokyo Night background (#1a1b26).
        let tokyo_bg = iskra_config::ThemePalette::tokyo_night().background;
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_tokyo = false;
        while !saw_tokyo {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for tokyo-night frame"
            );
            if let Some(ServerMsg::FrameUpdate(upd)) = read_frame_blocking(&mut gui).unwrap()
                && upd.default_bg == tokyo_bg
            {
                saw_tokyo = true;
            }
        }

        // Update config.toml to Nord (#2e3440) and trigger ReloadConfig from a control client.
        std::fs::write(&cfg_path, "[theme]\nname = \"nord\"\n").unwrap();
        let mut ctl = srv.connect();
        write_frame_blocking(&mut ctl, &ClientMsg::ReloadConfig).unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap(),
            Some(ServerMsg::Ok)
        );

        let nord_bg = iskra_config::ThemePalette::nord().background;
        let mut saw_nord = false;
        let mut saw_reloaded = false;
        let deadline2 = Instant::now() + Duration::from_secs(3);
        while !(saw_nord && saw_reloaded) {
            assert!(
                Instant::now() < deadline2,
                "timed out waiting for reload (nord={saw_nord}, reloaded={saw_reloaded})"
            );
            match read_frame_blocking::<_, ServerMsg>(&mut gui).unwrap() {
                Some(ServerMsg::FrameUpdate(upd)) if upd.default_bg == nord_bg => {
                    saw_nord = true;
                }
                Some(ServerMsg::ConfigReloaded) => {
                    saw_reloaded = true;
                }
                Some(_) => {}
                None => panic!("server disconnected unexpectedly"),
            }
        }
    }

    #[test]
    fn a_lua_config_reaches_the_daemon_only_through_a_client() {
        let srv = TestServer::start_with_lua_config("return { theme = { name = \"nord\" } }");
        let mut gui = srv.connect();
        write_frame_blocking(
            &mut gui,
            &ClientMsg::Attach {
                session: Some("lua".to_string()),
                viewport: WireViewport::for_grid(60, 16, 10, 20),
            },
        )
        .unwrap();
        // Read until a frame in `bg`, returning whether `ConfigReloaded` came before it.
        let wait_bg = |gui: &mut UnixStream, bg: iskra_proto::WireRgb| {
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut reloaded = false;
            loop {
                assert!(Instant::now() < deadline, "timed out waiting for {bg:?}");
                match read_frame_blocking::<_, ServerMsg>(gui).unwrap() {
                    Some(ServerMsg::FrameUpdate(upd)) if upd.default_bg == bg => return reloaded,
                    Some(ServerMsg::ConfigReloaded) => reloaded = true,
                    Some(_) => {}
                    None => panic!("server disconnected"),
                }
            }
        };
        // The daemon never runs the file: it starts with the default theme.
        wait_bg(&mut gui, iskra_config::ThemePalette::kanagawa().background);

        let mut ctl = srv.connect();
        assert!(
            matches!(
                rpc(&mut ctl, &ClientMsg::ReloadConfig),
                ServerMsg::Error { message } if message.contains("Lua config")
            ),
            "a Lua config cannot be reloaded by the daemon"
        );

        let (nord, _) = iskra_config::Config::parse_toml("[theme]\nname = \"nord\"\n").unwrap();
        let apply = |cfg: &iskra_config::Config, announce: bool| ClientMsg::ApplyServerConfig {
            config: cfg.server_settings().to_wire(),
            announce,
        };
        assert_eq!(rpc(&mut ctl, &apply(&nord, false)), ServerMsg::Ok);
        assert!(!wait_bg(&mut gui, nord.theme.background));

        let (tokyo, _) =
            iskra_config::Config::parse_toml("[theme]\nname = \"tokyo-night\"\n").unwrap();
        assert_eq!(rpc(&mut ctl, &apply(&tokyo, true)), ServerMsg::Ok);
        assert!(
            !wait_bg(&mut gui, tokyo.theme.background),
            "the earlier, unannounced apply told nobody to reload"
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for ConfigReloaded"
            );
            if let Some(ServerMsg::ConfigReloaded) = read_frame_blocking(&mut gui).unwrap() {
                break;
            }
        }
    }

    #[test]
    fn per_session_set_theme_isolates_sessions_and_osc11_replies() {
        let srv = TestServer::start();
        let attach = |name: &str| {
            let mut gui = srv.connect();
            write_frame_blocking(
                &mut gui,
                &ClientMsg::Attach {
                    session: Some(name.to_string()),
                    viewport: WireViewport::for_grid(60, 12, 10, 20),
                },
            )
            .unwrap();
            let pane = match read_frame_blocking::<_, ServerMsg>(&mut gui).unwrap() {
                Some(ServerMsg::Attached { pane, .. }) => pane,
                other => panic!("expected Attached, got {other:?}"),
            };
            (gui, pane)
        };
        let wait_bg = |gui: &mut UnixStream, bg: iskra_proto::WireRgb| {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                assert!(Instant::now() < deadline, "timed out waiting for {bg:?}");
                if let Some(ServerMsg::FrameUpdate(upd)) = read_frame_blocking(gui).unwrap()
                    && upd.default_bg == bg
                {
                    return;
                }
            }
        };

        let kanagawa = iskra_config::ThemePalette::kanagawa();
        let nord = iskra_config::ThemePalette::nord();
        let nord_wire = iskra_proto::WireTheme {
            foreground: nord.foreground,
            background: nord.background,
            cursor: nord.cursor,
            ansi_16: nord.ansi_16,
        };

        let (mut gui_a, pane_a) = attach("a");
        let (mut gui_b, pane_b) = attach("b");
        wait_bg(&mut gui_a, kanagawa.background);
        wait_bg(&mut gui_b, kanagawa.background);

        let mut ctl = srv.connect();
        assert_eq!(
            rpc(
                &mut ctl,
                &ClientMsg::SetTheme {
                    session: Some("a".to_string()),
                    theme: Some(nord_wire.clone()),
                }
            ),
            ServerMsg::Ok
        );
        wait_bg(&mut gui_a, nord.background);

        // OSC 11 background queries reflect each session's own theme.
        let query_osc11 = |ctl: &mut UnixStream, pane: PaneId, tag: &str| {
            let cmd = format!(
                "stty -echo raw; printf '\\033]11;?\\033\\\\'; dd bs=1 count=24 2>/dev/null | od -An -tx1; stty sane; printf '%s\\n' '{tag}'\n"
            );
            assert_eq!(
                rpc(
                    ctl,
                    &ClientMsg::SendText {
                        pane,
                        text: cmd,
                        refuse_if_waiting: false,
                        bracketed: false,
                        require_bracketed: false,
                        require_agent: false,
                    }
                ),
                ServerMsg::Ok
            );
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                assert!(Instant::now() < deadline, "timed out waiting for {tag}");
                if let ServerMsg::CapturedText { text, .. } =
                    rpc(ctl, &ClientMsg::CapturePane { pane, lines: None })
                    && text.lines().any(|l| l.trim() == tag)
                {
                    return text;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
        };
        // Nord bg = #2e3440 -> "2e2e/3434/4040" (hex: 32 65 32 65 ...)
        // Kanagawa bg = #1f1f28 -> "1f1f/1f1f/2828" (hex: 31 66 31 66 ...)
        let out_a = query_osc11(&mut ctl, pane_a, "OSC11_A_DONE");
        let out_b = query_osc11(&mut ctl, pane_b, "OSC11_B_DONE");
        assert!(out_a.contains("32 65 32 65"), "session a not nord: {out_a}");
        assert!(
            out_b.contains("31 66 31 66"),
            "session b not kanagawa: {out_b}"
        );

        // A new tab in session `a` inherits its override.
        let ServerMsg::PaneCreated { pane: new_pane, .. } = rpc(
            &mut ctl,
            &ClientMsg::NewTab {
                session: Some("a".to_string()),
                name: None,
                cwd: None,
                command: None,
                focus: true,
            },
        ) else {
            panic!("expected PaneCreated");
        };
        assert_ne!(new_pane, pane_a);
        wait_bg(&mut gui_a, nord.background);

        // Clearing session `a`'s override returns it to the daemon's default theme.
        assert_eq!(
            rpc(
                &mut ctl,
                &ClientMsg::SetTheme {
                    session: Some("a".to_string()),
                    theme: None,
                }
            ),
            ServerMsg::Ok
        );
        wait_bg(&mut gui_a, kanagawa.background);

        // So does clearing every override at once, for the panes that are open already.
        for (session, theme, background) in [
            (Some("a".to_string()), Some(nord_wire), nord.background),
            (None, None, kanagawa.background),
        ] {
            assert_eq!(
                rpc(&mut ctl, &ClientMsg::SetTheme { session, theme }),
                ServerMsg::Ok
            );
            wait_bg(&mut gui_a, background);
        }
    }

    #[test]
    fn a_wait_can_ignore_the_state_the_agent_is_in_already() {
        let srv = TestServer::start();
        let mut ctl = srv.connect();
        fn rpc(stream: &mut UnixStream, msg: &ClientMsg) -> ServerMsg {
            write_frame_blocking(stream, msg).unwrap();
            read_frame_blocking::<_, ServerMsg>(stream)
                .unwrap()
                .unwrap()
        }
        let ServerMsg::PaneCreated { pane, .. } = rpc(
            &mut ctl,
            &ClientMsg::NewSession {
                name: "agent".to_string(),
                cols: 80,
                rows: 24,
                cwd: None,
                command: Vec::new(),
                pinned: false,
                hidden: false,
            },
        ) else {
            panic!("expected PaneCreated");
        };
        let report = |ctl: &mut UnixStream, state, message: &str| {
            let reply = rpc(
                ctl,
                &ClientMsg::SetAgentStatus {
                    pane,
                    id: None,
                    state: Some(state),
                    kind: None,
                    progress: None,
                    app: Some("codex".to_string()),
                    title: None,
                    message: message.to_string(),
                },
            );
            assert_eq!(reply, ServerMsg::Ok);
        };
        let wait = |newer_than_ms| ClientMsg::WaitForStatus {
            targets: vec![pane],
            states: vec![WireAgentState::Done],
            stalled: false,
            any: false,
            newer_than_ms,
        };
        report(&mut ctl, WireAgentState::Done, "first");
        let mut waiter = srv.connect();
        let ServerMsg::WaitResult { matched, .. } = rpc(&mut waiter, &wait(None)) else {
            panic!("expected WaitResult");
        };
        let seen = matched[0].1.updated_at_ms;

        write_frame_blocking(&mut waiter, &wait(Some(seen))).unwrap();
        // Handled in order on one loop: the wait is registered once this is answered.
        write_frame_blocking(&mut waiter, &ClientMsg::ListSessions).unwrap();
        let next = read_frame_blocking::<_, ServerMsg>(&mut waiter).unwrap();
        assert!(matches!(next, Some(ServerMsg::Sessions(_))), "{next:?}");
        report(&mut ctl, WireAgentState::Working, "");
        report(&mut ctl, WireAgentState::Done, "second");
        match read_frame_blocking::<_, ServerMsg>(&mut waiter).unwrap() {
            Some(ServerMsg::WaitResult { matched, .. }) => {
                assert_eq!(matched[0].1.message, "second");
            }
            other => panic!("expected WaitResult, got {other:?}"),
        }
    }

    #[test]
    fn scrollback_search_scroll_to_row_and_extract_range_roundtrip() {
        let srv = TestServer::start();
        let mut gui = srv.connect();
        write_frame_blocking(
            &mut gui,
            &ClientMsg::Attach {
                session: Some("search-test".to_string()),
                viewport: WireViewport::for_grid(60, 6, 10, 20),
            },
        )
        .unwrap();
        let pane = match read_frame_blocking::<_, ServerMsg>(&mut gui).unwrap() {
            Some(ServerMsg::Attached { pane, .. }) => pane,
            other => panic!("expected Attached, got {other:?}"),
        };

        // Emit 20 numbered lines with a distinctive needle early in scrollback.
        // Split the marker & needle strings so the echoed shell command line doesn't match them.
        write_frame_blocking(
            &mut gui,
            &ClientMsg::SendText {
                pane,
                text: "i=1; while [ $i -le 20 ]; do printf 'ITEM_%02d %s_tok\\n' \"$i\" needle; i=$((i+1)); done; printf 'DONE_%s\\n' MARKER\n".to_string(),
                refuse_if_waiting: false,
                bracketed: false,
                require_bracketed: false,
                require_agent: false,
            },
        )
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(4);
        let mut last_sb;
        loop {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for DONE_MARKER"
            );
            if let Some(ServerMsg::FrameUpdate(upd)) = read_frame_blocking(&mut gui).unwrap() {
                last_sb = upd.scrollbar;
                let seq = upd.seq;
                write_frame_blocking(&mut gui, &ClientMsg::FrameAck { seq }).unwrap();
                if frame_text(&upd).contains("DONE_MARKER") {
                    break;
                }
            }
        }
        assert!(
            last_sb.total >= 20,
            "expected scrollback total >= 20, got {last_sb:?}"
        );

        // Query full scrollback via SearchScrollback.
        let mut ctl = srv.connect();
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::SearchScrollback {
                pane,
                query: "needle_tok".to_string(),
                case_sensitive: None,
                around: (0, 0),
            },
        )
        .unwrap();
        let matches = match read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap() {
            Some(ServerMsg::SearchResults {
                pane: p,
                query,
                matches,
                truncated,
            }) => {
                assert_eq!(p, pane);
                assert_eq!(query, "needle_tok");
                assert!(!truncated);
                matches
            }
            other => panic!("expected SearchResults, got {other:?}"),
        };
        assert!(
            matches.len() >= 20,
            "expected >= 20 scrollback matches, got {}",
            matches.len()
        );

        // Extract a range spanning 3 lines early in scrollback.
        let first_row = matches[0].row;
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::ExtractRange {
                pane,
                start_row: first_row,
                start_col: 0,
                end_row: first_row + 2,
                end_col: 0,
                mode: iskra_proto::WireSelectionMode::Line,
            },
        )
        .unwrap();
        match read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap() {
            Some(ServerMsg::ExtractedText { pane: p, text }) => {
                assert_eq!(p, pane);
                assert!(text.contains("ITEM_01 needle_tok"), "got: {text:?}");
                assert!(text.contains("ITEM_03 needle_tok"), "got: {text:?}");
            }
            other => panic!("expected ExtractedText, got {other:?}"),
        }

        // Scroll viewport directly to the first match row.
        write_frame_blocking(
            &mut gui,
            &ClientMsg::ScrollToRow {
                pane,
                row: first_row,
            },
        )
        .unwrap();
        let deadline2 = Instant::now() + Duration::from_secs(3);
        let mut saw_scrolled = false;
        while !saw_scrolled {
            assert!(
                Instant::now() < deadline2,
                "timed out waiting for ScrollToRow frame"
            );
            if let Some(ServerMsg::FrameUpdate(upd)) = read_frame_blocking(&mut gui).unwrap()
                && upd.scrollbar.offset == first_row
                && frame_text(&upd).contains("ITEM_01 needle_tok")
            {
                saw_scrolled = true;
            }
        }
    }

    #[test]
    fn agent_session_record_is_validated_shown_and_cleared() {
        let srv = TestServer::start();

        let mut gui = srv.connect();
        write_frame_blocking(
            &mut gui,
            &ClientMsg::Attach {
                session: Some("as".to_string()),
                viewport: WireViewport::for_grid(80, 20, 10, 20),
            },
        )
        .unwrap();
        let pane = match read_frame_blocking::<_, ServerMsg>(&mut gui).unwrap() {
            Some(ServerMsg::Attached { pane, .. }) => pane,
            other => panic!("expected Attached, got {other:?}"),
        };

        let mut sub = srv.connect();
        write_frame_blocking(
            &mut sub,
            &ClientMsg::SubscribeEvents {
                enabled: true,
                session: None,
                filters: vec!["agent".to_string()],
            },
        )
        .unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut sub).unwrap(),
            Some(ServerMsg::Ok)
        );

        let mut ctl = srv.connect();
        let mut rpc = |msg: ClientMsg| {
            write_frame_blocking(&mut ctl, &msg).unwrap();
            read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap()
        };
        let record = WireAgentSession {
            app: "claude-code".to_string(),
            id: "e67d8f6c-c7a7".to_string(),
            transcript: Some("/t/e67d8f6c-c7a7.jsonl".to_string()),
            cwd: Some("/w".to_string()),
        };
        let pane_session = |ov: Vec<SessionOverview>| {
            ov.into_iter()
                .flat_map(|s| s.tabs)
                .flat_map(|t| t.panes)
                .find(|p| p.id == pane)
                .expect("pane in overview")
                .agent_session
        };

        let bad = WireAgentSession {
            id: "--help".to_string(),
            ..record.clone()
        };
        assert!(matches!(
            rpc(ClientMsg::SetAgentSession {
                pane,
                report: WireAgentReport::Started(bad),
                owner: None,
            }),
            Some(ServerMsg::Error { .. })
        ));
        assert!(matches!(
            rpc(ClientMsg::SetAgentSession {
                pane: PaneId(9999),
                report: WireAgentReport::Started(record.clone()),
                owner: None,
            }),
            Some(ServerMsg::Error { .. })
        ));

        assert_eq!(
            rpc(ClientMsg::SetAgentSession {
                pane,
                report: WireAgentReport::Started(record.clone()),
                owner: None,
            }),
            Some(ServerMsg::Ok)
        );
        match rpc(ClientMsg::GetOverview) {
            Some(ServerMsg::OverviewUpdate(ov)) => {
                assert_eq!(pane_session(ov), Some(record.clone()));
            }
            other => panic!("expected OverviewUpdate, got {other:?}"),
        }
        // The first event is the set; the rejected attempts emitted nothing.
        match read_frame_blocking::<_, ServerMsg>(&mut sub).unwrap() {
            Some(ServerMsg::Event(ev)) => match ev.kind {
                WireEventKind::AgentSessionChanged {
                    tab,
                    pane: p,
                    session,
                } => {
                    assert!(tab.is_some());
                    assert_eq!(p, pane);
                    assert_eq!(session.as_deref(), Some(&record));
                }
                other => panic!("expected AgentSessionChanged, got {other:?}"),
            },
            other => panic!("expected Event, got {other:?}"),
        }

        // A process without a terminal, as an agent run by another agent is.
        let mut nested = std::process::Command::new("sleep");
        nested.arg("60");
        // SAFETY: `setsid` is async-signal-safe.
        unsafe {
            std::os::unix::process::CommandExt::pre_exec(&mut nested, || {
                libc::setsid();
                Ok(())
            });
        }
        let mut nested = nested.spawn().expect("sleep");
        assert!(matches!(
            rpc(ClientMsg::SetAgentSession {
                pane,
                report: WireAgentReport::Ended { id: None },
                owner: Some(nested.id()),
            }),
            Some(ServerMsg::Error { message }) if message.contains("terminal")
        ));
        nested.kill().and_then(|()| nested.wait()).expect("end it");

        // Re-reporting the same record is a no-op; clearing emits `session: None`.
        assert_eq!(
            rpc(ClientMsg::SetAgentSession {
                pane,
                report: WireAgentReport::Started(record.clone()),
                owner: None,
            }),
            Some(ServerMsg::Ok)
        );
        assert_eq!(
            rpc(ClientMsg::SetAgentSession {
                pane,
                report: WireAgentReport::Ended { id: None },
                owner: None,
            }),
            Some(ServerMsg::Ok)
        );
        match read_frame_blocking::<_, ServerMsg>(&mut sub).unwrap() {
            Some(ServerMsg::Event(ev)) => assert!(matches!(
                ev.kind,
                WireEventKind::AgentSessionChanged { session: None, pane: p, .. } if p == pane
            )),
            other => panic!("expected Event, got {other:?}"),
        }
        match rpc(ClientMsg::GetOverview) {
            Some(ServerMsg::OverviewUpdate(ov)) => assert_eq!(pane_session(ov), None),
            other => panic!("expected OverviewUpdate, got {other:?}"),
        }
    }

    #[test]
    fn attention_queue_orders_by_urgency_and_reply_requires_waiting() {
        let srv = TestServer::start();

        let attach = |name: &str| {
            let mut c = srv.connect();
            write_frame_blocking(
                &mut c,
                &ClientMsg::Attach {
                    session: Some(name.to_string()),
                    viewport: WireViewport::for_grid(80, 20, 10, 20),
                },
            )
            .unwrap();
            let pane = match read_frame_blocking::<_, ServerMsg>(&mut c).unwrap() {
                Some(ServerMsg::Attached { pane, .. }) => pane,
                other => panic!("expected Attached, got {other:?}"),
            };
            (c, pane)
        };
        let (_alpha, done_pane) = attach("alpha");
        let (_beta, waiting_pane) = attach("beta");
        let (_gamma, working_pane) = attach("gamma");

        let mut ctl = srv.connect();
        let mut rpc = |msg: ClientMsg| {
            write_frame_blocking(&mut ctl, &msg).unwrap();
            read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap()
        };
        let set = |pane, state| ClientMsg::SetAgentStatus {
            pane,
            id: None,
            state: Some(state),
            kind: None,
            progress: None,
            app: None,
            title: None,
            message: String::new(),
        };
        // `done` is reported first, yet `waiting` must still lead the queue.
        assert_eq!(
            rpc(set(done_pane, WireAgentState::Done)),
            Some(ServerMsg::Ok)
        );
        assert_eq!(
            rpc(set(waiting_pane, WireAgentState::Waiting)),
            Some(ServerMsg::Ok)
        );
        assert_eq!(
            rpc(set(working_pane, WireAgentState::Working)),
            Some(ServerMsg::Ok)
        );

        let waiting_since_ms = match rpc(ClientMsg::QueryAttention) {
            Some(ServerMsg::AttentionQueue(items)) => {
                let order: Vec<(PaneId, &str)> = items
                    .iter()
                    .map(|it| (it.pane, it.session_name.as_str()))
                    .collect();
                assert_eq!(order, vec![(waiting_pane, "beta"), (done_pane, "alpha")]);
                assert!(items.iter().all(|it| it.status.state_since_ms > 0));
                items[0].status.state_since_ms
            }
            other => panic!("expected AttentionQueue, got {other:?}"),
        };

        let key = |ch: &str| WireKeyEvent {
            action: WireKeyAction::Press,
            key: Key::Digit1 as i32,
            mods: 0,
            consumed_mods: 0,
            composing: false,
            utf8: Some(ch.to_string()),
            unshifted_codepoint: ch.chars().next().map_or(0, |c| c as u32),
        };
        assert!(matches!(
            rpc(ClientMsg::ReplyToWaiting {
                pane: done_pane,
                event: key("1"),
                expected_state_since_ms: None,
                expected_kind: None,
            }),
            Some(ServerMsg::SendRefused { reason, .. }) if reason == "agent_not_waiting"
        ));
        // Stale `state_since_ms` or mismatched `kind` is refused to prevent TOCTOU approval.
        assert!(matches!(
            rpc(ClientMsg::ReplyToWaiting {
                pane: waiting_pane,
                event: key("1"),
                expected_state_since_ms: Some(waiting_since_ms.saturating_sub(1)),
                expected_kind: None,
            }),
            Some(ServerMsg::SendRefused { reason, .. }) if reason == "agent_prompt_changed"
        ));
        assert!(matches!(
            rpc(ClientMsg::ReplyToWaiting {
                pane: waiting_pane,
                event: key("1"),
                expected_state_since_ms: Some(waiting_since_ms),
                expected_kind: Some(WireBlockedKind::Permission),
            }),
            Some(ServerMsg::SendRefused { reason, .. }) if reason == "agent_prompt_changed"
        ));
        assert!(matches!(
            rpc(ClientMsg::ReplyToWaiting {
                pane: waiting_pane,
                event: key(&"x".repeat(65)),
                expected_state_since_ms: Some(waiting_since_ms),
                expected_kind: None,
            }),
            Some(ServerMsg::Error { .. })
        ));
        assert_eq!(
            rpc(ClientMsg::ReplyToWaiting {
                pane: waiting_pane,
                event: key("1"),
                expected_state_since_ms: Some(waiting_since_ms),
                expected_kind: None,
            }),
            Some(ServerMsg::Ok)
        );
    }

    #[test]
    fn agent_status_osc7501_wait_refuse_send_and_live_session_switch() {
        let srv = TestServer::start();

        let mut gui = srv.connect();
        write_frame_blocking(
            &mut gui,
            &ClientMsg::Attach {
                session: Some("alpha".to_string()),
                viewport: WireViewport::for_grid(80, 20, 10, 20),
            },
        )
        .unwrap();
        let pane = match read_frame_blocking::<_, ServerMsg>(&mut gui).unwrap() {
            Some(ServerMsg::Attached { pane, .. }) => pane,
            other => panic!("expected Attached, got {other:?}"),
        };
        let _ = read_frame_blocking::<_, ServerMsg>(&mut gui).unwrap(); // LayoutUpdate
        let _ = read_frame_blocking::<_, ServerMsg>(&mut gui).unwrap(); // FrameUpdate

        // Subscribe to overview updates on the GUI client.
        write_frame_blocking(&mut gui, &ClientMsg::SubscribeOverview { enabled: true }).unwrap();
        loop {
            match read_frame_blocking::<_, ServerMsg>(&mut gui).unwrap() {
                Some(ServerMsg::OverviewUpdate(ov)) => {
                    assert_eq!(ov.len(), 1);
                    assert_eq!(ov[0].name, "alpha");
                    break;
                }
                // The shell's prompt.
                Some(ServerMsg::FrameUpdate(_)) => {}
                other => panic!("expected OverviewUpdate, got {other:?}"),
            }
        }

        // Start an event-driven waiter on a separate control connection waiting for `Done`.
        let mut waiter = srv.connect();
        write_frame_blocking(
            &mut waiter,
            &ClientMsg::WaitForStatus {
                targets: vec![pane],
                states: vec![WireAgentState::Done],
                stalled: false,
                any: false,
                newer_than_ms: None,
            },
        )
        .unwrap();

        // Set status to `Waiting` (`blocked` / `permission`) via RPC and verify safe `SendText` refuses.
        let mut ctl = srv.connect();
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::SetAgentStatus {
                pane,
                id: None,
                state: Some(WireAgentState::Waiting),
                kind: Some(WireBlockedKind::Permission),
                progress: None,
                app: Some("claude-code".to_string()),
                title: Some("Bash".to_string()),
                message: "approve tool".to_string(),
            },
        )
        .unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap(),
            Some(ServerMsg::Ok)
        );

        write_frame_blocking(
            &mut ctl,
            &ClientMsg::SendText {
                pane,
                text: "blocked\n".to_string(),
                refuse_if_waiting: true,
                bracketed: false,
                require_bracketed: false,
                require_agent: false,
            },
        )
        .unwrap();
        assert!(matches!(
            read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap(),
            Some(ServerMsg::SendRefused { pane: p, reason }) if p == pane && reason == "agent_waiting"
        ));

        // The same paste as a request: the refusal comes back wrapped with the request's id.
        // ExtractRange as a request returns ExtractedText for a live pane and Error for a missing
        // one, each tagged with its own id.
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::Request {
                id: RequestId(7),
                request: WireRequest::SendText {
                    pane,
                    text: "blocked\n".to_string(),
                    refuse_if_waiting: true,
                    bracketed: false,
                    require_bracketed: false,
                    require_agent: false,
                },
            },
        )
        .unwrap();
        assert!(matches!(
            read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap(),
            Some(ServerMsg::Reply {
                id: RequestId(7),
                reply: WireReply::SendRefused { ref reason, .. }
            }) if reason == "agent_waiting"
        ));
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::Request {
                id: RequestId(8),
                request: WireRequest::ExtractRange {
                    pane,
                    start_row: 0,
                    start_col: 0,
                    end_row: 0,
                    end_col: 0,
                    mode: iskra_proto::WireSelectionMode::Line,
                },
            },
        )
        .unwrap();
        assert!(matches!(
            read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap(),
            Some(ServerMsg::Reply {
                id: RequestId(8),
                reply: WireReply::ExtractedText { pane: p, .. }
            }) if p == pane
        ));
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::Request {
                id: RequestId(9),
                request: WireRequest::ExtractRange {
                    pane: PaneId(999_999),
                    start_row: 0,
                    start_col: 0,
                    end_row: 0,
                    end_col: 0,
                    mode: iskra_proto::WireSelectionMode::Line,
                },
            },
        )
        .unwrap();
        assert!(matches!(
            read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap(),
            Some(ServerMsg::Reply {
                id: RequestId(9),
                reply: WireReply::Error { .. }
            })
        ));

        // Emit standard OSC 7501 `state=done:app=claude-code:msg=<base64("all green")>` through the PTY
        // -> replaces root record and wakes up `waiter` without polling!
        let all_green_b64 = iskra_vt::osc7501::encode_b64(b"all green");
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::SendText {
                pane,
                text: format!(
                    "printf '\\033]7501;state=done:app=claude-code:msg={all_green_b64}\\033\\\\'\n"
                ),
                refuse_if_waiting: false,
                bracketed: false,
                require_bracketed: false,
                require_agent: false,
            },
        )
        .unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap(),
            Some(ServerMsg::Ok)
        );

        match read_frame_blocking::<_, ServerMsg>(&mut waiter).unwrap() {
            Some(ServerMsg::WaitResult { matched, gone }) => {
                assert!(gone.is_empty());
                assert_eq!(matched.len(), 1);
                assert_eq!(matched[0].0, pane);
                assert_eq!(matched[0].1.state, WireAgentState::Done);
                assert_eq!(matched[0].1.kind, None);
                assert_eq!(matched[0].1.app.as_deref(), Some("claude-code"));
                assert_eq!(matched[0].1.message, "all green");
            }
            other => panic!("expected WaitResult, got {other:?}"),
        }

        // Live session switch to a brand-new session `beta` without closing `alpha`.
        write_frame_blocking(
            &mut gui,
            &ClientMsg::SwitchSession {
                session: "beta".to_string(),
                create_if_missing: true,
                cwd: None,
                viewport: WireViewport::for_grid(80, 20, 10, 20),
            },
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut switched = false;
        while !switched {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for SwitchSession"
            );
            if let Some(ServerMsg::Attached { session_name, .. }) =
                read_frame_blocking(&mut gui).unwrap()
                && session_name == "beta"
            {
                switched = true;
            }
        }

        // Overview now reports both `alpha` and `beta`.
        write_frame_blocking(&mut ctl, &ClientMsg::GetOverview).unwrap();
        match read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap() {
            Some(ServerMsg::OverviewUpdate(ov)) => {
                let names: Vec<&str> = ov.iter().map(|s| s.name.as_str()).collect();
                assert_eq!(names, vec!["alpha", "beta"]);
            }
            other => panic!("expected OverviewUpdate, got {other:?}"),
        }
    }

    #[test]
    fn tab_name_from_cwd_extracts_last_segment() {
        assert_eq!(
            tab_name_from_cwd("/home/u/workspace/iskra").as_deref(),
            Some("iskra")
        );
        assert_eq!(
            tab_name_from_cwd("/home/u/workspace/iskra/").as_deref(),
            Some("iskra")
        );
        assert_eq!(tab_name_from_cwd("/tmp").as_deref(), Some("tmp"));
        assert_eq!(tab_name_from_cwd("/").as_deref(), Some("/"));
        assert_eq!(tab_name_from_cwd("///").as_deref(), Some("/"));
        assert_eq!(tab_name_from_cwd(""), None);
    }

    #[test]
    fn tab_names_inherit_cwd_segment_and_respect_custom_renames() {
        let srv = TestServer::start();

        let dir_a = std::env::temp_dir().join(format!("iskra-tab-alpha-{}", std::process::id()));
        let dir_b = std::env::temp_dir().join(format!("iskra-tab-beta-{}", std::process::id()));
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();

        let mut gui = srv.connect();
        write_frame_blocking(
            &mut gui,
            &ClientMsg::Attach {
                session: Some("cwdnames".to_string()),
                viewport: WireViewport::for_grid(80, 24, 10, 20),
            },
        )
        .unwrap();
        let (tab1, pane1) = match read_frame_blocking::<_, ServerMsg>(&mut gui).unwrap() {
            Some(ServerMsg::Attached { tab, pane, .. }) => (tab, pane),
            other => panic!("expected Attached, got {other:?}"),
        };

        // Initial tab name is the last segment of the directory it starts in, the home.
        let mut ctl = srv.connect();
        let expected_init = tab_name_from_cwd(&srv.dir().to_string_lossy()).unwrap();
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::GetLayout {
                session: Some("cwdnames".to_string()),
            },
        )
        .unwrap();
        let init_layout = match read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap() {
            Some(ServerMsg::LayoutUpdate(l)) => l,
            other => panic!("expected LayoutUpdate, got {other:?}"),
        };
        assert_eq!(init_layout.tabs[0].name, expected_init);

        // Emit OSC 7 for `dir_a` -> tab name updates immediately to `dir_a`'s last segment.
        let dir_a_str = dir_a.to_string_lossy().into_owned();
        let dir_a_name = dir_a.file_name().unwrap().to_string_lossy().into_owned();
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::SendText {
                pane: pane1,
                text: format!(
                    "cd '{}' && printf '\\033]7;file://localhost{}\\007' && printf 'OSC7_%s\\n' A\n",
                    dir_a_str, dir_a_str
                ),
                refuse_if_waiting: false,
                bracketed: false,
                require_bracketed: false,
                require_agent: false,
            },
        )
        .unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap(),
            Some(ServerMsg::Ok)
        );
        srv.wait_capture_contains(pane1, "OSC7_A");

        write_frame_blocking(
            &mut ctl,
            &ClientMsg::GetLayout {
                session: Some("cwdnames".to_string()),
            },
        )
        .unwrap();
        let after_osc7 = match read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap() {
            Some(ServerMsg::LayoutUpdate(l)) => l,
            other => panic!("expected LayoutUpdate, got {other:?}"),
        };
        assert_eq!(after_osc7.tabs[0].name, dir_a_name);

        // New tab without explicit name inherits the CWD and its last segment as tab name.
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::NewTab {
                session: Some("cwdnames".to_string()),
                name: None,
                cwd: Some(dir_b.to_string_lossy().into_owned()),
                command: None,
                focus: false,
            },
        )
        .unwrap();
        let tab2 = match read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap() {
            Some(ServerMsg::PaneCreated { tab, .. }) => tab,
            other => panic!("expected PaneCreated, got {other:?}"),
        };
        let dir_b_name = dir_b.file_name().unwrap().to_string_lossy().into_owned();
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::GetLayout {
                session: Some("cwdnames".to_string()),
            },
        )
        .unwrap();
        let with_tab2 = match read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap() {
            Some(ServerMsg::LayoutUpdate(l)) => l,
            other => panic!("expected LayoutUpdate, got {other:?}"),
        };
        assert_eq!(
            with_tab2.tabs.iter().find(|t| t.id == tab2).unwrap().name,
            dir_b_name
        );

        // Manual RenameTab pins the name so subsequent OSC 7 changes do not overwrite it.
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::RenameTab {
                tab: tab1,
                name: "pinned".to_string(),
            },
        )
        .unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap(),
            Some(ServerMsg::Ok)
        );
        let dir_b_str = dir_b.to_string_lossy().into_owned();
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::SendText {
                pane: pane1,
                text: format!(
                    "cd '{}' && printf '\\033]7;file://localhost{}\\007' && printf 'OSC7_%s\\n' B\n",
                    dir_b_str, dir_b_str
                ),
                refuse_if_waiting: false,
                bracketed: false,
                require_bracketed: false,
                require_agent: false,
            },
        )
        .unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap(),
            Some(ServerMsg::Ok)
        );
        srv.wait_capture_contains(pane1, "OSC7_B");

        write_frame_blocking(
            &mut ctl,
            &ClientMsg::GetLayout {
                session: Some("cwdnames".to_string()),
            },
        )
        .unwrap();
        let after_pinned = match read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap() {
            Some(ServerMsg::LayoutUpdate(l)) => l,
            other => panic!("expected LayoutUpdate, got {other:?}"),
        };
        assert_eq!(
            after_pinned
                .tabs
                .iter()
                .find(|t| t.id == tab1)
                .unwrap()
                .name,
            "pinned"
        );

        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    #[test]
    fn event_stream_emits_lifecycle_osc_status_and_respects_filters() {
        let srv = TestServer::start();

        // Invalid filter is rejected synchronously with ServerMsg::Error.
        let mut bad_sub = srv.connect();
        write_frame_blocking(
            &mut bad_sub,
            &ClientMsg::SubscribeEvents {
                enabled: true,
                session: None,
                filters: vec!["pane.does_not_exist".to_string()],
            },
        )
        .unwrap();
        assert!(matches!(
            read_frame_blocking::<_, ServerMsg>(&mut bad_sub).unwrap(),
            Some(ServerMsg::Error { .. })
        ));
        drop(bad_sub);

        // Unfiltered subscriber receives all events across all sessions.
        let mut all_sub = srv.connect();
        write_frame_blocking(
            &mut all_sub,
            &ClientMsg::SubscribeEvents {
                enabled: true,
                session: None,
                filters: Vec::new(),
            },
        )
        .unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut all_sub).unwrap(),
            Some(ServerMsg::Ok)
        );

        // Filtered subscriber receives only `status.changed` and `pane.exited` for session `ev`.
        let mut filt_sub = srv.connect();
        write_frame_blocking(
            &mut filt_sub,
            &ClientMsg::SubscribeEvents {
                enabled: true,
                session: Some("ev".to_string()),
                filters: vec!["status".to_string(), "pane.exited".to_string()],
            },
        )
        .unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut filt_sub).unwrap(),
            Some(ServerMsg::Ok)
        );

        let next_event = |stream: &mut UnixStream| -> WireEvent {
            match read_frame_blocking::<_, ServerMsg>(stream).unwrap() {
                Some(ServerMsg::Event(ev)) => *ev,
                other => panic!("expected ServerMsg::Event, got {other:?}"),
            }
        };

        // 1. Attach creates session `ev`, initial tab, initial pane, and attaches client.
        let mut gui = srv.connect();
        write_frame_blocking(
            &mut gui,
            &ClientMsg::Attach {
                session: Some("ev".to_string()),
                viewport: WireViewport::for_grid(80, 24, 10, 20),
            },
        )
        .unwrap();
        let (tab1, pane1) = match read_frame_blocking::<_, ServerMsg>(&mut gui).unwrap() {
            Some(ServerMsg::Attached { tab, pane, .. }) => (tab, pane),
            other => panic!("expected Attached, got {other:?}"),
        };

        let e1 = next_event(&mut all_sub);
        let e2 = next_event(&mut all_sub);
        let e3 = next_event(&mut all_sub);
        let e4 = next_event(&mut all_sub);
        assert_eq!(e1.kind, WireEventKind::SessionCreated { cwd: None });
        assert_eq!(e1.session_name.as_deref(), Some("ev"));
        assert!(
            matches!(e2.kind, WireEventKind::TabCreated { tab, pane, .. } if tab == tab1 && pane == pane1)
        );
        assert!(
            matches!(e3.kind, WireEventKind::PaneCreated { pane, floating: false, .. } if pane == pane1)
        );
        assert_eq!(
            e4.kind,
            WireEventKind::ClientAttached {
                attached_clients: 1
            }
        );
        assert!(e1.seq < e2.seq && e2.seq < e3.seq && e3.seq < e4.seq);

        // 2. Rename tab + split pane with a short-lived command that exits with code 42.
        let mut ctl = srv.connect();
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::RenameTab {
                tab: tab1,
                name: "work".to_string(),
            },
        )
        .unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap(),
            Some(ServerMsg::Ok)
        );
        let rename_ev = next_event(&mut all_sub);
        assert!(matches!(
            rename_ev.kind,
            WireEventKind::TabRenamed { tab, ref name, custom: true, .. } if tab == tab1 && name == "work"
        ));

        // 3. Emit OSC 7501 status via RPC -> reaches both unfiltered and filtered subscribers.
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::SetAgentStatus {
                pane: pane1,
                id: Some("build".to_string()),
                state: Some(WireAgentState::Working),
                kind: None,
                progress: Some(60),
                app: Some("cargo".to_string()),
                title: Some("Compile".to_string()),
                message: "compiling".to_string(),
            },
        )
        .unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap(),
            Some(ServerMsg::Ok)
        );

        let st_all = next_event(&mut all_sub);
        let st_filt = next_event(&mut filt_sub);
        assert_eq!(st_all, st_filt);
        match st_filt.kind {
            WireEventKind::ProgramStatusChanged {
                pane,
                record_id,
                cleared,
                status,
                effective,
                ..
            } => {
                assert_eq!(pane, pane1);
                assert_eq!(record_id.as_deref(), Some("build"));
                assert!(!cleared);
                let st = status.expect("record status");
                assert_eq!(st.state, WireAgentState::Working);
                assert_eq!(st.progress, Some(60));
                assert_eq!(st.app.as_deref(), Some("cargo"));
                assert_eq!(effective.unwrap().state, WireAgentState::Working);
            }
            other => panic!("expected ProgramStatusChanged, got {other:?}"),
        }

        // 4. Split a pane running `sh -c 'exit 42'` -> verify PaneCreated, LayoutChanged,
        //    PaneFocused, and PaneExited (with exit_code = Some(42) on filtered subscriber!).
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::SplitPane {
                session: Some("ev".to_string()),
                pane: Some(pane1),
                axis: SplitAxis::Horizontal,
                ratio: 0.5,
                cwd: None,
                command: Some(vec![
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    "exit 42".to_string(),
                ]),
                focus: true,
            },
        )
        .unwrap();
        let pane2 = match read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap() {
            Some(ServerMsg::PaneCreated { pane, .. }) => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        };

        let exited_ev = next_event(&mut filt_sub);
        match exited_ev.kind {
            WireEventKind::PaneExited {
                pane,
                floating,
                exit_code,
                signal,
                ..
            } => {
                assert_eq!(pane, pane2);
                assert!(!floating);
                assert_eq!(signal, None);
                assert_eq!(exit_code, Some(42));
            }
            other => panic!("expected PaneExited on filtered subscriber, got {other:?}"),
        }

        // 5. Emit OSC 0 title + BEL inside pane1 and confirm `all_sub` observes them.
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::SendText {
                pane: pane1,
                text: "printf '\\033]0;hello-ev\\007\\007'\n".to_string(),
                refuse_if_waiting: false,
                bracketed: false,
                require_bracketed: false,
                require_agent: false,
            },
        )
        .unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap(),
            Some(ServerMsg::Ok)
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_title = false;
        let mut saw_bell = false;
        while !(saw_title && saw_bell) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for title+bell events (title={saw_title}, bell={saw_bell})"
            );
            let ev = next_event(&mut all_sub);
            match ev.kind {
                WireEventKind::PaneTitleChanged { pane, title, .. }
                    if pane == pane1 && title == "hello-ev" =>
                {
                    saw_title = true;
                }
                WireEventKind::PaneBell { pane, .. } if pane == pane1 => {
                    saw_bell = true;
                }
                _ => {}
            }
        }

        // 6. Kill session -> `SessionClosed` arrives on `all_sub` and `PaneExited` on `filt_sub`.
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::KillSession {
                target: "ev".to_string(),
            },
        )
        .unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap(),
            Some(ServerMsg::Ok)
        );
        let pane1_exited = next_event(&mut filt_sub);
        assert!(matches!(
            pane1_exited.kind,
            WireEventKind::PaneExited { pane, .. } if pane == pane1
        ));

        let mut saw_session_closed = false;
        let deadline2 = Instant::now() + Duration::from_secs(3);
        while !saw_session_closed {
            assert!(
                Instant::now() < deadline2,
                "timed out waiting for SessionClosed event"
            );
            let ev = next_event(&mut all_sub);
            if ev.kind == WireEventKind::SessionClosed && ev.session_name.as_deref() == Some("ev") {
                saw_session_closed = true;
            }
        }
    }

    #[test]
    fn ui_prompt_routes_queues_and_cancels_cleanly() {
        let srv = TestServer::start();

        // Without an attached GUI, RequestUiPrompt fails immediately.
        let mut early = srv.connect();
        write_frame_blocking(
            &mut early,
            &ClientMsg::RequestUiPrompt {
                session: None,
                prompt: WireUiPromptKind::Input {
                    title: "Branch".to_string(),
                    placeholder: None,
                    initial_value: String::new(),
                    confirm_label: None,
                    password: false,
                    required: false,
                },
            },
        )
        .unwrap();
        assert!(matches!(
            read_frame_blocking::<_, ServerMsg>(&mut early).unwrap(),
            Some(ServerMsg::Error { .. })
        ));

        // Attach a simulated GUI client to session `ui`.
        let mut gui = srv.connect();
        write_frame_blocking(
            &mut gui,
            &ClientMsg::Attach {
                session: Some("ui".to_string()),
                viewport: WireViewport::for_grid(80, 24, 10, 20),
            },
        )
        .unwrap();
        let read_until_prompt = |stream: &mut UnixStream| -> (UiPromptId, WireUiPromptKind) {
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for UiPromptRequest"
                );
                match read_frame_blocking::<_, ServerMsg>(stream).unwrap() {
                    Some(ServerMsg::UiPromptRequest { id, prompt }) => return (id, prompt),
                    Some(_) => continue,
                    None => panic!("gui disconnected"),
                }
            }
        };

        // Queue two prompts concurrently from two callers.
        let mut caller1 = srv.connect();
        write_frame_blocking(
            &mut caller1,
            &ClientMsg::RequestUiPrompt {
                session: Some("ui".to_string()),
                prompt: WireUiPromptKind::Input {
                    title: "First".to_string(),
                    placeholder: Some("type…".to_string()),
                    initial_value: "feat/".to_string(),
                    confirm_label: Some("Create".to_string()),
                    password: false,
                    required: false,
                },
            },
        )
        .unwrap();
        let (id1, p1) = read_until_prompt(&mut gui);
        assert!(matches!(p1, WireUiPromptKind::Input { ref title, .. } if title == "First"));

        let mut caller2 = srv.connect();
        write_frame_blocking(
            &mut caller2,
            &ClientMsg::RequestUiPrompt {
                session: Some("ui".to_string()),
                prompt: WireUiPromptKind::Input {
                    title: "Second".to_string(),
                    placeholder: None,
                    initial_value: String::new(),
                    confirm_label: None,
                    password: false,
                    required: false,
                },
            },
        )
        .unwrap();

        // GUI answers prompt #1 -> caller1 receives Submitted, and GUI immediately receives prompt #2.
        write_frame_blocking(
            &mut gui,
            &ClientMsg::RespondUiPrompt {
                id: id1,
                result: WireUiPromptResult::Submitted {
                    values: vec!["feat/palette".to_string()],
                    indices: Vec::new(),
                },
            },
        )
        .unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut caller1).unwrap(),
            Some(ServerMsg::UiPromptResponse {
                id: id1,
                result: WireUiPromptResult::Submitted {
                    values: vec!["feat/palette".to_string()],
                    indices: Vec::new(),
                },
            })
        );

        let (id2, p2) = read_until_prompt(&mut gui);
        assert!(matches!(p2, WireUiPromptKind::Input { ref title, .. } if title == "Second"));

        // If caller2 disconnects while prompt #2 is active, GUI receives UiPromptCancel.
        drop(caller2);
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for UiPromptCancel"
            );
            match read_frame_blocking::<_, ServerMsg>(&mut gui).unwrap() {
                Some(ServerMsg::UiPromptCancel { id }) if id == id2 => break,
                Some(_) => continue,
                None => panic!("gui disconnected"),
            }
        }

        // If GUI disconnects while prompt #3 is active, caller3 gets Cancelled(client_disconnected).
        let mut caller3 = srv.connect();
        write_frame_blocking(
            &mut caller3,
            &ClientMsg::RequestUiPrompt {
                session: Some("ui".to_string()),
                prompt: WireUiPromptKind::Input {
                    title: "Third".to_string(),
                    placeholder: None,
                    initial_value: String::new(),
                    confirm_label: None,
                    password: false,
                    required: false,
                },
            },
        )
        .unwrap();
        let (id3, _) = read_until_prompt(&mut gui);
        drop(gui);
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut caller3).unwrap(),
            Some(ServerMsg::UiPromptResponse {
                id: id3,
                result: WireUiPromptResult::Cancelled {
                    reason: "client_disconnected".to_string(),
                },
            })
        );
    }

    #[test]
    fn agent_turns_in_band_and_over_ipc_are_queryable_blocks() {
        let srv = TestServer::start();

        let mut gui = srv.connect();
        write_frame_blocking(
            &mut gui,
            &ClientMsg::Attach {
                session: Some("turns".to_string()),
                viewport: WireViewport::for_grid(60, 10, 10, 20),
            },
        )
        .unwrap();
        let pane = match read_frame_blocking::<_, ServerMsg>(&mut gui).unwrap() {
            Some(ServerMsg::Attached { pane, .. }) => pane,
            other => panic!("expected Attached, got {other:?}"),
        };

        let mut sub = srv.connect();
        write_frame_blocking(
            &mut sub,
            &ClientMsg::SubscribeEvents {
                enabled: true,
                session: Some("turns".to_string()),
                filters: vec!["agent.turn_finished".to_string()],
            },
        )
        .unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut sub).unwrap(),
            Some(ServerMsg::Ok)
        );

        let mut ctl = srv.connect();
        let mut rpc = |msg: ClientMsg| {
            write_frame_blocking(&mut ctl, &msg).unwrap();
            read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap()
        };
        let reply = iskra_vt::osc7501::encode_b64(b"I fixed it.\nAll green.");
        // A turn without any prior OSC 7501 status is accepted (7502 is independent), an open
        // turn interrupted by RIS (`ESC c`) is discarded, and a second turn inside an OSC 133
        // command block with `app=fake` commits cleanly.
        let script = format!(
            concat!(
                "printf '\\033[2J\\033[H",
                "\\033]7502;t=begin:id=0\\007\\033]7502;t=data:id=0:seq=0:d={r}\\007\\033]7502;t=end:id=0\\007",
                "\\033]7502;t=begin:id=ris\\007\\033]7502;t=data:id=ris:seq=0:d={r}\\007\\033c\\033]7502;t=end:id=ris\\007",
                "\\033]133;A\\007$ \\033]133;B\\007agent\\r\\n\\033]133;C\\007",
                "\\033]7501;state=working:app=fake\\007",
                "\\033]7502;t=begin:id=1:app=fake\\007> fix it\\r\\nthinking\\r\\n",
                "\\033]7502;t=data:id=1:seq=0:d={r}\\007\\033]7502;t=end:id=1:n=22\\007'\n"
            ),
            r = reply
        );
        assert_eq!(
            rpc(ClientMsg::SendText {
                pane,
                text: script,
                refuse_if_waiting: false,
                bracketed: false,
                require_bracketed: false,
                require_agent: false,
            }),
            Some(ServerMsg::Ok)
        );

        let wait_turn = |sub: &mut UnixStream| -> WireTurnMeta {
            let deadline = Instant::now() + Duration::from_secs(4);
            while Instant::now() < deadline {
                if let Ok(Some(ServerMsg::Event(ev))) = read_frame_blocking::<_, ServerMsg>(sub)
                    && let WireEventKind::AgentTurnFinished { pane: p, turn, .. } = ev.kind
                    && p == pane
                {
                    return *turn;
                }
            }
            panic!("expected agent.turn_finished");
        };
        let meta0 = wait_turn(&mut sub);
        assert_eq!(meta0.app, None);
        assert_eq!((meta0.bytes, meta0.lines), (22, 2));
        // The `id=ris` turn was aborted by `ESC c`, so the next completed turn is `id=1`.
        let meta = wait_turn(&mut sub);
        assert_eq!(meta.app.as_deref(), Some("fake"));
        assert_eq!((meta.bytes, meta.lines), (22, 2));

        // The last block of an agent pane is its turn, with the reported text (not the screen).
        let (range, text, turn) = match rpc(ClientMsg::QueryCommandOutput {
            pane,
            at_row: None,
            yank: true,
            source: WireBlockSource::Any,
        }) {
            Some(ServerMsg::CommandOutputRange {
                range, text, turn, ..
            }) => (range, text, turn),
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(text.as_deref(), Some("I fixed it.\nAll green."));
        assert_eq!(turn, Some(meta.clone()));
        let (start, end) = range.expect("turn has marks");
        assert!(end >= start + 2, "{start}..{end}");

        // Positional: a row inside the turn finds it; `Command` still sees only OSC 133.
        match rpc(ClientMsg::QueryCommandOutput {
            pane,
            at_row: Some(start + 1),
            yank: false,
            source: WireBlockSource::Any,
        }) {
            Some(ServerMsg::CommandOutputRange {
                range,
                text: None,
                turn: Some(_),
                ..
            }) => assert_eq!(range, Some((start, end))),
            other => panic!("unexpected {other:?}"),
        }
        match rpc(ClientMsg::QueryCommandOutput {
            pane,
            at_row: None,
            yank: true,
            source: WireBlockSource::Command,
        }) {
            Some(ServerMsg::CommandOutputRange { turn: None, .. }) => {}
            other => panic!("unexpected {other:?}"),
        }

        // IPC side channel.
        assert_eq!(
            rpc(ClientMsg::SetTurn {
                pane,
                op: WireTurnOp::Begin {
                    app: Some("claude-code".into()),
                    prompt: Some("second\nprompt".into()),
                },
            }),
            Some(ServerMsg::Ok)
        );
        assert_eq!(
            rpc(ClientMsg::SetTurn {
                pane,
                op: WireTurnOp::End {
                    app: None,
                    text: "Second reply.".into(),
                },
            }),
            Some(ServerMsg::Ok)
        );
        let meta2 = wait_turn(&mut sub);
        assert_eq!(meta2.app.as_deref(), Some("claude-code"));
        assert_eq!(meta2.prompt.as_deref(), Some("second prompt"));
        match rpc(ClientMsg::QueryCommandOutput {
            pane,
            at_row: None,
            yank: true,
            source: WireBlockSource::Turn,
        }) {
            Some(ServerMsg::CommandOutputRange {
                text: Some(t),
                turn: Some(m),
                ..
            }) => {
                assert_eq!(t, "Second reply.");
                assert_eq!(m, meta2);
            }
            other => panic!("unexpected {other:?}"),
        }
        assert!(matches!(
            rpc(ClientMsg::SetTurn {
                pane,
                op: WireTurnOp::Begin {
                    app: Some("bad app".into()),
                    prompt: None,
                },
            }),
            Some(ServerMsg::Error { .. })
        ));
    }

    #[test]
    fn osc133_command_output_query_command_finished_event_and_osc11_reset_over_ipc() {
        let srv = TestServer::start();

        let mut gui = srv.connect();
        write_frame_blocking(
            &mut gui,
            &ClientMsg::Attach {
                session: Some("osc133".to_string()),
                viewport: WireViewport::for_grid(60, 10, 10, 20),
            },
        )
        .unwrap();
        let pane = match read_frame_blocking::<_, ServerMsg>(&mut gui).unwrap() {
            Some(ServerMsg::Attached { pane, .. }) => pane,
            other => panic!("expected Attached, got {other:?}"),
        };

        let mut sub = srv.connect();
        write_frame_blocking(
            &mut sub,
            &ClientMsg::SubscribeEvents {
                enabled: true,
                session: Some("osc133".to_string()),
                filters: vec!["pane.command_finished".to_string()],
            },
        )
        .unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut sub).unwrap(),
            Some(ServerMsg::Ok)
        );

        let mut ctl = srv.connect();
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::SendText {
                pane,
                text: concat!(
                    "printf '\\033[2J\\033[H",
                    "\\033]133;A\\007$ \\033]133;B\\007run_cmd\\r\\n",
                    "\\033]133;C\\007hello_out_1\\r\\nhello_out_2\\r\\n",
                    "\\033]133;D;7\\007",
                    "\\033]133;A\\007$ \\033]133;B\\007",
                    "\\033]11;#123456\\007'\n"
                )
                .to_string(),
                refuse_if_waiting: false,
                bracketed: false,
                require_bracketed: false,
                require_agent: false,
            },
        )
        .unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap(),
            Some(ServerMsg::Ok)
        );

        // Wait for `pane.command_finished` with exit_code == Some(7).
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut saw_finished = false;
        while Instant::now() < deadline {
            if let Ok(Some(ServerMsg::Event(ev))) = read_frame_blocking::<_, ServerMsg>(&mut sub)
                && matches!(
                    ev.kind,
                    WireEventKind::PaneCommandFinished {
                        pane: p,
                        exit_code: Some(7),
                        ..
                    } if p == pane
                )
            {
                saw_finished = true;
                break;
            }
        }
        assert!(saw_finished, "expected pane.command_finished(exit_code=7)");

        // Query last command output over IPC (`yank: true` and `yank: false`).
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::QueryCommandOutput {
                pane,
                at_row: None,
                yank: true,
                source: WireBlockSource::Any,
            },
        )
        .unwrap();
        let (sr, er) = match read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap() {
            Some(ServerMsg::CommandOutputRange {
                pane: p,
                range: Some((sr, er)),
                text: Some(txt),
                turn: None,
            }) => {
                assert_eq!(p, pane);
                assert_eq!(txt, "hello_out_1\nhello_out_2");
                (sr, er)
            }
            other => panic!("expected CommandOutputRange with text, got {other:?}"),
        };

        write_frame_blocking(
            &mut ctl,
            &ClientMsg::QueryCommandOutput {
                pane,
                at_row: Some(sr),
                yank: false,
                source: WireBlockSource::Any,
            },
        )
        .unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap(),
            Some(ServerMsg::CommandOutputRange {
                pane,
                range: Some((sr, er)),
                text: None,
                turn: None,
            })
        );

        // Verify OSC 11 default_bg override arrived on FrameUpdate, then reset via OSC 111.
        let osc11_rgb = iskra_proto::WireRgb {
            r: 0x12,
            g: 0x34,
            b: 0x56,
        };
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_osc11 = false;
        while Instant::now() < deadline {
            match read_frame_blocking::<_, ServerMsg>(&mut gui).unwrap() {
                Some(ServerMsg::FrameUpdate(upd)) if upd.pane == pane => {
                    if upd.seq != 0 {
                        let _ =
                            write_frame_blocking(&mut gui, &ClientMsg::FrameAck { seq: upd.seq });
                    }
                    if upd.default_bg == osc11_rgb {
                        saw_osc11 = true;
                        break;
                    }
                }
                Some(_) => continue,
                None => panic!("gui disconnected"),
            }
        }
        assert!(saw_osc11, "expected OSC 11 default_bg update");

        write_frame_blocking(
            &mut ctl,
            &ClientMsg::SendText {
                pane,
                text: "printf '\\033]111\\007'\n".to_string(),
                refuse_if_waiting: false,
                bracketed: false,
                require_bracketed: false,
                require_agent: false,
            },
        )
        .unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap(),
            Some(ServerMsg::Ok)
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_reset = false;
        while Instant::now() < deadline {
            match read_frame_blocking::<_, ServerMsg>(&mut gui).unwrap() {
                Some(ServerMsg::FrameUpdate(upd)) if upd.pane == pane => {
                    if upd.seq != 0 {
                        let _ =
                            write_frame_blocking(&mut gui, &ClientMsg::FrameAck { seq: upd.seq });
                    }
                    if upd.default_bg != osc11_rgb {
                        saw_reset = true;
                        break;
                    }
                }
                Some(_) => continue,
                None => panic!("gui disconnected"),
            }
        }
        assert!(saw_reset, "expected OSC 111 default_bg reset");
    }

    #[test]
    fn other_versions_get_a_readable_mismatch_and_an_inventory() {
        let srv = TestServer::start();
        let mut ctl = srv.connect();
        write_frame_blocking(
            &mut ctl,
            &ClientMsg::NewSession {
                name: "work".into(),
                cols: 80,
                rows: 24,
                cwd: None,
                command: Vec::new(),
                pinned: true,
                hidden: true,
            },
        )
        .unwrap();
        read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap();

        // A client of another version reads the frozen `Error`, not a misdecoded frame, also when
        // it sent a frame only its own version knows along with its `Hello`.
        let mut hello = Vec::new();
        let version = ClientMsg::Hello {
            protocol_version: PROTOCOL_VERSION - 1,
        };
        write_frame_blocking(&mut hello, &version).unwrap();
        let mut unknown = hello.clone();
        unknown[4..].fill(0xff);
        for sent in [hello.clone(), [hello, unknown].concat()] {
            let mut old = UnixStream::connect(srv.socket()).unwrap();
            old.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            std::io::Write::write_all(&mut old, &sent).unwrap();
            match read_frame_blocking::<_, ServerMsg>(&mut old).unwrap() {
                Some(ServerMsg::Error { message }) => {
                    assert!(message.contains("protocol mismatch"), "{message}");
                }
                other => panic!("expected mismatch Error, got {other:?}"),
            }
        }

        // `iskra daemons` / the GUI see the session without a handshake.
        let probes = iskra_proto::daemons::probe_dir(srv.dir(), crate::testing::WAIT_TIMEOUT);
        assert_eq!(probes.len(), 1);
        assert_eq!(probes[0].socket, srv.socket());
        assert_eq!(
            probes[0].state,
            iskra_proto::daemons::DaemonState::Live {
                pid: Some(std::process::id()),
                sessions: Some(vec![InventorySession {
                    name: "work".into(),
                    tabs: 1,
                    panes: 1,
                    attached_clients: 0,
                }]),
            }
        );
    }

    #[test]
    fn rejects_messages_before_hello_and_sets_0600_socket_and_handles_resync() {
        let srv = TestServer::start();

        // Wait for the server socket to come up via a normal handshaked client.
        let mut gui = srv.connect();

        // Socket permissions are restricted to 0600.
        let sock_mode = std::fs::symlink_metadata(srv.socket()).unwrap().mode() & 0o777;
        assert_eq!(sock_mode, 0o600);

        // Sending a command before `ClientMsg::Hello` returns an error and closes the stream.
        let mut raw = UnixStream::connect(srv.socket()).unwrap();
        raw.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        write_frame_blocking(&mut raw, &ClientMsg::ListSessions).unwrap();
        match read_frame_blocking::<_, ServerMsg>(&mut raw).unwrap() {
            Some(ServerMsg::Error { message }) => {
                assert!(message.contains("Hello"), "unexpected error: {message}");
            }
            other => panic!("expected Error before Hello, got {other:?}"),
        }
        assert_eq!(read_frame_blocking::<_, ServerMsg>(&mut raw).unwrap(), None);

        // Normal handshaked client receives full frames on `ClientMsg::RequestResync`.
        write_frame_blocking(
            &mut gui,
            &ClientMsg::Attach {
                session: Some("resync".to_string()),
                viewport: WireViewport::for_grid(40, 10, 8, 16),
            },
        )
        .unwrap();
        let mut pane = None;
        for _ in 0..10 {
            match read_frame_blocking::<_, ServerMsg>(&mut gui).unwrap() {
                Some(ServerMsg::FrameUpdate(upd)) if upd.full => {
                    pane = Some(upd.pane);
                    if upd.seq != 0 {
                        write_frame_blocking(&mut gui, &ClientMsg::FrameAck { seq: upd.seq })
                            .unwrap();
                    }
                    break;
                }
                Some(_) => continue,
                None => panic!("gui disconnected"),
            }
        }
        let pane = pane.expect("initial full frame");

        write_frame_blocking(&mut gui, &ClientMsg::RequestResync).unwrap();
        let mut got_resync = false;
        for _ in 0..10 {
            match read_frame_blocking::<_, ServerMsg>(&mut gui).unwrap() {
                Some(ServerMsg::FrameUpdate(upd)) if upd.pane == pane && upd.full => {
                    got_resync = true;
                    break;
                }
                Some(_) => continue,
                None => panic!("gui disconnected"),
            }
        }
        assert!(got_resync, "expected full FrameUpdate after RequestResync");
    }

    #[test]
    fn validates_session_names_and_detects_single_read_dec2026_end() {
        assert!(validate_session_name("main").is_ok());
        assert!(validate_session_name("work-1").is_ok());
        assert!(validate_session_name("").is_err());
        assert!(validate_session_name("   ").is_err());
        assert!(validate_session_name("42").is_err());
        assert!(validate_session_name("a\0b").is_err());
        assert!(validate_session_name("a\nb").is_err());
        assert!(validate_session_name(&"x".repeat(256)).is_ok());
        assert!(validate_session_name(&"x".repeat(257)).is_err());

        assert!(has_dec2026_end(b"\x1b[?2026hhello\x1b[?2026l"));
        assert!(!has_dec2026_end(b"\x1b[?2026hhello"));
        assert!(!has_dec2026_end(b"plain text without esc"));
    }

    #[test]
    fn find_editor_returns_same_tab_candidates_only() {
        let srv = TestServer::start();

        let mut c = srv.connect();
        write_frame_blocking(
            &mut c,
            &ClientMsg::NewSession {
                name: "ed".into(),
                cols: 80,
                rows: 24,
                pinned: true,
                hidden: true,
                cwd: None,
                command: Vec::new(),
            },
        )
        .unwrap();
        let pane1 = match read_frame_blocking::<_, ServerMsg>(&mut c).unwrap() {
            Some(ServerMsg::PaneCreated { pane, .. }) => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        };

        // Split tab 1 to add pane2 in the same tab.
        write_frame_blocking(
            &mut c,
            &ClientMsg::SplitPane {
                session: Some("ed".into()),
                pane: Some(pane1),
                axis: SplitAxis::Horizontal,
                ratio: 0.5,
                cwd: None,
                command: None,
                focus: true,
            },
        )
        .unwrap();
        let pane2 = match read_frame_blocking::<_, ServerMsg>(&mut c).unwrap() {
            Some(ServerMsg::PaneCreated { pane, .. }) => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        };

        // Create tab 2 with pane3 (different tab — must not appear in pane1's candidates).
        write_frame_blocking(
            &mut c,
            &ClientMsg::NewTab {
                session: Some("ed".into()),
                name: Some("other".into()),
                cwd: None,
                command: None,
                focus: true,
            },
        )
        .unwrap();
        let pane3 = match read_frame_blocking::<_, ServerMsg>(&mut c).unwrap() {
            Some(ServerMsg::PaneCreated { pane, .. }) => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        };

        let mut candidates_for = |pane: PaneId| {
            write_frame_blocking(&mut c, &ClientMsg::FindEditor { pane }).unwrap();
            match read_frame_blocking::<_, ServerMsg>(&mut c).unwrap() {
                Some(ServerMsg::EditorCandidates {
                    source_child_pid,
                    candidates,
                    ..
                }) => {
                    assert!(source_child_pid > 0);
                    candidates.iter().map(|c| c.pane).collect::<Vec<PaneId>>()
                }
                other => panic!("expected EditorCandidates, got {other:?}"),
            }
        };
        // A pane is a candidate once its child has taken the terminal: until then the terminal
        // has no foreground process group, and nothing in it could be an editor. So wait for all
        // three, each asked about from its own tab, before looking at who is listed for pane1.
        crate::testing::wait_until("every pane to be a candidate in its own tab", || {
            let here = candidates_for(pane1);
            (here.contains(&pane1) && here.contains(&pane2) && candidates_for(pane3) == [pane3])
                .then_some(())
        });
        let ids = candidates_for(pane1);
        assert!(ids.contains(&pane1), "expected pane1 in {ids:?}");
        assert!(ids.contains(&pane2), "expected pane2 in {ids:?}");
        assert!(!ids.contains(&pane3), "pane3 from another tab in {ids:?}");

        // Unknown pane returns Error.
        write_frame_blocking(
            &mut c,
            &ClientMsg::FindEditor {
                pane: PaneId(999999),
            },
        )
        .unwrap();
        match read_frame_blocking::<_, ServerMsg>(&mut c).unwrap() {
            Some(ServerMsg::Error { .. }) => {}
            other => panic!("expected Error for unknown pane, got {other:?}"),
        }
    }

    #[test]
    fn quiet_working_agent_stalls_until_its_next_report() {
        let srv = TestServer::start_with_config("[agents]\nstall_after = \"300ms\"\n");
        let mut ctl = srv.connect();
        let mut spawn = |name: &str| -> PaneId {
            match rpc(
                &mut ctl,
                &ClientMsg::NewSession {
                    name: name.to_string(),
                    cols: 80,
                    rows: 24,
                    cwd: None,
                    command: vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()],
                    pinned: true,
                    hidden: false,
                },
            ) {
                ServerMsg::PaneCreated { pane, .. } => pane,
                other => panic!("expected PaneCreated, got {other:?}"),
            }
        };
        let worker = spawn("worker");
        let finished = spawn("finished");
        let mut ctl = srv.connect();
        let report = |ctl: &mut UnixStream, pane: PaneId, state: WireAgentState| {
            let msg = ClientMsg::SetAgentStatus {
                pane,
                id: None,
                state: Some(state),
                kind: None,
                progress: None,
                app: Some("claude-code".into()),
                title: None,
                message: "Bash".into(),
            };
            assert_eq!(rpc(ctl, &msg), ServerMsg::Ok);
        };

        let mut sub = srv.connect();
        let filters = vec!["status.stalled".to_string()];
        let subscribe = ClientMsg::SubscribeEvents {
            enabled: true,
            session: None,
            filters,
        };
        assert_eq!(rpc(&mut sub, &subscribe), ServerMsg::Ok);
        let next_stall = |sub: &mut UnixStream| match read_frame_blocking::<_, ServerMsg>(sub) {
            Ok(Some(ServerMsg::Event(ev))) => match ev.kind {
                WireEventKind::ProgramStatusStalled { pane, status, .. } => (pane, status),
                other => panic!("expected status.stalled, got {other:?}"),
            },
            other => panic!("expected an event, got {other:?}"),
        };
        // `stalled` alone (no states) is a valid wait: it matches only a stall.
        let mut waiter = srv.connect();
        let wait = ClientMsg::WaitForStatus {
            targets: vec![worker],
            states: Vec::new(),
            stalled: true,
            any: false,
            newer_than_ms: None,
        };
        write_frame_blocking(&mut waiter, &wait).unwrap();

        report(&mut ctl, finished, WireAgentState::Done);
        report(&mut ctl, worker, WireAgentState::Working);

        let (pane, status) = next_stall(&mut sub);
        assert_eq!(pane, worker);
        assert_eq!(status.state, WireAgentState::Working);
        // The stall counts from the last report.
        let stalled_at = status.quiet_since_ms.expect("quiet_since_ms");
        assert_eq!(stalled_at, status.updated_at_ms);
        match read_frame_blocking::<_, ServerMsg>(&mut waiter).unwrap() {
            Some(ServerMsg::WaitResult { matched, gone }) => {
                assert!(gone.is_empty());
                assert_eq!(matched.len(), 1);
                assert_eq!(matched[0].0, worker);
                assert_eq!(matched[0].1.display_state(), "stalled");
            }
            other => panic!("expected WaitResult, got {other:?}"),
        }
        // Attention order: stalled before done.
        let attention = |ctl: &mut UnixStream| match rpc(ctl, &ClientMsg::QueryAttention) {
            ServerMsg::AttentionQueue(items) => items
                .iter()
                .map(|it| (it.pane, it.status.display_state()))
                .collect::<Vec<_>>(),
            other => panic!("expected AttentionQueue, got {other:?}"),
        };
        assert_eq!(
            attention(&mut ctl),
            vec![(worker, "stalled"), (finished, "done")]
        );

        // The next report clears the stall and re-arms the timer.
        report(&mut ctl, worker, WireAgentState::Working);
        assert_eq!(attention(&mut ctl), vec![(finished, "done")]);
        let (pane, status) = next_stall(&mut sub);
        assert_eq!(pane, worker);
        assert!(status.quiet_since_ms.expect("stalled again") > stalled_at);

        // Leaving `working` clears it for good.
        report(&mut ctl, worker, WireAgentState::Done);
        assert_eq!(
            attention(&mut ctl),
            vec![(finished, "done"), (worker, "done")]
        );
    }

    /// What one client has been sent for one pane, kept the way a real client keeps it: full
    /// frames replace the rows, partial ones apply `row_copies` and then the dirty rows.
    struct PaneMirror {
        stream: UnixStream,
        pane: PaneId,
        size: (u16, u16),
        rows: Vec<String>,
        /// Absolute screen row of the top row shown, and the rows there are in all.
        top: u64,
        total: u64,
        frames: usize,
        full_frames: usize,
        /// Images whose pixels were sent and not dropped since.
        images: Vec<u32>,
        /// `(image id, row)` of the placements shown.
        placements: Vec<(u32, i32)>,
        bells: usize,
        clipboard: Vec<String>,
        ended: bool,
        /// The last frame, while the test holds its acknowledgement back.
        unacked: Option<Option<u64>>,
    }

    impl PaneMirror {
        fn new(stream: UnixStream, pane: PaneId) -> Self {
            Self {
                stream,
                pane,
                size: (0, 0),
                rows: Vec::new(),
                top: 0,
                total: 0,
                frames: 0,
                full_frames: 0,
                images: Vec::new(),
                placements: Vec::new(),
                bells: 0,
                clipboard: Vec::new(),
                ended: false,
                unacked: None,
            }
        }

        fn send(&mut self, msg: &ClientMsg) {
            write_frame_blocking(&mut self.stream, msg).unwrap();
        }

        fn shows(&self, needle: &str) -> bool {
            self.rows.iter().any(|r| r.contains(needle))
        }

        /// Read one message; frames, bells and the end of the watch for this pane are applied
        /// and acknowledged, anything else is returned.
        fn step(&mut self, what: &str) -> Option<ServerMsg> {
            let msg = read_frame_blocking::<_, ServerMsg>(&mut self.stream)
                .unwrap_or_else(|e| panic!("timed out waiting for {what}: {e}"))
                .unwrap_or_else(|| panic!("server closed the connection waiting for {what}"));
            match msg {
                ServerMsg::FrameUpdate(upd) if upd.pane == self.pane => {
                    let rows = upd.rows as usize;
                    if upd.full {
                        self.full_frames += 1;
                        self.rows = vec![String::new(); rows];
                    }
                    assert_eq!(self.rows.len(), rows, "partial frame for rows never sent");
                    self.size = (upd.cols, upd.rows);
                    self.top = upd.scrollbar.offset;
                    self.total = upd.scrollbar.total;
                    self.frames += 1;
                    if let Some(placements) = &upd.placements {
                        self.placements = placements.iter().map(|p| (p.image_id, p.row)).collect();
                        for (image, _) in &self.placements {
                            assert!(
                                self.images.contains(image),
                                "placement of an image not sent"
                            );
                        }
                    }
                    for &(dst, src) in &upd.row_copies {
                        self.rows[dst as usize] = self.rows[src as usize].clone();
                    }
                    for (y, runs) in RowBlobIter::new(&upd.rows_blob) {
                        let mut text = String::new();
                        for run in runs {
                            match run {
                                BorrowedRun::Blank { count, .. } => {
                                    text.extend(std::iter::repeat_n(' ', count as usize));
                                }
                                BorrowedRun::SingleAscii { byte, .. } => text.push(byte as char),
                                BorrowedRun::AsciiSpan { bytes, .. } => {
                                    text.extend(bytes.iter().map(|&b| b as char));
                                }
                                BorrowedRun::Utf8Span { text: t, .. }
                                | BorrowedRun::Cell { text: t, .. } => text.push_str(t),
                                BorrowedRun::LineColor(_) => {}
                            }
                        }
                        self.rows[y as usize] = text;
                    }
                    match &mut self.unacked {
                        Some(last) => *last = Some(upd.seq),
                        None => self.send(&ClientMsg::FrameAck { seq: upd.seq }),
                    }
                    None
                }
                ServerMsg::Bell { pane, .. } if pane == self.pane => {
                    self.bells += 1;
                    None
                }
                ServerMsg::ImageData(chunk) if chunk.pane == self.pane => {
                    if !self.images.contains(&chunk.image_id) {
                        self.images.push(chunk.image_id);
                    }
                    None
                }
                ServerMsg::ImageDrop { pane, image_id } if pane == self.pane => {
                    self.images.retain(|i| *i != image_id);
                    None
                }
                ServerMsg::ClipboardSet { pane, text } if pane == self.pane => {
                    self.clipboard.push(text);
                    None
                }
                ServerMsg::WatchEnded { pane } if pane == self.pane => {
                    self.ended = true;
                    None
                }
                other => Some(other),
            }
        }

        /// Apply what arrives until `done` holds.
        fn pump_until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
            while !done(self) {
                self.step(what);
            }
        }

        /// Apply what arrives until the reply to a request this client sent.
        fn reply(&mut self, what: &str) -> ServerMsg {
            loop {
                if let Some(msg) = self.step(what) {
                    return msg;
                }
            }
        }
    }

    fn watched_script(srv: &TestServer, ctl: &mut UnixStream, script: &str) -> PaneMirror {
        let msg = ClientMsg::NewSession {
            name: "script".to_string(),
            cols: 80,
            rows: 10,
            cwd: None,
            command: vec!["/bin/sh".into(), "-c".into(), script.into()],
            pinned: true,
            hidden: false,
        };
        let ServerMsg::PaneCreated { pane, .. } = rpc(ctl, &msg) else {
            panic!("expected PaneCreated");
        };
        let mut watcher = PaneMirror::new(srv.connect(), pane);
        watcher.send(&ClientMsg::WatchPane {
            pane,
            enabled: true,
        });
        assert_eq!(watcher.reply("watch reply"), ServerMsg::Ok);
        watcher.pump_until("the script to start", |w| w.shows("READY"));
        watcher
    }

    #[test]
    fn a_frame_that_was_waiting_does_not_show_half_of_the_next_update() {
        let srv = TestServer::start();
        let mut ctl = srv.connect();
        let script = "stty -echo; printf READY; read _; printf one; sleep 0.01; printf two; \
            sleep 0.01; printf '\\033[?2026hHALF'; read _; printf ' WHOLE\\033[?2026l'; read _";
        let mut watcher = watched_script(&srv, &mut ctl, script);
        let pane = watcher.pane;

        // `two` waits for the acknowledgement of `one`, and then the next update begins.
        watcher.unacked = Some(None);
        let mut before_half = Instant::now();
        type_line(&mut ctl, pane, "");
        watcher.pump_until("a frame", |w| w.unacked != Some(None));
        loop {
            let asked = Instant::now();
            let ServerMsg::CapturedText { text, .. } =
                rpc(&mut ctl, &ClientMsg::CapturePane { pane, lines: None })
            else {
                panic!("expected CapturedText");
            };
            if text.contains("HALF") {
                break;
            }
            before_half = asked;
        }
        let seq = watcher.unacked.take().flatten().expect("a frame");
        watcher.send(&ClientMsg::FrameAck { seq });

        // An update that does not end is shown all the same, after 32 ms.
        watcher.pump_until("the unfinished update", |w| w.shows("HALF"));
        assert!(
            before_half.elapsed() >= Duration::from_millis(32),
            "shown after {:?}",
            before_half.elapsed()
        );
        type_line(&mut ctl, pane, "");
        watcher.pump_until("the finished update", |w| w.shows("HALF WHOLE"));
    }

    #[test]
    fn named_keys_are_pressed_in_the_mode_the_program_asked_for() {
        let srv = TestServer::start();
        let mut ctl = srv.connect();
        // Application cursor keys, as ncurses asks for.
        let script = "stty -echo -icanon; printf '\\033[?1hREADY\\n'; \
            dd bs=1 count=6 2>/dev/null | od -An -c; read _";
        let mut watcher = watched_script(&srv, &mut ctl, script);
        let keys = ["Up", "ab", "Enter"].map(str::to_string).to_vec();
        let pane = watcher.pane;
        assert_eq!(
            rpc(&mut ctl, &ClientMsg::SendKeys { pane, keys }),
            ServerMsg::Ok
        );
        watcher.pump_until("the bytes", |w| {
            w.rows
                .iter()
                .any(|r| r.split_whitespace().eq(["033", "O", "A", "a", "b", "\\n"]))
        });
        let gone = ClientMsg::SendKeys {
            pane: PaneId(9999),
            keys: vec!["Up".to_string()],
        };
        assert!(matches!(rpc(&mut ctl, &gone), ServerMsg::Error { .. }));
    }

    #[test]
    fn a_directory_on_another_machine_is_not_used_for_new_panes() {
        let srv = TestServer::start();
        let mut ctl = srv.connect();
        // As a shell reached through ssh reports it.
        let script = "cd /dev; printf '\\033]7;file://localhost/dev\\007'; \
            printf '\\033]7;file://build-box.example/etc\\007READY'; read _";
        let watcher = watched_script(&srv, &mut ctl, script);
        wait_cwd(&mut ctl, watcher.pane, "/dev");
        let split = ClientMsg::SplitPane {
            session: None,
            pane: Some(watcher.pane),
            axis: SplitAxis::Horizontal,
            ratio: 0.5,
            cwd: None,
            command: Some(vec![
                "/bin/sh".to_string(),
                "-c".to_string(),
                "echo in $(pwd); read _".to_string(),
            ]),
            focus: true,
        };
        let ServerMsg::PaneCreated { pane, .. } = rpc(&mut ctl, &split) else {
            panic!("expected PaneCreated");
        };
        let mut split = PaneMirror::new(srv.connect(), pane);
        split.send(&ClientMsg::WatchPane {
            pane,
            enabled: true,
        });
        split.pump_until("its directory", |w| w.shows("in /"));
        assert!(split.shows("in /dev"), "{:?}", split.rows);
    }

    /// A second viewer of the pane `follower` follows, scrolled `up` rows from the bottom.
    fn scrolled_beside(srv: &TestServer, follower: &PaneMirror, up: u64) -> PaneMirror {
        let pane = follower.pane;
        let mut view = PaneMirror::new(srv.connect(), pane);
        view.send(&ClientMsg::WatchPane {
            pane,
            enabled: true,
        });
        assert_eq!(view.reply("watch reply"), ServerMsg::Ok);
        let delta = -isize::try_from(up).expect("a few rows");
        view.send(&ClientMsg::Scroll { pane, delta });
        view.pump_until("the scrolled view", |v| {
            v.total > 0 && v.top + up + u64::from(v.size.1) == v.total
        });
        view
    }

    #[test]
    fn a_scrolled_view_stays_on_its_line_when_the_pane_gets_narrower_and_wider() {
        let srv = TestServer::start();
        let mut ctl = srv.connect();
        // Lines of 60 columns: one row each at 80, two at 40.
        let script = "i=100; while [ $i -lt 160 ]; do i=$((i+1)); \
            printf 'line %s %051d\\n' $i 0; done; printf READY; read _";
        let mut follower = watched_script(&srv, &mut ctl, script);
        let mut view = scrolled_beside(&srv, &follower, 30);
        let reading = view.rows.clone();
        let first_line = reading[0][..8].to_string();
        assert!(first_line.starts_with("line 1"), "{reading:?}");

        let mut resize = |cols: u16| {
            let msg = ClientMsg::ResizeSession {
                session: "script".to_string(),
                viewport: WireViewport::for_grid(cols, 10, 8, 16),
            };
            assert_eq!(rpc(&mut ctl, &msg), ServerMsg::Ok);
        };
        resize(40);
        view.pump_until("the narrow view", |v| v.size == (40, 10));
        follower.pump_until("the narrow pane", |v| v.size == (40, 10));
        assert!(view.rows[0].starts_with(&first_line), "{:?}", view.rows);
        assert!(view.rows[2].starts_with("line "), "{:?}", view.rows);
        resize(80);
        view.pump_until("the wide view", |v| v.size == (80, 10));
        follower.pump_until("the wide pane", |v| v.size == (80, 10));
        assert_eq!(view.rows, reading);
        pump_until_mirror_matches_terminal(&mut view, &mut ctl, "the view");
        pump_until_mirror_matches_terminal(&mut follower, &mut ctl, "the live screen");
        assert!(follower.shows("READY"));
    }

    #[test]
    fn a_scrolled_view_whose_rows_are_dropped_is_at_the_top_of_what_is_left() {
        let srv = TestServer::start_with_config("[terminal]\nscrollback_lines = 1000\n");
        let mut ctl = srv.connect();
        let script = "stty -echo; i=0; while [ $i -lt 40 ]; do i=$((i+1)); echo old $i; done; \
            printf READY; read _; seq 1 30000; printf DONE; read _";
        let mut follower = watched_script(&srv, &mut ctl, script);
        let mut view = scrolled_beside(&srv, &follower, 25);
        assert!(view.shows("old "), "{:?}", view.rows);

        type_line(&mut ctl, follower.pane, "");
        follower.pump_until("the end of the output", |v| v.shows("DONE"));
        let total = follower.total;
        assert!(total < 30_000, "nothing was dropped: {total} rows");
        view.pump_until("the last row count", |v| v.total == total);
        assert_eq!(view.top, 0);
        assert!(!view.shows("old "), "{:?}", view.rows);
        assert_mirror_matches_terminal(&view, &mut ctl, "the oldest rows left");
        assert_mirror_matches_terminal(&follower, &mut ctl, "the live screen");
    }

    #[test]
    fn a_scrolled_view_follows_the_pane_once_its_scrollback_is_cleared() {
        let srv = TestServer::start();
        let mut ctl = srv.connect();
        let script = "stty -echo; seq 1 60; printf READY; read _; printf '\\033[3J'; read _; \
            printf '\\nAFTER'; read _";
        let mut follower = watched_script(&srv, &mut ctl, script);
        let mut view = scrolled_beside(&srv, &follower, 25);
        assert!(!view.shows("READY"));

        type_line(&mut ctl, follower.pane, "");
        view.pump_until("the live screen", |v| v.shows("READY") && v.total == 10);
        follower.pump_until("no history", |v| v.total == 10);
        assert_mirror_matches_terminal(&view, &mut ctl, "the view");
        assert_mirror_matches_terminal(&follower, &mut ctl, "the follower");

        type_line(&mut ctl, follower.pane, "");
        for viewer in [&mut view, &mut follower] {
            viewer.pump_until("what is printed next", |v| v.shows("AFTER"));
            assert_mirror_matches_terminal(viewer, &mut ctl, "both follow");
        }
    }

    #[test]
    fn a_second_daemon_on_a_socket_is_refused_and_leaves_the_first_alone() {
        let srv = TestServer::start();
        let mut ctl = srv.connect();
        let second = || {
            let ended = run_server_with_options(
                srv.socket(),
                // One that starts all the same ends at once, instead of the test hanging.
                Arc::new(AtomicBool::new(true)),
                ServerOptions {
                    runtime_dir: Some(srv.dir().to_path_buf()),
                    home: Some(srv.dir().to_path_buf()),
                    ..ServerOptions::from_env()
                },
            );
            ended.expect_err("a second daemon").kind()
        };
        assert_eq!(second(), io::ErrorKind::AddrInUse);
        // Also when something cleaned up the lock file under it.
        let mut lock = srv.socket().as_os_str().to_owned();
        lock.push(".lock");
        std::fs::remove_file(lock).unwrap();
        assert_eq!(second(), io::ErrorKind::AddrInUse);

        assert!(matches!(
            rpc(&mut ctl, &ClientMsg::ListSessions),
            ServerMsg::Sessions(_)
        ));
        drop(srv.connect());
    }

    #[test]
    fn a_held_view_is_sent_the_rows_that_changed_before_they_became_history() {
        let srv = TestServer::start();
        let mut ctl = srv.connect();
        let script = "stty -echo; printf 'READY\\nhalf'; read _; \
            { printf 'WHOLE\\n'; seq 1 200; } | dd bs=64k iflag=fullblock 2>/dev/null; read _";
        let mut watcher = watched_script(&srv, &mut ctl, script);
        let pane = watcher.pane;
        watcher.pump_until("the half line", |w| w.shows("half"));
        watcher.send(&ClientMsg::HoldView { pane, hold: true });
        watcher.send(&ClientMsg::ListSessions);
        while !matches!(watcher.step("the hold"), Some(ServerMsg::Sessions(_))) {}

        // More than a screen in one read: the line ends and is history in the same frame.
        type_line(&mut ctl, pane, "");
        watcher.pump_until("the new row count", |w| w.total > 200);
        assert!(watcher.shows("halfWHOLE"), "{:?}", watcher.rows);
    }

    #[test]
    fn a_scrolled_view_has_one_frame_in_flight_beside_a_follower() {
        let srv = TestServer::start();
        let mut ctl = srv.connect();
        // Repaints the top row of the screen, which a view 3 rows up reaches.
        let stop = srv.dir().join("stop");
        let script = format!(
            "seq 1 30; printf READY; read _; i=0; \
             until [ -e '{}' ]; do i=$((i+1)); printf '\\033[H%s' $i; sleep 0.002; done; \
             printf '\\033[HLAST'; read _",
            stop.display()
        );
        let mut follower = watched_script(&srv, &mut ctl, &script);
        let pane = follower.pane;
        let mut scrolled = PaneMirror::new(srv.connect(), pane);
        scrolled.send(&ClientMsg::WatchPane {
            pane,
            enabled: true,
        });
        assert_eq!(scrolled.reply("watch reply"), ServerMsg::Ok);
        scrolled.send(&ClientMsg::Scroll { pane, delta: -3 });
        scrolled.pump_until("the scrolled view", |w| {
            w.total > 0 && w.top + 3 == w.total - 10
        });

        type_line(&mut ctl, pane, "");
        scrolled.unacked = Some(None);
        let (since, first) = (Instant::now(), scrolled.frames);
        while since.elapsed() < Duration::from_millis(400) {
            follower.step("the follower's frames");
        }
        // The answer comes after every frame sent before it.
        scrolled.send(&ClientMsg::ListSessions);
        while !matches!(scrolled.step("sessions"), Some(ServerMsg::Sessions(_))) {}
        let most = since.elapsed().as_millis() / FRAME_WATCHDOG.as_millis() + 2;
        let sent = (scrolled.frames - first) as u128;
        assert!(sent > 0 && sent <= most, "{sent} frames, at most {most}");

        // It is sent what it missed once it answers, with nothing new in the pane.
        std::fs::write(&stop, "").expect("write");
        follower.pump_until("the last output", |w| w.shows("LAST"));
        let seq = scrolled.unacked.take().flatten().expect("a frame");
        scrolled.send(&ClientMsg::FrameAck { seq });
        scrolled.pump_until("the last output", |w| w.shows("LAST"));
    }

    #[test]
    fn panes_that_print_all_the_time_take_turns_on_a_slow_link() {
        let srv = TestServer::start();
        let mut ctl = srv.connect();
        let mut slow = srv.connect();
        let mut panes = Vec::new();
        for n in 0..4 {
            let msg = ClientMsg::NewSession {
                name: format!("flood{n}"),
                cols: 40,
                rows: 10,
                cwd: None,
                command: vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "while :; do echo line; sleep 0.002; done".into(),
                ],
                pinned: true,
                hidden: false,
            };
            let ServerMsg::PaneCreated { pane, .. } = rpc(&mut ctl, &msg) else {
                panic!("expected PaneCreated");
            };
            write_frame_blocking(
                &mut slow,
                &ClientMsg::WatchPane {
                    pane,
                    enabled: true,
                },
            )
            .unwrap();
            panes.push(pane);
        }
        // Every acknowledgement takes longer than the pause between two frames of a pane.
        let mut frames: HashMap<PaneId, usize> = HashMap::new();
        for _ in 0..24 {
            let upd = loop {
                if let Some(ServerMsg::FrameUpdate(upd)) = read_frame_blocking(&mut slow).unwrap()
                    && !upd.full
                {
                    break upd;
                }
            };
            *frames.entry(upd.pane).or_default() += 1;
            std::thread::sleep(Duration::from_millis(10));
            write_frame_blocking(&mut slow, &ClientMsg::FrameAck { seq: upd.seq }).unwrap();
        }
        for pane in panes {
            let count = frames.get(&pane).copied().unwrap_or_default();
            assert!(count >= 3, "frames: {frames:?}");
        }
    }

    #[test]
    fn a_program_is_told_when_its_session_turns_light() {
        let srv = TestServer::start();
        let mut ctl = srv.connect();
        let script = "stty raw -echo; printf '\\033[?2031hREADY'; \
            dd bs=1 count=9 2>/dev/null | od -An -c; sleep 60";
        let mut watcher = watched_script(&srv, &mut ctl, script);
        let dark = iskra_config::ThemePalette::kanagawa();
        let light = iskra_proto::WireTheme {
            foreground: dark.background,
            background: dark.foreground,
            cursor: dark.background,
            ansi_16: dark.ansi_16,
        };
        let msg = ClientMsg::SetTheme {
            session: Some("script".to_string()),
            theme: Some(light),
        };
        assert_eq!(rpc(&mut ctl, &msg), ServerMsg::Ok);
        watcher.pump_until("the report", |w| w.shows("[   ?   9   9   7   ;   2   n"));
    }

    #[test]
    fn reloaded_stall_after_applies_to_agents_already_working() {
        let srv = TestServer::start_with_config("[agents]\nstall_after = \"off\"\n");
        let mut ctl = srv.connect();
        let pane = match rpc(
            &mut ctl,
            &ClientMsg::NewSession {
                name: "worker".to_string(),
                cols: 80,
                rows: 24,
                cwd: None,
                command: vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()],
                pinned: true,
                hidden: false,
            },
        ) {
            ServerMsg::PaneCreated { pane, .. } => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        };
        let mut ctl = srv.connect();
        let wait_stall = ClientMsg::WaitForStatus {
            targets: vec![pane],
            states: Vec::new(),
            stalled: true,
            any: false,
            newer_than_ms: None,
        };
        // With stall detection off, a stall-only wait could never finish.
        assert!(matches!(
            rpc(&mut ctl, &wait_stall),
            ServerMsg::Error { .. }
        ));

        let report = ClientMsg::SetAgentStatus {
            pane,
            id: None,
            state: Some(WireAgentState::Working),
            kind: None,
            progress: None,
            app: Some("claude-code".into()),
            title: None,
            message: "Bash".into(),
        };
        assert_eq!(rpc(&mut ctl, &report), ServerMsg::Ok);
        let reload = |ctl: &mut UnixStream, stall_after: &str| {
            std::fs::write(
                srv.config_path(),
                format!("[agents]\nstall_after = \"{stall_after}\"\n"),
            )
            .unwrap();
            assert_eq!(rpc(ctl, &ClientMsg::ReloadConfig), ServerMsg::Ok);
        };
        let attention = |ctl: &mut UnixStream| match rpc(ctl, &ClientMsg::QueryAttention) {
            ServerMsg::AttentionQueue(items) => items
                .iter()
                .map(|it| (it.pane, it.status.display_state()))
                .collect::<Vec<_>>(),
            other => panic!("expected AttentionQueue, got {other:?}"),
        };

        // Turning it on stalls the agent that went quiet before the reload; no new report needed.
        reload(&mut ctl, "200ms");
        let mut waiter = srv.connect();
        write_frame_blocking(&mut waiter, &wait_stall).unwrap();
        match read_frame_blocking::<_, ServerMsg>(&mut waiter).unwrap() {
            Some(ServerMsg::WaitResult { matched, .. }) => {
                assert_eq!(matched.len(), 1);
                assert_eq!(matched[0].1.display_state(), "stalled");
            }
            other => panic!("expected WaitResult, got {other:?}"),
        }
        assert_eq!(attention(&mut ctl), vec![(pane, "stalled")]);

        // A threshold the quiet time hasn't reached clears the stall; so does turning it off.
        reload(&mut ctl, "1h");
        assert_eq!(attention(&mut ctl), Vec::new());

        // An in-flight stall-only waiter fails when reload disables stall detection.
        let mut pending = srv.connect();
        write_frame_blocking(&mut pending, &wait_stall).unwrap();
        // Round-trip on the same stream guarantees WaitForStatus is queued before ReloadConfig.
        assert!(matches!(
            rpc(&mut pending, &ClientMsg::QueryAttention),
            ServerMsg::AttentionQueue(_)
        ));
        reload(&mut ctl, "off");
        assert!(matches!(
            read_frame_blocking::<_, ServerMsg>(&mut pending).unwrap(),
            Some(ServerMsg::Error { .. })
        ));

        reload(&mut ctl, "200ms");
        crate::testing::wait_until("stalled again after re-enabling", || {
            (attention(&mut ctl) == vec![(pane, "stalled")]).then_some(())
        });
        reload(&mut ctl, "off");
        assert_eq!(attention(&mut ctl), Vec::new());
    }

    #[test]
    fn stalled_attention_orders_by_quiet_since_not_state_since() {
        let srv = TestServer::start_with_config("[agents]\nstall_after = \"150ms\"\n");
        let spawn = |name: &str| {
            let mut s = srv.connect();
            match rpc(
                &mut s,
                &ClientMsg::NewSession {
                    name: name.to_string(),
                    cols: 80,
                    rows: 24,
                    cwd: None,
                    command: vec!["/bin/sh".into(), "-c".into(), "exec sleep 30".into()],
                    pinned: true,
                    hidden: false,
                },
            ) {
                ServerMsg::PaneCreated { pane, .. } => pane,
                other => panic!("expected PaneCreated, got {other:?}"),
            }
        };
        let older_working = spawn("older");
        let newer_working = spawn("newer");
        let mut ctl = srv.connect();
        let report_working = |ctl: &mut UnixStream, pane: PaneId, msg: &str| {
            assert_eq!(
                rpc(
                    ctl,
                    &ClientMsg::SetAgentStatus {
                        pane,
                        id: None,
                        state: Some(WireAgentState::Working),
                        kind: None,
                        progress: None,
                        app: Some("claude-code".into()),
                        title: None,
                        message: msg.into(),
                    }
                ),
                ServerMsg::Ok
            );
        };
        let wait_stalled = |pane: PaneId| {
            let mut w = srv.connect();
            match rpc(
                &mut w,
                &ClientMsg::WaitForStatus {
                    targets: vec![pane],
                    states: Vec::new(),
                    stalled: true,
                    any: false,
                    newer_than_ms: None,
                },
            ) {
                ServerMsg::WaitResult { matched, .. } => {
                    assert_eq!(matched.len(), 1);
                    matched[0].1.clone()
                }
                other => panic!("expected WaitResult, got {other:?}"),
            }
        };

        // `older_working` enters working first, then `newer_working` enters later and stalls.
        report_working(&mut ctl, older_working, "step 1");
        let _ = wait_stalled(older_working);
        report_working(&mut ctl, newer_working, "step 1");
        let _ = wait_stalled(newer_working);

        // `older_working` re-reports working (keeps its earlier `state_since_ms`, resets quiet
        // time) and then stalls again: now `newer_working` has been quiet longer.
        report_working(&mut ctl, older_working, "step 2");
        let _ = wait_stalled(older_working);

        let items = match rpc(&mut ctl, &ClientMsg::QueryAttention) {
            ServerMsg::AttentionQueue(items) => items,
            other => panic!("expected AttentionQueue, got {other:?}"),
        };
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].pane, newer_working);
        assert_eq!(items[1].pane, older_working);
        assert!(items[1].status.state_since_ms < items[0].status.state_since_ms);
        assert!(items[0].status.quiet_since_ms < items[1].status.quiet_since_ms);
    }

    fn rpc(stream: &mut UnixStream, msg: &ClientMsg) -> ServerMsg {
        write_frame_blocking(stream, msg).unwrap();
        read_frame_blocking::<_, ServerMsg>(stream)
            .unwrap()
            .expect("server closed the connection")
    }

    fn type_line(stream: &mut UnixStream, pane: PaneId, line: &str) {
        let reply = rpc(
            stream,
            &ClientMsg::SendText {
                pane,
                text: format!("{line}\n"),
                refuse_if_waiting: false,
                bracketed: false,
                require_bracketed: false,
                require_agent: false,
            },
        );
        assert_eq!(reply, ServerMsg::Ok);
    }

    fn session_size(stream: &mut UnixStream, name: &str) -> (u16, u16) {
        match rpc(stream, &ClientMsg::ListSessions) {
            ServerMsg::Sessions(list) => {
                let s = list.iter().find(|s| s.name == name).expect("session");
                (s.cols, s.rows)
            }
            other => panic!("expected Sessions, got {other:?}"),
        }
    }

    /// The rows `mirror` holds, and the ones the terminal has at the mirror's scroll position.
    fn mirror_and_terminal_rows(
        mirror: &PaneMirror,
        ctl: &mut UnixStream,
    ) -> (Vec<String>, Vec<String>) {
        let text = match rpc(
            ctl,
            &ClientMsg::ExtractRange {
                pane: mirror.pane,
                start_row: mirror.top,
                start_col: 0,
                end_row: mirror.top + u64::from(mirror.size.1) - 1,
                end_col: mirror.size.0 - 1,
                // A block is one line per row; a line selection joins rows that soft-wrapped.
                mode: iskra_proto::WireSelectionMode::Block,
            },
        ) {
            ServerMsg::ExtractedText { text, .. } => text,
            other => panic!("expected ExtractedText, got {other:?}"),
        };
        let mut want: Vec<String> = text.split('\n').map(|r| r.trim_end().to_string()).collect();
        want.resize(mirror.rows.len(), String::new());
        let got = mirror.rows.iter().map(|r| r.trim_end().to_string());
        (got.collect(), want)
    }

    fn assert_mirror_matches_terminal(mirror: &PaneMirror, ctl: &mut UnixStream, what: &str) {
        let (got, want) = mirror_and_terminal_rows(mirror, ctl);
        assert_eq!(got, want, "{what}");
    }

    /// Apply what arrives until `mirror` holds the terminal's rows, for a mirror that follows a
    /// pane whose last output (a prompt) changes no number a frame carries.
    fn pump_until_mirror_matches_terminal(
        mirror: &mut PaneMirror,
        ctl: &mut UnixStream,
        what: &str,
    ) {
        loop {
            let (got, want) = mirror_and_terminal_rows(mirror, ctl);
            if got == want {
                return;
            }
            mirror.step(what);
        }
    }

    #[test]
    fn each_viewer_scrolls_its_own_view_of_a_pane() {
        const ROWS: u64 = 6;
        let srv = TestServer::start();
        let mut ctl = srv.connect();
        let pane = match rpc(
            &mut ctl,
            &ClientMsg::NewSession {
                name: "views".to_string(),
                cols: 40,
                rows: ROWS as u16,
                cwd: None,
                command: Vec::new(),
                pinned: true,
                hidden: true,
            },
        ) {
            ServerMsg::PaneCreated { pane, .. } => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        };
        let viewer = |what: &str| {
            let mut v = PaneMirror::new(srv.connect(), pane);
            v.send(&ClientMsg::WatchPane {
                pane,
                enabled: true,
            });
            assert_eq!(v.reply(what), ServerMsg::Ok);
            v
        };
        let mut reader = viewer("reader's watch");
        let mut typist = viewer("typist's watch");
        // A reply follows every frame the server sent this client before it: a way to see that
        // none was sent.
        let settle = |v: &mut PaneMirror| {
            v.send(&ClientMsg::ListSessions);
            assert!(matches!(v.reply("settle"), ServerMsg::Sessions(_)));
        };
        let at_bottom = |v: &PaneMirror| v.total > ROWS && v.top == v.total - ROWS;

        // A hyperlinked line, then enough output to push it far into history.
        type_line(
            &mut ctl,
            pane,
            "printf '\\033]8;;https://example.org/x\\033\\\\LINK_%s\\033]8;;\\033\\\\\\n' HERE",
        );
        type_line(
            &mut ctl,
            pane,
            "i=1; while [ $i -le 30 ]; do echo row_$i; i=$((i+1)); done",
        );
        // With the prompt after it nothing more is to come.
        let done = |v: &PaneMirror| {
            let last = v.rows.last().map_or("", |row| row.trim_end());
            v.shows("row_30") && at_bottom(v) && last.ends_with(['$', '#'])
        };
        reader.pump_until("output", done);
        typist.pump_until("output", done);

        // The reader scrolls up a line at a time until the link shows. Nothing moves for the
        // typist.
        let typist_frames = typist.frames;
        while !reader.shows("LINK_HERE") {
            let top = reader.top;
            reader.send(&ClientMsg::Scroll { pane, delta: -1 });
            reader.pump_until("a line of history", |v| v.top + 1 == top);
            assert_mirror_matches_terminal(&reader, &mut ctl, "the reader's rows after a scroll");
        }
        settle(&mut typist);
        assert_eq!(typist.frames, typist_frames, "the typist was sent a frame");
        assert!(typist.shows("row_30") && at_bottom(&typist));
        // A capture is of the live screen, wherever anybody reads.
        let captured = srv.wait_capture_contains(pane, "row_30");
        assert!(!captured.contains("LINK_HERE"), "captured: {captured:?}");

        // A row and column mean the cell each client is shown there.
        let (link_row, link_col) = reader
            .rows
            .iter()
            .enumerate()
            .find_map(|(y, r)| r.find("LINK_HERE").map(|x| (y as u16, x as u16)))
            .expect("the link is on screen");
        let link_at = |v: &mut PaneMirror| {
            v.send(&ClientMsg::QueryHyperlink {
                pane,
                row: link_row,
                col: link_col,
                open: false,
            });
            match v.reply("hyperlink") {
                ServerMsg::HyperlinkUri { uri, .. } => uri,
                other => panic!("expected HyperlinkUri, got {other:?}"),
            }
        };
        assert_eq!(
            link_at(&mut reader).as_deref(),
            Some("https://example.org/x")
        );
        assert_eq!(link_at(&mut typist), None);

        // New output reaches the typist. The reader stays on the rows it was reading and learns
        // only that there are more rows now.
        let reading = reader.rows.clone();
        type_line(&mut ctl, pane, "echo fresh_$((40+2))");
        typist.pump_until("new output", |v| v.shows("fresh_42") && at_bottom(v));
        let total = typist.total;
        reader.pump_until("the new row count", |v| v.total == total);
        assert_eq!(reader.rows, reading);
        assert_mirror_matches_terminal(&reader, &mut ctl, "the reader's rows after new output");

        // Now the typist reads history too, somewhere else, and the reader pastes a command:
        // only the reader is taken back to the bottom.
        typist.send(&ClientMsg::Scroll { pane, delta: -12 });
        typist.pump_until("history", |v| v.top + 12 == v.total - ROWS);
        let typist_reading = typist.rows.clone();
        let reader_full_frames = reader.full_frames;
        reader.send(&ClientMsg::Paste {
            pane,
            text: "echo pasted_$((40+2))".to_string(),
        });
        reader.pump_until("the bottom after a paste", at_bottom);
        assert_eq!(
            reader.full_frames, reader_full_frames,
            "the way back to the bottom is a diff against the rows the client holds"
        );
        type_line(&mut ctl, pane, "");
        reader.pump_until("the pasted command's output", |v| {
            v.shows("pasted_42") && at_bottom(v)
        });
        let total = reader.total;
        typist.pump_until("the new row count", |v| v.total == total);
        assert_eq!(typist.rows, typist_reading);
        assert_mirror_matches_terminal(&typist, &mut ctl, "the typist's rows in history");

        // Back at the bottom, both hold the same rows again, and keep doing so. The reader,
        // who was following all along, is sent nothing for it.
        pump_until_mirror_matches_terminal(&mut reader, &mut ctl, "the reader's rows");
        let (reader_frames, typist_full_frames) = (reader.frames, typist.full_frames);
        typist.send(&ClientMsg::ScrollBottom { pane });
        typist.pump_until("the bottom", |v| v.shows("pasted_42") && at_bottom(v));
        assert_eq!(typist.full_frames, typist_full_frames);
        settle(&mut reader);
        assert_eq!(
            reader.frames, reader_frames,
            "a follower was sent a frame for another client's return"
        );
        type_line(&mut ctl, pane, "echo both_$((40+2))");
        reader.pump_until("shared output", |v| v.shows("both_42") && at_bottom(v));
        typist.pump_until("shared output", |v| v.shows("both_42") && at_bottom(v));
        // The prompt can still be on its way when the output is there.
        let prompt_is_back = |v: &PaneMirror| v.rows.last().is_some_and(|r| r.contains('$'));
        reader.pump_until("the prompt", prompt_is_back);
        typist.pump_until("the prompt", prompt_is_back);
        assert_eq!(reader.rows, typist.rows);
    }

    #[test]
    fn a_held_view_keeps_its_rows_at_the_bottom_and_lands_on_the_bottom_of_another_screen() {
        const ROWS: u64 = 6;
        let srv = TestServer::start();
        let mut ctl = srv.connect();
        let pane = match rpc(
            &mut ctl,
            &ClientMsg::NewSession {
                name: "held".to_string(),
                cols: 40,
                rows: ROWS as u16,
                cwd: None,
                command: Vec::new(),
                pinned: true,
                hidden: true,
            },
        ) {
            ServerMsg::PaneCreated { pane, .. } => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        };
        let mut reader = PaneMirror::new(srv.connect(), pane);
        reader.send(&ClientMsg::WatchPane {
            pane,
            enabled: true,
        });
        assert_eq!(reader.reply("watch"), ServerMsg::Ok);
        let at_bottom = |v: &PaneMirror| v.total >= ROWS && v.top == v.total - ROWS;
        // A row of output, not the command line that asked for it.
        let line = |v: &PaneMirror, text: &str| v.rows.iter().any(|r| r.trim_end() == text);
        // Each part of the output waits for a line typed into the pane.
        type_line(
            &mut ctl,
            pane,
            "seq 1 30; read a; seq 101 120; read b; printf '\\033[?1049hALT_%s\\n' SCREEN; \
             read c; printf '\\033[?1049l'; read d; seq 201 220",
        );
        reader.pump_until("output", |v| line(v, "30") && at_bottom(v));

        // Held at the bottom, the rows stay as output arrives below them.
        reader.send(&ClientMsg::HoldView { pane, hold: true });
        reader.send(&ClientMsg::ListSessions);
        while !matches!(reader.step("the hold"), Some(ServerMsg::Sessions(_))) {}
        let (reading, top, total) = (reader.rows.clone(), reader.top, reader.total);
        type_line(&mut ctl, pane, "");
        reader.pump_until("the new row count", |v| v.total >= total + 20);
        assert_eq!((reader.rows.clone(), reader.top), (reading, top));
        assert_mirror_matches_terminal(&reader, &mut ctl, "the held rows");

        // The other screen has no history: the view shows its live screen. Back on the first
        // screen it is at the bottom, not at the top of the history, and held there.
        type_line(&mut ctl, pane, "");
        reader.pump_until("the alternate screen", |v| v.shows("ALT_SCREEN"));
        type_line(&mut ctl, pane, "");
        reader.pump_until("the first screen's bottom", |v| {
            line(v, "120") && at_bottom(v)
        });
        let (reading, total) = (reader.rows.clone(), reader.total);
        type_line(&mut ctl, pane, "");
        reader.pump_until("the last row count", |v| v.total >= total + 20);
        assert_eq!(reader.rows, reading);

        // Let go, the client follows the pane again.
        reader.send(&ClientMsg::HoldView { pane, hold: false });
        type_line(&mut ctl, pane, "echo after_$((40+2))");
        reader.pump_until("output after the hold", |v| {
            v.shows("after_42") && at_bottom(v)
        });
        pump_until_mirror_matches_terminal(&mut reader, &mut ctl, "the followed rows");
    }

    #[test]
    fn a_scrolled_view_shows_the_images_under_it() {
        const ROWS: u64 = 6;
        let srv = TestServer::start();
        let mut ctl = srv.connect();
        let pane = match rpc(
            &mut ctl,
            &ClientMsg::NewSession {
                name: "view-images".to_string(),
                cols: 40,
                rows: ROWS as u16,
                cwd: None,
                command: Vec::new(),
                pinned: true,
                hidden: true,
            },
        ) {
            ServerMsg::PaneCreated { pane, .. } => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        };
        let viewer = |what: &str| {
            let mut v = PaneMirror::new(srv.connect(), pane);
            v.send(&ClientMsg::WatchPane {
                pane,
                enabled: true,
            });
            assert_eq!(v.reply(what), ServerMsg::Ok);
            v
        };
        let mut reader = viewer("reader's watch");
        let mut follower = viewer("follower's watch");
        let at_bottom = |v: &PaneMirror| v.total > ROWS && v.top == v.total - ROWS;

        // A 2x2 image, then enough output to push it off the screen.
        type_line(
            &mut ctl,
            pane,
            "printf '\\033_Ga=T,f=32,s=2,v=2,i=77,q=2;/wAA/wD/AP8AAP//////gA==\\033\\\\'",
        );
        reader.pump_until("the image", |v| v.placements.len() == 1);
        follower.pump_until("the image", |v| v.placements.len() == 1);
        type_line(
            &mut ctl,
            pane,
            "i=1; while [ $i -le 20 ]; do echo row_$i; i=$((i+1)); done",
        );
        let scrolled_off =
            |v: &PaneMirror| v.shows("row_20") && at_bottom(v) && v.placements.is_empty();
        reader.pump_until("the image scrolled off", scrolled_off);
        follower.pump_until("the image scrolled off", scrolled_off);

        // The reader scrolls back to it: the image is placed in its view, and moves with it.
        while reader.placements.is_empty() {
            let top = reader.top;
            reader.send(&ClientMsg::Scroll { pane, delta: -1 });
            reader.pump_until("a line of history", |v| v.top + 1 == top);
        }
        assert_eq!(reader.placements, vec![(77, 0)]);
        let top = reader.top;
        reader.send(&ClientMsg::Scroll { pane, delta: -1 });
        reader.pump_until("another line of history", |v| v.top + 1 == top);
        assert_eq!(reader.placements, vec![(77, 1)]);

        // The follower still has none, and neither has the reader once back at the bottom.
        follower.send(&ClientMsg::ListSessions);
        assert!(matches!(follower.reply("settle"), ServerMsg::Sessions(_)));
        assert!(follower.placements.is_empty());
        reader.send(&ClientMsg::ScrollBottom { pane });
        reader.pump_until("the bottom", scrolled_off);
    }

    #[test]
    fn watched_pane_streams_frames_and_resizes_without_an_attached_client() {
        let srv = TestServer::start();
        let mut ctl = srv.connect();
        let pane = match rpc(
            &mut ctl,
            &ClientMsg::NewSession {
                name: "free".to_string(),
                cols: 40,
                rows: 10,
                cwd: None,
                command: Vec::new(),
                pinned: true,
                hidden: true,
            },
        ) {
            ServerMsg::PaneCreated { pane, .. } => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        };

        // Watching needs no attach: the reply is followed by a full frame at the pane's size.
        let mut watcher = PaneMirror::new(srv.connect(), pane);
        watcher.send(&ClientMsg::WatchPane {
            pane,
            enabled: true,
        });
        assert_eq!(watcher.reply("watch reply"), ServerMsg::Ok);
        watcher.pump_until("first full frame", |w| w.full_frames >= 1);
        assert_eq!(watcher.size, (40, 10));

        // Output and pane notices reach the watcher.
        type_line(&mut ctl, pane, "echo watch_$((40+2)); printf '\\a'");
        watcher.pump_until("output and bell", |w| w.shows("watch_42") && w.bells == 1);

        // An unknown pane can't be watched.
        watcher.send(&ClientMsg::WatchPane {
            pane: PaneId(999_999),
            enabled: true,
        });
        assert!(matches!(
            watcher.reply("unknown pane reply"),
            ServerMsg::Error { .. }
        ));

        // The session is sized without a window, pinned or not; the PTY follows.
        assert_eq!(
            rpc(
                &mut ctl,
                &ClientMsg::ResizeSession {
                    session: "free".to_string(),
                    viewport: WireViewport::for_grid(50, 12, 8, 16),
                },
            ),
            ServerMsg::Ok
        );
        watcher.pump_until("full frame after resize", |w| w.size == (50, 12));
        assert_eq!(watcher.full_frames, 2);
        type_line(&mut ctl, pane, "echo size=$(stty size)");
        watcher.pump_until("resized pty", |w| w.shows("size=12 50"));
        assert!(matches!(
            rpc(
                &mut ctl,
                &ClientMsg::ResizeSession {
                    session: "nope".to_string(),
                    viewport: WireViewport::for_grid(50, 12, 8, 16),
                },
            ),
            ServerMsg::Error { .. }
        ));

        // A GUI attaching makes a second viewer. Its full frame goes to the watcher as well, so
        // both hold the same rows, and its window doesn't resize the pinned session.
        let mut gui = PaneMirror::new(srv.connect(), pane);
        gui.send(&ClientMsg::Attach {
            session: Some("free".to_string()),
            viewport: WireViewport::for_grid(200, 50, 10, 20),
        });
        assert!(matches!(
            gui.reply("attach reply"),
            ServerMsg::Attached { .. }
        ));
        gui.pump_until("attach full frame", |g| g.full_frames >= 1);
        watcher.pump_until("full frame for the new viewer", |w| w.full_frames >= 3);
        assert_eq!(session_size(&mut ctl, "free"), (50, 12));

        // OSC 52 clipboard writes reach the attached GUI, never a passive watcher.
        type_line(&mut ctl, pane, "printf '\\033]52;c;aXNrcmEtb3NjNTI=\\007'");
        gui.pump_until("attached clipboard write", |g| {
            g.clipboard.iter().any(|c| c == "iskra-osc52")
        });
        watcher.send(&ClientMsg::ListSessions);
        assert!(matches!(watcher.reply("sessions"), ServerMsg::Sessions(_)));
        assert!(watcher.clipboard.is_empty());
        for n in 0..30 {
            type_line(&mut ctl, pane, &format!("echo scroll_$(({n}+100))"));
        }
        watcher.pump_until("scrolled output", |w| w.shows("scroll_129"));
        gui.pump_until("scrolled output", |g| g.shows("scroll_129"));
        // `read` keeps the shell from printing a prompt, so this screen is final.
        type_line(&mut ctl, pane, "clear; echo settled_$((1+1)); read _");
        watcher.pump_until("settled screen", |w| w.shows("settled_2"));
        gui.pump_until("settled screen", |g| g.shows("settled_2"));
        assert_eq!(watcher.rows, gui.rows);
        type_line(&mut ctl, pane, "");

        // A new tab takes the pane out of the layout: the GUI stops viewing it, the watcher
        // doesn't.
        gui.send(&ClientMsg::NewTab {
            session: None,
            name: None,
            cwd: None,
            command: None,
            focus: true,
        });
        let other_pane = match gui.reply("new tab reply") {
            ServerMsg::PaneCreated { pane, .. } => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        };
        type_line(&mut ctl, pane, "echo hidden_$((1+1))");
        watcher.pump_until("output of a pane on an inactive tab", |w| {
            w.shows("hidden_2")
        });
        // A frame for the GUI would have been sent along with the watcher's, before this reply.
        gui.send(&ClientMsg::ListSessions);
        while !matches!(gui.reply("sessions"), ServerMsg::Sessions(_)) {}
        assert!(!gui.shows("hidden_2"));

        // After unwatching, nothing more arrives for the pane.
        watcher.send(&ClientMsg::WatchPane {
            pane,
            enabled: false,
        });
        assert_eq!(watcher.reply("unwatch reply"), ServerMsg::Ok);
        type_line(&mut ctl, pane, "echo unwatched_$((1+1))");
        srv.wait_capture_contains(pane, "unwatched_2");
        watcher.send(&ClientMsg::ListSessions);
        assert!(matches!(watcher.reply("sessions"), ServerMsg::Sessions(_)));
        assert!(!watcher.shows("unwatched_2"));

        // Watching again resyncs, and the watch ends when the pane exits...
        watcher.send(&ClientMsg::WatchPane {
            pane,
            enabled: true,
        });
        assert_eq!(watcher.reply("watch reply"), ServerMsg::Ok);
        watcher.pump_until("resync", |w| w.shows("unwatched_2"));
        type_line(&mut ctl, pane, "exit");
        watcher.pump_until("end of watch on exit", |w| w.ended);

        // ...or when its session is killed.
        let mut other = PaneMirror::new(srv.connect(), other_pane);
        other.send(&ClientMsg::WatchPane {
            pane: other_pane,
            enabled: true,
        });
        assert_eq!(other.reply("watch reply"), ServerMsg::Ok);
        assert_eq!(
            rpc(
                &mut ctl,
                &ClientMsg::KillSession {
                    target: "free".to_string(),
                },
            ),
            ServerMsg::Ok
        );
        other.pump_until("end of watch on kill", |o| o.ended);
    }

    #[test]
    fn an_attach_that_resizes_the_session_updates_clients_already_attached() {
        let srv = TestServer::start();
        let attach = |cols, rows| ClientMsg::Attach {
            session: Some("shared".to_string()),
            viewport: WireViewport::for_grid(cols, rows, 10, 20),
        };
        let mut first = srv.connect();
        assert!(matches!(
            rpc(&mut first, &attach(80, 24)),
            ServerMsg::Attached { .. }
        ));
        // A second window of another size attaches; the session takes its size.
        let mut second = srv.connect();
        assert!(matches!(
            rpc(&mut second, &attach(100, 30)),
            ServerMsg::Attached { .. }
        ));
        assert_eq!(session_size(&mut srv.connect(), "shared"), (100, 30));

        // Whatever the first client was sent because of that attach precedes this reply.
        write_frame_blocking(&mut first, &ClientMsg::ListSessions).unwrap();
        let (mut layout, mut frame) = (None, None);
        loop {
            match read_frame_blocking::<_, ServerMsg>(&mut first).unwrap() {
                Some(ServerMsg::LayoutUpdate(l)) => layout = Some(l),
                Some(ServerMsg::FrameUpdate(upd)) => frame = Some((upd.cols, upd.rows)),
                Some(ServerMsg::Sessions(_)) => break,
                Some(_) => {}
                None => panic!("server closed the connection"),
            }
        }
        // It knows the new geometry, and the frames it holds match it.
        let layout = layout.expect("a layout");
        assert_eq!(layout.viewport.grid(layout.viewport.bounds()), (100, 30));
        assert_eq!(frame, Some((100, 30)));
    }

    #[test]
    fn a_new_pane_reports_the_directory_it_was_started_in_at_once() {
        let srv = TestServer::start();
        let dir = srv.dir().join("work");
        std::fs::create_dir(&dir).unwrap();
        // `/proc` reports the resolved path once the program runs.
        let dir = std::fs::canonicalize(&dir).unwrap();
        let dir = dir.to_string_lossy().into_owned();

        let mut ctl = srv.connect();
        // No waiting between the two requests: the answer must not depend on how far the new
        // pane's program has got.
        for n in 0..40 {
            let name = format!("s{n}");
            let reply = rpc(
                &mut ctl,
                &ClientMsg::NewSession {
                    name: name.clone(),
                    cols: 80,
                    rows: 24,
                    cwd: Some(dir.clone()),
                    command: Vec::new(),
                    pinned: false,
                    hidden: false,
                },
            );
            assert!(matches!(reply, ServerMsg::PaneCreated { .. }), "{reply:?}");
            let ServerMsg::OverviewUpdate(ov) = rpc(&mut ctl, &ClientMsg::GetOverview) else {
                panic!("expected OverviewUpdate");
            };
            let session = ov.iter().find(|s| s.name == name).expect("the new session");
            let cwd = session.tabs[0].panes[0].cwd.as_deref();
            assert_eq!(cwd, Some(dir.as_str()), "session {name}");
        }
    }

    #[test]
    fn a_session_fits_the_window_that_is_left_when_another_leaves() {
        let small = WireViewport::for_grid(60, 20, 10, 20);
        let large = WireViewport::for_grid(120, 40, 10, 20);
        let attach = |window: &mut UnixStream, viewport| {
            let msg = ClientMsg::Attach {
                session: Some("work".to_string()),
                viewport,
            };
            write_frame_blocking(window, &msg).unwrap();
        };
        // The size of the next layout, and how many cells its pane has.
        let laid_out = |window: &mut UnixStream| loop {
            match read_frame_blocking::<_, ServerMsg>(window).unwrap() {
                Some(ServerMsg::LayoutUpdate(l)) => break (l.viewport, l.panes[0].cols),
                Some(_) => {}
                None => panic!("server closed the connection"),
            }
        };
        let elsewhere = ClientMsg::SwitchSession {
            session: "elsewhere".to_string(),
            create_if_missing: true,
            cwd: None,
            viewport: large,
        };
        let attach_elsewhere = ClientMsg::Attach {
            session: Some("elsewhere".to_string()),
            viewport: large,
        };
        for leave in [
            None,
            Some(ClientMsg::Detach),
            Some(ClientMsg::Leave),
            Some(elsewhere),
            Some(attach_elsewhere),
        ] {
            let srv = TestServer::start();
            let mut stays = srv.connect();
            attach(&mut stays, small);
            assert_eq!(laid_out(&mut stays), (small, 60));
            let mut leaves = srv.connect();
            attach(&mut leaves, large);
            assert_eq!(laid_out(&mut stays), (large, 120));

            // Using the smaller one changes nothing: the next layout is the one asked for here.
            write_frame_blocking(&mut stays, &ClientMsg::WindowFocus { focused: true }).unwrap();
            assert!(matches!(
                rpc(&mut srv.connect(), &ClientMsg::GetOverview),
                ServerMsg::OverviewUpdate(_)
            ));
            let larger = WireViewport::for_grid(130, 40, 10, 20);
            let resize = ClientMsg::ResizeViewport { viewport: larger };
            write_frame_blocking(&mut leaves, &resize).unwrap();
            assert_eq!(laid_out(&mut stays), (larger, 130));

            match &leave {
                Some(msg) => write_frame_blocking(&mut leaves, msg).unwrap(),
                None => drop(leaves),
            }
            assert_eq!(laid_out(&mut stays), (small, 60), "{leave:?}");
        }
    }

    #[test]
    fn a_session_without_a_directory_starts_at_home_and_has_no_root() {
        let srv = TestServer::start();
        let home = std::fs::canonicalize(srv.dir()).unwrap();
        let mut gui = srv.connect();
        let viewport = WireViewport::for_grid(80, 24, 10, 20);
        let attach = ClientMsg::Attach {
            session: Some("first".to_string()),
            viewport,
        };
        write_frame_blocking(&mut gui, &attach).unwrap();
        let switch = ClientMsg::SwitchSession {
            session: "second".to_string(),
            create_if_missing: true,
            cwd: None,
            viewport,
        };
        write_frame_blocking(&mut gui, &switch).unwrap();
        for _ in 0..2 {
            while !matches!(
                read_frame_blocking::<_, ServerMsg>(&mut gui).unwrap(),
                Some(ServerMsg::Attached { .. })
            ) {}
        }
        let ServerMsg::OverviewUpdate(sessions) = rpc(&mut srv.connect(), &ClientMsg::GetOverview)
        else {
            panic!("expected OverviewUpdate");
        };
        assert_eq!(sessions.len(), 2);
        for s in sessions {
            assert_eq!(s.cwd, None, "{}", s.name);
            let cwd = s.tabs[0].panes[0].cwd.as_deref();
            assert_eq!(cwd, home.to_str(), "{}", s.name);
        }
    }

    #[test]
    fn last_pane_exit_with_dead_event_subscriber_keeps_daemon_alive() {
        let srv = TestServer::start();
        let mut gui = srv.connect();
        assert!(matches!(
            rpc(
                &mut gui,
                &ClientMsg::Attach {
                    session: Some("ephemeral".to_string()),
                    viewport: WireViewport::for_grid(80, 24, 10, 20),
                },
            ),
            ServerMsg::Attached { .. }
        ));
        // Subscribe to overview so `disconnect_client` calls `broadcast_overview_if_needed()`.
        write_frame_blocking(&mut gui, &ClientMsg::SubscribeOverview { enabled: true }).unwrap();
        loop {
            match read_frame_blocking::<_, ServerMsg>(&mut gui).unwrap() {
                Some(ServerMsg::OverviewUpdate(_)) => break,
                Some(_) => {}
                None => panic!("gui disconnected"),
            }
        }

        // A second attached event subscriber that shuts down its read side right before the last
        // pane exits, forcing `send_to_client` -> `disconnect_client` during `PaneExited`.
        let mut sub = srv.connect();
        assert!(matches!(
            rpc(
                &mut sub,
                &ClientMsg::Attach {
                    session: Some("ephemeral".to_string()),
                    viewport: WireViewport::for_grid(80, 24, 10, 20),
                },
            ),
            ServerMsg::Attached { .. }
        ));
        write_frame_blocking(
            &mut sub,
            &ClientMsg::SubscribeEvents {
                enabled: true,
                filters: Vec::new(),
                session: None,
            },
        )
        .unwrap();
        // Close the read side (and drop later) without closing the socket yet so the peer write
        // fails with EPIPE inside `emit_event_raw`.
        sub.shutdown(std::net::Shutdown::Read).unwrap();
        drop(sub);

        let mut ctl = srv.connect();
        let ServerMsg::PaneCreated { pane, .. } = rpc(
            &mut ctl,
            &ClientMsg::NewSession {
                name: "keeper".to_string(),
                cols: 80,
                rows: 24,
                cwd: None,
                command: Vec::new(),
                pinned: false,
                hidden: false,
            },
        ) else {
            panic!("expected PaneCreated");
        };
        let _ = pane;

        // Close the sole pane of `ephemeral` and confirm the daemon stays healthy.
        assert_eq!(
            rpc(
                &mut ctl,
                &ClientMsg::ClosePane {
                    session: Some("ephemeral".to_string()),
                    pane: None,
                },
            ),
            ServerMsg::Ok
        );
        let ServerMsg::Sessions(sessions) = rpc(&mut ctl, &ClientMsg::ListSessions) else {
            panic!("daemon failed after last-pane exit");
        };
        assert!(sessions.iter().any(|s| s.name == "keeper"));
    }

    #[test]
    fn pty_child_gets_default_sigpipe() {
        let srv = TestServer::start();
        let mut ctl = srv.connect();
        // If SIGPIPE were SIG_IGN (inherited from Rust's runtime), the inner shell would ignore
        // `kill -PIPE $$` and exit 0 instead of dying with signal 13 (shell status 141).
        let ServerMsg::PaneCreated { pane, .. } = rpc(
            &mut ctl,
            &ClientMsg::NewSession {
                name: "sigpipe".to_string(),
                cols: 80,
                rows: 24,
                cwd: None,
                command: vec![
                    "/bin/sh".to_string(),
                    "-c".to_string(),
                    "sh -c 'kill -PIPE $$'; printf 'SIGPIPE_RC=%d\\n' \"$?\"; sleep 5".to_string(),
                ],
                pinned: false,
                hidden: false,
            },
        ) else {
            panic!("expected PaneCreated");
        };
        let mut mirror = PaneMirror::new(srv.connect(), pane);
        mirror.send(&ClientMsg::WatchPane {
            pane,
            enabled: true,
        });
        assert_eq!(mirror.reply("watch reply"), ServerMsg::Ok);
        mirror.pump_until("sigpipe exit status", |m| m.shows("SIGPIPE_RC=141"));
    }

    #[test]
    fn pane_notes_enforce_count_cap() {
        let srv = TestServer::start();
        let mut ctl = srv.connect();
        let ServerMsg::PaneCreated { pane, .. } = rpc(
            &mut ctl,
            &ClientMsg::NewSession {
                name: "notes".to_string(),
                cols: 80,
                rows: 24,
                cwd: None,
                command: Vec::new(),
                pinned: false,
                hidden: false,
            },
        ) else {
            panic!("expected PaneCreated");
        };
        for i in 0..MAX_PANE_NOTES_COUNT {
            let reply = rpc(
                &mut ctl,
                &ClientMsg::Request {
                    id: iskra_proto::RequestId(i as u64 + 1),
                    request: WireRequest::AddNote {
                        pane,
                        quote: String::new(),
                        note: String::new(),
                    },
                },
            );
            assert!(
                matches!(
                    reply,
                    ServerMsg::Reply {
                        reply: WireReply::Ok,
                        ..
                    }
                ),
                "note {i} failed: {reply:?}"
            );
        }
        let over = rpc(
            &mut ctl,
            &ClientMsg::Request {
                id: iskra_proto::RequestId(MAX_PANE_NOTES_COUNT as u64 + 1),
                request: WireRequest::AddNote {
                    pane,
                    quote: String::new(),
                    note: String::new(),
                },
            },
        );
        assert!(
            matches!(
                over,
                ServerMsg::Reply {
                    reply: WireReply::Error { .. },
                    ..
                }
            ),
            "expected count-cap error, got {over:?}"
        );
    }

    #[test]
    fn mux_requests_answer_by_id_and_give_new_panes_their_env() {
        let srv = TestServer::start();
        let mut ctl = srv.connect();
        let mut next_id = 0;
        let mut request = |ctl: &mut UnixStream, request: WireRequest| {
            next_id += 1;
            let id = iskra_proto::RequestId(next_id);
            match rpc(ctl, &ClientMsg::Request { id, request }) {
                ServerMsg::Reply { id: got, reply } if got == id => reply,
                other => panic!("expected the reply to request {}, got {other:?}", id.0),
            }
        };
        let env = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };

        let WireReply::PaneCreated {
            session,
            tab,
            pane: first,
        } = request(
            &mut ctl,
            WireRequest::NewSession {
                name: "work".to_string(),
                cols: 80,
                rows: 24,
                cwd: None,
                start_cwd: None,
                command: Vec::new(),
                env: env(&[("ROLE", "first")]),
                pinned: false,
                hidden: false,
            },
        )
        else {
            panic!("expected PaneCreated");
        };
        // A sibling is told the first pane's id before its program starts.
        let WireReply::PaneCreated {
            session: split_session,
            tab: split_tab,
            pane: second,
        } = request(
            &mut ctl,
            WireRequest::SplitPane {
                session: None,
                pane: Some(first),
                axis: SplitAxis::Horizontal,
                ratio: 0.5,
                cwd: None,
                command: Some(vec![
                    "sh".to_string(),
                    "-c".to_string(),
                    "echo \"peer=$PEER_PANE role=$ROLE me=$ISKRA_PANE\"; exec cat".to_string(),
                ]),
                env: env(&[("PEER_PANE", &first.0.to_string()), ("ROLE", "second")]),
                focus: false,
            },
        )
        else {
            panic!("expected PaneCreated");
        };
        assert_eq!((split_session, split_tab), (session, tab));
        srv.wait_capture_contains(
            second,
            &format!("peer={} role=second me={}", first.0, second.0),
        );

        // iskra's own variables cannot be given; nothing is started.
        let refused = request(
            &mut ctl,
            WireRequest::NewTab {
                session: Some("work".to_string()),
                name: None,
                cwd: None,
                command: None,
                env: env(&[("ISKRA_PANE", "1")]),
                focus: false,
            },
        );
        assert!(
            matches!(&refused, WireReply::Error { message } if message.contains("set by iskra")),
            "{refused:?}"
        );

        assert_eq!(
            request(&mut ctl, WireRequest::FocusPane { pane: second }),
            WireReply::Ok
        );
        let WireReply::Overview(overview) = request(&mut ctl, WireRequest::GetOverview) else {
            panic!("expected Overview");
        };
        let work = overview.iter().find(|s| s.id == session).expect("session");
        assert_eq!(work.tabs.len(), 1, "the refused tab was never made");
        assert_eq!(work.focused_pane, second);

        let WireReply::CapturedText { text, .. } = request(
            &mut ctl,
            WireRequest::CapturePane {
                pane: second,
                lines: None,
            },
        ) else {
            panic!("expected CapturedText");
        };
        assert!(text.contains("role=second"), "{text}");
        assert_eq!(
            request(
                &mut ctl,
                WireRequest::ClosePane {
                    session: None,
                    pane: Some(second),
                    if_idle: false,
                }
            ),
            WireReply::Ok
        );
        let missing = request(&mut ctl, WireRequest::FocusPane { pane: second });
        assert!(matches!(missing, WireReply::Error { .. }), "{missing:?}");
    }

    #[test]
    fn a_session_directory_is_taken_from_a_pane_and_cleared_and_tabs_can_start_at_home() {
        let srv = TestServer::start();
        let mut ctl = srv.connect();
        let home = std::fs::canonicalize(srv.dir()).unwrap();
        let project = home.join("project");
        std::fs::create_dir(&project).unwrap();
        let [home, project] = [home, project].map(|p| p.to_string_lossy().into_owned());
        let where_am_i = || -> Vec<String> {
            let script = "echo in:$(pwd):; exec sleep 60";
            vec!["/bin/sh".into(), "-c".into(), script.into()]
        };
        let created = rpc(
            &mut ctl,
            &ClientMsg::NewSession {
                name: "proj".to_string(),
                cols: 200,
                rows: 24,
                cwd: Some(project.clone()),
                command: where_am_i(),
                pinned: true,
                hidden: false,
            },
        );
        let ServerMsg::PaneCreated { pane: first, .. } = created else {
            panic!("expected PaneCreated, got {created:?}");
        };
        srv.wait_capture_contains(first, &format!("in:{project}:"));
        let set_cwd = |ctl: &mut UnixStream, cwd: WireSessionCwd| {
            let session = Some("proj".to_string());
            let reply = rpc(ctl, &ClientMsg::SetSessionCwd { session, cwd });
            assert_eq!(reply, ServerMsg::Ok);
            let ServerMsg::OverviewUpdate(sessions) = rpc(ctl, &ClientMsg::GetOverview) else {
                panic!("expected OverviewUpdate");
            };
            let session = sessions.into_iter().find(|s| s.name == "proj");
            session.expect("the session").cwd
        };
        let new_tab = |ctl: &mut UnixStream| {
            let tab = ClientMsg::NewTab {
                session: Some("proj".to_string()),
                name: None,
                cwd: None,
                command: Some(where_am_i()),
                focus: true,
            };
            match rpc(ctl, &tab) {
                ServerMsg::PaneCreated { pane, .. } => pane,
                other => panic!("expected PaneCreated, got {other:?}"),
            }
        };

        // Cleared, a tab starts where the focused pane is.
        assert_eq!(set_cwd(&mut ctl, WireSessionCwd::Clear), None);
        let second = new_tab(&mut ctl);
        srv.wait_capture_contains(second, &format!("in:{project}:"));

        // At home, whatever the session's directory is.
        let elsewhere = WireSessionCwd::Set("/".to_string());
        assert_eq!(set_cwd(&mut ctl, elsewhere).as_deref(), Some("/"));
        let mut cfg = Config::default();
        cfg.terminal.new_tab_cwd = NewTabCwd::Home;
        let apply = ClientMsg::ApplyServerConfig {
            config: cfg.server_settings().to_wire(),
            announce: false,
        };
        assert_eq!(rpc(&mut ctl, &apply), ServerMsg::Ok);
        let third = new_tab(&mut ctl);
        srv.wait_capture_contains(third, &format!("in:{home}:"));

        // Of the focused pane, and of one that is named.
        let focused = set_cwd(&mut ctl, WireSessionCwd::FromPane(None));
        assert_eq!(focused, Some(home));
        let named = set_cwd(&mut ctl, WireSessionCwd::FromPane(Some(first)));
        assert_eq!(named, Some(project));
    }

    #[test]
    fn session_cwd_and_new_tab_cwd_policies() {
        let server = TestServer::start();
        let mut ctl = server.connect();

        let base = std::env::temp_dir().join(format!("iskra-sess-cwd-{}", std::process::id()));
        let dir_a = base.join("proj-a");
        let dir_b = base.join("proj-b");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        let dir_a_canon = std::fs::canonicalize(&dir_a).unwrap();
        let dir_b_canon = std::fs::canonicalize(&dir_b).unwrap();
        let dir_a_s = dir_a_canon.to_string_lossy().into_owned();
        let dir_b_s = dir_b_canon.to_string_lossy().into_owned();

        let rpc = |stream: &mut UnixStream, msg: &ClientMsg| -> ServerMsg {
            write_frame_blocking(stream, msg).unwrap();
            read_frame_blocking::<_, ServerMsg>(stream)
                .unwrap()
                .expect("reply")
        };

        // Create a project session rooted at `dir_a`.
        let created = rpc(
            &mut ctl,
            &ClientMsg::NewSession {
                name: "proj".to_string(),
                cols: 80,
                rows: 24,
                cwd: Some(dir_a_s.clone()),
                command: Vec::new(),
                pinned: false,
                hidden: false,
            },
        );
        let ServerMsg::PaneCreated { pane: p1, .. } = created else {
            panic!("expected PaneCreated, got {created:?}");
        };

        // Overview reports `session.cwd == dir_a`.
        let ServerMsg::OverviewUpdate(ov) = rpc(&mut ctl, &ClientMsg::GetOverview) else {
            panic!("expected OverviewUpdate");
        };
        let proj = ov.iter().find(|s| s.name == "proj").expect("proj session");
        assert_eq!(proj.cwd.as_deref(), Some(dir_a_s.as_str()));

        // Move pane 1 to `dir_b` via `cd`, then open a new tab: with default `new_tab_cwd = "session"`,
        // the new tab must open at `dir_a`, while splitting pane 1 must stay in `dir_b`.
        let _ = rpc(
            &mut ctl,
            &ClientMsg::SendText {
                pane: p1,
                text: format!("cd {dir_b_s}\n"),
                refuse_if_waiting: false,
                bracketed: false,
                require_bracketed: false,
                require_agent: false,
            },
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            assert!(Instant::now() < deadline, "timed out waiting for cd");
            let ServerMsg::OverviewUpdate(ov) = rpc(&mut ctl, &ClientMsg::GetOverview) else {
                panic!("expected overview");
            };
            let p1_cwd = ov
                .iter()
                .find(|s| s.name == "proj")
                .and_then(|s| s.tabs.first())
                .and_then(|t| t.panes.iter().find(|p| p.id == p1))
                .and_then(|p| p.cwd.as_deref());
            if p1_cwd == Some(dir_b_s.as_str()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        // Split pane 1 -> inherits pane 1's cwd (`dir_b`).
        let ServerMsg::PaneCreated { pane: split_p, .. } = rpc(
            &mut ctl,
            &ClientMsg::SplitPane {
                session: Some("proj".to_string()),
                pane: Some(p1),
                axis: SplitAxis::Horizontal,
                ratio: 0.5,
                cwd: None,
                command: Some(vec![
                    "sh".into(),
                    "-c".into(),
                    "basename \"$PWD\"; sleep 5".into(),
                ]),
                focus: false,
            },
        ) else {
            panic!("expected PaneCreated for split");
        };

        // New tab -> uses `Session.cwd` (`dir_a`), NOT pane 1's `dir_b`.
        let ServerMsg::PaneCreated { pane: tab2_p, .. } = rpc(
            &mut ctl,
            &ClientMsg::NewTab {
                session: Some("proj".to_string()),
                name: Some("tab2".to_string()),
                cwd: None,
                command: Some(vec![
                    "sh".into(),
                    "-c".into(),
                    "basename \"$PWD\"; sleep 5".into(),
                ]),
                focus: true,
            },
        ) else {
            panic!("expected PaneCreated for tab2");
        };

        let wait_capture = |stream: &mut UnixStream, pane: PaneId, needle: &str| {
            let dl = Instant::now() + Duration::from_secs(3);
            loop {
                let ServerMsg::CapturedText { text, .. } =
                    rpc(stream, &ClientMsg::CapturePane { pane, lines: None })
                else {
                    panic!("expected CapturedText");
                };
                if text.contains(needle) {
                    return;
                }
                assert!(
                    Instant::now() < dl,
                    "pane {} did not print `{needle}`; screen:\n{text}",
                    pane.0
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        // The directory's name and not its path, which wraps in a split pane once the temp dir
        // is long enough.
        wait_capture(&mut ctl, split_p, "proj-b");
        wait_capture(&mut ctl, tab2_p, "proj-a");

        // Pin `Session.cwd` to `dir_b` via `SetSessionCwd`, and confirm a third tab starts in `dir_b`.
        assert!(matches!(
            rpc(
                &mut ctl,
                &ClientMsg::SetSessionCwd {
                    session: Some("proj".to_string()),
                    cwd: WireSessionCwd::Set(dir_b_s.clone()),
                }
            ),
            ServerMsg::Ok
        ));
        let ServerMsg::PaneCreated { pane: tab3_p, .. } = rpc(
            &mut ctl,
            &ClientMsg::NewTab {
                session: Some("proj".to_string()),
                name: Some("tab3".to_string()),
                cwd: None,
                command: Some(vec![
                    "sh".into(),
                    "-c".into(),
                    "basename \"$PWD\"; sleep 5".into(),
                ]),
                focus: true,
            },
        ) else {
            panic!("expected PaneCreated for tab3");
        };
        wait_capture(&mut ctl, tab3_p, "proj-b");

        // With the session's directory gone, a tab starts where the focused pane is and says why.
        std::fs::remove_dir_all(&dir_b).unwrap();
        assert!(matches!(
            rpc(&mut ctl, &ClientMsg::FocusPane { pane: tab2_p }),
            ServerMsg::FocusMoved { .. }
        ));
        let ServerMsg::PaneCreated { pane: gone_p, .. } = rpc(
            &mut ctl,
            &ClientMsg::NewTab {
                session: Some("proj".to_string()),
                name: Some("gone".to_string()),
                cwd: None,
                command: Some(vec![
                    "sh".into(),
                    "-c".into(),
                    "echo in:$(basename \"$PWD\"); sleep 5".into(),
                ]),
                focus: true,
            },
        ) else {
            panic!("expected PaneCreated for the tab without a directory");
        };
        wait_capture(&mut ctl, gone_p, "cannot go to");
        wait_capture(&mut ctl, gone_p, "in:proj-a");

        // Switch server policy to `new_tab_cwd = Pane`: now a new tab from `tab2_p` (in `dir_a`)
        // inherits `dir_a` even though `Session.cwd` is `dir_b`.
        let mut cfg = Config::default();
        cfg.terminal.new_tab_cwd = NewTabCwd::Pane;
        assert!(matches!(
            rpc(
                &mut ctl,
                &ClientMsg::ApplyServerConfig {
                    config: cfg.server_settings().to_wire(),
                    announce: false,
                }
            ),
            ServerMsg::Ok
        ));
        assert!(matches!(
            rpc(&mut ctl, &ClientMsg::FocusPane { pane: tab2_p }),
            ServerMsg::FocusMoved { .. }
        ));
        let ServerMsg::PaneCreated { pane: tab4_p, .. } = rpc(
            &mut ctl,
            &ClientMsg::NewTab {
                session: Some("proj".to_string()),
                name: Some("tab4".to_string()),
                cwd: None,
                command: Some(vec![
                    "sh".into(),
                    "-c".into(),
                    "basename \"$PWD\"; sleep 5".into(),
                ]),
                focus: true,
            },
        ) else {
            panic!("expected PaneCreated for tab4");
        };
        wait_capture(&mut ctl, tab4_p, "proj-a");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn inbox_questions_mailbox_safe_delivery_and_verified_provenance() {
        let server = crate::testing::TestServer::start();
        let mut gui = server.connect();
        let mut ctl = server.connect();
        let mut asker = server.connect();

        let rpc = |stream: &mut UnixStream, msg: &ClientMsg| -> ServerMsg {
            write_frame_blocking(stream, msg).unwrap();
            read_frame_blocking::<_, ServerMsg>(stream)
                .unwrap()
                .unwrap()
        };
        let req = |stream: &mut UnixStream, id: u64, request: WireRequest| -> WireReply {
            write_frame_blocking(
                stream,
                &ClientMsg::Request {
                    id: iskra_proto::RequestId(id),
                    request,
                },
            )
            .unwrap();
            loop {
                match read_frame_blocking::<_, ServerMsg>(stream)
                    .unwrap()
                    .unwrap()
                {
                    ServerMsg::Reply { id: rid, reply, .. } if rid.0 == id => return reply,
                    _ => continue,
                }
            }
        };

        // Attach GUI so it counts as an interactive human client (verified provenance).
        write_frame_blocking(
            &mut gui,
            &ClientMsg::Attach {
                session: Some("work".to_string()),
                viewport: WireViewport::for_grid(80, 24, 8, 16),
            },
        )
        .unwrap();
        let pane1 = loop {
            if let ServerMsg::Attached { pane, .. } = read_frame_blocking::<_, ServerMsg>(&mut gui)
                .unwrap()
                .unwrap()
            {
                break pane;
            }
        };

        // Start a second pane running `cat` as the agent, which asks for bracketed paste as real
        // ones do, so we can observe safely delivered PTY pastes.
        let ServerMsg::PaneCreated { pane: pane2, .. } = rpc(
            &mut ctl,
            &ClientMsg::NewTab {
                session: Some("work".to_string()),
                name: Some("worker".to_string()),
                cwd: None,
                command: Some(vec![
                    "sh".into(),
                    "-c".into(),
                    "printf '\\033[?2004h'; echo READY; cat".into(),
                ]),
                focus: false,
            },
        ) else {
            panic!("expected PaneCreated");
        };
        server.wait_capture_contains(pane2, "READY");

        // 1. Queued `AskHuman` answered by attached GUI is marked `verified: true`.
        write_frame_blocking(
            &mut asker,
            &ClientMsg::AskHuman {
                pane: Some(pane1),
                app: Some("claude-code".to_string()),
                title: Some("Deploy".to_string()),
                question: "Ship now?".to_string(),
                options: vec![
                    iskra_proto::WirePickOption {
                        value: "ship".to_string(),
                        label: "Ship it".to_string(),
                        detail: None,
                    },
                    iskra_proto::WirePickOption {
                        value: "hold".to_string(),
                        label: "Hold".to_string(),
                        detail: None,
                    },
                ],
                allow_custom: false,
            },
        )
        .unwrap();

        let qid = crate::testing::wait_until("question to appear in QueryInbox", || {
            match req(&mut ctl, 1, WireRequest::QueryInbox) {
                WireReply::Inbox(snap) => snap.questions.first().map(|q| q.id),
                _ => None,
            }
        });
        assert_eq!(
            req(
                &mut gui,
                2,
                WireRequest::AnswerHumanQuestion {
                    id: qid,
                    value: "ship".to_string(),
                    option_index: Some(0),
                },
            ),
            WireReply::Ok
        );
        let Some(ServerMsg::HumanQuestionAnswered { id, answer }) =
            read_frame_blocking::<_, ServerMsg>(&mut asker).unwrap()
        else {
            panic!("expected HumanQuestionAnswered");
        };
        assert_eq!(id, qid);
        assert_eq!(
            answer,
            iskra_proto::WireHumanAnswer::Answered {
                value: "ship".to_string(),
                option_index: Some(0),
                verified: true,
            }
        );

        // 2. Mail sent while target pane is `Waiting` stays Pending (never types into prompt),
        //    and auto-delivers safely as soon as the pane leaves `Waiting`.
        assert_eq!(
            rpc(
                &mut ctl,
                &ClientMsg::SetAgentStatus {
                    pane: pane2,
                    id: None,
                    state: Some(WireAgentState::Waiting),
                    kind: Some(WireBlockedKind::Permission),
                    progress: None,
                    app: Some("codex".to_string()),
                    title: None,
                    message: "approve?".to_string(),
                },
            ),
            ServerMsg::Ok
        );
        let WireReply::MailSent(sent) = req(
            &mut ctl,
            3,
            WireRequest::SendMail {
                from_pane: Some(pane1),
                from_app: Some("claude-code".to_string()),
                to_pane: Some(pane2),
                kind: WireMailKind::Question,
                subject: Some("Status".to_string()),
                body: "PING_MAIL_BODY".to_string(),
                reply_to: None,
                deliver_to_pty: true,
            },
        ) else {
            panic!("expected MailSent");
        };
        assert_eq!(sent.delivery, WireMailDelivery::Pending);
        assert!(!sent.from_human);
        let ServerMsg::CapturedText { text, .. } = rpc(
            &mut ctl,
            &ClientMsg::CapturePane {
                pane: pane2,
                lines: None,
            },
        ) else {
            panic!("expected CapturedText");
        };
        assert!(
            !text.contains("PING_MAIL_BODY"),
            "mail must never type into a waiting pane:\n{text}"
        );

        // Register a waiter for the reply on a separate connection.
        let mut waiter = server.connect();
        write_frame_blocking(&mut waiter, &ClientMsg::WaitMailReply { id: sent.id }).unwrap();

        // Transition pane2 out of Waiting -> server auto-delivers the pending mail to pane2's PTY.
        assert_eq!(
            rpc(
                &mut ctl,
                &ClientMsg::SetAgentStatus {
                    pane: pane2,
                    id: None,
                    state: Some(WireAgentState::Done),
                    kind: None,
                    progress: None,
                    app: Some("codex".to_string()),
                    title: None,
                    message: String::new(),
                },
            ),
            ServerMsg::Ok
        );
        server.wait_capture_contains(pane2, "PING_MAIL_BODY");
        let WireReply::MailMessage(fetched) = req(
            &mut ctl,
            4,
            WireRequest::ReadMail {
                id: sent.id,
                mark_read: true,
            },
        ) else {
            panic!("expected MailMessage");
        };
        assert_eq!(fetched.delivery, WireMailDelivery::Delivered);
        assert!(fetched.read);

        // 3. Human reply from attached GUI wakes `WaitMailReply` and is marked `from_human: true`.
        let WireReply::MailSent(reply_msg) = req(
            &mut gui,
            5,
            WireRequest::SendMail {
                from_pane: None,
                from_app: None,
                to_pane: Some(pane1),
                kind: WireMailKind::Reply,
                subject: None,
                body: "VERIFIED_ANSWER".to_string(),
                reply_to: Some(sent.id),
                deliver_to_pty: false,
            },
        ) else {
            panic!("expected MailSent reply");
        };
        assert!(reply_msg.from_human);
        let Some(ServerMsg::MailReply { id, reply, gone }) =
            read_frame_blocking::<_, ServerMsg>(&mut waiter).unwrap()
        else {
            panic!("expected MailReply");
        };
        assert_eq!(id, sent.id);
        assert!(!gone);
        let reply = reply.expect("reply message");
        assert!(reply.from_human);
        assert_eq!(reply.body, "VERIFIED_ANSWER");
    }

    #[test]
    fn what_a_client_sent_before_it_went_away_is_handled() {
        let srv = TestServer::start();
        let mut ctl = srv.connect();
        let new_session = |name: String| ClientMsg::NewSession {
            name,
            cols: 40,
            rows: 6,
            cwd: None,
            command: vec!["sleep".into(), "30".into()],
            pinned: true,
            hidden: true,
        };
        // It never reads the replies, so its end is a reset, or its replies fail, by turns.
        for i in 0..20 {
            let mut hasty = srv.connect();
            for part in ["a", "b", "c"] {
                write_frame_blocking(&mut hasty, &new_session(format!("{part}{i}"))).unwrap();
            }
            drop(hasty);
        }
        crate::testing::wait_until("every session", || {
            match rpc(&mut ctl, &ClientMsg::ListSessions) {
                ServerMsg::Sessions(list) => (list.len() == 60).then_some(()),
                other => panic!("expected Sessions, got {other:?}"),
            }
        });
    }

    #[test]
    fn a_full_mailbox_can_still_be_read() {
        let srv = TestServer::start();
        let mut ctl = srv.connect();
        for _ in 0..140 {
            let sent = rpc(
                &mut ctl,
                &ClientMsg::Request {
                    id: RequestId(1),
                    request: WireRequest::SendMail {
                        from_pane: None,
                        from_app: None,
                        to_pane: None,
                        kind: WireMailKind::Message,
                        subject: None,
                        body: "x".repeat(crate::inbox::MAX_MAIL_BODY_BYTES),
                        reply_to: None,
                        deliver_to_pty: false,
                    },
                },
            );
            assert!(
                matches!(&sent, ServerMsg::Reply { reply, .. } if !matches!(reply, WireReply::Error { .. })),
                "{}",
                sent.name()
            );
        }
        let reply = rpc(
            &mut ctl,
            &ClientMsg::Request {
                id: RequestId(2),
                request: WireRequest::QueryInbox,
            },
        );
        let ServerMsg::Reply {
            reply: WireReply::Inbox(inbox),
            ..
        } = reply
        else {
            panic!("expected the Inbox, got {}", reply.name());
        };
        assert_eq!(inbox.mail.len(), 32);
    }

    #[test]
    fn an_answer_that_is_too_large_is_an_error_not_the_end() {
        let huge = WireReply::ExtractedText {
            pane: PaneId(1),
            text: "x".repeat(iskra_proto::framing::MAX_FRAME_LEN + 1),
        };
        let mut writer = FrameWriter::new();
        let id = RequestId(7);
        enqueue_or_say_why(&mut writer, 1, &ServerMsg::Reply { id, reply: huge }).unwrap();
        enqueue_or_say_why(&mut writer, 1, &ServerMsg::Ok).unwrap();
        let mut wire = Vec::new();
        writer.flush_nonblocking(&mut wire).unwrap();
        let mut wire = &wire[..];
        assert!(matches!(
            read_frame_blocking(&mut wire).unwrap(),
            Some(ServerMsg::Reply { id: RequestId(7), reply: WireReply::Error { message } })
                if message.contains("MAX_FRAME_LEN")
        ));
        assert_eq!(read_frame_blocking(&mut wire).unwrap(), Some(ServerMsg::Ok));
    }

    #[test]
    fn a_flood_of_reports_sends_one_layout_and_a_prompt_ends_the_status() {
        let srv = TestServer::start();
        let mut ctl = srv.connect();
        let pane = match rpc(
            &mut ctl,
            &ClientMsg::NewSession {
                name: "flood".to_string(),
                cols: 40,
                rows: 6,
                cwd: None,
                command: vec!["sh".into(), "-c".into(), "stty -echo; echo UP; cat".into()],
                pinned: true,
                hidden: false,
            },
        ) {
            ServerMsg::PaneCreated { pane, .. } => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        };
        srv.wait_capture_contains(pane, "UP");
        let mut gui = srv.connect();
        write_frame_blocking(
            &mut gui,
            &ClientMsg::Attach {
                session: Some("flood".to_string()),
                viewport: WireViewport::for_grid(40, 6, 10, 20),
            },
        )
        .unwrap();
        let state_of = |ctl: &mut UnixStream| match rpc(ctl, &ClientMsg::GetOverview) {
            ServerMsg::OverviewUpdate(list) => list
                .iter()
                .flat_map(|s| &s.tabs)
                .flat_map(|t| &t.panes)
                .find(|p| p.id == pane)
                .and_then(|p| p.agent.as_ref().map(|a| (a.state, a.app.clone()))),
            other => panic!("expected OverviewUpdate, got {}", other.name()),
        };
        let mut layouts_until = |needle: &str| {
            let mut layouts = 0;
            loop {
                match read_frame_blocking::<_, ServerMsg>(&mut gui)
                    .unwrap()
                    .unwrap()
                {
                    ServerMsg::LayoutUpdate(_) => layouts += 1,
                    ServerMsg::FrameUpdate(u) => {
                        let seen = frame_text(&u).contains(needle);
                        write_frame_blocking(&mut gui, &ClientMsg::FrameAck { seq: u.seq })
                            .unwrap();
                        if seen {
                            return layouts;
                        }
                    }
                    _ => {}
                }
            }
        };
        layouts_until("UP");
        type_line(&mut ctl, pane, "ready");
        layouts_until("ready");

        // `cat` writes the line back in one go. macOS keeps no more than 1024 bytes of a line.
        let report = "\x1b]7501;state=working:app=claude-code\x07";
        type_line(&mut ctl, pane, &format!("{}FLOODED", report.repeat(20)));
        let layouts = layouts_until("FLOODED");
        assert!((1..=5).contains(&layouts), "{layouts} layouts");
        assert_eq!(
            state_of(&mut ctl),
            Some((WireAgentState::Working, Some("claude-code".to_string())))
        );

        // The shell is back at its prompt: the program is gone, whatever it said last.
        type_line(&mut ctl, pane, "\x1b]133;D;0\x07PROMPT");
        layouts_until("PROMPT");
        assert_eq!(state_of(&mut ctl), None);
        type_line(
            &mut ctl,
            pane,
            "\x1b]7501;state=done:app=claude-code\x07FINISHED",
        );
        layouts_until("FINISHED");
        type_line(&mut ctl, pane, "\x1bcCLEAN");
        layouts_until("CLEAN");
        assert_eq!(state_of(&mut ctl), None);
    }

    #[test]
    fn mail_is_typed_only_where_an_agent_reads_it() {
        let srv = TestServer::start();
        let mut ctl = srv.connect();
        fn rpc(stream: &mut UnixStream, msg: &ClientMsg) -> ServerMsg {
            write_frame_blocking(stream, msg).unwrap();
            read_frame_blocking::<_, ServerMsg>(stream)
                .unwrap()
                .unwrap()
        }
        let new_session = |ctl: &mut UnixStream, name: &str, command: Vec<String>| match rpc(
            ctl,
            &ClientMsg::NewSession {
                name: name.to_string(),
                cols: 100,
                rows: 24,
                cwd: None,
                command,
                pinned: false,
                hidden: false,
            },
        ) {
            ServerMsg::PaneCreated { pane, .. } => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        };
        let mail = |ctl: &mut UnixStream, from, to, reply_to: Option<MailId>, body: &str| {
            let reply = rpc(
                ctl,
                &ClientMsg::Request {
                    id: iskra_proto::RequestId(1),
                    request: WireRequest::SendMail {
                        from_pane: from,
                        from_app: None,
                        to_pane: to,
                        kind: if reply_to.is_some() {
                            WireMailKind::Reply
                        } else {
                            WireMailKind::Question
                        },
                        subject: None,
                        body: body.to_string(),
                        reply_to,
                        deliver_to_pty: true,
                    },
                },
            );
            match reply {
                ServerMsg::Reply {
                    reply: WireReply::MailSent(sent),
                    ..
                } => sent,
                other => panic!("expected MailSent, got {other:?}"),
            }
        };
        let status = |ctl: &mut UnixStream, pane, state| {
            let reply = rpc(
                ctl,
                &ClientMsg::SetAgentStatus {
                    pane,
                    id: None,
                    state,
                    kind: None,
                    progress: None,
                    app: state.is_some().then(|| "codex".to_string()),
                    title: None,
                    message: String::new(),
                },
            );
            assert_eq!(reply, ServerMsg::Ok);
        };
        let failed = |reason: &str| WireMailDelivery::Failed {
            reason: reason.to_string(),
        };
        // Whatever was typed into a shell before this line ran as commands.
        let not_typed = |ctl: &mut UnixStream, pane, needle: &str, done: &str| {
            let text = format!("echo {done}\n");
            let reply = rpc(
                ctl,
                &ClientMsg::SendText {
                    pane,
                    text,
                    refuse_if_waiting: false,
                    bracketed: false,
                    require_bracketed: false,
                    require_agent: false,
                },
            );
            assert_eq!(reply, ServerMsg::Ok);
            let text = srv.wait_capture_contains(pane, &format!("{done}\n"));
            assert!(!text.contains(needle), "{text}");
        };

        // A shell never had an agent, or the agent's records outlived it.
        let shell = new_session(&mut ctl, "shell", Vec::new());
        not_typed(&mut ctl, shell, "TYPED", "PROMPT_OK");
        let sent = mail(&mut ctl, None, Some(shell), None, "echo TYPED_1");
        assert_eq!(sent.delivery, failed("no_agent"));
        status(&mut ctl, shell, Some(WireAgentState::Done));
        let sent = mail(&mut ctl, None, Some(shell), None, "echo TYPED_2");
        assert_eq!(sent.delivery, failed("no_agent"));
        // Queued behind a prompt, then the agent went away.
        status(&mut ctl, shell, Some(WireAgentState::Waiting));
        let sent = mail(&mut ctl, None, Some(shell), None, "echo TYPED_3");
        assert_eq!(sent.delivery, WireMailDelivery::Pending);
        status(&mut ctl, shell, None);
        not_typed(&mut ctl, shell, "TYPED", "SHELL_OK");

        // Without bracketed paste every line of the body would be submitted on its own.
        let script = |s: &str| vec!["sh".to_string(), "-c".to_string(), s.to_string()];
        let plain = new_session(&mut ctl, "plain", script("echo READY; cat"));
        srv.wait_capture_contains(plain, "READY");
        status(&mut ctl, plain, Some(WireAgentState::Done));
        let sent = mail(&mut ctl, None, Some(plain), None, "hello");
        assert_eq!(sent.delivery, failed("bracketed_paste_disabled"));

        // The asker waits for the reply on its own connection: it is not typed into its pane too.
        let asker = new_session(
            &mut ctl,
            "asker",
            script("printf '\\033[?2004h'; echo READY; cat"),
        );
        srv.wait_capture_contains(asker, "READY");
        status(&mut ctl, asker, Some(WireAgentState::Working));
        let question = mail(&mut ctl, Some(asker), Some(plain), None, "passed?");
        let mut waiter = srv.connect();
        write_frame_blocking(&mut waiter, &ClientMsg::WaitMailReply { id: question.id }).unwrap();
        // Handled in order on one loop, so the waiter is registered once this is answered.
        write_frame_blocking(&mut waiter, &ClientMsg::ListSessions).unwrap();
        assert!(matches!(
            read_frame_blocking::<_, ServerMsg>(&mut waiter).unwrap(),
            Some(ServerMsg::Sessions(_))
        ));
        let reply = mail(&mut ctl, None, Some(asker), Some(question.id), "REPLY_BODY");
        assert_eq!(reply.delivery, WireMailDelivery::Delivered);
        match read_frame_blocking::<_, ServerMsg>(&mut waiter).unwrap() {
            Some(ServerMsg::MailReply { reply: Some(r), .. }) => assert_eq!(r.body, "REPLY_BODY"),
            other => panic!("expected MailReply, got {other:?}"),
        }
        not_typed(&mut ctl, asker, "REPLY_BODY", "ASKER_OK");
        // With nobody waiting for it any more, the next one is.
        let reply = mail(
            &mut ctl,
            None,
            Some(asker),
            Some(question.id),
            "SECOND_REPLY",
        );
        assert_eq!(reply.delivery, WireMailDelivery::Delivered);
        srv.wait_capture_contains(asker, "SECOND_REPLY");
    }

    #[test]
    fn a_viewer_that_stops_reading_does_not_hold_up_the_others() {
        let srv = TestServer::start();
        let attach = || {
            let mut gui = srv.connect();
            write_frame_blocking(
                &mut gui,
                &ClientMsg::Attach {
                    session: Some("shared".to_string()),
                    viewport: WireViewport::for_grid(200, 50, 8, 16),
                },
            )
            .unwrap();
            loop {
                match read_frame_blocking::<_, ServerMsg>(&mut gui).unwrap() {
                    Some(ServerMsg::Attached { pane, .. }) => return (gui, pane),
                    Some(_) => {}
                    None => panic!("server closed the connection"),
                }
            }
        };
        // Reads and acknowledges frames until one shows `needle`.
        fn read_until(gui: &mut UnixStream, needle: &str) {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                assert!(Instant::now() < deadline, "timed out waiting for {needle}");
                if let Some(ServerMsg::FrameUpdate(u)) = read_frame_blocking(gui).unwrap() {
                    write_frame_blocking(gui, &ClientMsg::FrameAck { seq: u.seq }).unwrap();
                    if crate::testing::frame_text(&u).contains(needle) {
                        return;
                    }
                }
            }
        }
        let (mut stuck, pane) = attach();
        let (mut live, same) = attach();
        assert_eq!(pane, same);

        // An image far larger than a socket buffer, which only one of the two reads.
        let image = srv.dir().join("big.rgba");
        std::fs::write(&image, vec![90u8; 2000 * 1500 * 4]).unwrap();
        let path = iskra_vt::osc7501::encode_b64(image.to_str().unwrap().as_bytes());
        let show = format!(
            "printf '\\033_Ga=T,q=2,i=9,f=32,s=2000,v=1500,c=4,r=2,t=f;{path}\\033\\\\'; \
             echo SHOWN_$((40+1))\n"
        );
        let mut ctl = srv.connect();
        let mut send = |text: &str| {
            write_frame_blocking(
                &mut ctl,
                &ClientMsg::SendText {
                    pane,
                    text: text.to_string(),
                    refuse_if_waiting: false,
                    bracketed: false,
                    require_bracketed: false,
                    require_agent: false,
                },
            )
            .unwrap();
            assert_eq!(
                read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap(),
                Some(ServerMsg::Ok)
            );
        };
        send(&show);
        read_until(&mut live, "SHOWN_41");
        let t0 = Instant::now();
        send("echo STILL_$((40+2))\n");
        read_until(&mut live, "STILL_42");
        assert!(t0.elapsed() < Duration::from_secs(1), "{:?}", t0.elapsed());

        // Once it reads again, it ends up with what is on the screen.
        read_until(&mut stuck, "STILL_42");
    }

    #[test]
    fn a_window_that_leaves_keeps_its_connection_notes_and_provenance() {
        let srv = TestServer::start();
        let mut ctl = srv.connect();
        let mut gui = srv.connect();
        let mut probe = srv.connect();
        let viewport = WireViewport::for_grid(80, 24, 8, 16);

        // Read until `want` matches, acknowledging frames so the next one is sent.
        fn read_until<T>(
            stream: &mut UnixStream,
            mut seen: impl FnMut(&ServerMsg),
            mut want: impl FnMut(&ServerMsg) -> Option<T>,
        ) -> T {
            loop {
                let msg = read_frame_blocking::<_, ServerMsg>(stream)
                    .unwrap()
                    .expect("server closed the connection");
                if let ServerMsg::FrameUpdate(u) = &msg {
                    write_frame_blocking(stream, &ClientMsg::FrameAck { seq: u.seq }).unwrap();
                }
                seen(&msg);
                if let Some(t) = want(&msg) {
                    return t;
                }
            }
        }
        let attach = |stream: &mut UnixStream| -> PaneId {
            write_frame_blocking(
                stream,
                &ClientMsg::Attach {
                    session: Some("work".to_string()),
                    viewport,
                },
            )
            .unwrap();
            read_until(
                stream,
                |_| {},
                |m| match m {
                    ServerMsg::Attached { pane, .. } => Some(*pane),
                    _ => None,
                },
            )
        };
        let mail_from_human = |stream: &mut UnixStream, id: u64| -> bool {
            write_frame_blocking(
                stream,
                &ClientMsg::Request {
                    id: iskra_proto::RequestId(id),
                    request: WireRequest::SendMail {
                        from_pane: None,
                        from_app: None,
                        to_pane: None,
                        kind: WireMailKind::Message,
                        subject: None,
                        body: "hi".to_string(),
                        reply_to: None,
                        deliver_to_pty: false,
                    },
                },
            )
            .unwrap();
            read_until(
                stream,
                |_| {},
                |m| match m {
                    ServerMsg::Reply {
                        id: rid,
                        reply: WireReply::MailSent(sent),
                    } if rid.0 == id => Some(sent.from_human),
                    ServerMsg::Reply { id: rid, reply } if rid.0 == id => {
                        panic!("expected MailSent, got {reply:?}")
                    }
                    _ => None,
                },
            )
        };

        // A window that never attached answers as the human once it says it is a window.
        assert!(
            !mail_from_human(&mut gui, 1),
            "a bare connection is not the human"
        );
        write_frame_blocking(&mut gui, &ClientMsg::IdentifyWindow).unwrap();
        assert!(mail_from_human(&mut gui, 2));

        let pane = attach(&mut gui);
        assert_eq!(attach(&mut probe), pane);
        let reply = rpc(
            &mut ctl,
            &ClientMsg::Request {
                id: iskra_proto::RequestId(1),
                request: WireRequest::AddNote {
                    pane,
                    quote: "q".to_string(),
                    note: "remember".to_string(),
                },
            },
        );
        assert!(
            matches!(
                reply,
                ServerMsg::Reply {
                    reply: WireReply::Ok,
                    ..
                }
            ),
            "{reply:?}"
        );
        read_until(
            &mut gui,
            |_| {},
            |m| matches!(m, ServerMsg::PaneNotes { .. }).then_some(()),
        );

        // `Leave` keeps the connection; the session counts one window fewer.
        write_frame_blocking(&mut gui, &ClientMsg::Leave).unwrap();
        read_until(
            &mut gui,
            |_| {},
            |m| matches!(m, ServerMsg::Ok).then_some(()),
        );
        let ServerMsg::Sessions(list) = rpc(&mut ctl, &ClientMsg::ListSessions) else {
            panic!("expected Sessions");
        };
        assert_eq!(
            list.iter()
                .find(|s| s.name == "work")
                .unwrap()
                .attached_clients,
            1
        );

        // Output the remaining viewer is shown never reaches the window that left: the frame
        // is built once for every viewer, so it would be queued before the reply below.
        type_line(&mut ctl, pane, "echo LEFT_BEHIND_$((6*7))");
        read_until(
            &mut probe,
            |_| {},
            |m| match m {
                ServerMsg::FrameUpdate(u)
                    if u.pane == pane && frame_text(u).contains("LEFT_BEHIND_42") =>
                {
                    Some(())
                }
                _ => None,
            },
        );
        let mut framed = false;
        write_frame_blocking(&mut gui, &ClientMsg::ListSessions).unwrap();
        read_until(
            &mut gui,
            |m| framed |= matches!(m, ServerMsg::FrameUpdate(_) | ServerMsg::LayoutUpdate(_)),
            |m| matches!(m, ServerMsg::Sessions(_)).then_some(()),
        );
        assert!(!framed, "a window that left was sent the session's frames");

        // Still a window: its mail is the human's.
        assert!(mail_from_human(&mut gui, 3));

        // Going back to an existing session never creates one, and the notes come again.
        write_frame_blocking(
            &mut gui,
            &ClientMsg::SwitchSession {
                session: "gone".to_string(),
                create_if_missing: false,
                cwd: None,
                viewport,
            },
        )
        .unwrap();
        read_until(
            &mut gui,
            |_| {},
            |m| matches!(m, ServerMsg::Error { .. }).then_some(()),
        );
        write_frame_blocking(
            &mut gui,
            &ClientMsg::SwitchSession {
                session: "work".to_string(),
                create_if_missing: false,
                cwd: None,
                viewport,
            },
        )
        .unwrap();
        let mut noted = false;
        read_until(
            &mut gui,
            |m| noted |= matches!(m, ServerMsg::PaneNotes { pane: p, .. } if *p == pane),
            |m| matches!(m, ServerMsg::LayoutUpdate(_)).then_some(()),
        );
        assert!(
            noted,
            "a window that came back was not sent the notes again"
        );
        let ServerMsg::Sessions(list) = rpc(&mut ctl, &ClientMsg::ListSessions) else {
            panic!("expected Sessions");
        };
        assert!(list.iter().all(|s| s.name != "gone"));
        assert_eq!(
            list.iter()
                .find(|s| s.name == "work")
                .unwrap()
                .attached_clients,
            2
        );
    }

    #[test]
    fn a_host_request_goes_to_the_window_used_last_and_fails_when_it_closes() {
        let srv = TestServer::start();
        let request = ClientMsg::RequestHost {
            host: "box".to_string(),
            op: WireHostOp::Connect,
        };
        let asked = |window: &mut UnixStream| loop {
            match read_frame_blocking::<_, ServerMsg>(window).unwrap() {
                Some(ServerMsg::HostRequest { id, host, op }) => {
                    assert_eq!((host.as_str(), op), ("box", WireHostOp::Connect));
                    return id;
                }
                Some(_) => {}
                None => panic!("server closed the connection"),
            }
        };
        // Both are used, `last` after `first`; a window of another machine never takes requests.
        let open = |takes: bool| {
            let mut window = srv.connect();
            write_frame_blocking(&mut window, &ClientMsg::IdentifyWindow).unwrap();
            if takes {
                write_frame_blocking(&mut window, &ClientMsg::TakeHostRequests).unwrap();
            }
            for focused in [true, false] {
                write_frame_blocking(&mut window, &ClientMsg::WindowFocus { focused }).unwrap();
            }
            // Answered once everything above was read.
            assert!(matches!(
                rpc(&mut window, &ClientMsg::ListSessions),
                ServerMsg::Sessions(_)
            ));
            window
        };
        let mut first = open(true);
        let mut last = open(true);
        let _elsewhere = open(false);

        let mut cli = srv.connect();
        write_frame_blocking(&mut cli, &request).unwrap();
        let id = asked(&mut last);
        // Only the window that was asked can answer.
        let forged = ClientMsg::HostRequestDone { id, error: None };
        write_frame_blocking(&mut first, &forged).unwrap();
        assert!(matches!(
            rpc(&mut first, &ClientMsg::ListSessions),
            ServerMsg::Sessions(_)
        ));
        write_frame_blocking(
            &mut last,
            &ClientMsg::HostRequestDone {
                id,
                error: Some("no route".to_string()),
            },
        )
        .unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut cli).unwrap(),
            Some(ServerMsg::Error {
                message: "no route".to_string()
            })
        );

        write_frame_blocking(&mut cli, &request).unwrap();
        asked(&mut last);
        drop(last);
        match read_frame_blocking::<_, ServerMsg>(&mut cli).unwrap() {
            Some(ServerMsg::Error { message }) => assert!(message.contains("closed"), "{message}"),
            other => panic!("expected an error, got {other:?}"),
        }
    }

    #[test]
    fn an_open_goes_to_the_window_that_shows_its_panes_session_or_back_to_the_asker() {
        use iskra_proto::{WireOpenAction, WireOpenDone, WireOpenFile};

        let srv = TestServer::start();
        let mut ctl = srv.connect();
        let mut session = |name: &str| {
            let new = ClientMsg::NewSession {
                name: name.to_string(),
                cols: 80,
                rows: 24,
                cwd: None,
                command: Vec::new(),
                pinned: false,
                hidden: false,
            };
            match rpc(&mut ctl, &new) {
                ServerMsg::PaneCreated { pane, .. } => pane,
                other => panic!("expected PaneCreated, got {other:?}"),
            }
        };
        let seen = session("seen");
        let unseen = session("unseen");
        let ask = |pane: PaneId| WireOpenAsk {
            pane,
            raw: "data.csv:3".to_string(),
            file: Some(WireOpenFile {
                path: "/work/data.csv".to_string(),
                is_dir: false,
                line: 3,
                col: 0,
            }),
            place: None,
            ratio_permille: Some(550),
            width: None,
            height: None,
            focus: Some(false),
            rule: None,
            dry_run: false,
            keep_popup: None,
            editor: None,
        };
        let id = RequestId(7);
        let request = |pane: PaneId| ClientMsg::Request {
            id,
            request: WireRequest::OpenInWindow(ask(pane)),
        };
        let nobody = ServerMsg::Reply {
            id,
            reply: WireReply::Opened(WireOpenAnswer::NoWindow),
        };
        let mut cli = srv.connect();
        assert_eq!(rpc(&mut cli, &request(seen)), nobody, "no window at all");

        // Both show `seen`, `last` used after `first`.
        let open = || {
            let mut window = srv.connect();
            let attach = ClientMsg::Attach {
                session: Some("seen".to_string()),
                viewport: WireViewport::for_grid(80, 24, 10, 20),
            };
            write_frame_blocking(&mut window, &attach).unwrap();
            for focused in [true, false] {
                write_frame_blocking(&mut window, &ClientMsg::WindowFocus { focused }).unwrap();
            }
            window
        };
        // What a window reads up to the answer to `probe`, which it sends now.
        let read_to = |window: &mut UnixStream| {
            write_frame_blocking(window, &ClientMsg::ListSessions).unwrap();
            let mut msgs = Vec::new();
            loop {
                match read_frame_blocking::<_, ServerMsg>(window).unwrap() {
                    Some(ServerMsg::Sessions(_)) => return msgs,
                    Some(msg) => msgs.push(msg),
                    None => panic!("server closed the connection"),
                }
            }
        };
        let asked = |msgs: Vec<ServerMsg>| {
            msgs.into_iter().find_map(|m| match m {
                ServerMsg::OpenAsk { id, ask } => Some((id, ask)),
                _ => None,
            })
        };
        let mut first = open();
        read_to(&mut first);
        let mut last = open();
        read_to(&mut last);

        assert_eq!(rpc(&mut cli, &request(unseen)), nobody, "no window on it");

        write_frame_blocking(&mut cli, &request(seen)).unwrap();
        // The server has read the ask once it answers what is sent after it.
        assert!(matches!(
            rpc(&mut ctl, &ClientMsg::ListSessions),
            ServerMsg::Sessions(_)
        ));
        let (ask_id, passed) = asked(read_to(&mut last)).expect("the window used last is asked");
        assert_eq!(passed, ask(seen));
        assert_eq!(asked(read_to(&mut first)), None);

        let done = WireOpenAnswer::Done(WireOpenDone {
            rule: Some("csv".to_string()),
            action: WireOpenAction::Run,
            placement: None,
            pane: Some(PaneId(9)),
            argv: vec!["vd".to_string(), "/work/data.csv".to_string()],
            reused: false,
        });
        // Only the window that was asked can answer.
        let forged = ClientMsg::AnswerOpenAsk {
            id: ask_id,
            answer: WireOpenAnswer::Failed("forged".to_string()),
        };
        write_frame_blocking(&mut first, &forged).unwrap();
        read_to(&mut first);
        let answer = ClientMsg::AnswerOpenAsk {
            id: ask_id,
            answer: done.clone(),
        };
        write_frame_blocking(&mut last, &answer).unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut cli).unwrap(),
            Some(ServerMsg::Reply {
                id,
                reply: WireReply::Opened(done)
            })
        );

        // A window that takes the ask is waited for. One that does not is no window to the
        // asker, and finds the ask gone when it takes it late: nothing is opened twice.
        let take = |window: &mut UnixStream, id: OpenAskId| {
            let request = WireRequest::TakeOpenAsk { id };
            let id = RequestId(1);
            write_frame_blocking(window, &ClientMsg::Request { id, request }).unwrap();
            loop {
                match read_frame_blocking::<_, ServerMsg>(window).unwrap() {
                    Some(ServerMsg::Reply { reply, .. }) => return reply,
                    Some(_) => {}
                    None => panic!("server closed the connection"),
                }
            }
        };
        let mut ignored_cli = srv.connect();
        let mut asks = Vec::new();
        for cli in [&mut cli, &mut ignored_cli] {
            write_frame_blocking(cli, &request(seen)).unwrap();
            assert!(matches!(
                rpc(&mut ctl, &ClientMsg::ListSessions),
                ServerMsg::Sessions(_)
            ));
            let (ask_id, _) = asked(read_to(&mut last)).expect("the window is asked");
            asks.push(ask_id);
        }
        let (taken, ignored) = (asks[0], asks[1]);
        assert!(matches!(take(&mut last, taken), WireReply::Overview(_)));
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut ignored_cli).unwrap(),
            Some(nobody.clone()),
            "the ask the window did not take"
        );
        assert!(matches!(take(&mut last, ignored), WireReply::Error { .. }));
        assert!(
            matches!(take(&mut first, taken), WireReply::Error { .. }),
            "only the window that was asked takes it"
        );
        // The one it took, asked before the other, is still its to answer.
        let answer = ClientMsg::AnswerOpenAsk {
            id: taken,
            answer: WireOpenAnswer::Failed("no viewer".to_string()),
        };
        write_frame_blocking(&mut last, &answer).unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut cli).unwrap(),
            Some(ServerMsg::Reply {
                id,
                reply: WireReply::Opened(WireOpenAnswer::Failed("no viewer".to_string()))
            })
        );

        // A window that goes away after it took an ask has maybe opened the target: the asker
        // is not told to do it itself. An ask it had not taken is the asker's to route.
        let mut asks = Vec::new();
        for cli in [&mut cli, &mut ignored_cli] {
            write_frame_blocking(cli, &request(seen)).unwrap();
            assert!(matches!(
                rpc(&mut ctl, &ClientMsg::ListSessions),
                ServerMsg::Sessions(_)
            ));
            let (ask_id, _) = asked(read_to(&mut last)).expect("the window is asked");
            asks.push(ask_id);
        }
        assert!(matches!(take(&mut last, asks[0]), WireReply::Overview(_)));
        drop(last);
        match read_frame_blocking::<_, ServerMsg>(&mut cli).unwrap() {
            Some(ServerMsg::Reply {
                reply: WireReply::Error { message },
                ..
            }) => assert!(message.contains("closed"), "{message}"),
            other => panic!("expected an error, got {other:?}"),
        }
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut ignored_cli).unwrap(),
            Some(nobody.clone()),
            "the ask the window had not taken when it went away"
        );

        assert_eq!(
            rpc(&mut cli, &request(PaneId(4242))),
            nobody,
            "no such pane"
        );
    }

    #[test]
    fn pane_caps_state_rpc_events_and_cleanup() {
        use iskra_proto::{WirePaneMethod, WirePaneRpcResult};

        let srv = TestServer::start();
        let mut ctl = srv.connect();
        let pane = match rpc(
            &mut ctl,
            &ClientMsg::NewSession {
                name: "caps".to_string(),
                cols: 80,
                rows: 24,
                cwd: None,
                command: vec!["/bin/sh".to_string()],
                pinned: true,
                hidden: false,
            },
        ) {
            ServerMsg::PaneCreated { pane, .. } => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        };

        let mut events = srv.connect();
        assert_eq!(
            rpc(
                &mut events,
                &ClientMsg::SubscribeEvents {
                    enabled: true,
                    session: Some("caps".to_string()),
                    filters: vec![
                        "pane.state_changed".to_string(),
                        "pane.capabilities_changed".to_string(),
                    ],
                },
            ),
            ServerMsg::Ok
        );

        let send_req = |stream: &mut UnixStream, id: u64, request: WireRequest| {
            write_frame_blocking(
                stream,
                &ClientMsg::Request {
                    id: RequestId(id),
                    request,
                },
            )
            .unwrap();
            loop {
                match read_frame_blocking::<_, ServerMsg>(stream)
                    .unwrap()
                    .unwrap()
                {
                    ServerMsg::Reply { id: rid, reply } if rid.0 == id => return reply,
                    _ => continue,
                }
            }
        };

        // 1. Set structured state and verify event + overview + GetPaneCaps.
        assert_eq!(
            send_req(
                &mut ctl,
                1,
                WireRequest::SetPaneState {
                    pane,
                    entries: vec![
                        (
                            "selected_file".to_string(),
                            Some(r#""/src/main.rs""#.to_string())
                        ),
                        (
                            "cursor".to_string(),
                            Some(r#"{"line":12,"col":4}"#.to_string())
                        ),
                    ],
                    replace: false,
                },
            ),
            WireReply::Ok
        );

        match read_frame_blocking::<_, ServerMsg>(&mut events)
            .unwrap()
            .unwrap()
        {
            ServerMsg::Event(ev) => match ev.kind {
                WireEventKind::PaneStateChanged {
                    pane: p,
                    changed,
                    removed,
                    ..
                } => {
                    assert_eq!(p, pane);
                    assert_eq!(changed, vec!["cursor", "selected_file"]);
                    assert!(removed.is_empty());
                }
                other => panic!("expected PaneStateChanged, got {other:?}"),
            },
            other => panic!("expected Event, got {other:?}"),
        }

        // 2. Register RPC methods from a provider connection.
        let mut provider = srv.connect();
        assert_eq!(
            send_req(
                &mut provider,
                1,
                WireRequest::RegisterPaneMethods {
                    pane,
                    methods: vec![WirePaneMethod {
                        name: "open".to_string(),
                        description: Some("Open a file".to_string()),
                        params_schema: Some(r#"{"path":"string"}"#.to_string()),
                    }],
                },
            ),
            WireReply::Ok
        );

        match read_frame_blocking::<_, ServerMsg>(&mut events)
            .unwrap()
            .unwrap()
        {
            ServerMsg::Event(ev) => match ev.kind {
                WireEventKind::PaneCapabilitiesChanged {
                    pane: p, methods, ..
                } => {
                    assert_eq!(p, pane);
                    assert_eq!(methods, vec!["open"]);
                }
                other => panic!("expected PaneCapabilitiesChanged, got {other:?}"),
            },
            other => panic!("expected Event, got {other:?}"),
        }

        // PaneOverview advertises state_keys and rpc_methods.
        match rpc(&mut ctl, &ClientMsg::GetOverview) {
            ServerMsg::OverviewUpdate(sessions) => {
                let po = &sessions[0].tabs[0].panes[0];
                assert_eq!(po.id, pane);
                assert_eq!(po.state_keys, vec!["cursor", "selected_file"]);
                assert_eq!(po.rpc_methods, vec!["open"]);
            }
            other => panic!("expected OverviewUpdate, got {other:?}"),
        }

        // 3. Call method from caller -> proxied to provider -> reply delivered to caller.
        let mut caller = srv.connect();
        write_frame_blocking(
            &mut caller,
            &ClientMsg::Request {
                id: RequestId(42),
                request: WireRequest::CallPaneMethod {
                    pane,
                    method: "open".to_string(),
                    params_json: r#"{"path":"/src/lib.rs"}"#.to_string(),
                    timeout_ms: None,
                },
            },
        )
        .unwrap();

        let rpc_id = match read_frame_blocking::<_, ServerMsg>(&mut provider)
            .unwrap()
            .unwrap()
        {
            ServerMsg::PaneRpcRequest {
                id,
                pane: p,
                method,
                params_json,
            } => {
                assert_eq!(p, pane);
                assert_eq!(method, "open");
                assert_eq!(params_json, r#"{"path":"/src/lib.rs"}"#);
                id
            }
            other => panic!("expected PaneRpcRequest, got {other:?}"),
        };

        write_frame_blocking(
            &mut provider,
            &ClientMsg::RespondPaneRpc {
                id: rpc_id,
                result: WirePaneRpcResult::Ok {
                    result_json: r#"{"opened":true}"#.to_string(),
                },
            },
        )
        .unwrap();

        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut caller).unwrap(),
            Some(ServerMsg::Reply {
                id: RequestId(42),
                reply: WireReply::PaneRpcResult(WirePaneRpcResult::Ok {
                    result_json: r#"{"opened":true}"#.to_string(),
                }),
            })
        );

        // 4. Caller disconnect cancels in-flight call on provider.
        let mut ephemeral_caller = srv.connect();
        write_frame_blocking(
            &mut ephemeral_caller,
            &ClientMsg::Request {
                id: RequestId(7),
                request: WireRequest::CallPaneMethod {
                    pane,
                    method: "open".to_string(),
                    params_json: "{}".to_string(),
                    timeout_ms: None,
                },
            },
        )
        .unwrap();
        let cancelled_id = match read_frame_blocking::<_, ServerMsg>(&mut provider)
            .unwrap()
            .unwrap()
        {
            ServerMsg::PaneRpcRequest { id, .. } => id,
            other => panic!("expected PaneRpcRequest, got {other:?}"),
        };
        drop(ephemeral_caller);
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut provider).unwrap(),
            Some(ServerMsg::PaneRpcCancel { id: cancelled_id })
        );

        // A provider that does not answer in the caller's time is told that the call is over.
        write_frame_blocking(
            &mut caller,
            &ClientMsg::Request {
                id: RequestId(8),
                request: WireRequest::CallPaneMethod {
                    pane,
                    method: "open".to_string(),
                    params_json: "{}".to_string(),
                    timeout_ms: Some(50),
                },
            },
        )
        .unwrap();
        let late_id = match read_frame_blocking::<_, ServerMsg>(&mut provider)
            .unwrap()
            .unwrap()
        {
            ServerMsg::PaneRpcRequest { id, .. } => id,
            other => panic!("expected PaneRpcRequest, got {other:?}"),
        };
        match read_frame_blocking::<_, ServerMsg>(&mut caller).unwrap() {
            Some(ServerMsg::Reply {
                id: RequestId(8),
                reply: WireReply::PaneRpcResult(WirePaneRpcResult::Error { code, .. }),
            }) => assert_eq!(code, "timeout"),
            other => panic!("expected the timeout, got {other:?}"),
        }
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut provider).unwrap(),
            Some(ServerMsg::PaneRpcCancel { id: late_id })
        );

        // 5. Provider disconnect fails in-flight call and clears registered methods.
        write_frame_blocking(
            &mut caller,
            &ClientMsg::Request {
                id: RequestId(43),
                request: WireRequest::CallPaneMethod {
                    pane,
                    method: "open".to_string(),
                    params_json: "{}".to_string(),
                    timeout_ms: None,
                },
            },
        )
        .unwrap();
        let _ = read_frame_blocking::<_, ServerMsg>(&mut provider).unwrap();
        drop(provider);
        match read_frame_blocking::<_, ServerMsg>(&mut caller)
            .unwrap()
            .unwrap()
        {
            ServerMsg::Reply {
                id: RequestId(43),
                reply: WireReply::Error { message },
            } => assert!(message.contains("disconnected"), "{message}"),
            other => panic!("expected Error reply on provider disconnect, got {other:?}"),
        }

        // 6. Pane exit sends PaneRpcEnded to provider and fails in-flight call.
        let mut provider2 = srv.connect();
        assert_eq!(
            send_req(
                &mut provider2,
                1,
                WireRequest::RegisterPaneMethods {
                    pane,
                    methods: vec![WirePaneMethod {
                        name: "ping".to_string(),
                        description: None,
                        params_schema: None,
                    }],
                },
            ),
            WireReply::Ok
        );
        write_frame_blocking(
            &mut caller,
            &ClientMsg::Request {
                id: RequestId(44),
                request: WireRequest::CallPaneMethod {
                    pane,
                    method: "ping".to_string(),
                    params_json: "null".to_string(),
                    timeout_ms: None,
                },
            },
        )
        .unwrap();
        let _ = read_frame_blocking::<_, ServerMsg>(&mut provider2).unwrap();

        assert_eq!(
            rpc(
                &mut ctl,
                &ClientMsg::ClosePane {
                    session: Some("caps".to_string()),
                    pane: Some(pane),
                },
            ),
            ServerMsg::Ok
        );
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut provider2).unwrap(),
            Some(ServerMsg::PaneRpcEnded { pane })
        );
        match read_frame_blocking::<_, ServerMsg>(&mut caller)
            .unwrap()
            .unwrap()
        {
            ServerMsg::Reply {
                id: RequestId(44),
                reply: WireReply::Error { message },
            } => assert!(message.contains("exited"), "{message}"),
            other => panic!("expected Error reply on pane exit, got {other:?}"),
        }
    }

    #[test]
    fn killing_a_session_answers_everyone_waiting_on_its_panes() {
        use iskra_proto::WirePaneMethod;

        let srv = TestServer::start();
        let mut ctl = srv.connect();
        let new_session = |name: &str| ClientMsg::NewSession {
            name: name.to_string(),
            cols: 80,
            rows: 24,
            cwd: None,
            command: vec!["/bin/sh".to_string()],
            pinned: true,
            hidden: false,
        };
        let ServerMsg::PaneCreated { pane, .. } = rpc(&mut ctl, &new_session("doomed")) else {
            panic!("expected PaneCreated");
        };
        // The daemon goes on after the kill.
        assert!(matches!(
            rpc(&mut ctl, &new_session("other")),
            ServerMsg::PaneCreated { .. }
        ));

        // A program that serves a method of the pane, and a call it has not answered.
        let mut provider = srv.connect();
        let register = ClientMsg::Request {
            id: RequestId(1),
            request: WireRequest::RegisterPaneMethods {
                pane,
                methods: vec![WirePaneMethod {
                    name: "ping".to_string(),
                    description: None,
                    params_schema: None,
                }],
            },
        };
        assert!(matches!(
            rpc(&mut provider, &register),
            ServerMsg::Reply {
                reply: WireReply::Ok,
                ..
            }
        ));
        let mut caller = srv.connect();
        let call = ClientMsg::Request {
            id: RequestId(2),
            request: WireRequest::CallPaneMethod {
                pane,
                method: "ping".to_string(),
                params_json: "null".to_string(),
                timeout_ms: None,
            },
        };
        write_frame_blocking(&mut caller, &call).unwrap();
        assert!(matches!(
            read_frame_blocking::<_, ServerMsg>(&mut provider).unwrap(),
            Some(ServerMsg::PaneRpcRequest { .. })
        ));

        // Someone waiting for the pane's agent to answer a mail.
        let mut waiter = srv.connect();
        let mail = ClientMsg::Request {
            id: RequestId(3),
            request: WireRequest::SendMail {
                from_pane: None,
                from_app: None,
                to_pane: Some(pane),
                kind: WireMailKind::Question,
                subject: None,
                body: "passed?".to_string(),
                reply_to: None,
                deliver_to_pty: false,
            },
        };
        let ServerMsg::Reply {
            reply: WireReply::MailSent(sent),
            ..
        } = rpc(&mut ctl, &mail)
        else {
            panic!("expected MailSent");
        };
        let sent = sent.id;
        write_frame_blocking(&mut waiter, &ClientMsg::WaitMailReply { id: sent }).unwrap();
        // Its answer shows that the server has read the wait before the kill is sent.
        assert!(matches!(
            rpc(&mut waiter, &ClientMsg::ListSessions),
            ServerMsg::Sessions(_)
        ));

        let kill = ClientMsg::KillSession {
            target: "doomed".to_string(),
        };
        assert_eq!(rpc(&mut ctl, &kill), ServerMsg::Ok);

        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut provider).unwrap(),
            Some(ServerMsg::PaneRpcEnded { pane })
        );
        match read_frame_blocking::<_, ServerMsg>(&mut caller).unwrap() {
            Some(ServerMsg::Reply {
                id: RequestId(2),
                reply: WireReply::Error { message },
            }) => assert!(message.contains("exited"), "{message}"),
            other => panic!("expected an error reply, got {other:?}"),
        }
        let gone = ServerMsg::MailReply {
            id: sent,
            reply: None,
            gone: true,
        };
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut waiter).unwrap(),
            Some(gone.clone())
        );
        // Nor does one that starts to wait only now wait for ever.
        assert_eq!(
            rpc(&mut waiter, &ClientMsg::WaitMailReply { id: sent }),
            gone
        );
    }
}
