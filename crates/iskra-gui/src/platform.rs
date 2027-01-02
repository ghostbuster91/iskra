//! What the GUI asks of the windowing backend, and what it learns from it, as plain data.
//!
//! The GUI logic never calls the window system. It queues [`PlatformEffect`]s, and whoever owns
//! the window (the Wayland shell, or a test) carries them out and reports back.

use std::path::PathBuf;
use std::sync::Arc;

pub use cursor_icon::CursorIcon;
use iskra_proto::{MAX_PASTE_BYTES, PaneId};

use crate::agent_cli::AgentCliKind;
use crate::notify::Notification;
use crate::pasted::Pasted;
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
    /// Run `staging::stage` for `server` in the background and hand the text it returns to
    /// `AppCore::paste_staged` for `pane` (ADR-0032).
    StagePaste {
        server: ServerId,
        pane: PaneId,
        pasted: Pasted,
    },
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
    /// Run `iskra layout-apply` for `server`, where its host's config says what the layout is, and
    /// report a failure (`AppCore::layout_applied`).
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
    /// The query of the open scrollback search.
    Search,
}

impl PasteTarget {
    /// The most clipboard text worth reading for this target.
    pub fn max_bytes(self) -> usize {
        match self {
            // One more than can be pasted, so what is longer is seen to be.
            PasteTarget::Pane(..) => MAX_PASTE_BYTES + 1,
            PasteTarget::Modal | PasteTarget::Search => 64 * 1024,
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

/// How many device pixels a logical pixel of the window is, in the 120ths in which Wayland's
/// `wp_fractional_scale_v1` gives it: 180 is 150 %.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scale(u32);

impl Scale {
    pub const ONE: Scale = Scale(120);

    /// `None` for 0, which is no scale.
    pub fn from_120ths(scale: u32) -> Option<Self> {
        (scale > 0).then_some(Self(scale))
    }

    /// A whole number, 1 for anything smaller.
    pub fn whole(scale: i32) -> Self {
        Self(u32::try_from(scale).unwrap_or(0).max(1).saturating_mul(120))
    }

    pub fn factor(self) -> f32 {
        self.0 as f32 / 120.0
    }

    /// The device pixels `logical` ones take, at least one. Halves are rounded up, as the
    /// protocol asks: a buffer that is a pixel off is scaled, and blurred, by the compositor.
    pub fn to_device(self, logical: u32) -> u32 {
        let device = (u64::from(logical) * u64::from(self.0) + 60) / 120;
        u32::try_from(device).unwrap_or(u32::MAX).max(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scale_gives_whole_device_pixels() {
        let at = |scale, logical| {
            Scale::from_120ths(scale)
                .expect("a scale")
                .to_device(logical)
        };
        assert_eq!(at(120, 801), 801);
        assert_eq!(at(150, 1001), 1251, "1251.25");
        assert_eq!(at(180, 801), 1202, "1201.5, a half");
        assert_eq!(at(210, 1001), 1752, "1751.75");
        assert_eq!(at(150, 0), 1);
        assert_eq!(at(u32::MAX, u32::MAX), u32::MAX);
        assert_eq!(Scale::from_120ths(0), None);
        assert_eq!(Scale::whole(2).to_device(801), 1602);
        assert_eq!(Scale::whole(0), Scale::ONE);
        assert_eq!(Scale::from_120ths(150).expect("a scale").factor(), 1.25);
    }
}
