//! Non-blocking IPC client connecting `iskra-gui` to `iskra-server`.

use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use iskra_proto::framing::{FrameReader, FrameWriter};
use iskra_proto::{
    ClientMsg, ServerMsg, WireCell, WireCellRun, WireCellWidth, WireCursor, WireCursorStyle,
    WireFrameUpdate, WireRgb, WireUnderline,
};
use iskra_vt::{Cell, CellWidth, CursorState, CursorStyle, DirtyFrame, Rgb, UnderlineStyle};

pub struct ServerClient {
    stream: UnixStream,
    reader: FrameReader,
    writer: FrameWriter,
}

impl ServerClient {
    /// Connect to `iskra-server` at `socket_path`, auto-starting a detached `iskra-server`
    /// process if none is currently listening.
    pub fn connect_or_spawn(socket_path: &Path) -> io::Result<Self> {
        let stream = match UnixStream::connect(socket_path) {
            Ok(s) => s,
            Err(_) => {
                let mut child = spawn_server_daemon(socket_path)?;
                wait_for_server(socket_path, &mut child, Duration::from_secs(3))?
            }
        };
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream,
            reader: FrameReader::new(),
            writer: FrameWriter::new(),
        })
    }

    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.stream.as_fd()
    }

    pub fn send(&mut self, msg: &ClientMsg) -> io::Result<()> {
        self.writer.enqueue(msg)?;
        self.writer.flush_nonblocking(&mut self.stream)
    }

    pub fn flush(&mut self) -> io::Result<()> {
        if !self.writer.is_empty() {
            self.writer.flush_nonblocking(&mut self.stream)?;
        }
        Ok(())
    }

    pub fn read_messages(&mut self, out: &mut Vec<ServerMsg>) -> io::Result<bool> {
        let eof = self.reader.read_available(&mut self.stream)?;
        while let Some(msg) = self.reader.next_message::<ServerMsg>()? {
            out.push(msg);
        }
        Ok(eof)
    }
}

fn find_sibling_binary(name: &str) -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(name);
        if sibling.is_file() {
            return sibling;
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

fn wire_cell(c: WireCell) -> Cell {
    Cell {
        text: c.text,
        fg: wire_rgb(c.fg),
        bg: wire_rgb(c.bg),
        has_explicit_bg: c.has_explicit_bg,
        bold: c.bold,
        italic: c.italic,
        faint: c.faint,
        invisible: c.invisible,
        strikethrough: c.strikethrough,
        has_hyperlink: c.has_hyperlink,
        underline: match c.underline {
            WireUnderline::None => UnderlineStyle::None,
            WireUnderline::Single => UnderlineStyle::Single,
            WireUnderline::Double => UnderlineStyle::Double,
            WireUnderline::Curly => UnderlineStyle::Curly,
            WireUnderline::Dotted => UnderlineStyle::Dotted,
            WireUnderline::Dashed => UnderlineStyle::Dashed,
        },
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
                    row.push(Cell {
                        text: String::new(),
                        fg: default_fg,
                        bg: bg_rgb,
                        has_explicit_bg,
                        bold: false,
                        italic: false,
                        faint: false,
                        invisible: false,
                        strikethrough: false,
                        has_hyperlink: false,
                        underline: UnderlineStyle::None,
                        width: CellWidth::Narrow,
                    });
                }
            }
            WireCellRun::Cell(c) => row.push(wire_cell(c)),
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
        dirty_rows: upd
            .dirty_rows
            .into_iter()
            .map(|(y, runs)| (y, decode_row_runs(runs, cols, default_fg, default_bg)))
            .collect(),
    }
}
