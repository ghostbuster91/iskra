//! What the GUI asks of the windowing backend, and what it learns from it, as plain data.
//!
//! The GUI logic never calls the window system. It queues [`PlatformEffect`]s, and whoever owns
//! the window (the Wayland shell, or a test) carries them out and reports back.

use std::path::PathBuf;
use std::sync::Arc;

pub use cursor_icon::CursorIcon;
use iskra_proto::PaneId;

use crate::agent_cli::AgentCliKind;
use crate::notify::Notification;
use crate::servers::ServerId;
use crate::titlebar::ResizeEdge;

/// Hands a worker thread's result to the thread that owns the GUI and wakes its event loop.
/// Which loop that is (calloop under Wayland and in tests, the AppKit run loop on macOS) is the
/// host's business.
pub struct LoopSender<T>(Arc<dyn Fn(T) + Send + Sync>);

impl<T> LoopSender<T> {
    pub fn new(deliver: impl Fn(T) + Send + Sync + 'static) -> Self {
        Self(Arc::new(deliver))
    }

    /// Never blocks. A value sent after the loop is gone is dropped.
    pub fn send(&self, value: T) {
        (self.0)(value);
    }
}

impl<T> Clone for LoopSender<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T: Send + 'static> From<calloop::channel::Sender<T>> for LoopSender<T> {
    fn from(tx: calloop::channel::Sender<T>) -> Self {
        Self::new(move |value| {
            let _ = tx.send(value);
        })
    }
}

/// A side effect outside the GUI's own state.
#[derive(Debug, Clone, PartialEq)]
pub enum PlatformEffect {
    SetTitle(String),
    /// Requested on every pointer move over the window; the backend skips repeats.
    SetCursor(CursorIcon),
    /// Replace the system clipboard. Never empty.
    SetClipboard(String),
    /// Read the system clipboard and hand what it holds back for `target`.
    RequestPaste(PasteTarget),
    /// Open with the desktop's handler. Already checked to be an openable URL.
    OpenUrl(String),
    /// Show a desktop notification. With a `tag`, the outcome comes back as a `NotifierEvent`.
    Notify(Notification),
    CloseNotification(u32),
    Window(WindowOp),
    /// Run an `iskra` agent verb for `pane` of `server` and report how it ended. Work that
    /// finishes later always names the server it was queued for (ADR-0029), never the one shown
    /// when it finishes.
    RunAgentCli {
        server: ServerId,
        kind: AgentCliKind,
        pane: PaneId,
    },
    /// Run `iskra layout-apply` for `server`.
    ApplyLayout {
        server: ServerId,
        layout: String,
        session: String,
        cwd: Option<String>,
    },
    /// Watch these files, and only these, for changes, and reload the config when one changes:
    /// a `config.lua` and the modules it requires, which change as the config is edited.
    WatchConfigFiles(Vec<PathBuf>),
    /// Run `iskra projects list --json` for `server` in the background and return
    /// `ProjectWorkerEvent::Listed`.
    ListProjects {
        server: ServerId,
    },
    /// Run `iskra projects mkdir --json -- <query>` for `server` in the background and return
    /// `ProjectWorkerEvent::Created`.
    CreateProjectDir {
        server: ServerId,
        query: String,
    },
    /// Run `iskra remote <host> --detach --batch` and hand the outcome to
    /// `AppCore::tunnel_opened` (ADR-0029). ssh may not prompt: there is no terminal.
    OpenTunnel {
        server: ServerId,
        host: String,
    },
    /// `server` has a new connection (`AppCore::server_fd`): read it when it is readable, with
    /// `AppCore::read_server`, and flush it when it is writable.
    WatchServer(ServerId),
    /// Stop watching `server`'s connection, which is closed or about to be.
    UnwatchServer(ServerId),
}

/// A request to the window manager about our window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowOp {
    /// Ask for server-side (`true`) or client-side decorations.
    RequestDecorations {
        server: bool,
    },
    SetMaximized(bool),
    Minimize,
    /// Start an interactive move with the button press being handled.
    Move,
    /// Start an interactive resize with the button press being handled.
    Resize(ResizeEdge),
    /// Show the window menu at this logical surface position.
    ShowMenu {
        x: i32,
        y: i32,
    },
    /// Bring the window to the user's attention, with the notification's activation token
    /// when there is one.
    Raise {
        token: Option<String>,
    },
}

/// Where pasted text goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteTarget {
    /// A pane of a server: the clipboard arrives later, maybe after the window showed another.
    Pane(ServerId, PaneId),
    /// The text field of the open modal.
    Modal,
}

impl PasteTarget {
    /// The most clipboard text worth reading for this target.
    pub fn max_bytes(self) -> usize {
        match self {
            PasteTarget::Pane(..) => 16 * 1024 * 1024,
            PasteTarget::Modal => 64 * 1024,
        }
    }
}

/// What the window manager last told us about our window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowInfo {
    /// We draw the title bar and resize borders ourselves.
    pub client_decorations: bool,
    pub fullscreen: bool,
    pub maximized: bool,
    pub tiled_top: bool,
    pub tiled_bottom: bool,
    pub tiled_left: bool,
    pub tiled_right: bool,
    pub can_minimize: bool,
    pub can_maximize: bool,
    pub can_window_menu: bool,
}

impl WindowInfo {
    /// Before the first configure: a floating window we decorate, with every capability.
    pub const INITIAL: WindowInfo = WindowInfo {
        client_decorations: true,
        fullscreen: false,
        maximized: false,
        tiled_top: false,
        tiled_bottom: false,
        tiled_left: false,
        tiled_right: false,
        can_minimize: true,
        can_maximize: true,
        can_window_menu: true,
    };
}
