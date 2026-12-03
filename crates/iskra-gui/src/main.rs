//! `iskra-gui` Slice 4A entrypoint: configurable, themed multi-pane Wayland + `wgpu` client attached to `iskra-server`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use iskra_config::theme_file::{ThemeEntry, ThemeSource};
use iskra_config::{
    BUILTIN_THEME_NAMES, ChromeColors, Config, MAX_FONT_SIZE_PT, MIN_FONT_SIZE_PT, ThemePalette,
    default_config_path,
};
use iskra_gui::agent_cli::{self, AgentCliDone, AgentCliOutcome};
use iskra_gui::agent_send;
use iskra_gui::client::{ServerClient, apply_wire_update, find_sibling_binary};
use iskra_gui::copymode::{CopyCommand, CopyMode};
use iskra_gui::flash::{self, HintAction};
use iskra_gui::images::ImageAssembler;
use iskra_gui::input::{InputMods, KeyInput, PointerButton, PointerInput, PointerKind};
use iskra_gui::keys::{
    KeyDispatcher, KeyDisposition, LocalAction, is_modifier_key, to_wire_key_event, translate_mods,
};
use iskra_gui::notify::{DesktopNotifier, Notification, NotifierEvent, Urgency};
use iskra_gui::palette::{
    ModalBounds, ModalHitbox, ModalOrigin, ModalOutcome, PaletteAction, UiModal,
};
use iskra_gui::pane_pick::{PanePick, PickUnavailable};
use iskra_gui::platform::{PasteTarget, PlatformEffect, WindowInfo, WindowOp};
use iskra_gui::renderer::{
    GpuRenderer, HoveredLink, SceneChrome, SceneHitboxes, TabHitbox, ThemeRemap, TitlebarScene,
    YankHighlight, tab_bar_height,
};
use iskra_gui::selection::SelectionMode;
use iskra_gui::sidebar::{
    SidebarCommand, SidebarHitbox, SidebarState, SidebarTarget, preview_lines,
};
use iskra_gui::text::TextEngine;
use iskra_gui::titlebar::{
    DOUBLE_CLICK_MAX_DIST_LOGICAL, DOUBLE_CLICK_MS, DecorationHit, Decorations, ResizableEdges,
    ResizeEdge, TitlebarButton,
};
use iskra_gui::watch::ConfigWatcher;
use iskra_proto::{
    AttentionItem, ClientMsg, Direction, LayoutSnapshot, PROTOCOL_VERSION, PaneId, ServerMsg,
    TabId, WireAgentState, WireAgentStatus, WireBlockSource, WireBlockedKind, WireEvent,
    WireEventKind, WireKeyAction, WireKeyEvent, WireMouseAction, WireMouseButton, WireMouseEvent,
    WirePlacement, WireProgressState, WireScrollbar, WireTurnMeta, WireUiPromptResult,
    default_socket_path,
};

/// Summary and body for an agent notification, e.g. "claude-code wants permission" /
/// "Bash: rm -rf target" plus the session name.
/// "Send to agent" request waiting on the server (see `App::start_agent_send`).
struct PendingAgentSend {
    source: PaneId,
    /// Hint text, or the command output once `CommandOutputRange` arrives.
    text: Option<String>,
    /// Command output gets a header (or a context file); hint text is pasted as-is.
    is_output: bool,
    /// Set when the block turned out to be an agent turn (`OSC 7502`): the header says "Reply".
    turn: Option<WireTurnMeta>,
    source_cwd: Option<String>,
    /// Agents offered in the picker; non-empty while it's open.
    candidates: Vec<agent_send::AgentCandidate>,
}

fn agent_notification_text(st: &WireAgentStatus, session: &str) -> (String, String) {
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
fn char_key_event(ch: char) -> WireKeyEvent {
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

/// Wall-clock milliseconds, comparable with the server's `state_since_ms` on the same host.
fn unix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}
use iskra_vt::{Frame, Key, Rgb};

mod wayland;
use wayland::keys::{evdev_to_ghostty_key, input_mods, key_input};
use wayland::pointer::pointer_input;
use wayland::window::{window_info, xdg_resize_edge};

use smithay_client_toolkit::activation::{ActivationHandler, ActivationState, RequestData};
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState};
use smithay_client_toolkit::data_device_manager::data_device::DataDeviceHandler;
use smithay_client_toolkit::data_device_manager::data_offer::DataOfferHandler;
use smithay_client_toolkit::data_device_manager::data_source::{
    CopyPasteSource, DataSourceHandler,
};
use smithay_client_toolkit::data_device_manager::{DataDeviceManagerState, WritePipe};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::reexports::calloop::channel as loop_channel;
use smithay_client_toolkit::reexports::calloop::generic::Generic;
use smithay_client_toolkit::reexports::calloop::{EventLoop, Interest, Mode, PostAction};
use smithay_client_toolkit::reexports::calloop_wayland_source::WaylandSource;
use smithay_client_toolkit::reexports::client::globals::registry_queue_init;
use smithay_client_toolkit::reexports::client::protocol::{
    wl_data_device, wl_keyboard, wl_output, wl_pointer, wl_seat, wl_surface,
};
use smithay_client_toolkit::reexports::client::{Connection, Proxy, QueueHandle};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::seat::keyboard::{
    KeyEvent, KeyboardHandler, Keysym, Modifiers, RepeatInfo,
};
use smithay_client_toolkit::seat::pointer::{
    CursorIcon, PointerEvent, PointerEventKind, PointerHandler, ThemeSpec, ThemedPointer,
};
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::xdg::XdgShell;
use smithay_client_toolkit::shell::xdg::window::{
    DecorationMode, Window, WindowConfigure, WindowDecorations, WindowHandler,
};
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use smithay_client_toolkit::{
    delegate_activation, delegate_compositor, delegate_data_device, delegate_keyboard,
    delegate_output, delegate_pointer, delegate_registry, delegate_seat, delegate_shm,
    delegate_xdg_shell, delegate_xdg_window, registry_handlers,
};

const FONT_ZOOM_STEP_PT: f32 = 1.0;

/// A desktop notification shown for an agent, kept until clicked, closed, or stale.
#[derive(Debug, Clone)]
struct AgentNotice {
    pane: PaneId,
    session_name: String,
    state: WireAgentState,
    since_ms: u64,
    approve_key: Option<char>,
}

/// Notifications only fire for state changes this recent, so the first status event after
/// the GUI starts doesn't announce an agent that has been waiting for an hour.
const AGENT_NOTIFY_MAX_AGE_MS: u64 = 10_000;

/// Theme in effect before the theme picker opened, and the theme currently previewed.
struct ThemePreview {
    original: ThemePalette,
    shown: String,
}

/// An OSC 8 hyperlink picked in Hints mode, waiting for `ServerMsg::HyperlinkUri` before applying `action`.
struct PendingHyperlinkHint {
    pane: PaneId,
    row: u16,
    col: u16,
    action: HintAction,
    fallback: String,
}

enum ThemeWorkerEvent {
    Catalog(Vec<ThemeEntry>),
    Loaded {
        name: String,
        result: Result<ThemePalette, String>,
    },
}

struct AgentSendPrepared {
    target: agent_send::AgentCandidate,
    result: Result<String, String>,
}

fn builtin_theme_entries() -> Vec<ThemeEntry> {
    BUILTIN_THEME_NAMES
        .iter()
        .map(|&name| ThemeEntry {
            name: name.to_string(),
            source: ThemeSource::Builtin,
            path: None,
        })
        .collect()
}

const YANK_HIGHLIGHT_DURATION: Duration = Duration::from_millis(250);

struct Toast {
    title: String,
    body: String,
    expires_at: Instant,
}

#[derive(Debug, Clone, Copy)]
struct MouseDrag {
    pane: PaneId,
    /// Absolute `(abs_row, col)` where the left mouse button went down.
    anchor: (u64, u16),
    /// Selection mode (`Char` for click-drag, `Word` for double-click, `Line` for triple-click).
    mode: SelectionMode,
    /// `true` once a visual selection is active (immediately for double/triple-click,
    /// or upon moving to another cell during a single-click drag).
    active: bool,
    /// `true` for double/triple-click selections, which always exit Copy Mode on release.
    always_exit_on_release: bool,
}

/// Everything the GUI knows and does that is not a Wayland object: session state, chrome,
/// input handling and the server connection. It asks for platform work through `effects`.
struct AppCore {
    /// Last refresh rate sent via `ClientMsg::DisplayRefresh` (millihertz, 0 = unknown).
    reported_refresh_mhz: u32,
    /// Decorations, state and capabilities from the last configure.
    window_info: WindowInfo,
    /// Requests to the platform queued by the GUI logic; see `run_effects`.
    effects: Vec<PlatformEffect>,
    /// Current toplevel title, mirrored into the client-side title bar.
    window_title: String,
    titlebar_hover: Option<TitlebarButton>,
    titlebar_pressed: Option<TitlebarButton>,
    last_titlebar_click: Option<(Instant, f32, f32)>,
    config_path: PathBuf,
    config: Config,
    chrome_colors: ChromeColors,
    font_size_offset_pt: f32,
    renderer: Option<GpuRenderer>,
    text: TextEngine,
    client: ServerClient,
    session_name: String,
    focused_pane: Option<PaneId>,
    layout: Option<LayoutSnapshot>,
    frames: HashMap<PaneId, Frame>,
    pane_scrollbars: HashMap<PaneId, WireScrollbar>,
    pane_mouse_tracking: HashMap<PaneId, bool>,
    /// Kitty graphics placements per visible pane (replaced whenever the server sends `Some`).
    pane_placements: HashMap<PaneId, Vec<WirePlacement>>,
    /// Reassembles `ImageData` chunks; drained into GPU textures at draw time.
    images: ImageAssembler,
    fallback_frame: Frame,
    tab_hitboxes: Vec<TabHitbox>,
    sidebar_hitboxes: Vec<SidebarHitbox>,
    modal_rows: Vec<ModalHitbox>,
    modal_bounds: ModalBounds,
    sidebar: SidebarState,
    modal: Option<UiModal>,
    overview_subscribed: bool,
    pending_focus_moves: VecDeque<bool>,
    kitty_flags: u8,
    last_title: String,
    mouse_drag: Option<MouseDrag>,
    copy_mode: Option<CopyMode>,
    /// Whether each in-flight `ClientMsg::ExtractRange` reply should exit Copy Mode.
    pending_extract_exits: VecDeque<bool>,
    /// Brief visual flash over yanked command output rows.
    yank_highlight: Option<(YankHighlight, Instant)>,
    last_click: Option<(Instant, PaneId, u64, u16, u8)>,
    pointer_buttons_down: u8,
    mouse_captured_pane: Option<PaneId>,
    rename_tab: Option<(TabId, String)>,
    /// "Swap with…" picker labelling the active tab's panes (`Ctrl+b S`).
    pane_pick: Option<PanePick>,
    attention_tabs: HashSet<TabId>,
    pane_progress: HashMap<PaneId, (WireProgressState, Option<u8>)>,
    hovered_link: Option<HoveredLink>,
    last_link_query: Option<(PaneId, u16, u16)>,
    last_pointer_pos: Option<(f32, f32)>,
    pending_hyperlink_hint: Option<PendingHyperlinkHint>,
    toast: Option<Toast>,
    /// `NextAttention` sent `QueryAttention`; the next `AttentionQueue` reply is ours to act on.
    attention_jump_pending: bool,
    /// "Send to agent" in flight: waiting for the output text, an overview, or the picker.
    agent_send: Option<PendingAgentSend>,
    /// Focus sequence per pane (higher = more recent), to prefer the last-used agent.
    focus_recency: HashMap<PaneId, u64>,
    focus_seq: u64,
    /// Last waiting-agent preview capture requested `(pane, when)` (refreshed about once a second).
    preview_captured: Option<(PaneId, Instant)>,
    /// Last redraw driven only by "time in state" labels ageing.
    agent_clock_tick: Instant,
    /// `Some(actions supported)` once the notification service answered.
    notifier_actions: Option<bool>,
    /// Off-thread context-file payload preparation for `deliver_agent_send`.
    agent_send_tx: loop_channel::Sender<AgentSendPrepared>,
    /// Off-thread theme catalog scans and external theme file loads.
    theme_events_tx: loop_channel::Sender<ThemeWorkerEvent>,
    /// Cached catalog of built-in + user + Ghostty themes (refreshed off-thread).
    theme_catalog: Vec<ThemeEntry>,
    /// Cached parsed external themes keyed by lowercase theme name (cleared on reload).
    theme_cache: HashMap<String, ThemePalette>,
    /// Lowercase names of external themes currently being loaded off-thread.
    theme_loading: HashSet<String>,
    /// Theme name committed by the user while its external file was still loading.
    theme_commit_pending: Option<String>,
    /// Avoids spamming `RequestResync` when multiple partial frames arrive for an absent pane.
    resync_requested: bool,
    /// Last effective `(state, state_since_ms)` per pane seen on the event stream.
    agent_seen: HashMap<PaneId, (WireAgentState, u64)>,
    /// Shown agent notifications by server id, and the one per pane.
    agent_notices: HashMap<u32, AgentNotice>,
    pane_notice: HashMap<PaneId, u32>,
    /// Notifications sent but not yet assigned an id, by local tag.
    pending_notices: HashMap<u64, AgentNotice>,
    next_notice_tag: u64,
    /// `ActivationToken` signals waiting for their `ActionInvoked`.
    activation_tokens: HashMap<u32, String>,
    logical_width: u32,
    logical_height: u32,
    scale_factor: i32,
    configured: bool,
    focused: bool,
    show_overlay: bool,
    debug_keys: bool,
    debug_mouse: bool,
    debug_render: bool,
    start_time: Instant,
    modifiers: InputMods,
    keys: KeyDispatcher,
    needs_redraw: bool,
    /// Live preview while the theme picker is open (see `sync_theme_preview`).
    theme_preview: Option<ThemePreview>,
    pending_frame_ack: Option<u64>,
    last_ipc_ms: f64,
    last_ipc_msgs: usize,
    last_frame_seq: u64,
    exit: bool,
    exit_error: bool,
    detach_requested: bool,
    incoming: Vec<ServerMsg>,
}

/// The Wayland window around an [`AppCore`].
struct App {
    core: AppCore,
    conn: Connection,
    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,
    /// Outputs the window surface currently overlaps (from `wl_surface.enter`/`leave`).
    surface_outputs: Vec<wl_output::WlOutput>,
    shm: Shm,
    data_device_manager: DataDeviceManagerState,
    data_device: Option<smithay_client_toolkit::data_device_manager::data_device::DataDevice>,
    copy_source: Option<CopyPasteSource>,
    clipboard_text: String,
    qh: QueueHandle<App>,
    last_serial: u32,
    window: Window,
    compositor: CompositorState,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<ThemedPointer>,
    /// Seat owning `pointer`, for `xdg_toplevel` move/resize/menu requests.
    pointer_seat: Option<wl_seat::WlSeat>,
    /// Cursor last set on the pointer (reset on enter, when the compositor forgets it).
    cursor_icon: Option<CursorIcon>,
    loop_handle: smithay_client_toolkit::reexports::calloop::LoopHandle<'static, App>,
    config_watcher: Option<ConfigWatcher>,
    /// freedesktop notifications over D-Bus (agent alerts + OSC 9/777).
    notifier: DesktopNotifier,
    /// Socket of the server this GUI talks to, passed to `iskra` CLI children (Slice 8F).
    socket_path: PathBuf,
    /// Outcomes of agent interop CLI runs, delivered back onto the event loop.
    agent_cli_tx: loop_channel::Sender<AgentCliDone>,
    activation: Option<ActivationState>,
}

