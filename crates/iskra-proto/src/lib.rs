//! Shared wire protocol types between `iskra-server`, `iskra-gui`, and `iskra-cli`.
//!
//! Core invariant: PTY bytes are parsed ONCE inside `iskra-server` by `libghostty-vt`.
//! Clients exchange structured input events and dirty `RenderState` row diffs—never raw VT streams.

pub mod framing;

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PaneId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WireRgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireCell {
    pub text: String,
    pub fg: WireRgb,
    pub bg: WireRgb,
    pub has_explicit_bg: bool,
    pub bold: bool,
    pub italic: bool,
    pub faint: bool,
    pub invisible: bool,
    pub strikethrough: bool,
    pub underline: WireUnderline,
    pub width: WireCellWidth,
}

/// Incremental or full viewport update emitted by `iskra-server`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireFrameUpdate {
    pub pane: PaneId,
    pub cols: u16,
    pub rows: u16,
    pub default_fg: WireRgb,
    pub default_bg: WireRgb,
    pub cursor: Option<WireCursor>,
    pub kitty_flags: u8,
    pub title: Option<String>,
    /// When `true`, `dirty_rows` contains every row `0..rows` (e.g. attach/resize/full dirty).
    /// When `false`, only rows marked dirty by `libghostty-vt` are present.
    pub full: bool,
    pub dirty_rows: Vec<(u16, Vec<WireCell>)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireKeyAction {
    Release,
    Press,
    Repeat,
}

/// Structured platform key event sent from GUI → Server so `iskra-server` runs
/// `libghostty-vt`'s `KeyEncoder` against the focused pane's live Kitty keyboard stack.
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: SessionId,
    pub name: String,
    pub pane: PaneId,
    pub cols: u16,
    pub rows: u16,
    pub attached_clients: u32,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClientMsg {
    Hello {
        protocol_version: u32,
    },
    /// Attach to an existing named session, or create it if missing.
    Attach {
        session: Option<String>,
        cols: u16,
        rows: u16,
        cell_width_px: u32,
        cell_height_px: u32,
    },
    Detach,
    Resize {
        pane: PaneId,
        cols: u16,
        rows: u16,
        cell_width_px: u32,
        cell_height_px: u32,
    },
    KeyInput {
        pane: PaneId,
        event: WireKeyEvent,
    },
    Focus {
        pane: PaneId,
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
    ScrollBottom {
        pane: PaneId,
    },
    ListSessions,
    KillSession {
        target: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerMsg {
    Welcome {
        protocol_version: u32,
    },
    Attached {
        session: SessionId,
        session_name: String,
        pane: PaneId,
    },
    FrameUpdate(WireFrameUpdate),
    Sessions(Vec<SessionInfo>),
    PaneExited {
        pane: PaneId,
    },
    Ok,
    Error {
        message: String,
    },
}

/// Resolve the default Unix socket path for `iskra-server`.
pub fn default_socket_path() -> PathBuf {
    if let Ok(path) = std::env::var("ISKRA_SOCKET")
        && !path.is_empty()
    {
        return PathBuf::from(path);
    }
    if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR")
        && !runtime_dir.is_empty()
    {
        return PathBuf::from(runtime_dir).join("iskra").join("server.sock");
    }
    PathBuf::from("/tmp").join("iskra-server.sock")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framing::{FrameReader, encode_frame};

    #[test]
    fn ids_are_comparable() {
        assert_eq!(PaneId(1), PaneId(1));
        assert_ne!(PaneId(1), PaneId(2));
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
        // Feed 3 bytes first (incomplete header).
        let mut slice1 = &wire[..3];
        reader.read_available(&mut slice1).unwrap();
        assert_eq!(reader.next_message::<ClientMsg>().unwrap(), None);

        // Feed remaining bytes.
        let mut slice2 = &wire[3..];
        reader.read_available(&mut slice2).unwrap();
        assert_eq!(reader.next_message::<ClientMsg>().unwrap(), Some(msg));
        assert_eq!(reader.next_message::<ClientMsg>().unwrap(), None);
    }
}
