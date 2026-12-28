//! Non-blocking IPC client connecting `iskra-gui` to `iskra-server`.

use std::io;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use iskra_proto::debug::IpcDebug;
use iskra_proto::framing::{FrameReader, FrameWriter, ReadStatus};
use iskra_proto::logs;
use iskra_proto::peer::connect_own;
use iskra_proto::rows_blob::{BorrowedRun, RowBlobIter};
use iskra_proto::spawn::SpawnServer;
use iskra_proto::{
    ClientMsg, MAX_TERM_COLS, MAX_TERM_ROWS, ServerMsg, WireCellWidth, WireCursor, WireCursorStyle,
    WireFrameUpdate, WireRgb,
};
use iskra_vt::{
    CELL_FLAG_HAS_EXPLICIT_BG, CELL_FLAG_LINE_DECOR_MASK, CELL_FLAG_WIRE_MASK, Cell, CellText,
    CellWidth, CursorState, CursorStyle, DirtyFrame, Frame, ROW_DECOR_BG, ROW_DECOR_LINE, Rgb,
    hash_and_decor_row_cells, hash_row_cells,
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
        let (stream, spawned) = match connect_own(socket_path) {
            Ok(s) => (s, false),
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return Err(e),
            Err(_) => {
                let bin = find_sibling_binary("iskra-server");
                let s = SpawnServer::new(&bin, socket_path)
                    .inherit_stderr(logs::stderr_kept())
                    .timeout(Duration::from_secs(3))
                    .spawn_and_wait(|| connect_own(socket_path))
                    .map_err(|e| e.into_io_error())?;
                (s, true)
            }
        };
        Self::from_stream(stream, socket_path, spawned, debug_ipc)
    }

    /// Connect to an `iskra-server` that is already listening at `socket_path`.
    pub fn connect(socket_path: &Path) -> io::Result<Self> {
        let stream = connect_own(socket_path)?;
        Self::from_stream(stream, socket_path, false, IpcDebug::from_env())
    }

    fn from_stream(
        stream: UnixStream,
        socket_path: &Path,
        spawned: bool,
        debug_ipc: IpcDebug,
    ) -> io::Result<Self> {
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

    pub fn has_pending_writes(&self) -> bool {
        !self.writer.is_empty()
    }

    pub fn send(&mut self, msg: &ClientMsg) -> io::Result<()> {
        let len = self.writer.enqueue(msg)?;
        if self.debug_ipc.enabled() && self.debug_ipc.logs(msg.is_high_frequency()) {
            if matches!(msg, ClientMsg::RespondUiPrompt { .. }) {
                eprintln!("[iskra:ipc] gui send {}", msg.name());
            } else if let Some(detail) = msg.debug_detail() {
                eprintln!("[iskra:ipc] gui send {} bytes={len} {detail}", msg.name());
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
                        if let ServerMsg::FrameUpdate(upd) = &msg {
                            check_grid(upd)?;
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
fn wire_width(w: WireCellWidth) -> CellWidth {
    match w {
        WireCellWidth::Narrow => CellWidth::Narrow,
        WireCellWidth::Wide => CellWidth::Wide,
        WireCellWidth::SpacerTail => CellWidth::SpacerTail,
        WireCellWidth::SpacerHead => CellWidth::SpacerHead,
    }
}

pub fn wire_update_to_dirty_frame(upd: WireFrameUpdate) -> DirtyFrame {
    let default_fg = wire_rgb(upd.default_fg);
    let default_bg = wire_rgb(upd.default_bg);
    let cols = upd.cols as usize;
    let mut dirty_rows = Vec::with_capacity(upd.dirty_row_count as usize);
    for (y, runs) in RowBlobIter::new(&upd.rows_blob) {
        let mut row = Vec::with_capacity(cols);
        let mut line = Rgb::default();
        for run in runs {
            match run {
                BorrowedRun::LineColor(color) => line = wire_rgb(color),
                BorrowedRun::Blank { count, bg } => {
                    let (has_explicit_bg, bg_rgb) = match bg {
                        Some(c) => (true, wire_rgb(c)),
                        None => (false, default_bg),
                    };
                    let blank = Cell::blank(default_fg, bg_rgb, has_explicit_bg);
                    for _ in 0..count {
                        row.push(blank.clone());
                    }
                }
                BorrowedRun::SingleAscii {
                    byte,
                    fg,
                    bg,
                    flags,
                } => {
                    let bg_rgb = bg.map(wire_rgb).unwrap_or(default_bg);
                    row.push(Cell::from_wire_flags(
                        CellText::from_ascii_byte(byte),
                        wire_rgb(fg),
                        bg_rgb,
                        line,
                        flags,
                        CellWidth::Narrow,
                    ));
                }
                BorrowedRun::AsciiSpan {
                    bytes,
                    fg,
                    bg,
                    flags,
                } => {
                    let fg_rgb = wire_rgb(fg);
                    let bg_rgb = bg.map(wire_rgb).unwrap_or(default_bg);
                    for &b in bytes {
                        row.push(Cell::from_wire_flags(
                            CellText::from_ascii_byte(b),
                            fg_rgb,
                            bg_rgb,
                            line,
                            flags,
                            CellWidth::Narrow,
                        ));
                    }
                }
                BorrowedRun::Utf8Span {
                    text,
                    fg,
                    bg,
                    flags,
                } => {
                    let fg_rgb = wire_rgb(fg);
                    let bg_rgb = bg.map(wire_rgb).unwrap_or(default_bg);
                    for ch in text.chars() {
                        row.push(Cell::from_wire_flags(
                            CellText::from_char(ch),
                            fg_rgb,
                            bg_rgb,
                            line,
                            flags,
                            CellWidth::Narrow,
                        ));
                    }
                }
                BorrowedRun::Cell {
                    text,
                    fg,
                    bg,
                    flags,
                    width,
                } => {
                    let bg_rgb = bg.map(wire_rgb).unwrap_or(default_bg);
                    row.push(Cell::from_wire_flags(
                        CellText::from_str_slice(text),
                        wire_rgb(fg),
                        bg_rgb,
                        line,
                        flags,
                        wire_width(width),
                    ));
                }
            }
        }
        dirty_rows.push((y, row));
    }
    DirtyFrame {
        cols: upd.cols,
        rows: upd.rows,
        default_fg,
        default_bg,
        cursor: upd.cursor.map(wire_cursor),
        full: upd.full,
        row_copies: upd.row_copies,
        dirty_rows,
    }
}

/// Room is made for the grid a frame names before its rows are looked at, and another host's
/// daemon is not to be trusted with how much.
fn check_grid(upd: &WireFrameUpdate) -> io::Result<()> {
    if upd.cols <= MAX_TERM_COLS && upd.rows <= MAX_TERM_ROWS {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!("a frame of {}x{} cells", upd.cols, upd.rows),
    ))
}

/// Decode `upd.rows_blob` directly into `frame.cells` in a single zero-allocation pass —
/// computing `row_hashes` and `row_decor_flags` inline per run with hoisted style/decor state.
pub fn apply_wire_update(frame: &mut Frame, upd: WireFrameUpdate) {
    let default_fg = wire_rgb(upd.default_fg);
    let default_bg = wire_rgb(upd.default_bg);
    let resized = frame.cols != upd.cols || frame.rows != upd.rows;
    frame.cols = upd.cols;
    frame.rows = upd.rows;
    frame.default_fg = default_fg;
    frame.default_bg = default_bg;
    frame.cursor = upd.cursor.map(wire_cursor);

    let cols = frame.cols as usize;
    let rows = frame.rows as usize;
    let total = cols * rows;
    let need_blank_omitted = if resized || frame.cells.len() != total {
        let blank = Cell::blank(default_fg, default_bg, false);
        frame.cells.clear();
        frame.cells.resize(total, blank);
        let blank_hash = if cols > 0 {
            hash_row_cells(&frame.cells[..cols])
        } else {
            0
        };
        frame.row_hashes.clear();
        frame.row_hashes.resize(rows, blank_hash);
        frame.row_decor_flags.clear();
        frame.row_decor_flags.resize(rows, 0);
        false
    } else if upd.full {
        if frame.row_hashes.len() != rows || frame.row_decor_flags.len() != rows {
            frame.row_hashes.resize(rows, 0);
            frame.row_decor_flags.resize(rows, 0);
        }
        true
    } else {
        if frame.row_hashes.len() != rows || frame.row_decor_flags.len() != rows {
            frame.refresh_row_metadata();
        }
        for &(dst, src) in &upd.row_copies {
            frame.copy_row(dst as usize, src as usize);
        }
        false
    };

    let mut written_bits = [0u64; 8];
    let mut written_overflow: Vec<bool> = if need_blank_omitted && rows > 512 {
        vec![false; rows]
    } else {
        Vec::new()
    };

    const K: u64 = 0x517c_c1b7_2722_0a95;
    const HASH_STYLE_MASK: u16 = iskra_vt::CELL_FLAG_BOLD
        | iskra_vt::CELL_FLAG_ITALIC
        | iskra_vt::CELL_FLAG_FAINT
        | iskra_vt::CELL_FLAG_INVISIBLE;

    let default_fg_bits =
        u64::from(default_fg.r) | (u64::from(default_fg.g) << 8) | (u64::from(default_fg.b) << 16);

    for (row_idx, runs) in RowBlobIter::new(&upd.rows_blob) {
        let r = row_idx as usize;
        if r >= rows {
            continue;
        }

        let start = r * cols;
        let row_slice = &mut frame.cells[start..start + cols];
        let mut col = 0usize;
        let mut h = (cols as u64).wrapping_mul(K);
        let mut decor_acc: u16 = 0;

        let mut line = Rgb::default();
        for run in runs {
            match run {
                BorrowedRun::LineColor(color) => line = wire_rgb(color),
                BorrowedRun::Blank { count, bg } => {
                    let n = (count as usize).min(cols - col);
                    let (has_explicit_bg, bg_rgb) = match bg {
                        Some(c) => {
                            decor_acc |= CELL_FLAG_HAS_EXPLICIT_BG;
                            (true, wire_rgb(c))
                        }
                        None => (false, default_bg),
                    };
                    let blank = Cell::blank(default_fg, bg_rgb, has_explicit_bg);
                    let end = col + n;
                    for dst in &mut row_slice[col..end] {
                        *dst = blank.clone();
                        h = (h.rotate_left(5) ^ default_fg_bits).wrapping_mul(K);
                    }
                    col = end;
                }
                BorrowedRun::SingleAscii {
                    byte,
                    fg,
                    bg,
                    flags,
                } => {
                    if col >= cols {
                        break;
                    }
                    let wf = flags & CELL_FLAG_WIRE_MASK;
                    let bg_rgb = bg.map(wire_rgb).unwrap_or(default_bg);
                    decor_acc |= wf;
                    let fg_rgb = wire_rgb(fg);
                    let word = u64::from(fg_rgb.r)
                        | (u64::from(fg_rgb.g) << 8)
                        | (u64::from(fg_rgb.b) << 16)
                        | (u64::from(wf & HASH_STYLE_MASK) << 23)
                        | (1u64 << 30)
                        | (u64::from(byte) << 32);
                    h = (h.rotate_left(5) ^ word).wrapping_mul(K);
                    row_slice[col] = Cell::from_wire_flags(
                        CellText::from_ascii_byte(byte),
                        fg_rgb,
                        bg_rgb,
                        line,
                        wf,
                        CellWidth::Narrow,
                    );
                    col += 1;
                }
                BorrowedRun::AsciiSpan {
                    bytes,
                    fg,
                    bg,
                    flags,
                } => {
                    let n = bytes.len().min(cols - col);
                    let fg_rgb = wire_rgb(fg);
                    let wf = flags & CELL_FLAG_WIRE_MASK;
                    let bg_rgb = bg.map(wire_rgb).unwrap_or(default_bg);
                    decor_acc |= wf;
                    let fg_and_flags = u64::from(fg_rgb.r)
                        | (u64::from(fg_rgb.g) << 8)
                        | (u64::from(fg_rgb.b) << 16)
                        | (u64::from(wf & HASH_STYLE_MASK) << 23)
                        | (1u64 << 30);
                    let end = col + n;
                    for (dst, &b) in row_slice[col..end].iter_mut().zip(&bytes[..n]) {
                        *dst = Cell::from_wire_flags(
                            CellText::from_ascii_byte(b),
                            fg_rgb,
                            bg_rgb,
                            line,
                            wf,
                            CellWidth::Narrow,
                        );
                        let word = fg_and_flags | (u64::from(b) << 32);
                        h = (h.rotate_left(5) ^ word).wrapping_mul(K);
                    }
                    col = end;
                }
                BorrowedRun::Utf8Span {
                    text,
                    fg,
                    bg,
                    flags,
                } => {
                    let fg_rgb = wire_rgb(fg);
                    let wf = flags & CELL_FLAG_WIRE_MASK;
                    let bg_rgb = bg.map(wire_rgb).unwrap_or(default_bg);
                    decor_acc |= wf;
                    let fg_and_flags = u64::from(fg_rgb.r)
                        | (u64::from(fg_rgb.g) << 8)
                        | (u64::from(fg_rgb.b) << 16)
                        | (u64::from(wf & HASH_STYLE_MASK) << 23)
                        | (1u64 << 30);
                    for ch in text.chars() {
                        if col >= cols {
                            break;
                        }
                        let t = CellText::from_char(ch);
                        if let Some((_, w)) = t.small_utf8_le() {
                            let word = fg_and_flags | (u64::from(w) << 32);
                            h = (h.rotate_left(5) ^ word).wrapping_mul(K);
                        }
                        row_slice[col] =
                            Cell::from_wire_flags(t, fg_rgb, bg_rgb, line, wf, CellWidth::Narrow);
                        col += 1;
                    }
                }
                BorrowedRun::Cell {
                    text,
                    fg,
                    bg,
                    flags,
                    width,
                } => {
                    if col >= cols {
                        break;
                    }
                    let wf = flags & CELL_FLAG_WIRE_MASK;
                    let bg_rgb = bg.map(wire_rgb).unwrap_or(default_bg);
                    let cell = Cell::from_wire_flags(
                        CellText::from_str_slice(text),
                        wire_rgb(fg),
                        bg_rgb,
                        line,
                        wf,
                        wire_width(width),
                    );
                    decor_acc |= cell.flags;
                    let fg_and_flags = u64::from(cell.fg.r)
                        | (u64::from(cell.fg.g) << 8)
                        | (u64::from(cell.fg.b) << 16)
                        | (u64::from(cell.flags & HASH_STYLE_MASK) << 23)
                        | (u64::from(cell.flags & iskra_vt::CELL_FLAG_WIDTH_MASK) << 18);
                    if let Some((len, w)) = cell.text.small_utf8_le() {
                        let word =
                            fg_and_flags | (u64::from(len != 0) << 30) | (u64::from(w) << 32);
                        h = (h.rotate_left(5) ^ word).wrapping_mul(K);
                    } else {
                        let bytes = cell.text.as_bytes();
                        let mut acc = (bytes.len() as u64).wrapping_mul(K);
                        for &b in bytes {
                            acc = (acc.rotate_left(5) ^ u64::from(b)).wrapping_mul(K);
                        }
                        h = (h.rotate_left(5) ^ fg_and_flags).wrapping_mul(K);
                        h = (h.rotate_left(5) ^ acc).wrapping_mul(K);
                    }
                    row_slice[col] = cell;
                    col += 1;
                }
            }
        }

        if col < cols {
            let blank = Cell::blank(default_fg, default_bg, false);
            for dst in &mut row_slice[col..cols] {
                *dst = blank.clone();
                h = (h.rotate_left(5) ^ default_fg_bits).wrapping_mul(K);
            }
        }

        let decor = (if (decor_acc & CELL_FLAG_HAS_EXPLICIT_BG) != 0 {
            ROW_DECOR_BG
        } else {
            0
        }) | (if (decor_acc & CELL_FLAG_LINE_DECOR_MASK) != 0 {
            ROW_DECOR_LINE
        } else {
            0
        });
        debug_assert_eq!((h, decor), hash_and_decor_row_cells(row_slice));
        frame.row_hashes[r] = h;
        frame.row_decor_flags[r] = decor;
        if need_blank_omitted {
            if r < 512 {
                written_bits[r >> 6] |= 1u64 << (r & 63);
            } else {
                written_overflow[r] = true;
            }
        }
    }

    if need_blank_omitted {
        let mut blank_hash: Option<u64> = None;
        for r in 0..rows {
            let was_written = if r < 512 {
                (written_bits[r >> 6] & (1u64 << (r & 63))) != 0
            } else {
                written_overflow[r]
            };
            if !was_written {
                let start = r * cols;
                let blank = Cell::blank(default_fg, default_bg, false);
                for c in &mut frame.cells[start..start + cols] {
                    *c = blank.clone();
                }
                let bh = *blank_hash.get_or_insert_with(|| {
                    if cols > 0 {
                        hash_row_cells(&frame.cells[start..start + cols])
                    } else {
                        0
                    }
                });
                frame.row_hashes[r] = bh;
                frame.row_decor_flags[r] = 0;
            }
        }
    }
    frame.mark_changed();
}

#[cfg(test)]
mod tests {
    use iskra_proto::framing::write_frame_blocking;
    use iskra_proto::{PaneId, WireScrollbar};

    use super::*;

    #[test]
    fn a_frame_larger_than_any_terminal_ends_the_connection() {
        let (stream, mut server) = UnixStream::pair().expect("a pair of sockets");
        let mut client =
            ServerClient::from_stream(stream, Path::new("test"), false, IpcDebug::from_env())
                .expect("a client");
        let mut send = |cols, rows| {
            let frame = ServerMsg::FrameUpdate(WireFrameUpdate {
                seq: 1,
                pane: PaneId(1),
                cols,
                rows,
                default_fg: WireRgb { r: 0, g: 0, b: 0 },
                default_bg: WireRgb { r: 0, g: 0, b: 0 },
                cursor: None,
                scrollbar: WireScrollbar {
                    total: 0,
                    offset: 0,
                    len: 0,
                },
                kitty_flags: 0,
                mouse_tracking: false,
                title: None,
                full: true,
                row_copies: Vec::new(),
                dirty_row_count: 0,
                rows_blob: Vec::new(),
                placements: None,
                command_times: None,
                rows_moved: 0,
            });
            write_frame_blocking(&mut server, &frame).expect("send a frame");
        };
        let mut got = Vec::new();
        send(1024, 512);
        assert!(
            !client
                .read_messages(&mut got)
                .expect("the largest there is")
        );
        assert_eq!(got.len(), 1);
        send(u16::MAX, u16::MAX);
        let err = client.read_messages(&mut got).expect_err("too large");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
        assert_eq!(got.len(), 1);
    }
}