impl AppCore {
    fn physical_size(&self) -> (u32, u32) {
        let s = self.scale_factor.max(1) as u32;
        (
            (self.logical_width * s).max(1),
            (self.logical_height * s).max(1),
        )
    }

    fn effective_font_size_pt(&self) -> f32 {
        (self.config.font.size + self.font_size_offset_pt).clamp(MIN_FONT_SIZE_PT, MAX_FONT_SIZE_PT)
    }

    fn show_toast(&mut self, title: impl Into<String>, body: impl Into<String>, dur: Duration) {
        self.toast = Some(Toast {
            title: title.into(),
            body: body.into(),
            expires_at: Instant::now() + dur,
        });
        self.request_redraw();
    }

    fn apply_font_zoom(&mut self, new_offset_pt: f32) {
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
            self.scale_factor as f32,
        );
        if changed {
            self.mouse_drag = None;
            self.send_resize();
        }
        let body = format!("{clamped_size:.1} pt · {}", self.text.family_name());
        self.show_toast("Font", body, Duration::from_millis(1400));
    }

    fn reload_config(&mut self, sync_theme_to_server: bool) {
        match Config::load_from_path(&self.config_path) {
            Ok((new_cfg, warnings)) => {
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
                let theme_changed = new_cfg.theme != self.config.theme;
                let titlebar_changed = new_cfg.window.titlebar != self.config.window.titlebar;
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

                self.config = new_cfg;
                self.theme_cache.clear();
                self.theme_loading.clear();
                self.theme_preview = None;
                self.theme_commit_pending = None;
                self.spawn_theme_catalog_refresh();
                self.sidebar.width_cols = self.config.sidebar.width_cols;
                self.chrome_colors = self.config.chrome_colors();
                self.keys.set_config(self.config.keys.clone());

                let fg = Rgb::new(
                    self.config.theme.foreground.r,
                    self.config.theme.foreground.g,
                    self.config.theme.foreground.b,
                );
                let bg = Rgb::new(
                    self.config.theme.background.r,
                    self.config.theme.background.g,
                    self.config.theme.background.b,
                );
                self.fallback_frame.default_fg = fg;
                self.fallback_frame.default_bg = bg;

                let eff_pt = self.effective_font_size_pt();
                let font_changed = self.text.reconfigure(
                    self.config.font.family.as_deref(),
                    eff_pt,
                    self.config.font.line_height,
                    self.scale_factor as f32,
                );
                if font_changed
                    || pad_changed
                    || titlebar_changed
                    || (self.sidebar.open && sidebar_width_changed)
                {
                    self.mouse_drag = None;
                    self.send_resize();
                }
                if sync_theme_to_server && theme_changed {
                    let _ = self.client.send(&ClientMsg::SetTheme {
                        theme: self.config.wire_theme(),
                    });
                }
                let warn_note = if warnings.is_empty() {
                    String::new()
                } else {
                    format!(" ({} warning)", warnings.len())
                };
                self.show_toast(
                    "Config reloaded",
                    format!(
                        "{} · {:.1}pt {}{warn_note}",
                        self.config.theme.name,
                        eff_pt,
                        self.text.family_name()
                    ),
                    Duration::from_millis(2000),
                );
            }
            Err(err) => {
                eprintln!(
                    "iskra-gui config error ({}): {err}",
                    self.config_path.display()
                );
                self.show_toast("Config error", err, Duration::from_secs(4));
            }
        }
    }

    fn padding_px(&self) -> f32 {
        (self.config.window.padding * self.scale_factor.max(1) as f32).round()
    }

    fn sidebar_width_px(&self) -> f32 {
        let (pw, _) = self.physical_size();
        self.sidebar.width_px(self.text.metrics().width, pw as f32)
    }

    fn content_origin_x(&self) -> f32 {
        self.sidebar_width_px() + self.padding_px()
    }

    /// Closing the window detaches; the session keeps running in the server.
    fn close_window(&mut self) {
        self.detach_requested = true;
        let _ = self.client.send(&ClientMsg::Detach);
        self.exit = true;
    }

    fn set_window_title(&mut self, title: String) {
        self.effects.push(PlatformEffect::SetTitle(title.clone()));
        if title != self.window_title {
            self.window_title = title;
            self.request_redraw();
        }
    }

    /// Client-side decoration geometry for the current surface. Empty when the compositor
    /// draws decorations; the title bar is also dropped when hidden or fullscreen.
    fn decorations(&self) -> Decorations {
        let (pw, ph) = self.physical_size();
        let scale = self.scale_factor.max(1) as f32;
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

    fn toggle_maximized(&mut self) {
        let maximize = !self.window_info.maximized;
        self.effects
            .push(PlatformEffect::Window(WindowOp::SetMaximized(maximize)));
    }

    fn set_cursor(&mut self, icon: CursorIcon) {
        self.effects.push(PlatformEffect::SetCursor(icon));
    }

    /// Title bar / resize-border half of pointer handling. `y` is in surface pixels;
    /// returns `true` when the event was consumed and must not reach the scene.
    fn handle_decoration_pointer(&mut self, ev: &PointerInput, x: f32, y: f32) -> bool {
        let deco = self.decorations();
        let hit = deco.hit(x, y);
        let dragging = self.mouse_drag.is_some() || self.mouse_captured_pane.is_some();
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

    fn update_cursor(&mut self, hit: DecorationHit, x: f32, scene_y: f32) {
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
                if self.modal.is_none()
                    && !self.show_overlay
                    && self.pane_pick.is_none()
                    && self.pane_hit_at_physical(x, scene_y).is_some()
                {
                    if self.hovered_link.is_some() {
                        CursorIcon::Pointer
                    } else {
                        CursorIcon::Text
                    }
                } else {
                    CursorIcon::Default
                }
            }
        };
        self.set_cursor(icon);
    }

    fn update_pointer_cursor(&mut self) {
        let Some((px, surface_y)) = self.last_pointer_pos else {
            return;
        };
        let deco = self.decorations();
        let hit = deco.hit(px, surface_y);
        self.update_cursor(hit, px, surface_y - deco.titlebar_h);
    }

    fn clear_hovered_link(&mut self) {
        self.last_link_query = None;
        if self.hovered_link.take().is_some() {
            self.request_redraw();
        }
    }

    fn refresh_hovered_link(&mut self) {
        if !self.modifiers.ctrl
            || self.show_overlay
            || self.modal.is_some()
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
                    let _ = self.client.send(&ClientMsg::QueryHyperlink {
                        pane,
                        row,
                        col: query_col,
                        open: false,
                    });
                }
            } else if let Some((start_col, end_col, uri)) = self
                .frames
                .get(&pane)
                .and_then(|f| flash::plain_url_at(f, row, col))
            {
                self.last_link_query = None;
                let next = Some(HoveredLink {
                    pane,
                    row,
                    start_col,
                    end_col,
                    uri,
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

    fn sync_overview_subscription(&mut self) {
        let wanted = self.sidebar.needs_subscription();
        if wanted != self.overview_subscribed {
            self.overview_subscribed = wanted;
            let _ = self
                .client
                .send(&ClientMsg::SubscribeOverview { enabled: wanted });
        }
    }

    fn toggle_sidebar(&mut self) {
        self.sidebar.open = !self.sidebar.open;
        if !self.sidebar.open {
            self.sidebar.focused = false;
            self.sidebar.filtering = false;
            self.sidebar.filter.clear();
        }
        self.sync_overview_subscription();
        self.mouse_drag = None;
        self.send_resize();
        self.request_redraw();
    }

    /// Focus the agent after the current one in the server's attention order (wrapping),
    /// switching sessions when it lives elsewhere.
    fn jump_to_attention(&mut self, items: &[AttentionItem]) {
        let current = self
            .focused_pane
            .and_then(|fp| items.iter().position(|it| it.pane == fp));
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
        let (session, pane) = (target.session_name.clone(), target.pane);
        self.focus_agent_pane(&session, pane);
    }

    /// Show `pane` (in `session`) in this window, switching session when needed.
    fn focus_agent_pane(&mut self, session: &str, pane: PaneId) {
        self.mouse_drag = None;
        self.copy_mode = None;
        // Focus first so the session arrives already showing the target pane.
        let _ = self.client.send(&ClientMsg::FocusPane { pane });
        if session != self.session_name {
            let (cols, rows, cw, ch) = self.grid_dimensions();
            let _ = self.client.send(&ClientMsg::SwitchSession {
                session: session.to_string(),
                create_if_missing: false,
                cols,
                rows,
                cell_width_px: cw,
                cell_height_px: ch,
            });
        }
        self.request_redraw();
    }

    fn handle_server_event(&mut self, ev: WireEvent) {
        match ev.kind {
            // Hidden (test-harness) sessions never notify.
            WireEventKind::ProgramStatusChanged { .. } if ev.session_hidden => {}
            WireEventKind::ProgramStatusChanged {
                pane, effective, ..
            } => {
                let session = ev.session_name.unwrap_or_default();
                self.on_agent_status(pane, session, effective.map(|b| *b));
            }
            WireEventKind::PaneExited { pane, .. } => {
                self.agent_seen.remove(&pane);
                self.focus_recency.remove(&pane);
                self.close_agent_notice(pane);
            }
            _ => {}
        }
    }

    fn close_agent_notice(&mut self, pane: PaneId) {
        if let Some(id) = self.pane_notice.remove(&pane) {
            self.agent_notices.remove(&id);
            self.activation_tokens.remove(&id);
            self.effects.push(PlatformEffect::CloseNotification(id));
        }
        self.pending_notices.retain(|_, n| n.pane != pane);
    }

    /// Track each pane's effective agent state; on entering a notifying state while the window
    /// is unfocused, show a desktop notification. Any state change retires the previous one.
    fn on_agent_status(
        &mut self,
        pane: PaneId,
        session_name: String,
        effective: Option<WireAgentStatus>,
    ) {
        let now = effective
            .as_ref()
            .filter(|st| st.state != WireAgentState::Idle)
            .map(|st| (st.state, st.state_since_ms));
        let prev = match now {
            Some(v) => self.agent_seen.insert(pane, v),
            None => self.agent_seen.remove(&pane),
        };
        if prev == now {
            return;
        }
        self.close_agent_notice(pane);
        let (Some(st), Some((state, since_ms))) = (effective, now) else {
            return;
        };
        let cfg = &self.config.notifications;
        if self.focused
            || !cfg.agents
            || !cfg.agent_states.contains(&state)
            || unix_now_ms().saturating_sub(since_ms) > AGENT_NOTIFY_MAX_AGE_MS
        {
            return;
        }
        let approve_key = (state == WireAgentState::Waiting
            && st.kind == Some(WireBlockedKind::Permission))
        .then(|| cfg.approve_key(st.app.as_deref()))
        .flatten();
        let (summary, body) = agent_notification_text(&st, &session_name);
        let mut actions = vec![
            ("default".to_string(), "Show".to_string()),
            ("focus".to_string(), "Show".to_string()),
        ];
        if approve_key.is_some() {
            actions.push(("approve".to_string(), "Approve".to_string()));
        }
        let tag = self.next_notice_tag;
        self.next_notice_tag += 1;
        // If the notifier can't take it, a `NotifierEvent::Failed` retires the pending notice.
        self.effects.push(PlatformEffect::Notify(Notification {
            summary,
            body,
            actions,
            urgency: if state == WireAgentState::Waiting {
                Urgency::Critical
            } else {
                Urgency::Normal
            },
            tag: Some(tag),
        }));
        self.pending_notices.insert(
            tag,
            AgentNotice {
                pane,
                session_name,
                state,
                since_ms,
                approve_key,
            },
        );
    }

    fn handle_agent_cli_done(&mut self, done: AgentCliDone) {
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

    fn handle_notifier_event(&mut self, ev: NotifierEvent) {
        match ev {
            NotifierEvent::Ready { actions } => self.notifier_actions = Some(actions),
            NotifierEvent::Shown { tag, id } => {
                let Some(notice) = self.pending_notices.remove(&tag) else {
                    // Retired before the daemon answered.
                    self.effects.push(PlatformEffect::CloseNotification(id));
                    return;
                };
                if self.agent_seen.get(&notice.pane) != Some(&(notice.state, notice.since_ms)) {
                    self.effects.push(PlatformEffect::CloseNotification(id));
                    return;
                }
                if let Some(old) = self.pane_notice.insert(notice.pane, id) {
                    self.agent_notices.remove(&old);
                    self.effects.push(PlatformEffect::CloseNotification(old));
                }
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
                self.pane_notice.remove(&notice.pane);
                if key == "approve" {
                    if let Some(ch) = notice.approve_key {
                        let _ = self.client.send(&ClientMsg::ReplyToWaiting {
                            pane: notice.pane,
                            event: char_key_event(ch),
                            expected_state_since_ms: Some(notice.since_ms),
                            expected_kind: Some(WireBlockedKind::Permission),
                        });
                    }
                } else {
                    self.focus_agent_pane(&notice.session_name, notice.pane);
                    self.raise_window(token);
                }
            }
            NotifierEvent::Closed { id } => {
                self.activation_tokens.remove(&id);
                if let Some(notice) = self.agent_notices.remove(&id) {
                    self.pane_notice.remove(&notice.pane);
                }
            }
        }
    }

    fn raise_window(&mut self, token: Option<String>) {
        self.effects
            .push(PlatformEffect::Window(WindowOp::Raise { token }));
    }

    /// Keep the waiting-agent preview in step with the sidebar selection; `force` recaptures
    /// even when the last capture is recent (status just changed).
    fn refresh_reply_preview(&mut self, force: bool) {
        let Some(pane) = self.sidebar.selected_waiting_pane(&self.session_name) else {
            self.preview_captured = None;
            return;
        };
        let fresh_target = self.preview_captured.is_none_or(|(p, _)| p != pane);
        let stale = self
            .preview_captured
            .is_none_or(|(_, t)| t.elapsed() >= Duration::from_secs(1));
        if force || fresh_target || stale {
            self.preview_captured = Some((pane, Instant::now()));
            let _ = self.client.send(&ClientMsg::CapturePane {
                pane,
                lines: Some(60),
            });
        }
    }

    /// Compute the next wakeup interval for background GUI timers (toast expiry, agent elapsed
    /// clock, waiting-agent preview refresh), or `None` when completely idle (0 Hz wakeups).
    fn next_idle_timeout(&self) -> Option<Duration> {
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
        } else if self
            .sidebar
            .selected_waiting_pane(&self.session_name)
            .is_some()
        {
            clamp(Duration::from_millis(1));
        }
        if let Some(period) = self.agent_clock_period() {
            let rem = period.saturating_sub(self.agent_clock_tick.elapsed());
            clamp(rem.max(Duration::from_millis(1)));
        }
        timeout
    }

    fn has_non_idle_agent(&self) -> bool {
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
                .overview
                .iter()
                .flat_map(|s| &s.tabs)
                .filter_map(|t| t.agent.as_ref())
                .any(|st| st.state != WireAgentState::Idle)
    }

    fn agent_clock_period(&self) -> Option<Duration> {
        if !self.has_non_idle_agent() {
            return None;
        }
        let now_ms = unix_now_ms();
        let mut youngest: Option<u64> = None;
        let mut note = |st: &iskra_proto::WireAgentStatus| {
            if st.state != WireAgentState::Idle {
                let age = now_ms.saturating_sub(st.state_since_ms);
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
                .overview
                .iter()
                .flat_map(|s| &s.tabs)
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
    fn tick_agent_clock(&mut self) {
        if self.sidebar.open {
            self.refresh_reply_preview(false);
        } else {
            self.preview_captured = None;
        }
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

    fn execute_sidebar_target(&mut self, target: SidebarTarget) {
        self.mouse_drag = None;
        self.copy_mode = None;
        let (cols, rows, cw, ch) = self.grid_dimensions();
        match target {
            SidebarTarget::Session { name } => {
                if name != self.session_name {
                    let _ = self.client.send(&ClientMsg::SwitchSession {
                        session: name,
                        create_if_missing: false,
                        cols,
                        rows,
                        cell_width_px: cw,
                        cell_height_px: ch,
                    });
                }
            }
            SidebarTarget::Tab {
                session_name,
                tab_id,
                ..
            } => {
                if session_name != self.session_name {
                    let _ = self.client.send(&ClientMsg::SwitchSession {
                        session: session_name.clone(),
                        create_if_missing: false,
                        cols,
                        rows,
                        cell_width_px: cw,
                        cell_height_px: ch,
                    });
                    let _ = self.client.send(&ClientMsg::SelectTabById {
                        session: Some(session_name),
                        tab: tab_id,
                    });
                } else {
                    let _ = self.client.send(&ClientMsg::SelectTabById {
                        session: None,
                        tab: tab_id,
                    });
                }
            }
        }
        self.request_redraw();
    }

    fn grid_dimensions(&self) -> (u16, u16, u32, u32) {
        let (pw, ph) = self.physical_size();
        let pad = self.padding_px();
        let m = self.text.metrics();
        let bar_h = tab_bar_height(m.height) + self.decorations().titlebar_h;
        let sidebar_w = self.sidebar.width_px(m.width, pw as f32);
        let avail_w = (pw as f32 - sidebar_w - pad * 2.0).max(m.width);
        let avail_h = (ph as f32 - bar_h - pad * 2.0).max(m.height);
        let cols = (avail_w / m.width).floor().max(1.0) as u16;
        let rows = (avail_h / m.height).floor().max(1.0) as u16;
        (cols, rows, m.width.round() as u32, m.height.round() as u32)
    }

    fn send_resize(&mut self) {
        if self.focused_pane.is_none() {
            return;
        }
        let (cols, rows, cw, ch) = self.grid_dimensions();
        let _ = self.client.send(&ClientMsg::ResizeViewport {
            cols,
            rows,
            cell_width_px: cw,
            cell_height_px: ch,
        });
    }

    fn request_redraw(&mut self) {
        self.needs_redraw = true;
    }

    /// Tell the server the refresh rate of the fastest output the window is on (0 = unknown),
    /// so it paces unprompted frames to what the display can show (interactive input stays 0 ms).
    fn set_display_refresh(&mut self, millihertz: u32) {
        // Keep the last known display rate while transiently off-output (e.g. moving between
        // monitors or hidden) instead of resetting the server back to its 250 fps fallback.
        if millihertz == 0 {
            return;
        }
        if millihertz != self.reported_refresh_mhz {
            self.reported_refresh_mhz = millihertz;
            let _ = self.client.send(&ClientMsg::DisplayRefresh { millihertz });
        }
    }

    fn draw_if_needed(&mut self) {
        if !self.configured || !self.needs_redraw {
            return;
        }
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
        let theme_remap = self
            .theme_preview
            .as_ref()
            .filter(|p| p.original != self.config.theme)
            .map(|p| ThemeRemap::new(&p.original, &self.config.theme));
        let chrome = SceneChrome {
            padding: pad,
            window_focused: self.focused,
            show_overlay: self.show_overlay,
            leader_active: self.keys.is_leader_active(),
            kitty_flags: self.kitty_flags,
            session_name: &self.session_name,
            theme_name: &self.config.theme.name,
            font_info: &font_info,
            leader_label: &leader_label,
            chrome_colors: &self.chrome_colors,
            theme_remap,
            selection: None,
            copy_mode: self.copy_mode.as_ref(),
            yank_highlight: active_yank_highlight,
            sidebar: &self.sidebar,
            modal: self.modal.as_ref(),
            pane_scrollbars: &self.pane_scrollbars,
            pane_placements: &self.pane_placements,
            rename_prompt: self.rename_tab.as_ref().map(|(_, s)| s.as_str()),
            pane_pick: self.pane_pick.as_ref(),
            attention_tabs: &self.attention_tabs,
            progress: active_progress,
            hovered_link,
            toast: active_toast,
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
        };
        if let Some(renderer) = self.renderer.as_mut() {
            if self.images.has_ops() {
                renderer.apply_image_ops(self.images.take_ops(), self.debug_render);
            }
            let SceneHitboxes {
                tabs,
                sidebar,
                modal_rows,
                modal_bounds,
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
        }

        if let Some(seq) = self.pending_frame_ack.take() {
            self.last_frame_seq = seq;
            let _ = self.client.send(&ClientMsg::FrameAck { seq });
            let _ = self.client.flush();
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
                self.kitty_flags,
            );
            self.last_ipc_ms = 0.0;
            self.last_ipc_msgs = 0;
        }
    }

    fn pane_origin_and_size(&self, pane: PaneId) -> Option<(f32, f32, u16, u16)> {
        let layout = self.layout.as_ref()?;
        let content_x = self.content_origin_x();
        let pad = self.padding_px();
        let m = self.text.metrics();
        let p = layout.panes.iter().find(|p| p.pane == pane)?;
        Some((
            content_x + p.rect.x as f32 * m.width,
            pad + p.rect.y as f32 * m.height,
            p.rect.cols,
            p.rect.rows,
        ))
    }

    fn pane_hit_at_physical(&self, px: f32, py: f32) -> Option<(PaneId, f32, f32, u16, u16)> {
        let layout = self.layout.as_ref()?;
        let content_x = self.content_origin_x();
        let pad = self.padding_px();
        let m = self.text.metrics();
        // Check floating popup first, then tiled panes.
        for p in layout.panes.iter().rev() {
            let x0 = content_x + p.rect.x as f32 * m.width;
            let y0 = pad + p.rect.y as f32 * m.height;
            let x1 = x0 + p.rect.cols as f32 * m.width;
            let y1 = y0 + p.rect.rows as f32 * m.height;
            if px >= x0 && px < x1 && py >= y0 && py < y1 {
                let lx = (px - x0).max(0.0);
                let ly = (py - y0).max(0.0);
                let col = ((lx / m.width).floor() as u16).min(p.rect.cols.saturating_sub(1));
                let row = ((ly / m.height).floor() as u16).min(p.rect.rows.saturating_sub(1));
                return Some((p.pane, lx, ly, row, col));
            }
        }
        None
    }

    fn cell_in_pane_clamped(&self, pane: PaneId, px: f32, py: f32) -> Option<(f32, f32, u16, u16)> {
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

    fn pane_at_physical(&self, px: f32, py: f32) -> Option<PaneId> {
        self.pane_hit_at_physical(px, py).map(|(pid, ..)| pid)
    }

    fn has_floating_popup(&self) -> bool {
        self.layout
            .as_ref()
            .is_some_and(|l| l.panes.iter().any(|p| p.floating))
    }

    fn show_copied_toast(&mut self, text: &str) {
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

    fn set_clipboard_text(&mut self, text: String) {
        if text.is_empty() {
            return;
        }
        self.effects.push(PlatformEffect::SetClipboard(text));
    }

    fn flash_yank_highlight(&mut self, pane: PaneId, start_row: u64, end_row: u64) {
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

    fn copy_selection_to_clipboard(&mut self) {
        if let Some((pane, cmd)) = self.copy_mode.as_ref().and_then(|cm| {
            let frame = self.frames.get(&cm.pane)?;
            let sb = self.pane_scrollbar(cm.pane, frame);
            Some((cm.pane, cm.yank_or_redraw(frame, sb)))
        }) {
            self.execute_copy_command(pane, cmd);
        }
    }

    fn mark_background_pane_attention(&mut self, pane: PaneId) {
        if let Some(layout) = self.layout.as_ref()
            && !layout.panes.iter().any(|p| p.pane == pane)
            && let Some(tab) = layout.tabs.iter().find(|t| t.active_pane == pane)
        {
            self.attention_tabs.insert(tab.id);
            self.request_redraw();
        }
    }

    fn handle_server_msg(&mut self, msg: ServerMsg) {
        match msg {
            ServerMsg::Welcome { .. }
            | ServerMsg::Ok
            | ServerMsg::Sessions(_)
            | ServerMsg::PaneCreated { .. }
            | ServerMsg::WaitResult { .. }
            | ServerMsg::EditorCandidates { .. }
            | ServerMsg::UiPromptResponse { .. } => {}
            ServerMsg::UiPromptRequest { id, prompt } => {
                if let Some(prev) = self.modal.take()
                    && let Some(prev_id) = prev.remote_id()
                {
                    let _ = self.client.send(&ClientMsg::RespondUiPrompt {
                        id: prev_id,
                        result: WireUiPromptResult::Cancelled {
                            reason: "replaced".to_string(),
                        },
                    });
                }
                self.show_overlay = false;
                self.rename_tab = None;
                self.pane_pick = None;
                self.agent_send = None;
                self.copy_mode = None;
                if self.sidebar.focused {
                    self.sidebar.unfocus_dock();
                }
                if self.sidebar.switcher_open {
                    self.sidebar.close_switcher();
                    self.sync_overview_subscription();
                }
                self.mouse_drag = None;
                self.modal = Some(UiModal::from_wire(id, prompt));
                self.request_redraw();
            }
            ServerMsg::UiPromptCancel { id } => {
                if self.modal.as_ref().and_then(UiModal::remote_id) == Some(id) {
                    self.modal = None;
                    self.request_redraw();
                }
            }
            ServerMsg::FocusMoved { moved, .. } => {
                if self.pending_focus_moves.pop_front().unwrap_or(false)
                    && !moved
                    && self.sidebar.open
                    && !self.has_floating_popup()
                {
                    self.sidebar.focus_dock(&self.session_name);
                    self.request_redraw();
                }
            }
            ServerMsg::OverviewUpdate(mut overview) => {
                // Hidden (test-harness) sessions stay out of the sidebar and session switcher,
                // unless this window is attached to one to watch it.
                overview.retain(|s| !s.hidden || s.name == self.session_name);
                self.resolve_agent_send(&overview);
                self.sidebar.set_overview(overview, &self.session_name);
                self.refresh_reply_preview(true);
                self.request_redraw();
            }
            ServerMsg::Event(ev) => self.handle_server_event(*ev),
            ServerMsg::EditorOpenResult {
                editor_pane,
                location,
            } => {
                let preview: String = location.chars().take(48).collect();
                match editor_pane {
                    Some(editor) => {
                        let _ = self.client.send(&ClientMsg::FocusPane { pane: editor });
                        self.show_toast("Opened in Neovim", preview, Duration::from_millis(1400));
                    }
                    None => {
                        self.finish_yank(location, true);
                        self.show_toast(
                            "No Neovim in this tab",
                            format!("copied {preview}"),
                            Duration::from_millis(1800),
                        );
                    }
                }
            }
            ServerMsg::AttentionQueue(items) => {
                if std::mem::take(&mut self.attention_jump_pending) {
                    self.jump_to_attention(&items);
                }
            }
            ServerMsg::CapturedText { pane, text } => {
                if self.sidebar.selected_waiting_pane(&self.session_name) == Some(pane) {
                    self.sidebar.preview = Some((pane, preview_lines(&text)));
                    self.request_redraw();
                }
            }
            ServerMsg::SendRefused { reason, .. } => {
                if reason == "agent_not_waiting" {
                    self.sidebar.replying = None;
                    self.show_toast(
                        "Reply not sent",
                        "agent is no longer waiting",
                        Duration::from_millis(1600),
                    );
                } else if reason == "agent_prompt_changed" {
                    self.sidebar.replying = None;
                    self.show_toast(
                        "Reply not sent",
                        "agent prompt changed",
                        Duration::from_millis(1800),
                    );
                } else if reason == "agent_waiting" {
                    self.show_toast(
                        "Not sent to agent",
                        "it is waiting for your answer",
                        Duration::from_millis(2000),
                    );
                } else if reason == "bracketed_paste_disabled" {
                    self.show_toast(
                        "Not sent to agent",
                        "target pane does not support bracketed paste",
                        Duration::from_millis(2400),
                    );
                }
            }
            ServerMsg::Attached {
                session_name, pane, ..
            } => {
                self.session_name = session_name;
                self.focused_pane = Some(pane);
                self.pending_focus_moves.clear();
                self.pending_extract_exits.clear();
                self.pending_hyperlink_hint = None;
                self.mouse_drag = None;
                self.yank_highlight = None;
                self.images.clear();
                self.pane_placements.clear();
                self.set_window_title(format!("iskra [{}]", self.session_name));
                self.sync_overview_subscription();
                if self.configured {
                    self.send_resize();
                }
            }
            ServerMsg::LayoutUpdate(layout) => {
                self.session_name = layout.session_name.clone();
                if self.focused_pane != Some(layout.focused_pane) {
                    self.focus_seq += 1;
                    self.focus_recency
                        .insert(layout.focused_pane, self.focus_seq);
                }
                self.focused_pane = Some(layout.focused_pane);
                self.attention_tabs.remove(&layout.active_tab);
                let live_tabs: HashSet<TabId> = layout.tabs.iter().map(|t| t.id).collect();
                self.attention_tabs.retain(|tid| live_tabs.contains(tid));
                let visible_ids: HashSet<u64> = layout.panes.iter().map(|p| p.pane.0).collect();
                self.frames.retain(|pid, _| visible_ids.contains(&pid.0));
                self.pane_scrollbars
                    .retain(|pid, _| visible_ids.contains(&pid.0));
                self.pane_mouse_tracking
                    .retain(|pid, _| visible_ids.contains(&pid.0));
                self.pane_placements
                    .retain(|pid, _| visible_ids.contains(&pid.0));
                if let Some(drag) = self.mouse_drag
                    && !visible_ids.contains(&drag.pane.0)
                {
                    self.mouse_drag = None;
                }
                if let Some((yh, _)) = self.yank_highlight
                    && !visible_ids.contains(&yh.pane.0)
                {
                    self.yank_highlight = None;
                }
                if let Some(ref cm) = self.copy_mode
                    && (!visible_ids.contains(&cm.pane.0)
                        || (cm.pane != layout.focused_pane
                            && self.mouse_drag.is_none_or(|d| d.pane != cm.pane)))
                {
                    self.copy_mode = None;
                }
                self.hovered_link = None;
                self.last_link_query = None;
                self.pane_pick = self
                    .pane_pick
                    .as_ref()
                    .and_then(|pick| pick.refreshed(&layout));
                self.text.prune_panes(&visible_ids);
                self.layout = Some(layout);
                self.update_pointer_cursor();
                self.request_redraw();
            }
            ServerMsg::ClipboardSet { text, .. } => {
                self.set_clipboard_text(text);
            }
            ServerMsg::DesktopNotification { pane, title, body } => {
                self.mark_background_pane_attention(pane);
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
                self.toast = Some(Toast {
                    title,
                    body,
                    expires_at: Instant::now() + Duration::from_secs(4),
                });
                self.request_redraw();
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
            ServerMsg::Bell { pane } => {
                self.mark_background_pane_attention(pane);
            }
            ServerMsg::HyperlinkUri {
                pane,
                row,
                col,
                uri,
                open,
            } => {
                if open {
                    if self
                        .pending_hyperlink_hint
                        .as_ref()
                        .is_some_and(|p| p.pane == pane && p.row == row && p.col == col)
                    {
                        if let Some(pending) = self.pending_hyperlink_hint.take() {
                            let text = uri.unwrap_or(pending.fallback);
                            self.apply_hint_text(pane, pending.action, text);
                        }
                    } else if let Some(url) = uri
                        && flash::is_openable_url(&url)
                    {
                        self.effects.push(PlatformEffect::OpenUrl(url.clone()));
                        let preview: String = url.chars().take(48).collect();
                        self.show_toast("Opened URL", preview, Duration::from_millis(1600));
                    }
                } else if self.modifiers.ctrl && self.last_link_query == Some((pane, row, col)) {
                    if let Some(u) = uri {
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
                            uri: u,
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
            ServerMsg::ExtractedText { text, .. } => {
                let exit_cm = self.pending_extract_exits.pop_front().unwrap_or(true);
                self.finish_yank(text, exit_cm);
            }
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
                if self.images.push_chunk(chunk) {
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
                if upd.seq != 0 {
                    self.pending_frame_ack = Some(upd.seq);
                }
                let sb = upd.scrollbar;
                self.pane_scrollbars.insert(pane_id, sb);
                self.pane_mouse_tracking.insert(pane_id, upd.mouse_tracking);
                if self.focused_pane == Some(pane_id) {
                    self.kitty_flags = upd.kitty_flags;
                    if let Some(ref title) = upd.title
                        && *title != self.last_title
                    {
                        self.last_title = title.clone();
                        self.set_window_title(format!("{title} — iskra [{}]", self.session_name));
                    }
                }
                let absent = !self.frames.contains_key(&pane_id);
                if absent && !upd.full {
                    // Partial update (possibly with `row_copies`) for a pane we don't have yet:
                    // skip decoding entirely, ack backpressure, and ask for a resync.
                    if let Some(seq) = self.pending_frame_ack.take() {
                        let _ = self.client.send(&ClientMsg::FrameAck { seq });
                    }
                    if !self.resync_requested {
                        self.resync_requested = true;
                        let _ = self.client.send(&ClientMsg::RequestResync);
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
                if let Some(ref mut cm) = self.copy_mode
                    && cm.pane == pane_id
                {
                    cm.on_frame_updated(frame, sb);
                }
                if self.modifiers.ctrl
                    && self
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
                self.exit = true;
            }
            ServerMsg::ConfigReloaded => {
                self.reload_config(false);
            }
            ServerMsg::Error { message } => {
                self.pending_focus_moves.clear();
                self.agent_send = None;
                self.attention_jump_pending = false;
                self.pending_hyperlink_hint = None;
                eprintln!("iskra-server error: {message}");
            }
        }
    }

    fn select_relative_tab(&mut self, delta: isize) {
        let Some(layout) = self.layout.as_ref() else {
            return;
        };
        let count = layout.tabs.len();
        if count <= 1 {
            return;
        }
        let cur_pos = layout.tabs.iter().position(|t| t.active).unwrap_or(0) as isize;
        let next_pos = (cur_pos + delta).rem_euclid(count as isize) as usize;
        let next_index = layout.tabs[next_pos].index;
        let _ = self.client.send(&ClientMsg::SelectTab {
            session: None,
            index: next_index,
            create_if_missing: false,
        });
    }

    fn handle_rename_key(&mut self, event: &KeyInput, action: WireKeyAction) {
        if action == WireKeyAction::Release {
            return;
        }
        let key = event.key;
        match key {
            Key::Escape => {
                self.rename_tab = None;
                self.request_redraw();
            }
            Key::Enter | Key::NumpadEnter => {
                if let Some((tab, name)) = self.rename_tab.take() {
                    let trimmed = name.trim().to_string();
                    if !trimmed.is_empty() {
                        let _ = self
                            .client
                            .send(&ClientMsg::RenameTab { tab, name: trimmed });
                    }
                }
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

    fn pane_scrollbar(&self, pane: PaneId, frame: &Frame) -> WireScrollbar {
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
    fn start_agent_send(&mut self, source: PaneId, text: Option<String>, at_row: Option<u64>) {
        let is_output = text.is_none();
        self.agent_send = Some(PendingAgentSend {
            source,
            text,
            is_output,
            turn: None,
            source_cwd: None,
            candidates: Vec::new(),
        });
        if is_output {
            let _ = self.client.send(&ClientMsg::QueryCommandOutput {
                pane: source,
                at_row,
                yank: true,
                source: WireBlockSource::Any,
            });
        } else {
            let _ = self.client.send(&ClientMsg::GetOverview);
        }
    }

    fn on_agent_send_output(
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
                let _ = self.client.send(&ClientMsg::GetOverview);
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
    fn resolve_agent_send(&mut self, overview: &[iskra_proto::SessionOverview]) {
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
        match agent_send::choose_target(overview, p.source, &self.focus_recency) {
            agent_send::TargetChoice::One(target) => self.deliver_agent_send(target),
            agent_send::TargetChoice::Pick(candidates) => {
                self.modal = Some(UiModal::agent_target_picker(&candidates));
                p.candidates = candidates;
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

    fn deliver_agent_send(&mut self, target: agent_send::AgentCandidate) {
        let Some(p) = self.agent_send.take() else {
            return;
        };
        let text = p.text.unwrap_or_default();
        if !p.is_output {
            self.finish_agent_send(target, Ok(format!("{text} ")));
            return;
        }
        // Build the context payload off the Wayland thread so large outputs that spill to disk
        // (creating/pruning/writing context files) never stall rendering or input.
        let cfg = self.config.agents.clone();
        let source_id = p.source.0;
        let is_reply = p.turn.is_some();
        let turn_app = p.turn.and_then(|t| t.app);
        let source_cwd = p.source_cwd;
        let tx = self.agent_send_tx.clone();
        let spawned = std::thread::Builder::new()
            .name("iskra-agent-send".to_string())
            .spawn(move || {
                let kind = if is_reply {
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
                let _ = tx.send(AgentSendPrepared { target, result });
            });
        if let Err(e) = spawned {
            self.show_toast(
                "Not sent to agent",
                format!("cannot start background send worker: {e}"),
                Duration::from_millis(2600),
            );
        }
    }

    fn handle_agent_send_prepared(&mut self, done: AgentSendPrepared) {
        self.finish_agent_send(done.target, done.result);
    }

    fn finish_agent_send(
        &mut self,
        target: agent_send::AgentCandidate,
        payload: Result<String, String>,
    ) {
        let payload = match payload {
            Ok(payload) => payload,
            Err(e) => {
                self.show_toast("Not sent to agent", e, Duration::from_millis(2600));
                return;
            }
        };
        let _ = self.client.send(&ClientMsg::SendText {
            pane: target.pane,
            text: payload,
            refuse_if_waiting: true,
            bracketed: true,
            require_bracketed: true,
        });
        self.show_toast(
            "Sent to agent",
            format!("{} ({})", target.location, target.app),
            Duration::from_millis(1400),
        );
    }

    fn finish_yank(&mut self, text: String, exit_copy_mode: bool) {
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

    fn finish_mouse_copy(&mut self, pane: PaneId, exit_copy_mode: bool) {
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
                cm.visual = None;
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
                self.pending_extract_exits.push_back(exit_copy_mode);
                let _ = self.client.send(&ClientMsg::ExtractRange {
                    pane,
                    start_row,
                    start_col,
                    end_row,
                    end_col,
                    mode,
                });
                self.request_redraw();
            }
            other => self.execute_copy_command(pane, other),
        }
    }

    fn execute_copy_command(&mut self, pane: PaneId, cmd: CopyCommand) {
        match cmd {
            CopyCommand::None => {}
            CopyCommand::Redraw => self.request_redraw(),
            CopyCommand::Exit { scroll_bottom } => {
                self.copy_mode = None;
                self.mouse_drag = None;
                if scroll_bottom {
                    let _ = self.client.send(&ClientMsg::ScrollBottom { pane });
                }
                self.request_redraw();
            }
            CopyCommand::ScrollDelta(delta) => {
                let _ = self.client.send(&ClientMsg::Scroll { pane, delta });
            }
            CopyCommand::ScrollTop => {
                let _ = self.client.send(&ClientMsg::ScrollTop { pane });
            }
            CopyCommand::ScrollBottom => {
                let _ = self.client.send(&ClientMsg::ScrollBottom { pane });
                self.request_redraw();
            }
            CopyCommand::ScrollToRow(row) => {
                let _ = self.client.send(&ClientMsg::ScrollToRow { pane, row });
            }
            CopyCommand::JumpPrompt(delta) => {
                let _ = self.client.send(&ClientMsg::JumpPrompt { pane, delta });
            }
            CopyCommand::YankCommandOutput { at_row } => {
                let _ = self.client.send(&ClientMsg::QueryCommandOutput {
                    pane,
                    at_row,
                    yank: true,
                    source: WireBlockSource::Any,
                });
            }
            CopyCommand::SelectCommandOutput { at_row } => {
                let _ = self.client.send(&ClientMsg::QueryCommandOutput {
                    pane,
                    at_row,
                    yank: false,
                    source: WireBlockSource::Any,
                });
            }
            CopyCommand::SearchScrollback { query } => {
                let _ = self.client.send(&ClientMsg::SearchScrollback {
                    pane,
                    query,
                    case_sensitive: None,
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
                self.pending_extract_exits.push_back(true);
                let _ = self.client.send(&ClientMsg::ExtractRange {
                    pane,
                    start_row,
                    start_col,
                    end_row,
                    end_col,
                    mode,
                });
            }
            CopyCommand::HintYank(text) => {
                self.apply_hint_text(pane, HintAction::Yank, text);
            }
            CopyCommand::SendCommandOutput { at_row } => {
                self.start_agent_send(pane, None, at_row);
            }
            CopyCommand::HintSend(text) => {
                self.apply_hint_text(pane, HintAction::Send, text);
            }
            CopyCommand::HintPaste(text) => {
                self.apply_hint_text(pane, HintAction::Paste, text);
            }
            CopyCommand::HintOpen(text) => {
                self.apply_hint_text(pane, HintAction::Open, text);
            }
            CopyCommand::HintHyperlink {
                row,
                col,
                action,
                fallback,
            } => {
                self.copy_mode = None;
                self.pending_hyperlink_hint = Some(PendingHyperlinkHint {
                    pane,
                    row,
                    col,
                    action,
                    fallback,
                });
                let _ = self.client.send(&ClientMsg::QueryHyperlink {
                    pane,
                    row,
                    col,
                    open: true,
                });
                self.request_redraw();
            }
        }
    }

    fn apply_hint_text(&mut self, pane: PaneId, action: HintAction, text: String) {
        match action {
            HintAction::Yank => {
                self.finish_yank(text, true);
            }
            HintAction::Send => {
                self.copy_mode = None;
                if !text.is_empty() {
                    self.start_agent_send(pane, Some(text), None);
                }
                self.request_redraw();
            }
            HintAction::Paste => {
                self.copy_mode = None;
                if !text.is_empty() {
                    let _ = self.client.send(&ClientMsg::Paste {
                        pane,
                        text: text.clone(),
                    });
                    let preview: String = text.chars().take(42).collect();
                    self.show_toast("Pasted hint", preview, Duration::from_millis(1400));
                }
                self.request_redraw();
            }
            HintAction::Open => {
                self.copy_mode = None;
                if flash::is_openable_url(&text) {
                    self.effects.push(PlatformEffect::OpenUrl(text.clone()));
                    let preview: String = text.chars().take(48).collect();
                    self.show_toast("Opened URL", preview, Duration::from_millis(1600));
                } else if text.contains('/') {
                    // File and Nix store paths: hand to this tab's Neovim; the reply either
                    // focuses it or falls back to yanking (`EditorOpenResult`).
                    let _ = self.client.send(&ClientMsg::OpenInEditor {
                        pane,
                        location: text,
                    });
                } else {
                    self.finish_yank(text, true);
                }
                self.request_redraw();
            }
            HintAction::Select => {}
        }
    }

    fn handle_copy_mode_key(&mut self, event: &KeyInput, action: WireKeyAction) {
        if action == WireKeyAction::Release {
            return;
        }
        let key = event.key;
        // Allow `Ctrl+Shift+C` to yank the active Copy Mode visual selection too.
        if self.modifiers.ctrl
            && self.modifiers.shift
            && !self.modifiers.alt
            && !self.modifiers.logo
            && key == Key::KeyC
            && let Some(ref cm) = self.copy_mode
            && let Some(frame) = self.frames.get(&cm.pane)
        {
            let pane = cm.pane;
            let sb = self.pane_scrollbar(pane, frame);
            let cmd = cm.yank_or_redraw(frame, sb);
            self.keys.swallow_release(event.key);
            self.execute_copy_command(pane, cmd);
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
            let cmd = cm.handle_key(key, event.utf8.as_deref(), &self.modifiers, frame, sb);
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
                | CopyCommand::HintOpen(_)
                | CopyCommand::HintSend(_)
                | CopyCommand::HintHyperlink { .. }
        ) {
            self.keys.swallow_release(event.key);
        }
        self.execute_copy_command(pane, cmd);
    }

    fn handle_sidebar_key(&mut self, event: &KeyInput, action: WireKeyAction) {
        if action == WireKeyAction::Release {
            return;
        }
        let key = event.key;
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
                pane,
                state_since_ms,
            } => {
                let _ = self.client.send(&ClientMsg::ReplyToWaiting {
                    pane,
                    event: to_wire_key_event(event, &self.modifiers, action),
                    expected_state_since_ms: Some(state_since_ms),
                    expected_kind: None,
                });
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
            SidebarCommand::CreateSession(name) => {
                self.keys.swallow_release(event.key);
                self.sync_overview_subscription();
                let (cols, rows, cw, ch) = self.grid_dimensions();
                let _ = self.client.send(&ClientMsg::SwitchSession {
                    session: name,
                    create_if_missing: true,
                    cols,
                    rows,
                    cell_width_px: cw,
                    cell_height_px: ch,
                });
                self.request_redraw();
            }
            SidebarCommand::NewTab { session } => {
                let _ = self.client.send(&ClientMsg::NewTab {
                    session: Some(session),
                    name: None,
                    cwd: None,
                    command: None,
                    focus: true,
                });
            }
            SidebarCommand::CloseTab { session, tab } => {
                let _ = self.client.send(&ClientMsg::CloseTab {
                    session: Some(session),
                    tab: Some(tab),
                });
            }
        }
    }

    fn spawn_theme_catalog_refresh(&self) {
        let tx = self.theme_events_tx.clone();
        let _ = std::thread::Builder::new()
            .name("iskra-theme-catalog".to_string())
            .spawn(move || {
                let catalog = iskra_config::theme_file::theme_catalog();
                let _ = tx.send(ThemeWorkerEvent::Catalog(catalog));
            });
    }

    fn resolve_cached_theme(&self, name: &str) -> Option<ThemePalette> {
        if let Some(p) = ThemePalette::by_name(name) {
            return Some(p);
        }
        self.theme_cache.get(&name.to_ascii_lowercase()).cloned()
    }

    fn request_theme_load(&mut self, name: &str) {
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
                let _ = tx.send(ThemeWorkerEvent::Loaded {
                    name: name_owned,
                    result,
                });
            });
    }

    fn handle_theme_worker_event(&mut self, ev: ThemeWorkerEvent) {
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
                        if self
                            .theme_commit_pending
                            .as_deref()
                            .is_some_and(|pending| pending.eq_ignore_ascii_case(&name))
                        {
                            self.theme_commit_pending = None;
                            self.commit_theme(palette);
                        } else if self
                            .theme_preview
                            .as_ref()
                            .is_some_and(|p| p.shown.eq_ignore_ascii_case(&name))
                        {
                            self.apply_local_theme(palette);
                            self.request_redraw();
                        }
                    }
                    Err(e) => {
                        if self
                            .theme_commit_pending
                            .as_deref()
                            .is_some_and(|pending| pending.eq_ignore_ascii_case(&name))
                        {
                            self.theme_commit_pending = None;
                            self.show_toast("Theme", e, Duration::from_millis(4000));
                        }
                    }
                }
            }
        }
    }

    fn apply_live_theme(&mut self, name: &str) {
        if let Some(palette) = self.resolve_cached_theme(name) {
            self.theme_commit_pending = None;
            self.commit_theme(palette);
        } else {
            self.theme_commit_pending = Some(name.to_string());
            self.request_theme_load(name);
        }
    }

    /// Preview the highlighted theme locally while the theme picker is open, and restore the
    /// original theme once the picker closes without a pick (Esc, or replaced by another modal).
    /// Runs before each redraw without touching disk or broadcasting `SetTheme` to the daemon;
    /// external theme files load asynchronously and are cached in `theme_cache`.
    fn sync_theme_preview(&mut self) {
        let Some(preview) = self.theme_preview.as_mut() else {
            return;
        };
        let picker = self
            .modal
            .as_ref()
            .filter(|m| m.origin == ModalOrigin::SwitchTheme);
        let Some(picker) = picker else {
            let original = self.theme_preview.take().map(|p| p.original);
            if let Some(original) = original {
                self.apply_local_theme(original);
            }
            return;
        };
        // No match for the filter: keep showing whatever is previewed.
        let Some(name) = picker.highlighted_value() else {
            return;
        };
        if name.eq_ignore_ascii_case(&preview.shown) {
            return;
        }
        preview.shown = name.to_string();
        let name = preview.shown.clone();
        if let Some(palette) = self.resolve_cached_theme(&name) {
            self.apply_local_theme(palette);
        } else {
            self.request_theme_load(&name);
        }
    }

    /// Update this window's local chrome/preview theme without sending `ClientMsg::SetTheme`.
    fn apply_local_theme(&mut self, palette: ThemePalette) {
        self.config.theme = palette;
        self.chrome_colors = self.config.chrome_colors();
        self.fallback_frame.default_fg = Rgb::new(
            self.config.theme.foreground.r,
            self.config.theme.foreground.g,
            self.config.theme.foreground.b,
        );
        self.fallback_frame.default_bg = Rgb::new(
            self.config.theme.background.r,
            self.config.theme.background.g,
            self.config.theme.background.b,
        );
    }

    /// Commit `palette` as the active theme locally and on the daemon (once).
    fn commit_theme(&mut self, palette: ThemePalette) {
        self.apply_local_theme(palette);
        let _ = self.client.send(&ClientMsg::SetTheme {
            theme: self.config.wire_theme(),
        });
        let theme_name = self.config.theme.name.clone();
        self.show_toast("Theme", theme_name, Duration::from_millis(1600));
    }

    fn spawn_layout_from_palette(&mut self, layout_name: &str) {
        let focused_cwd = self.layout.as_ref().and_then(|l| {
            l.panes
                .iter()
                .find(|p| p.focused)
                .and_then(|p| p.cwd.clone())
        });
        self.effects.push(PlatformEffect::ApplyLayout {
            layout: layout_name.to_string(),
            session: self.session_name.clone(),
            cwd: focused_cwd,
        });
    }

    fn complete_modal_outcome(&mut self, outcome: ModalOutcome) {
        match outcome {
            ModalOutcome::None => {}
            ModalOutcome::Redraw => self.request_redraw(),
            ModalOutcome::RequestPaste => self.paste_into_modal(),
            ModalOutcome::Cancelled { origin, reason } => {
                self.modal = None;
                if origin == ModalOrigin::SendToAgent {
                    self.agent_send = None;
                }
                if let ModalOrigin::Remote(id) = origin {
                    let _ = self.client.send(&ClientMsg::RespondUiPrompt {
                        id,
                        result: WireUiPromptResult::Cancelled {
                            reason: reason.to_string(),
                        },
                    });
                }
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
                        let _ = self.client.send(&ClientMsg::RespondUiPrompt {
                            id,
                            result: WireUiPromptResult::Submitted { values, indices },
                        });
                    }
                    ModalOrigin::CommandPalette(actions) => {
                        if let Some(act) = indices.first().and_then(|&i| actions.get(i)).cloned() {
                            match act {
                                PaletteAction::Local(local) => {
                                    self.dispatch_local_action(local, WireKeyAction::Press);
                                }
                                PaletteAction::SwitchThemePrompt => {
                                    self.theme_preview = Some(ThemePreview {
                                        original: self.config.theme.clone(),
                                        shown: self.config.theme.name.clone(),
                                    });
                                    self.modal = Some(UiModal::theme_picker(
                                        &self.config.theme.name,
                                        &self.theme_catalog,
                                    ));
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
                    ModalOrigin::SwitchTheme => {
                        // Committed: the preview becomes the theme, nothing to restore.
                        self.theme_preview = None;
                        if let Some(name) = values.first() {
                            self.apply_live_theme(name);
                        }
                    }
                    ModalOrigin::NewSession => {
                        if let Some(raw) = values.first() {
                            let name = raw.trim().to_string();
                            if !name.is_empty() {
                                let (cols, rows, cw, ch) = self.grid_dimensions();
                                let _ = self.client.send(&ClientMsg::SwitchSession {
                                    session: name,
                                    create_if_missing: true,
                                    cols,
                                    rows,
                                    cell_width_px: cw,
                                    cell_height_px: ch,
                                });
                            }
                        }
                    }
                    ModalOrigin::RenameTab(tab) => {
                        if let Some(raw) = values.first() {
                            let trimmed = raw.trim().to_string();
                            if !trimmed.is_empty() {
                                let _ = self
                                    .client
                                    .send(&ClientMsg::RenameTab { tab, name: trimmed });
                            }
                        }
                    }
                    ModalOrigin::PopupCommand => {
                        if let Some(raw) = values.first() {
                            let argv = split_shell_words(raw);
                            if !argv.is_empty() {
                                let _ = self.client.send(&ClientMsg::OpenPopup {
                                    session: None,
                                    width_pct: 85,
                                    height_pct: 80,
                                    cwd: None,
                                    command: Some(argv),
                                });
                            }
                        }
                    }
                }
                self.request_redraw();
            }
        }
    }

    fn handle_modal_key(&mut self, event: &KeyInput, action: WireKeyAction) {
        if action == WireKeyAction::Release {
            self.keys.clear_swallowed_release(event.key);
            return;
        }
        let key = event.key;
        if is_modifier_key(key) {
            return;
        }
        let Some(outcome) = self
            .modal
            .as_mut()
            .map(|m| m.handle_key(key, event.utf8.as_deref(), &self.modifiers))
        else {
            return;
        };
        if matches!(
            outcome,
            ModalOutcome::Submitted { .. } | ModalOutcome::Cancelled { .. }
        ) {
            self.keys.swallow_release(event.key);
        }
        self.complete_modal_outcome(outcome);
    }

    fn handle_overlay_key(&mut self, event: &KeyInput, action: WireKeyAction) {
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

    /// Open the "swap with…" picker for the focused pane; with exactly one other pane in the
    /// tab, swap right away.
    fn start_pane_pick(&mut self) {
        let (Some(layout), Some(source)) = (self.layout.as_ref(), self.focused_pane) else {
            return;
        };
        if self.has_floating_popup() {
            self.show_toast("Swap pane", "Close the popup first", Duration::from_secs(2));
            return;
        }
        match PanePick::new(layout, source) {
            Ok(pick) if pick.targets.len() == 1 => {
                let target = pick.targets[0].0;
                self.swap_panes(source, target);
            }
            Ok(pick) => {
                self.copy_mode = None;
                self.mouse_drag = None;
                self.pane_pick = Some(pick);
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

    fn swap_panes(&mut self, a: PaneId, b: PaneId) {
        let _ = self.client.send(&ClientMsg::SwapPanes { a, b });
    }

    /// Finish the picker on `target` (or cancel with `None`).
    fn finish_pane_pick(&mut self, target: Option<PaneId>) {
        if let Some(pick) = self.pane_pick.take()
            && let Some(target) = target
        {
            self.swap_panes(pick.source, target);
        }
        self.request_redraw();
    }

    fn handle_pane_pick_key(&mut self, event: &KeyInput, action: WireKeyAction) {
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

    fn handle_key_tagged(&mut self, event: KeyInput, action: WireKeyAction, tag: &str) {
        if self.show_overlay {
            self.handle_overlay_key(&event, action);
            return;
        }
        if self.modal.is_some() {
            self.handle_modal_key(&event, action);
            return;
        }
        if self.rename_tab.is_some() {
            self.handle_rename_key(&event, action);
            return;
        }
        if self.pane_pick.is_some() {
            self.handle_pane_pick_key(&event, action);
            return;
        }
        if self.sidebar.switcher_open {
            self.handle_sidebar_key(&event, action);
            return;
        }
        if self.copy_mode.is_some() {
            self.handle_copy_mode_key(&event, action);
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
                self.dispatch_local_action(local, action);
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
            }
        }

        let Some(pane) = self.focused_pane else {
            return;
        };
        // Skip forwarding key-release IPC when Kitty `REPORT_EVENTS` (bit 1) is off:
        // legacy VT protocols never encode key releases, avoiding unnecessary server wakeups.
        if action == WireKeyAction::Release && (self.kitty_flags & 0b00010) == 0 {
            return;
        }
        let wire_event = to_wire_key_event(&event, &self.modifiers, action);
        let _ = self.client.send(&ClientMsg::KeyInput {
            pane,
            event: wire_event,
        });
    }

    fn dispatch_local_action(&mut self, local: LocalAction, action: WireKeyAction) {
        let sidebar_focused = self.sidebar.open && self.sidebar.focused;
        match local {
            LocalAction::ToggleOverlay if action == WireKeyAction::Press => {
                self.show_overlay = !self.show_overlay;
                if self.show_overlay {
                    self.mouse_drag = None;
                }
                self.request_redraw();
            }
            LocalAction::CopySelection if action == WireKeyAction::Press => {
                if !sidebar_focused {
                    self.copy_selection_to_clipboard();
                }
            }
            LocalAction::PasteClipboard if action == WireKeyAction::Press => {
                if !sidebar_focused {
                    self.paste_from_clipboard();
                }
            }
            LocalAction::Detach if action == WireKeyAction::Press => {
                self.detach_requested = true;
                let _ = self.client.send(&ClientMsg::Detach);
                self.exit = true;
            }
            LocalAction::ScrollUp(d) | LocalAction::ScrollDown(d) => {
                if !sidebar_focused && let Some(pane) = self.focused_pane {
                    let _ = self.client.send(&ClientMsg::Scroll { pane, delta: d });
                }
            }
            LocalAction::JumpPrompt(delta) => {
                if !sidebar_focused && let Some(pane) = self.focused_pane {
                    let _ = self.client.send(&ClientMsg::JumpPrompt { pane, delta });
                }
            }
            LocalAction::AgentCli(kind) if action == WireKeyAction::Press => {
                if let Some(pane) = self.focused_pane {
                    self.effects
                        .push(PlatformEffect::RunAgentCli { kind, pane });
                }
            }
            LocalAction::SendLastOutputToAgent if action == WireKeyAction::Press => {
                if let Some(pane) = self.focused_pane {
                    self.start_agent_send(pane, None, None);
                }
            }
            LocalAction::YankLastOutput if action == WireKeyAction::Press => {
                if !sidebar_focused && let Some(pane) = self.focused_pane {
                    let _ = self.client.send(&ClientMsg::QueryCommandOutput {
                        pane,
                        at_row: None,
                        yank: true,
                        source: WireBlockSource::Any,
                    });
                }
            }
            LocalAction::SelectLastOutput if action == WireKeyAction::Press => {
                if !sidebar_focused && let Some(pane) = self.focused_pane {
                    let _ = self.client.send(&ClientMsg::QueryCommandOutput {
                        pane,
                        at_row: None,
                        yank: false,
                        source: WireBlockSource::Any,
                    });
                }
            }
            LocalAction::NewTab if action == WireKeyAction::Press => {
                if sidebar_focused {
                    self.sidebar.focused = false;
                    self.request_redraw();
                }
                let _ = self.client.send(&ClientMsg::NewTab {
                    session: None,
                    name: None,
                    cwd: None,
                    command: None,
                    focus: true,
                });
            }
            LocalAction::NextTab if action == WireKeyAction::Press => {
                if sidebar_focused {
                    self.sidebar.focused = false;
                    self.request_redraw();
                }
                self.select_relative_tab(1);
            }
            LocalAction::PrevTab if action == WireKeyAction::Press => {
                if sidebar_focused {
                    self.sidebar.focused = false;
                    self.request_redraw();
                }
                self.select_relative_tab(-1);
            }
            LocalAction::SelectTab {
                index,
                create_if_missing,
            } if action == WireKeyAction::Press => {
                if sidebar_focused {
                    self.sidebar.focused = false;
                    self.request_redraw();
                }
                let _ = self.client.send(&ClientMsg::SelectTab {
                    session: None,
                    index,
                    create_if_missing,
                });
            }
            LocalAction::Split(axis) if action == WireKeyAction::Press => {
                if sidebar_focused {
                    self.sidebar.focused = false;
                    self.request_redraw();
                }
                let _ = self.client.send(&ClientMsg::SplitPane {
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
                if sidebar_focused {
                    self.toggle_sidebar();
                } else {
                    let _ = self.client.send(&ClientMsg::ClosePane {
                        session: None,
                        pane: self.focused_pane,
                    });
                }
            }
            LocalAction::ToggleZoom if action == WireKeyAction::Press => {
                if sidebar_focused {
                    self.sidebar.focused = false;
                    self.request_redraw();
                }
                let _ = self.client.send(&ClientMsg::ToggleZoom { session: None });
            }
            LocalAction::StartRenameTab if action == WireKeyAction::Press => {
                if sidebar_focused {
                    self.sidebar.focused = false;
                }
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
            LocalAction::FocusDir(dir) if action == WireKeyAction::Press => {
                if sidebar_focused {
                    if dir == Direction::Right {
                        self.sidebar.focused = false;
                        self.request_redraw();
                    }
                } else {
                    let try_sidebar =
                        dir == Direction::Left && self.sidebar.open && !self.has_floating_popup();
                    self.pending_focus_moves.push_back(try_sidebar);
                    let _ = self
                        .client
                        .send(&ClientMsg::FocusDirection { session: None, dir });
                }
            }
            LocalAction::ResizeDir(dir) => {
                if !sidebar_focused {
                    let _ = self.client.send(&ClientMsg::ResizePane {
                        session: None,
                        pane: self.focused_pane,
                        dir,
                        delta: 0.05,
                    });
                }
            }
            LocalAction::TogglePopup if action == WireKeyAction::Press => {
                if sidebar_focused {
                    self.sidebar.focused = false;
                    self.request_redraw();
                }
                if self.has_floating_popup() {
                    let _ = self.client.send(&ClientMsg::ClosePopup { session: None });
                } else {
                    let _ = self.client.send(&ClientMsg::OpenPopup {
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
                self.reload_config(true);
            }
            LocalAction::EnterCopyMode if action == WireKeyAction::Press => {
                if sidebar_focused {
                    self.sidebar.focused = false;
                }
                if let Some(pane) = self.focused_pane
                    && let Some(frame) = self.frames.get(&pane)
                {
                    let sb = self.pane_scrollbar(pane, frame);
                    self.mouse_drag = None;
                    self.copy_mode = Some(CopyMode::enter(pane, frame, sb));
                    self.request_redraw();
                }
            }
            LocalAction::StartFlash if action == WireKeyAction::Press => {
                if sidebar_focused {
                    self.sidebar.focused = false;
                }
                if let Some(pane) = self.focused_pane
                    && let Some(frame) = self.frames.get(&pane)
                {
                    let sb = self.pane_scrollbar(pane, frame);
                    self.mouse_drag = None;
                    self.copy_mode = Some(CopyMode::enter_with_flash(pane, frame, sb));
                    self.request_redraw();
                }
            }
            LocalAction::StartSearch if action == WireKeyAction::Press => {
                if sidebar_focused {
                    self.sidebar.focused = false;
                }
                if let Some(pane) = self.focused_pane
                    && let Some(frame) = self.frames.get(&pane)
                {
                    let sb = self.pane_scrollbar(pane, frame);
                    self.mouse_drag = None;
                    self.copy_mode = Some(CopyMode::enter_with_search(pane, frame, sb, true));
                    self.request_redraw();
                }
            }
            LocalAction::StartHints if action == WireKeyAction::Press => {
                if sidebar_focused {
                    self.sidebar.focused = false;
                }
                if let Some(pane) = self.focused_pane
                    && let Some(frame) = self.frames.get(&pane)
                {
                    let sb = self.pane_scrollbar(pane, frame);
                    let cm = CopyMode::enter_with_hints(pane, frame, sb, HintAction::Yank);
                    if cm.flash.as_ref().is_some_and(|fl| fl.targets.is_empty()) {
                        self.show_toast(
                            "Hints",
                            "No targets in focused pane",
                            Duration::from_millis(1200),
                        );
                    } else {
                        self.mouse_drag = None;
                        self.copy_mode = Some(cm);
                        self.request_redraw();
                    }
                }
            }
            LocalAction::ToggleSidebar if action == WireKeyAction::Press => {
                self.toggle_sidebar();
            }
            LocalAction::NextAttention if action == WireKeyAction::Press => {
                if sidebar_focused {
                    self.sidebar.focused = false;
                    self.sidebar.sync_reply_target(&self.session_name);
                    self.request_redraw();
                }
                self.attention_jump_pending = true;
                let _ = self.client.send(&ClientMsg::QueryAttention);
            }
            LocalAction::FocusSidebar if action == WireKeyAction::Press => {
                let was_open = self.sidebar.open;
                self.sidebar.focus_dock(&self.session_name);
                self.sync_overview_subscription();
                if !was_open {
                    self.send_resize();
                }
                self.request_redraw();
            }
            LocalAction::SessionSwitcher if action == WireKeyAction::Press => {
                self.sidebar.open_switcher(&self.session_name);
                self.sync_overview_subscription();
                let _ = self.client.send(&ClientMsg::GetOverview);
                self.request_redraw();
            }
            LocalAction::CommandPalette if action == WireKeyAction::Press => {
                if sidebar_focused {
                    self.sidebar.focused = false;
                }
                self.mouse_drag = None;
                let leader = self.keys.leader_label();
                self.modal = Some(UiModal::command_palette(&leader, &self.config.layouts));
                self.request_redraw();
            }
            LocalAction::CloseTab if action == WireKeyAction::Press => {
                if sidebar_focused {
                    self.sidebar.focused = false;
                    self.request_redraw();
                }
                let _ = self.client.send(&ClientMsg::CloseTab {
                    session: None,
                    tab: None,
                });
            }
            LocalAction::SwapPick if action == WireKeyAction::Press && !sidebar_focused => {
                self.start_pane_pick();
            }
            LocalAction::Equalize if action == WireKeyAction::Press => {
                let _ = self.client.send(&ClientMsg::EqualizePanes {
                    session: None,
                    tab: None,
                });
            }
            LocalAction::SwapPane(dir) if action == WireKeyAction::Press && !sidebar_focused => {
                let _ = self.client.send(&ClientMsg::SwapPane {
                    session: None,
                    pane: self.focused_pane,
                    dir,
                });
            }
            _ => {}
        }
    }

    fn paste_into_modal(&mut self) {
        self.effects
            .push(PlatformEffect::RequestPaste(PasteTarget::Modal));
    }

    fn paste_from_clipboard(&mut self) {
        if let Some(pane) = self.focused_pane {
            self.effects
                .push(PlatformEffect::RequestPaste(PasteTarget::Pane(pane)));
        }
    }

    /// Clipboard text asked for with `PlatformEffect::RequestPaste` has arrived.
    fn on_paste(&mut self, target: PasteTarget, text: String) {
        if text.is_empty() {
            return;
        }
        match target {
            PasteTarget::Pane(pane) => {
                let _ = self.client.send(&ClientMsg::Paste { pane, text });
                let _ = self.client.flush();
            }
            PasteTarget::Modal => {
                if self.modal.as_mut().is_some_and(|m| m.paste_text(&text)) {
                    self.request_redraw();
                }
            }
        }
    }

    /// One pointer event. Positions arrive in logical surface coordinates.
    fn on_pointer(&mut self, ev: &PointerInput) {
        let scale = self.scale_factor.max(1) as f32;
        let mods_bits = translate_mods(&self.modifiers).0;
        let px = ev.x as f32 * scale;
        let surface_y = ev.y as f32 * scale;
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
                if let Some(pick) = self.pane_pick.as_ref() {
                    // Left click on a labelled pane picks it; any other click cancels.
                    let target = (button == PointerButton::Left)
                        .then(|| self.pane_at_physical(px, py))
                        .flatten()
                        .filter(|p| pick.is_target(*p));
                    self.finish_pane_pick(target);
                    return;
                }
                // Check bottom tab pills first on left click.
                if button == PointerButton::Left
                    && let Some(hit) = self
                        .tab_hitboxes
                        .iter()
                        .find(|h| px >= h.x0 && px <= h.x1 && py >= h.y0 && py <= h.y1)
                {
                    self.mouse_drag = None;
                    self.copy_mode = None;
                    self.sidebar.focused = false;
                    let _ = self.client.send(&ClientMsg::SelectTab {
                        session: None,
                        index: hit.index,
                        create_if_missing: false,
                    });
                    return;
                }

                // Check collapsible Agent Sidebar rows on left click.
                if button == PointerButton::Left
                    && let Some(target) = self
                        .sidebar_hitboxes
                        .iter()
                        .find(|h| px >= h.x0 && px <= h.x1 && py >= h.y0 && py <= h.y1)
                        .map(|h| h.target.clone())
                {
                    self.sidebar.focused = false;
                    self.execute_sidebar_target(target);
                    return;
                }
                if self.sidebar.focused {
                    self.sidebar.focused = false;
                    self.request_redraw();
                }

                let Some((pane, lx, ly, row, col)) = self.pane_hit_at_physical(px, py) else {
                    return;
                };
                if self.focused_pane != Some(pane) {
                    // Switching focus to another pane exits Copy Mode / Flash / Search on the
                    // previous pane so jumping and selection never span across split panes.
                    self.mouse_drag = None;
                    if self.copy_mode.take().is_some() {
                        self.request_redraw();
                    }
                    self.pending_focus_moves.push_back(false);
                    let _ = self.client.send(&ClientMsg::FocusPane { pane });
                }

                // Ctrl+Left-Click opens an OSC 8 hyperlink or plain-text URL directly.
                if button == PointerButton::Left && self.modifiers.ctrl {
                    if let Some((query_col, _, _)) = self
                        .frames
                        .get(&pane)
                        .and_then(|f| flash::osc8_span_at(f, row, col))
                    {
                        let _ = self.client.send(&ClientMsg::QueryHyperlink {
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
                        .and_then(|f| flash::plain_url_at(f, row, col))
                    {
                        self.effects.push(PlatformEffect::OpenUrl(url.clone()));
                        let preview: String = url.chars().take(48).collect();
                        self.show_toast("Opened URL", preview, Duration::from_millis(1600));
                        return;
                    }
                }

                let in_copy_mode = self.copy_mode.as_ref().is_some_and(|cm| cm.pane == pane);
                let app_wants_mouse = !in_copy_mode
                    && self
                        .pane_mouse_tracking
                        .get(&pane)
                        .copied()
                        .unwrap_or(false)
                    && !self.modifiers.shift;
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
                        let _ = self.client.send(&ClientMsg::MouseInput {
                            pane,
                            event: WireMouseEvent {
                                action: WireMouseAction::Press,
                                button: Some(wbtn),
                                mods: mods_bits,
                                x_px: lx,
                                y_px: ly,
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
                if self.show_overlay || self.modal.is_some() {
                    return;
                }
                self.refresh_hovered_link();
                if let Some(pane) = self.mouse_captured_pane {
                    if let Some((lx, ly, _, _)) = self.cell_in_pane_clamped(pane, px, py) {
                        let _ = self.client.send(&ClientMsg::MouseInput {
                            pane,
                            event: WireMouseEvent {
                                action: WireMouseAction::Motion,
                                button: active_button_from_mask(self.pointer_buttons_down),
                                mods: mods_bits,
                                x_px: lx,
                                y_px: ly,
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
                    && self
                        .pane_mouse_tracking
                        .get(&pane)
                        .copied()
                        .unwrap_or(false)
                    && !self.modifiers.shift
                {
                    // Forward hover motion when app requested any-event tracking (mode 1003).
                    let _ = self.client.send(&ClientMsg::MouseInput {
                        pane,
                        event: WireMouseEvent {
                            action: WireMouseAction::Motion,
                            button: None,
                            mods: mods_bits,
                            x_px: lx,
                            y_px: ly,
                            any_button_pressed: false,
                        },
                    });
                }
            }
            PointerKind::Release(button) => {
                if let Some((wbtn, bit)) = button_to_wire(button)
                    && (self.pointer_buttons_down & bit) != 0
                {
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
                        let _ = self.client.send(&ClientMsg::MouseInput {
                            pane,
                            event: WireMouseEvent {
                                action: WireMouseAction::Release,
                                button: Some(wbtn),
                                mods: mods_bits,
                                x_px: lx,
                                y_px: ly,
                                any_button_pressed: self.pointer_buttons_down != 0,
                            },
                        });
                    }
                } else if button == PointerButton::Left
                    && let Some(drag) = self.mouse_drag.take()
                    && drag.active
                {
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
                if self.show_overlay {
                    return;
                }
                let v_steps = if vertical.discrete != 0 {
                    vertical.discrete
                } else if vertical.absolute.abs() > 0.5 {
                    (vertical.absolute / 15.0).round() as i32
                } else {
                    0
                };
                if let Some(ref mut modal) = self.modal {
                    if modal.handle_scroll(v_steps) {
                        self.request_redraw();
                    }
                    return;
                }
                let h_steps = if horizontal.discrete != 0 {
                    horizontal.discrete
                } else if horizontal.absolute.abs() > 0.5 {
                    (horizontal.absolute / 15.0).round() as i32
                } else {
                    0
                };
                if let Some((pane, lx, ly, _, _)) = self.pane_hit_at_physical(px, py) {
                    let in_copy_mode = self.copy_mode.as_ref().is_some_and(|cm| cm.pane == pane);
                    let app_wants_mouse = !in_copy_mode
                        && self
                            .pane_mouse_tracking
                            .get(&pane)
                            .copied()
                            .unwrap_or(false)
                        && !self.modifiers.shift;
                    if app_wants_mouse {
                        if v_steps != 0 {
                            let wbtn = if v_steps < 0 {
                                WireMouseButton::WheelUp
                            } else {
                                WireMouseButton::WheelDown
                            };
                            for _ in 0..v_steps.unsigned_abs().min(5) {
                                let _ = self.client.send(&ClientMsg::MouseInput {
                                    pane,
                                    event: WireMouseEvent {
                                        action: WireMouseAction::Press,
                                        button: Some(wbtn),
                                        mods: mods_bits,
                                        x_px: lx,
                                        y_px: ly,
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
                                let _ = self.client.send(&ClientMsg::MouseInput {
                                    pane,
                                    event: WireMouseEvent {
                                        action: WireMouseAction::Press,
                                        button: Some(wbtn),
                                        mods: mods_bits,
                                        x_px: lx,
                                        y_px: ly,
                                        any_button_pressed: self.pointer_buttons_down != 0,
                                    },
                                });
                            }
                        }
                    } else if v_steps != 0 {
                        let delta = v_steps as isize * 3;
                        let _ = self.client.send(&ClientMsg::Scroll { pane, delta });
                    }
                }
            }
            _ => {}
        }
    }
}

/// The Wayland side of `App`: carries out what the GUI logic queued in `effects`.
impl App {
    /// Entry point for Wayland key events: log the raw event, then hand it on platform-neutral.
    fn handle_wl_key(&mut self, event: KeyEvent, action: WireKeyAction, tag: &str) {
        if self.core.debug_keys {
            eprintln!(
                "[iskra:keys] +{}ms {action:?}{tag} raw={} key={:?} keysym={:#x}",
                self.core.start_time.elapsed().as_millis(),
                event.raw_code,
                evdev_to_ghostty_key(event.raw_code),
                event.keysym.raw(),
            );
        }
        self.core.handle_key_tagged(key_input(event), action, tag);
    }

    /// Carry out queued effects, including any that doing so queues in turn.
    fn run_effects(&mut self) {
        while !self.core.effects.is_empty() {
            let mut batch = std::mem::take(&mut self.core.effects);
            for effect in batch.drain(..) {
                self.run_effect(effect);
            }
            if self.core.effects.is_empty() {
                // Keep the allocation for the next round.
                self.core.effects = batch;
            }
        }
    }

    fn run_effect(&mut self, effect: PlatformEffect) {
        match effect {
            PlatformEffect::SetTitle(title) => self.window.set_title(title),
            PlatformEffect::SetCursor(icon) => self.apply_cursor(icon),
            PlatformEffect::SetClipboard(text) => self.set_selection(text),
            PlatformEffect::RequestPaste(target) => self.start_paste(target),
            PlatformEffect::OpenUrl(uri) => spawn_open_url(&uri),
            PlatformEffect::Notify(notification) => {
                let tag = notification.tag;
                if !self.notifier.show(notification)
                    && let Some(tag) = tag
                {
                    self.core
                        .handle_notifier_event(NotifierEvent::Failed { tag });
                }
            }
            PlatformEffect::CloseNotification(id) => self.notifier.close(id),
            PlatformEffect::Window(op) => self.run_window_op(op),
            PlatformEffect::RunAgentCli { kind, pane } => {
                let tx = self.agent_cli_tx.clone();
                agent_cli::spawn(
                    find_sibling_binary("iskra"),
                    self.socket_path.clone(),
                    kind,
                    pane,
                    move |done| {
                        let _ = tx.send(done);
                    },
                );
            }
            PlatformEffect::ApplyLayout {
                layout,
                session,
                cwd,
            } => {
                let mut cmd = std::process::Command::new(find_sibling_binary("iskra"));
                cmd.arg("layout-apply")
                    .arg(layout)
                    .arg("--session")
                    .arg(session);
                if let Some(cwd) = cwd {
                    cmd.arg("--cwd").arg(cwd);
                }
                let _ = cmd
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn();
            }
        }
    }

    fn run_window_op(&mut self, op: WindowOp) {
        match op {
            WindowOp::RequestDecorations { server } => {
                self.window.request_decoration_mode(Some(if server {
                    DecorationMode::Server
                } else {
                    DecorationMode::Client
                }));
            }
            WindowOp::SetMaximized(true) => self.window.set_maximized(),
            WindowOp::SetMaximized(false) => self.window.unset_maximized(),
            WindowOp::Minimize => self.window.set_minimized(),
            WindowOp::Raise { token } => self.activate_window(token),
            // The rest act on the pointer press being handled.
            WindowOp::Move | WindowOp::Resize(_) | WindowOp::ShowMenu { .. } => {
                let Some(seat) = self.pointer_seat.as_ref() else {
                    return;
                };
                let serial = self.last_serial;
                match op {
                    WindowOp::Move => self.window.move_(seat, serial),
                    WindowOp::Resize(edge) => {
                        self.window.resize(seat, serial, xdg_resize_edge(edge));
                    }
                    WindowOp::ShowMenu { x, y } => {
                        self.window.show_window_menu(seat, serial, (x, y));
                    }
                    _ => {}
                }
            }
        }
    }

    /// Set the pointer's cursor unless it already shows `icon` (`cursor_icon` is cleared
    /// whenever the compositor forgets it).
    fn apply_cursor(&mut self, icon: CursorIcon) {
        if self.cursor_icon == Some(icon) {
            return;
        }
        if let Some(ptr) = self.pointer.as_ref()
            && ptr.set_cursor(&self.conn, icon).is_ok()
        {
            self.cursor_icon = Some(icon);
        }
    }

    /// Ask the compositor to focus our window: with the notification daemon's token when it
    /// sent one (GNOME, KDE), otherwise with a token we request ourselves, which compositors
    /// treat as "focus" or "demands attention" depending on policy.
    fn activate_window(&mut self, token: Option<String>) {
        let Some(activation) = self.activation.as_ref() else {
            return;
        };
        match token {
            Some(token) => activation.activate::<App>(self.window.wl_surface(), token),
            None => activation.request_token(
                &self.qh,
                RequestData {
                    app_id: Some("iskra".to_string()),
                    seat_and_serial: None,
                    surface: Some(self.window.wl_surface().clone()),
                },
            ),
        }
    }

    /// Scan the outputs the window is on and report the fastest refresh rate.
    fn report_display_refresh(&mut self) {
        let millihertz = self
            .surface_outputs
            .iter()
            .filter_map(|o| self.output_state.info(o))
            .filter_map(|info| {
                info.modes
                    .iter()
                    .find(|m| m.current)
                    .map(|m| m.refresh_rate)
            })
            .max()
            .map_or(0, |r| u32::try_from(r).unwrap_or(0));
        self.core.set_display_refresh(millihertz);
    }

    /// Take the Wayland selection with `text`.
    fn set_selection(&mut self, text: String) {
        self.clipboard_text = text;
        if let Some(dd) = &self.data_device {
            let source = self.data_device_manager.create_copy_paste_source(
                &self.qh,
                ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"],
            );
            source.set_selection(dd, self.last_serial);
            self.copy_source = Some(source);
            let _ = self.conn.flush();
        }
    }

    /// Read the selection for `target`. The Wayland request is flushed at once and the pipe is
    /// read asynchronously on the event loop, so pasting (from other apps or from our own
    /// selection) can never deadlock.
    fn start_paste(&mut self, target: PasteTarget) {
        if let Some(dd) = &self.data_device
            && let Some(offer) = dd.data().selection_offer()
            && let Some(mime) = offer.with_mime_types(choose_text_mime)
            && let Ok(pipe) = offer.receive(mime)
        {
            let _ = self.conn.flush();
            set_fd_nonblocking(pipe.as_raw_fd());
            let max_bytes = target.max_bytes();
            let mut buf: Vec<u8> = Vec::new();
            let _ = self
                .loop_handle
                .insert_source(pipe, move |(), file, app: &mut App| {
                    let mut chunk = [0u8; 16 * 1024];
                    loop {
                        match (&**file).read(&mut chunk) {
                            Ok(0) => {
                                app.finish_paste(target, &buf);
                                return PostAction::Remove;
                            }
                            Ok(n) => {
                                let take = n.min(max_bytes.saturating_sub(buf.len()));
                                buf.extend_from_slice(&chunk[..take]);
                                if buf.len() >= max_bytes {
                                    app.finish_paste(target, &buf);
                                    return PostAction::Remove;
                                }
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                return PostAction::Continue;
                            }
                            Err(_) => return PostAction::Remove,
                        }
                    }
                });
            return;
        }
        // No offer to read: fall back to the text we put on the clipboard ourselves.
        if self.copy_source.is_some() && !self.clipboard_text.is_empty() {
            let text = self.clipboard_text.clone();
            self.core.on_paste(target, text);
        }
    }

    fn finish_paste(&mut self, target: PasteTarget, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.core
                .on_paste(target, String::from_utf8_lossy(bytes).into_owned());
        }
    }
}

impl CompositorHandler for App {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        new_factor: i32,
    ) {
        if surface != self.window.wl_surface() {
            // Cursor surface scale changed; drop cached icon so SHM fallback re-renders at new DPI.
            self.cursor_icon = None;
            return;
        }
        let new_factor = new_factor.max(1);
        if self.core.scale_factor != new_factor {
            self.core.scale_factor = new_factor;
            self.window.wl_surface().set_buffer_scale(new_factor);
            let eff_pt = self.core.effective_font_size_pt();
            self.core.text.reconfigure(
                self.core.config.font.family.as_deref(),
                eff_pt,
                self.core.config.font.line_height,
                new_factor as f32,
            );
            let (pw, ph) = self.core.physical_size();
            if let Some(renderer) = self.core.renderer.as_mut() {
                renderer.resize(pw, ph);
            }
            self.core.send_resize();
            self.core.request_redraw();
        }
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        output: &wl_output::WlOutput,
    ) {
        if surface == self.window.wl_surface() && !self.surface_outputs.contains(output) {
            self.surface_outputs.push(output.clone());
            self.report_display_refresh();
        }
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        output: &wl_output::WlOutput,
    ) {
        if surface == self.window.wl_surface() {
            self.surface_outputs.retain(|o| o != output);
            self.report_display_refresh();
        }
    }
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        if self.surface_outputs.contains(&output) {
            self.report_display_refresh();
        }
    }
    fn output_destroyed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        self.surface_outputs.retain(|o| o != &output);
        self.report_display_refresh();
    }
}

impl WindowHandler for App {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window) {
        self.core.close_window();
    }

    fn configure(
        &mut self,
        conn: &Connection,
        _qh: &QueueHandle<Self>,
        _window: &Window,
        configure: WindowConfigure,
        _serial: u32,
    ) {
        let new_w = configure
            .new_size
            .0
            .map(|w| w.get())
            .unwrap_or(self.core.logical_width);
        let new_h = configure
            .new_size
            .1
            .map(|h| h.get())
            .unwrap_or(self.core.logical_height);
        self.core.logical_width = new_w.max(64);
        self.core.logical_height = new_h.max(64);
        self.core.configured = true;
        self.core.window_info = window_info(&configure);

        let (pw, ph) = self.core.physical_size();
        if self.core.renderer.is_none() {
            let display_ptr = conn.backend().display_ptr().cast();
            let surface_ptr = self.window.wl_surface().id().as_ptr().cast();
            let gpu = unsafe { GpuRenderer::new(display_ptr, surface_ptr, pw, ph) };
            if self.core.debug_render {
                eprintln!("[iskra:render] gpu {}", gpu.backend_summary());
            }
            self.core.renderer = Some(gpu);
        } else if let Some(renderer) = self.core.renderer.as_mut() {
            renderer.resize(pw, ph);
        }

        self.core.send_resize();
        self.core.request_redraw();
        self.core.draw_if_needed();
    }
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _conn: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        if self.data_device.is_none() {
            self.data_device = Some(self.data_device_manager.get_data_device(qh, &seat));
        }
    }

    fn new_capability(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if self.data_device.is_none() {
            self.data_device = Some(self.data_device_manager.get_data_device(qh, &seat));
        }
        if capability == Capability::Keyboard
            && self.keyboard.is_none()
            && let Ok(kbd) = self.seat_state.get_keyboard_with_repeat(
                qh,
                &seat,
                None,
                self.loop_handle.clone(),
                Box::new(move |state, _wl_kbd, event| {
                    state.handle_wl_key(event, WireKeyAction::Repeat, "(timer)");
                }),
            )
        {
            if self.core.debug_keys {
                eprintln!(
                    "[iskra:keys] +{}ms wl_keyboard bound version={}",
                    self.core.start_time.elapsed().as_millis(),
                    kbd.version()
                );
            }
            self.keyboard = Some(kbd);
        }
        if capability == Capability::Pointer
            && self.pointer.is_none()
            && let Ok(ptr) = self.seat_state.get_pointer_with_theme(
                qh,
                &seat,
                self.shm.wl_shm(),
                self.compositor.create_surface(qh),
                ThemeSpec::System,
            )
        {
            self.pointer = Some(ptr);
            self.pointer_seat = Some(seat);
            self.cursor_icon = None;
        }
    }

    fn remove_capability(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard
            && let Some(kbd) = self.keyboard.take()
        {
            kbd.release();
        }
        if capability == Capability::Pointer
            && let Some(ptr) = self.pointer.take()
        {
            ptr.pointer().release();
            self.pointer_seat = None;
            self.cursor_icon = None;
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl KeyboardHandler for App {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        serial: u32,
        _: &[u32],
        _: &[Keysym],
    ) {
        self.last_serial = serial;
        self.core.focused = true;
        let _ = self
            .core
            .client
            .send(&ClientMsg::WindowFocus { focused: true });
        self.core.request_redraw();
    }

    fn leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: &wl_surface::WlSurface,
        _: u32,
    ) {
        self.core.focused = false;
        self.core.keys.cancel_leader();
        let _ = self
            .core
            .client
            .send(&ClientMsg::WindowFocus { focused: false });
        self.core.request_redraw();
    }

    fn press_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        serial: u32,
        event: KeyEvent,
    ) {
        self.last_serial = serial;
        self.handle_wl_key(event, WireKeyAction::Press, "");
    }

    fn release_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        self.handle_wl_key(event, WireKeyAction::Release, "");
    }

    fn update_modifiers(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        modifiers: Modifiers,
        raw_modifiers: smithay_client_toolkit::seat::keyboard::RawModifiers,
        layout: u32,
    ) {
        if self.core.debug_keys {
            eprintln!(
                "[iskra:keys] modifiers=(c:{} a:{} s:{} l:{} caps:{} num:{}) raw=(dep:{:#x} lat:{:#x} lck:{:#x}) layout={layout}",
                u8::from(modifiers.ctrl),
                u8::from(modifiers.alt),
                u8::from(modifiers.shift),
                u8::from(modifiers.logo),
                u8::from(modifiers.caps_lock),
                u8::from(modifiers.num_lock),
                raw_modifiers.depressed,
                raw_modifiers.latched,
                raw_modifiers.locked,
            );
        }
        let ctrl_changed = modifiers.ctrl != self.core.modifiers.ctrl;
        self.core.modifiers = input_mods(modifiers);
        if ctrl_changed {
            self.core.refresh_hovered_link();
        }
    }

    fn repeat_key(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        _: u32,
        event: KeyEvent,
    ) {
        self.handle_wl_key(event, WireKeyAction::Repeat, "(wl)");
    }

    fn update_repeat_info(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_keyboard::WlKeyboard,
        info: RepeatInfo,
    ) {
        if self.core.debug_keys {
            eprintln!(
                "[iskra:keys] +{}ms repeat_info={info:?}",
                self.core.start_time.elapsed().as_millis()
            );
        }
    }
}

fn button_to_wire(button: PointerButton) -> Option<(WireMouseButton, u8)> {
    match button {
        PointerButton::Left => Some((WireMouseButton::Left, 1 << 0)),
        PointerButton::Middle => Some((WireMouseButton::Middle, 1 << 1)),
        PointerButton::Right => Some((WireMouseButton::Right, 1 << 2)),
        PointerButton::Other => None,
    }
}

fn active_button_from_mask(mask: u8) -> Option<WireMouseButton> {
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

impl PointerHandler for App {
    fn pointer_frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for ev in events {
            match ev.kind {
                // The compositor forgets our cursor whenever the pointer crosses the surface edge.
                PointerEventKind::Enter { .. } | PointerEventKind::Leave { .. } => {
                    self.cursor_icon = None;
                }
                PointerEventKind::Press { serial, .. }
                | PointerEventKind::Release { serial, .. } => self.last_serial = serial,
                _ => {}
            }
            self.core.on_pointer(&pointer_input(ev));
            // Before the next event, so a cursor request can't outlive a later leave.
            self.run_effects();
        }
    }
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl DataDeviceHandler for App {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_data_device::WlDataDevice,
        _: f64,
        _: f64,
        _: &wl_surface::WlSurface,
    ) {
    }
    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_data_device::WlDataDevice) {}
    fn motion(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_data_device::WlDataDevice,
        _: f64,
        _: f64,
    ) {
    }
    fn selection(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_data_device::WlDataDevice,
    ) {
    }
    fn drop_performed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_data_device::WlDataDevice,
    ) {
    }
}

impl DataOfferHandler for App {
    fn source_actions(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &mut smithay_client_toolkit::data_device_manager::data_offer::DragOffer,
        _: smithay_client_toolkit::reexports::client::protocol::wl_data_device_manager::DndAction,
    ) {
    }
    fn selected_action(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &mut smithay_client_toolkit::data_device_manager::data_offer::DragOffer,
        _: smithay_client_toolkit::reexports::client::protocol::wl_data_device_manager::DndAction,
    ) {
    }
}

impl DataSourceHandler for App {
    fn accept_mime(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &smithay_client_toolkit::reexports::client::protocol::wl_data_source::WlDataSource,
        _: Option<String>,
    ) {
    }
    fn send_request(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &smithay_client_toolkit::reexports::client::protocol::wl_data_source::WlDataSource,
        _: String,
        mut write_pipe: WritePipe,
    ) {
        let data = self.clipboard_text.as_bytes().to_vec();
        if data.is_empty() {
            return;
        }
        set_fd_nonblocking(write_pipe.as_raw_fd());
        let mut offset = 0usize;
        while offset < data.len() {
            match write_pipe.write(&data[offset..]) {
                Ok(0) => return,
                Ok(n) => offset += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    let _ = self.loop_handle.insert_source(
                        write_pipe,
                        move |(), file, _app: &mut App| {
                            while offset < data.len() {
                                match (&**file).write(&data[offset..]) {
                                    Ok(0) => return PostAction::Remove,
                                    Ok(n) => offset += n,
                                    Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {
                                        continue;
                                    }
                                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                                        return PostAction::Continue;
                                    }
                                    Err(_) => return PostAction::Remove,
                                }
                            }
                            PostAction::Remove
                        },
                    );
                    return;
                }
                Err(_) => return,
            }
        }
    }
    fn cancelled(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        source: &smithay_client_toolkit::reexports::client::protocol::wl_data_source::WlDataSource,
    ) {
        if self
            .copy_source
            .as_ref()
            .is_some_and(|cur| cur.inner() == source)
        {
            self.copy_source = None;
        }
    }
    fn dnd_dropped(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &smithay_client_toolkit::reexports::client::protocol::wl_data_source::WlDataSource,
    ) {
    }
    fn dnd_finished(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &smithay_client_toolkit::reexports::client::protocol::wl_data_source::WlDataSource,
    ) {
    }
    fn action(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &smithay_client_toolkit::reexports::client::protocol::wl_data_source::WlDataSource,
        _: smithay_client_toolkit::reexports::client::protocol::wl_data_device_manager::DndAction,
    ) {
    }
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

delegate_compositor!(App);
delegate_output!(App);
delegate_shm!(App);
delegate_seat!(App);
delegate_keyboard!(App);
delegate_pointer!(App);
delegate_data_device!(App);
delegate_xdg_shell!(App);
delegate_xdg_window!(App);
delegate_registry!(App);
delegate_activation!(App);

impl ActivationHandler for App {
    type RequestData = RequestData;

    fn new_token(&mut self, token: String, _data: &Self::RequestData) {
        if let Some(activation) = self.activation.as_ref() {
            activation.activate::<App>(self.window.wl_surface(), token);
        }
    }
}

fn set_fd_nonblocking(fd: std::os::fd::RawFd) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

fn choose_text_mime(mimes: &[String]) -> Option<String> {
    for wanted in ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"] {
        if let Some(m) = mimes.iter().find(|m| m.eq_ignore_ascii_case(wanted)) {
            return Some(m.clone());
        }
    }
    mimes
        .iter()
        .find(|m| m.to_ascii_lowercase().starts_with("text/plain"))
        .cloned()
}

fn split_shell_words(cmd: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = cmd.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '\\' if !in_single => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            c if c.is_whitespace() && !in_single && !in_double => {
                if !cur.is_empty() {
                    args.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        args.push(cur);
    }
    args
}

fn spawn_open_url(uri: &str) {
    if !flash::is_openable_url(uri) {
        return;
    }
    let _ = std::process::Command::new("xdg-open")
        .arg(uri)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
}

fn parse_args() -> (String, PathBuf, PathBuf, bool) {
    let mut args = std::env::args().skip(1);
    let mut session = "main".to_string();
    let mut socket: Option<PathBuf> = None;
    let mut config: Option<PathBuf> = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--session" | "-s" => {
                if let Some(s) = args.next() {
                    session = s;
                }
            }
            "--socket" => {
                socket = args.next().map(PathBuf::from);
            }
            "--config" => {
                config = args.next().map(PathBuf::from);
            }
            _ => {}
        }
    }
    let explicit_config = config.is_some();
    (
        session,
        socket.unwrap_or_else(default_socket_path),
        config.unwrap_or_else(default_config_path),
        explicit_config,
    )
}

fn main() -> std::process::ExitCode {
    let (session_name, socket_path, config_path, explicit_config) = parse_args();
    let (config, initial_toast) = match Config::load_from_path(&config_path) {
        Ok((cfg, warnings)) => {
            for w in &warnings {
                eprintln!("iskra-gui config warning ({}): {w}", config_path.display());
            }
            (cfg, None)
        }
        Err(err) => {
            eprintln!("iskra-gui config error ({}): {err}", config_path.display());
            (
                Config::default(),
                Some(Toast {
                    title: "Config error".to_string(),
                    body: err,
                    expires_at: Instant::now() + Duration::from_secs(5),
                }),
            )
        }
    };
    let chrome_colors = config.chrome_colors();

    let conn = Connection::connect_to_env().expect("connect to Wayland display");
    let (globals, event_queue) = registry_queue_init(&conn).expect("init Wayland registry");
    let qh = event_queue.handle();

    let mut event_loop: EventLoop<App> = EventLoop::try_new().expect("create calloop event loop");
    let loop_handle = event_loop.handle();

    let compositor = CompositorState::bind(&globals, &qh).expect("wl_compositor unavailable");
    let xdg_shell = XdgShell::bind(&globals, &qh).expect("xdg_wm_base unavailable");
    let shm = Shm::bind(&globals, &qh).expect("wl_shm unavailable");
    let data_device_manager =
        DataDeviceManagerState::bind(&globals, &qh).expect("wl_data_device_manager unavailable");

    let activation = ActivationState::bind(&globals, &qh).ok();
    let (notify_tx, notify_rx) = loop_channel::channel::<NotifierEvent>();
    let notifier = DesktopNotifier::spawn(notify_tx);
    let _ = loop_handle.insert_source(notify_rx, |event, _, app: &mut App| {
        if let loop_channel::Event::Msg(ev) = event {
            app.core.handle_notifier_event(ev);
        }
    });
    let (agent_cli_tx, agent_cli_rx) = loop_channel::channel::<AgentCliDone>();
    let _ = loop_handle.insert_source(agent_cli_rx, |event, _, app: &mut App| {
        if let loop_channel::Event::Msg(done) = event {
            app.core.handle_agent_cli_done(done);
        }
    });
    let (agent_send_tx, agent_send_rx) = loop_channel::channel::<AgentSendPrepared>();
    let _ = loop_handle.insert_source(agent_send_rx, |event, _, app: &mut App| {
        if let loop_channel::Event::Msg(done) = event {
            app.core.handle_agent_send_prepared(done);
        }
    });
    let (theme_events_tx, theme_events_rx) = loop_channel::channel::<ThemeWorkerEvent>();
    let _ = loop_handle.insert_source(theme_events_rx, |event, _, app: &mut App| {
        if let loop_channel::Event::Msg(ev) = event {
            app.core.handle_theme_worker_event(ev);
        }
    });

    let surface = compositor.create_surface(&qh);
    let decorations = if config.window.titlebar {
        WindowDecorations::RequestServer
    } else {
        WindowDecorations::RequestClient
    };
    let window = xdg_shell.create_window(surface, decorations, &qh);
    let window_title = format!("iskra [{session_name}]");
    window.set_title(window_title.clone());
    window.set_app_id("iskra");
    window.set_min_size(Some((240, 160)));
    window.commit();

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
    let init_pad = config.window.padding;
    let init_cols = ((init_w as f32 - init_pad * 2.0) / m.width)
        .floor()
        .max(1.0) as u16;
    // First guess assumes we draw the title bar; the first configure corrects it.
    let init_titlebar_h = if config.window.titlebar {
        Decorations::titlebar_height(1.0, m.height)
    } else {
        0.0
    };
    let init_rows = ((init_h as f32 - bar_h - init_titlebar_h - init_pad * 2.0) / m.height)
        .floor()
        .max(1.0) as u16;

    let mut client =
        ServerClient::connect_or_spawn(&socket_path).expect("connect to or spawn iskra-server");
    client
        .send(&ClientMsg::Hello {
            protocol_version: PROTOCOL_VERSION,
        })
        .expect("send Hello");
    client
        .send(&ClientMsg::Attach {
            session: Some(session_name.clone()),
            cols: init_cols,
            rows: init_rows,
            cell_width_px: m.width.round() as u32,
            cell_height_px: m.height.round() as u32,
        })
        .expect("send Attach");
    // Agent status changes across every session drive desktop notifications.
    let _ = client.send(&ClientMsg::SubscribeEvents {
        enabled: true,
        session: None,
        filters: vec!["status.changed".to_string(), "pane.exited".to_string()],
    });
    if explicit_config {
        let _ = client.send(&ClientMsg::SetTheme {
            theme: config.wire_theme(),
        });
    }

    let config_watcher = match ConfigWatcher::new(&config_path) {
        Ok(w) => w,
        Err(err) => {
            eprintln!(
                "iskra-gui: failed to watch {}: {err}",
                config_path.display()
            );
            None
        }
    };
    if let Some(ref watcher) = config_watcher {
        let watch_fd = watcher.as_raw_fd();
        let watch_source = Generic::new(
            unsafe { std::os::fd::BorrowedFd::borrow_raw(watch_fd) },
            Interest::READ,
            Mode::Level,
        );
        let _ = loop_handle.insert_source(watch_source, move |_, _, app: &mut App| {
            let changed = app
                .config_watcher
                .as_ref()
                .is_some_and(ConfigWatcher::drain_matches);
            if changed {
                app.core.reload_config(true);
            }
            Ok(PostAction::Continue)
        });
    }

    let server_raw_fd = client.as_fd().as_raw_fd();
    let server_source = Generic::new(
        unsafe { std::os::fd::BorrowedFd::borrow_raw(server_raw_fd) },
        Interest::READ,
        Mode::Level,
    );
    let socket_path_log = socket_path.clone();
    loop_handle
        .insert_source(server_source, move |_, _, app: &mut App| {
            let ipc_t0 = if app.core.debug_render {
                Some(Instant::now())
            } else {
                None
            };
            app.core.incoming.clear();
            match app.core.client.read_messages(&mut app.core.incoming) {
                Ok(eof) => {
                    let mut msgs = std::mem::take(&mut app.core.incoming);
                    let count = msgs.len();
                    for msg in msgs.drain(..) {
                        app.core.handle_server_msg(msg);
                    }
                    app.core.incoming = msgs;
                    if let Some(t0) = ipc_t0 {
                        app.core.last_ipc_ms += t0.elapsed().as_secs_f64() * 1000.0;
                        app.core.last_ipc_msgs += count;
                    }
                    if eof {
                        if !app.core.detach_requested && !app.core.exit {
                            eprintln!(
                                "iskra-gui: server at {} closed the connection unexpectedly",
                                socket_path_log.display()
                            );
                            app.core.exit_error = true;
                        }
                        app.core.exit = true;
                        return Ok(PostAction::Remove);
                    }
                }
                Err(err) => {
                    eprintln!(
                        "iskra-gui: IPC error on {}: {err} (protocol mismatch with running iskra-server?)",
                        socket_path_log.display()
                    );
                    app.core.exit_error = true;
                    app.core.exit = true;
                    return Ok(PostAction::Remove);
                }
            }
            Ok(PostAction::Continue)
        })
        .expect("register server socket source");

    WaylandSource::new(conn.clone(), event_queue)
        .insert(loop_handle.clone())
        .expect("register Wayland source");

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
    let sidebar = SidebarState::new(config.sidebar.enabled, config.sidebar.width_cols);
    let keys = KeyDispatcher::with_config(config.keys.clone());

    let debug_keys = std::env::var("ISKRA_DEBUG_KEYS")
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false);
    let debug_mouse = std::env::var("ISKRA_DEBUG_MOUSE")
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false);
    let debug_render = std::env::var("ISKRA_DEBUG_RENDER")
        .map(|v| !v.is_empty() && v != "0")
        .unwrap_or(false);

    let seat_state = SeatState::new(&globals, &qh);
    let data_device = seat_state
        .seats()
        .next()
        .map(|seat| data_device_manager.get_data_device(&qh, &seat));

    let core = AppCore {
        reported_refresh_mhz: 0,
        window_info: WindowInfo::INITIAL,
        effects: Vec::new(),
        window_title,
        titlebar_hover: None,
        titlebar_pressed: None,
        last_titlebar_click: None,
        config_path,
        config,
        chrome_colors,
        font_size_offset_pt: 0.0,
        renderer: None,
        text,
        client,
        session_name,
        focused_pane: None,
        layout: None,
        frames: HashMap::new(),
        pane_scrollbars: HashMap::new(),
        pane_mouse_tracking: HashMap::new(),
        pane_placements: HashMap::new(),
        images: ImageAssembler::default(),
        fallback_frame,
        tab_hitboxes: Vec::new(),
        sidebar_hitboxes: Vec::new(),
        attention_jump_pending: false,
        agent_send: None,
        focus_recency: HashMap::new(),
        focus_seq: 0,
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
        pane_notice: HashMap::new(),
        pending_notices: HashMap::new(),
        next_notice_tag: 1,
        activation_tokens: HashMap::new(),
        modal_rows: Vec::new(),
        modal_bounds: ModalBounds::default(),
        sidebar,
        modal: None,
        overview_subscribed: false,
        pending_focus_moves: VecDeque::new(),
        kitty_flags: 0,
        last_title: String::new(),
        mouse_drag: None,
        copy_mode: None,
        pending_extract_exits: VecDeque::new(),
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
        pending_hyperlink_hint: None,
        toast: initial_toast,
        logical_width: init_w,
        logical_height: init_h,
        scale_factor: 1,
        configured: false,
        focused: true,
        show_overlay: false,
        debug_keys,
        debug_mouse,
        debug_render,
        start_time: Instant::now(),
        modifiers: InputMods::default(),
        keys,
        needs_redraw: true,
        theme_preview: None,
        pending_frame_ack: None,
        last_ipc_ms: 0.0,
        last_ipc_msgs: 0,
        last_frame_seq: 0,
        exit: false,
        exit_error: false,
        detach_requested: false,
        incoming: Vec::with_capacity(32),
    };
    let mut app = App {
        core,
        conn: conn.clone(),
        registry_state: RegistryState::new(&globals),
        seat_state,
        output_state: OutputState::new(&globals, &qh),
        surface_outputs: Vec::new(),
        shm,
        data_device_manager,
        data_device,
        copy_source: None,
        clipboard_text: String::new(),
        qh,
        last_serial: 0,
        window,
        compositor,
        keyboard: None,
        pointer: None,
        pointer_seat: None,
        cursor_icon: None,
        loop_handle,
        config_watcher,
        notifier,
        socket_path: socket_path.clone(),
        agent_cli_tx,
        activation,
    };
    app.core.spawn_theme_catalog_refresh();

    while !app.core.exit {
        let timeout = app.core.next_idle_timeout();
        event_loop
            .dispatch(timeout, &mut app)
            .expect("calloop dispatch");
        let now = Instant::now();
        if let Some(ref t) = app.core.toast
            && now >= t.expires_at
        {
            app.core.toast = None;
            app.core.request_redraw();
        }
        if let Some((_, expires_at)) = app.core.yank_highlight
            && now >= expires_at
        {
            app.core.yank_highlight = None;
            app.core.request_redraw();
        }
        app.core.tick_agent_clock();
        app.run_effects();
        let _ = app.core.client.flush();
        app.core.draw_if_needed();
        let _ = conn.flush();
    }

    // Drop GPU surface before wl_surface/window!
    app.core.renderer.take();
    if app.core.exit_error {
        std::process::ExitCode::FAILURE
    } else {
        std::process::ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choose_text_mime_prefers_utf8_and_handles_variants() {
        let mimes = vec![
            "image/png".to_string(),
            "text/plain".to_string(),
            "text/plain;charset=utf-8".to_string(),
        ];
        assert_eq!(
            choose_text_mime(&mimes).as_deref(),
            Some("text/plain;charset=utf-8")
        );

        let spaced = vec!["text/plain; charset=utf-8".to_string()];
        assert_eq!(
            choose_text_mime(&spaced).as_deref(),
            Some("text/plain; charset=utf-8")
        );

        let utf8_str = vec!["UTF8_STRING".to_string()];
        assert_eq!(choose_text_mime(&utf8_str).as_deref(), Some("UTF8_STRING"));

        let none = vec!["image/png".to_string()];
        assert_eq!(choose_text_mime(&none), None);
    }
}
