//! Non-blocking IPC client connecting `iskra-gui` to `iskra-server`.

use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use iskra_proto::debug::IpcDebug;
use iskra_proto::framing::{FrameReader, FrameWriter, ReadStatus};
use iskra_proto::{
    ClientMsg, ServerMsg, WIRE_FLAG_BOLD, WIRE_FLAG_FAINT, WIRE_FLAG_HAS_EXPLICIT_BG,
    WIRE_FLAG_HAS_HYPERLINK, WIRE_FLAG_INVISIBLE, WIRE_FLAG_ITALIC, WIRE_FLAG_STRIKETHROUGH,
    WireCell, WireCellRun, WireCellWidth, WireCursor, WireCursorStyle, WireFrameUpdate, WireRgb,
    WireUnderline, unpack_underline,
};
use iskra_vt::{
    Cell, CellText, CellWidth, CursorState, CursorStyle, DirtyFrame, Rgb, UnderlineStyle,
};

pub struct ServerClient {
    stream: UnixStream,
    reader: FrameReader,
    writer: FrameWriter,
    debug_ipc: IpcDebug,
}

impl ServerClient {
    /// Connect to `iskra-server` at `socket_path`, auto-starting a detached `iskra-server`
    /// process if none is currently listening.
    pub fn connect_or_spawn(socket_path: &Path) -> io::Result<Self> {
        let debug_ipc = IpcDebug::from_env();
        let (stream, spawned) = match UnixStream::connect(socket_path) {
            Ok(s) => (s, false),
            Err(_) => {
                let mut child = spawn_server_daemon(socket_path)?;
                let s = wait_for_server(socket_path, &mut child, Duration::from_secs(3))?;
                (s, true)
            }
        };
        stream.set_nonblocking(true)?;
        if debug_ipc.enabled() {
            eprintln!(
                "[iskra:ipc] gui connected socket={} spawned_server={spawned}",
                socket_path.display()
            );
        }
        Ok(Self {
            stream,
            reader: FrameReader::new(),
            writer: FrameWriter::new(),
            debug_ipc,
        })
    }

    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.stream.as_fd()
    }

    pub fn send(&mut self, msg: &ClientMsg) -> io::Result<()> {
        let len = self.writer.enqueue(msg)?;
        if self.debug_ipc.enabled() && self.debug_ipc.logs(msg.is_high_frequency()) {
            if matches!(msg, ClientMsg::RespondUiPrompt { .. }) {
                eprintln!("[iskra:ipc] gui send {}", msg.name());
            } else {
                eprintln!("[iskra:ipc] gui send {} bytes={len}", msg.name());
            }
        }
        self.writer.flush_nonblocking(&mut self.stream)
    }

    pub fn flush(&mut self) -> io::Result<()> {
        if !self.writer.is_empty() {
            self.writer.flush_nonblocking(&mut self.stream)?;
        }
        Ok(())
    }

    pub fn read_messages(&mut self, out: &mut Vec<ServerMsg>) -> io::Result<bool> {
        loop {
            let status = self.reader.read_step(&mut self.stream)?;
            loop {
                match self.reader.next_message_sized::<ServerMsg>() {
                    Ok(Some((msg, len))) => {
                        if self.debug_ipc.enabled() && self.debug_ipc.logs(msg.is_high_frequency())
                        {
                            log_received(&msg, len);
                        }
                        out.push(msg);
                    }
                    Ok(None) => break,
                    Err(e) => {
                        if self.debug_ipc.enabled() {
                            eprintln!("[iskra:ipc] gui undecodable frame from server: {e}");
                        }
                        return Err(e);
                    }
                }
            }
            match status {
                ReadStatus::WouldBlock => return Ok(false),
                ReadStatus::BufferFull => continue,
                ReadStatus::Eof => {
                    if self.debug_ipc.enabled() {
                        eprintln!("[iskra:ipc] gui disconnected reason=\"closed by server\"");
                    }
                    return Ok(true);
                }
            }
        }
    }
}

/// `ISKRA_DEBUG_IPC` line for a message the GUI received.
fn log_received(msg: &ServerMsg, len: usize) {
    match msg.debug_detail() {
        Some(detail) => eprintln!("[iskra:ipc] gui recv {} bytes={len} {detail}", msg.name()),
        None => eprintln!("[iskra:ipc] gui recv {} bytes={len}", msg.name()),
    }
}

/// Locate a sibling `iskra` binary next to the running executable, falling back to absolute
/// directories on `$PATH` (never empty or relative `.` entries) to prevent CWD hijacking.
pub fn find_sibling_binary(name: &str) -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(name);
        if sibling.is_file() {
            return sibling;
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if !dir.is_absolute() {
                continue;
            }
            let cand = dir.join(name);
            if cand.is_file() {
                return cand;
            }
        }
    }
    PathBuf::from(name)
}

fn spawn_server_daemon(socket_path: &Path) -> io::Result<std::process::Child> {
    let bin = find_sibling_binary("iskra-server");
    let mut cmd = Command::new(&bin);
    cmd.arg("--socket")
        .arg(socket_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    cmd.spawn().map_err(|e| {
        io::Error::new(
            e.kind(),
            format!(
                "failed to start {}: {e} (if using cargo, run `cargo build -p iskra-server` first)",
                bin.display()
            ),
        )
    })
}

fn wait_for_server(
    socket_path: &Path,
    child: &mut std::process::Child,
    timeout: Duration,
) -> io::Result<UnixStream> {
    let deadline = Instant::now() + timeout;
    loop {
        match UnixStream::connect(socket_path) {
            Ok(s) => return Ok(s),
            Err(e) if Instant::now() >= deadline => {
                return Err(io::Error::new(
                    e.kind(),
                    format!(
                        "timed out waiting for iskra-server at {}: {e}",
                        socket_path.display()
                    ),
                ));
            }
            Err(_) => {
                if let Ok(Some(status)) = child.try_wait() {
                    return Err(io::Error::other(format!(
                        "iskra-server exited prematurely with {status} before binding {}",
                        socket_path.display()
                    )));
                }
                std::thread::sleep(Duration::from_millis(15));
            }
        }
    }
}

fn wire_rgb(c: WireRgb) -> Rgb {
    Rgb::new(c.r, c.g, c.b)
}

fn wire_cursor(c: WireCursor) -> CursorState {
    CursorState {
        x: c.x,
        y: c.y,
        visible: c.visible,
        style: match c.style {
            WireCursorStyle::Bar => CursorStyle::Bar,
            WireCursorStyle::Block => CursorStyle::Block,
            WireCursorStyle::Underline => CursorStyle::Underline,
            WireCursorStyle::BlockHollow => CursorStyle::BlockHollow,
        },
        color: wire_rgb(c.color),
    }
}

#[inline]
fn wire_underline(u: WireUnderline) -> UnderlineStyle {
    match u {
        WireUnderline::None => UnderlineStyle::None,
        WireUnderline::Single => UnderlineStyle::Single,
        WireUnderline::Double => UnderlineStyle::Double,
        WireUnderline::Curly => UnderlineStyle::Curly,
        WireUnderline::Dotted => UnderlineStyle::Dotted,
        WireUnderline::Dashed => UnderlineStyle::Dashed,
    }
}

fn wire_cell(c: WireCell, default_bg: Rgb) -> Cell {
    let has_explicit_bg = (c.flags & WIRE_FLAG_HAS_EXPLICIT_BG) != 0 || c.bg.is_some();
    let bg = c.bg.map(wire_rgb).unwrap_or(default_bg);
    Cell {
        text: CellText::from(c.text),
        fg: wire_rgb(c.fg),
        bg,
        has_explicit_bg,
        bold: (c.flags & WIRE_FLAG_BOLD) != 0,
        italic: (c.flags & WIRE_FLAG_ITALIC) != 0,
        faint: (c.flags & WIRE_FLAG_FAINT) != 0,
        invisible: (c.flags & WIRE_FLAG_INVISIBLE) != 0,
        strikethrough: (c.flags & WIRE_FLAG_STRIKETHROUGH) != 0,
        has_hyperlink: (c.flags & WIRE_FLAG_HAS_HYPERLINK) != 0,
        underline: wire_underline(unpack_underline(c.flags)),
        width: match c.width {
            WireCellWidth::Narrow => CellWidth::Narrow,
            WireCellWidth::Wide => CellWidth::Wide,
            WireCellWidth::SpacerTail => CellWidth::SpacerTail,
            WireCellWidth::SpacerHead => CellWidth::SpacerHead,
        },
    }
}

fn decode_row_runs(
    runs: Vec<WireCellRun>,
    cols: usize,
    default_fg: Rgb,
    default_bg: Rgb,
) -> Vec<Cell> {
    let mut row = Vec::with_capacity(cols);
    for run in runs {
        match run {
            WireCellRun::Blank { count, bg } => {
                let (has_explicit_bg, bg_rgb) = match bg {
                    Some(c) => (true, wire_rgb(c)),
                    None => (false, default_bg),
                };
                for _ in 0..count {
                    row.push(Cell::blank(default_fg, bg_rgb, has_explicit_bg));
                }
            }
            WireCellRun::Char { ch, fg, bg, flags } => {
                let has_explicit_bg = (flags & WIRE_FLAG_HAS_EXPLICIT_BG) != 0 || bg.is_some();
                let bg_rgb = bg.map(wire_rgb).unwrap_or(default_bg);
                row.push(Cell {
                    text: CellText::from_char(ch),
                    fg: wire_rgb(fg),
                    bg: bg_rgb,
                    has_explicit_bg,
                    bold: (flags & WIRE_FLAG_BOLD) != 0,
                    italic: (flags & WIRE_FLAG_ITALIC) != 0,
                    faint: (flags & WIRE_FLAG_FAINT) != 0,
                    invisible: (flags & WIRE_FLAG_INVISIBLE) != 0,
                    strikethrough: (flags & WIRE_FLAG_STRIKETHROUGH) != 0,
                    has_hyperlink: (flags & WIRE_FLAG_HAS_HYPERLINK) != 0,
                    underline: wire_underline(unpack_underline(flags)),
                    width: CellWidth::Narrow,
                });
            }
            WireCellRun::Span {
                text,
                fg,
                bg,
                flags,
            } => {
                let fg_rgb = wire_rgb(fg);
                let has_explicit_bg = (flags & WIRE_FLAG_HAS_EXPLICIT_BG) != 0 || bg.is_some();
                let bg_rgb = bg.map(wire_rgb).unwrap_or(default_bg);
                let bold = (flags & WIRE_FLAG_BOLD) != 0;
                let italic = (flags & WIRE_FLAG_ITALIC) != 0;
                let faint = (flags & WIRE_FLAG_FAINT) != 0;
                let invisible = (flags & WIRE_FLAG_INVISIBLE) != 0;
                let strikethrough = (flags & WIRE_FLAG_STRIKETHROUGH) != 0;
                let has_hyperlink = (flags & WIRE_FLAG_HAS_HYPERLINK) != 0;
                let underline = wire_underline(unpack_underline(flags));
                for ch in text.chars() {
                    row.push(Cell {
                        text: CellText::from_char(ch),
                        fg: fg_rgb,
                        bg: bg_rgb,
                        has_explicit_bg,
                        bold,
                        italic,
                        faint,
                        invisible,
                        strikethrough,
                        has_hyperlink,
                        underline,
                        width: CellWidth::Narrow,
                    });
                }
            }
            WireCellRun::Cell(c) => row.push(wire_cell(c, default_bg)),
        }
    }
    row
}

pub fn wire_update_to_dirty_frame(upd: WireFrameUpdate) -> DirtyFrame {
    let default_fg = wire_rgb(upd.default_fg);
    let default_bg = wire_rgb(upd.default_bg);
    let cols = upd.cols as usize;
    DirtyFrame {
        cols: upd.cols,
        rows: upd.rows,
        default_fg,
        default_bg,
        cursor: upd.cursor.map(wire_cursor),
        full: upd.full,
        row_copies: upd.row_copies,
        dirty_rows: upd
            .dirty_rows
            .into_iter()
            .map(|(y, runs)| (y, decode_row_runs(runs, cols, default_fg, default_bg)))
            .collect(),
    }
}
