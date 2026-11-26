//! Single-threaded `calloop`-driven headless multiplexer daemon.
//!
//! Owns all PTYs and `libghostty-vt` terminals directly with zero mutexes and zero dual parsing.

use std::collections::HashMap;
use std::io;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use calloop::generic::Generic;
use calloop::{EventLoop, Interest, LoopHandle, Mode, PostAction, RegistrationToken};
use iskra_proto::framing::{FrameReader, FrameWriter};
use iskra_proto::{ClientMsg, PROTOCOL_VERSION, PaneId, ServerMsg, SessionId, SessionInfo};
use iskra_vt::Terminal;

use crate::convert::{dirty_frame_to_wire, wire_to_key_input};
use crate::pty::Pty;

type ClientId = u64;

struct Pane {
    id: PaneId,
    session_id: SessionId,
    pty: Pty,
    terminal: Terminal,
    cols: u16,
    rows: u16,
    cell_width_px: u32,
    cell_height_px: u32,
    title: String,
    pty_token: Option<RegistrationToken>,
}

struct Session {
    id: SessionId,
    name: String,
    pane_id: PaneId,
}

struct ClientConn {
    stream: UnixStream,
    reader: FrameReader,
    writer: FrameWriter,
    attached_pane: Option<PaneId>,
    token: Option<RegistrationToken>,
}

struct ServerState {
    loop_handle: LoopHandle<'static, ServerState>,
    sessions: HashMap<SessionId, Session>,
    panes: HashMap<PaneId, Pane>,
    clients: HashMap<ClientId, ClientConn>,
    next_session_id: u64,
    next_pane_id: u64,
    next_client_id: u64,
    read_buf: Vec<u8>,
    shell_override: Option<String>,
}

impl ServerState {
    fn new(loop_handle: LoopHandle<'static, ServerState>, shell_override: Option<String>) -> Self {
        Self {
            loop_handle,
            sessions: HashMap::new(),
            panes: HashMap::new(),
            clients: HashMap::new(),
            next_session_id: 1,
            next_pane_id: 1,
            next_client_id: 1,
            read_buf: Vec::with_capacity(64 * 1024),
            shell_override,
        }
    }

    fn accept_client(&mut self, stream: UnixStream) -> io::Result<()> {
        stream.set_nonblocking(true)?;
        let client_id = self.next_client_id;
        self.next_client_id += 1;

        let raw_fd = stream.as_raw_fd();
        let source = Generic::new(
            unsafe { BorrowedFd::borrow_raw(raw_fd) },
            Interest::READ,
            Mode::Level,
        );

        let token = self
            .loop_handle
            .insert_source(source, move |_, _, state: &mut ServerState| {
                if state.handle_client_readable(client_id) {
                    Ok(PostAction::Continue)
                } else {
                    state.disconnect_client(client_id);
                    Ok(PostAction::Remove)
                }
            })
            .map_err(|e| io::Error::other(e.to_string()))?;

        self.clients.insert(
            client_id,
            ClientConn {
                stream,
                reader: FrameReader::new(),
                writer: FrameWriter::new(),
                attached_pane: None,
                token: Some(token),
            },
        );
        Ok(())
    }

    /// Returns `false` if the client disconnected or errored and should be removed.
    fn handle_client_readable(&mut self, client_id: ClientId) -> bool {
        let mut msgs = Vec::new();
        let eof = {
            let Some(client) = self.clients.get_mut(&client_id) else {
                return false;
            };
            let eof = match client.reader.read_available(&mut client.stream) {
                Ok(eof) => eof,
                Err(_) => return false,
            };
            loop {
                match client.reader.next_message::<ClientMsg>() {
                    Ok(Some(msg)) => msgs.push(msg),
                    Ok(None) => break,
                    Err(_) => return false,
                }
            }
            eof
        };

        for msg in msgs {
            if !self.handle_client_msg(client_id, msg) {
                return false;
            }
        }
        !eof
    }

    fn disconnect_client(&mut self, client_id: ClientId) {
        if let Some(client) = self.clients.remove(&client_id)
            && let Some(token) = client.token
        {
            self.loop_handle.remove(token);
        }
    }

    fn send_to_client(&mut self, client_id: ClientId, msg: &ServerMsg) {
        let dead = if let Some(client) = self.clients.get_mut(&client_id) {
            if client.writer.enqueue(msg).is_err() {
                true
            } else {
                client.writer.flush_nonblocking(&mut client.stream).is_err()
            }
        } else {
            false
        };
        if dead {
            self.disconnect_client(client_id);
        }
    }

    fn flush_all_clients(&mut self) {
        let ids: Vec<ClientId> = self.clients.keys().copied().collect();
        for id in ids {
            let dead = if let Some(client) = self.clients.get_mut(&id) {
                !client.writer.is_empty()
                    && client.writer.flush_nonblocking(&mut client.stream).is_err()
            } else {
                false
            };
            if dead {
                self.disconnect_client(id);
            }
        }
    }

    fn handle_client_msg(&mut self, client_id: ClientId, msg: ClientMsg) -> bool {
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
                self.send_to_client(
                    client_id,
                    &ServerMsg::Welcome {
                        protocol_version: PROTOCOL_VERSION,
                    },
                );
            }
            ClientMsg::Attach {
                session,
                cols,
                rows,
                cell_width_px,
                cell_height_px,
            } => {
                let target_name = session.unwrap_or_else(|| "main".to_string());
                let existing = self
                    .sessions
                    .values()
                    .find(|s| s.name == target_name)
                    .map(|s| (s.id, s.pane_id, s.name.clone()));

                let (session_id, pane_id, session_name) = match existing {
                    Some(found) => found,
                    None => match self.create_session(
                        target_name,
                        cols.max(1),
                        rows.max(1),
                        cell_width_px.max(1),
                        cell_height_px.max(1),
                    ) {
                        Ok(created) => created,
                        Err(e) => {
                            self.send_to_client(
                                client_id,
                                &ServerMsg::Error {
                                    message: format!("failed to spawn session: {e}"),
                                },
                            );
                            return true;
                        }
                    },
                };

                if let Some(client) = self.clients.get_mut(&client_id) {
                    client.attached_pane = Some(pane_id);
                }

                // Resize pane to the attaching client's viewport.
                self.resize_pane(
                    pane_id,
                    cols.max(1),
                    rows.max(1),
                    cell_width_px.max(1),
                    cell_height_px.max(1),
                );

                self.send_to_client(
                    client_id,
                    &ServerMsg::Attached {
                        session: session_id,
                        session_name,
                        pane: pane_id,
                    },
                );

                // Immediately push a full viewport snapshot so reattaching paints instantly.
                if let Some(update) = self.build_frame_update(pane_id, true) {
                    self.send_to_client(client_id, &ServerMsg::FrameUpdate(update));
                }
            }
            ClientMsg::Detach => {
                if let Some(client) = self.clients.get_mut(&client_id) {
                    client.attached_pane = None;
                }
                self.send_to_client(client_id, &ServerMsg::Ok);
                return false;
            }
            ClientMsg::Resize {
                pane,
                cols,
                rows,
                cell_width_px,
                cell_height_px,
            } => {
                self.resize_pane(
                    pane,
                    cols.max(1),
                    rows.max(1),
                    cell_width_px.max(1),
                    cell_height_px.max(1),
                );
                self.broadcast_pane_update(pane, true);
            }
            ClientMsg::KeyInput { pane, event } => {
                if let Some(p) = self.panes.get_mut(&pane) {
                    let input = wire_to_key_input(&event);
                    let bytes = p.terminal.encode_key(&input);
                    if !bytes.is_empty() {
                        p.pty.queue_write(&bytes);
                    }
                }
            }
            ClientMsg::Focus { pane, focused } => {
                if let Some(p) = self.panes.get_mut(&pane)
                    && let Some(seq) = p.terminal.encode_focus(focused)
                {
                    p.pty.queue_write(&seq);
                }
            }
            ClientMsg::Paste { pane, text } => {
                if let Some(p) = self.panes.get_mut(&pane) {
                    let encoded = p.terminal.encode_paste(&text);
                    if !encoded.is_empty() {
                        p.pty.queue_write(&encoded);
                    }
                }
            }
            ClientMsg::Scroll { pane, delta } => {
                if let Some(p) = self.panes.get_mut(&pane) {
                    p.terminal.scroll_delta(delta);
                }
                self.broadcast_pane_update(pane, true);
            }
            ClientMsg::ScrollBottom { pane } => {
                if let Some(p) = self.panes.get_mut(&pane) {
                    p.terminal.scroll_bottom();
                }
                self.broadcast_pane_update(pane, true);
            }
            ClientMsg::ListSessions => {
                let mut list: Vec<SessionInfo> = self
                    .sessions
                    .values()
                    .filter_map(|s| {
                        let pane = self.panes.get(&s.pane_id)?;
                        let attached = self
                            .clients
                            .values()
                            .filter(|c| c.attached_pane == Some(s.pane_id))
                            .count() as u32;
                        Some(SessionInfo {
                            id: s.id,
                            name: s.name.clone(),
                            pane: s.pane_id,
                            cols: pane.cols,
                            rows: pane.rows,
                            attached_clients: attached,
                            title: pane.title.clone(),
                        })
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
        }
        true
    }

    fn create_session(
        &mut self,
        name: String,
        cols: u16,
        rows: u16,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> io::Result<(SessionId, PaneId, String)> {
        let session_id = SessionId(self.next_session_id);
        self.next_session_id += 1;
        let pane_id = PaneId(self.next_pane_id);
        self.next_pane_id += 1;

        let terminal = Terminal::new(cols, rows, cell_width_px, cell_height_px)
            .map_err(|rc| io::Error::other(format!("libghostty-vt init failed: {rc}")))?;

        let pixel_w = (cols as u32 * cell_width_px).min(u16::MAX as u32) as u16;
        let pixel_h = (rows as u32 * cell_height_px).min(u16::MAX as u32) as u16;
        let pty = match &self.shell_override {
            Some(prog) => Pty::spawn_program(cols, rows, pixel_w, pixel_h, prog, &[])?,
            None => Pty::spawn(cols, rows, pixel_w, pixel_h)?,
        };

        let pty_raw_fd = pty.as_fd().as_raw_fd();
        let source = Generic::new(
            unsafe { BorrowedFd::borrow_raw(pty_raw_fd) },
            Interest::READ,
            Mode::Level,
        );
        let token = self
            .loop_handle
            .insert_source(source, move |_, _, state: &mut ServerState| {
                if state.handle_pty_readable(pane_id) {
                    Ok(PostAction::Continue)
                } else {
                    state.handle_pane_exited(pane_id);
                    Ok(PostAction::Remove)
                }
            })
            .map_err(|e| io::Error::other(e.to_string()))?;

        self.panes.insert(
            pane_id,
            Pane {
                id: pane_id,
                session_id,
                pty,
                terminal,
                cols,
                rows,
                cell_width_px,
                cell_height_px,
                title: String::new(),
                pty_token: Some(token),
            },
        );
        self.sessions.insert(
            session_id,
            Session {
                id: session_id,
                name: name.clone(),
                pane_id,
            },
        );

        Ok((session_id, pane_id, name))
    }

    fn resize_pane(
        &mut self,
        pane_id: PaneId,
        cols: u16,
        rows: u16,
        cell_width_px: u32,
        cell_height_px: u32,
    ) {
        if let Some(pane) = self.panes.get_mut(&pane_id) {
            if pane.cols == cols
                && pane.rows == rows
                && pane.cell_width_px == cell_width_px
                && pane.cell_height_px == cell_height_px
            {
                return;
            }
            pane.cols = cols;
            pane.rows = rows;
            pane.cell_width_px = cell_width_px;
            pane.cell_height_px = cell_height_px;
            pane.terminal
                .resize(cols, rows, cell_width_px, cell_height_px);
            let pw = (cols as u32 * cell_width_px).min(u16::MAX as u32) as u16;
            let ph = (rows as u32 * cell_height_px).min(u16::MAX as u32) as u16;
            pane.pty.resize(cols, rows, pw, ph);
        }
    }

    /// Returns `false` if the pane's PTY reached EOF / exited.
    fn handle_pty_readable(&mut self, pane_id: PaneId) -> bool {
        self.read_buf.clear();
        let read_res = match self.panes.get(&pane_id) {
            Some(pane) => pane.pty.read_available(&mut self.read_buf),
            None => return false,
        };

        match read_res {
            Ok(Some(n)) if n > 0 => {
                if let Some(pane) = self.panes.get_mut(&pane_id) {
                    // Single-parse invariant: raw PTY bytes are parsed ONCE here.
                    pane.terminal.vt_write(&self.read_buf);
                    for resp in pane.terminal.take_pty_writes() {
                        pane.pty.queue_write(&resp);
                    }
                    if let Some(title) = pane.terminal.take_title_if_changed() {
                        pane.title = title;
                    }
                }
                self.broadcast_pane_update(pane_id, false);
                true
            }
            Ok(Some(_)) => true,
            Ok(None) | Err(_) => false,
        }
    }

    fn build_frame_update(
        &mut self,
        pane_id: PaneId,
        force_full: bool,
    ) -> Option<iskra_proto::WireFrameUpdate> {
        let pane = self.panes.get_mut(&pane_id)?;
        let dirty = pane.terminal.snapshot_dirty(force_full)?;
        let kitty_flags = pane.terminal.kitty_keyboard_flags();
        let title = if pane.title.is_empty() {
            None
        } else {
            Some(pane.title.clone())
        };
        Some(dirty_frame_to_wire(pane.id, dirty, kitty_flags, title))
    }

    fn broadcast_pane_update(&mut self, pane_id: PaneId, force_full: bool) {
        let targets: Vec<ClientId> = self
            .clients
            .iter()
            .filter_map(|(&cid, c)| (c.attached_pane == Some(pane_id)).then_some(cid))
            .collect();
        if targets.is_empty() {
            return;
        }
        let Some(update) = self.build_frame_update(pane_id, force_full) else {
            return;
        };
        let msg = ServerMsg::FrameUpdate(update);
        for cid in targets {
            self.send_to_client(cid, &msg);
        }
    }

    fn handle_pane_exited(&mut self, pane_id: PaneId) {
        if let Some(pane) = self.panes.remove(&pane_id) {
            if let Some(token) = pane.pty_token {
                self.loop_handle.remove(token);
            }
            self.sessions.remove(&pane.session_id);
        }
        let targets: Vec<ClientId> = self
            .clients
            .iter()
            .filter_map(|(&cid, c)| (c.attached_pane == Some(pane_id)).then_some(cid))
            .collect();
        for cid in targets {
            if let Some(client) = self.clients.get_mut(&cid) {
                client.attached_pane = None;
            }
            self.send_to_client(cid, &ServerMsg::PaneExited { pane: pane_id });
        }
    }

    fn remove_session(&mut self, session_id: SessionId) {
        if let Some(session) = self.sessions.remove(&session_id) {
            self.handle_pane_exited(session.pane_id);
        }
    }

    fn flush_all_ptys_and_reap(&mut self) {
        let mut exited = Vec::new();
        for (&pid, pane) in &mut self.panes {
            if pane.pty.has_pending_writes() {
                let _ = pane.pty.flush_writes();
            }
            if pane.pty.child_exited() {
                exited.push(pid);
            }
        }
        for pid in exited {
            self.handle_pane_exited(pid);
        }
    }
}

/// Bind `socket_path` (cleaning up a stale socket if no live server responds) and run the daemon
/// until `shutdown` becomes `true`.
pub fn run_server(
    socket_path: &Path,
    shutdown: Arc<AtomicBool>,
    shell_override: Option<String>,
) -> io::Result<()> {
    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    if socket_path.exists() {
        if UnixStream::connect(socket_path).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("iskra-server already running at {}", socket_path.display()),
            ));
        }
        let _ = std::fs::remove_file(socket_path);
    }

    let listener = UnixListener::bind(socket_path)?;
    listener.set_nonblocking(true)?;

    let mut event_loop: EventLoop<ServerState> =
        EventLoop::try_new().map_err(|e| io::Error::other(e.to_string()))?;
    let loop_handle = event_loop.handle();

    let listener_fd = listener.as_raw_fd();
    let listener_source = Generic::new(
        unsafe { BorrowedFd::borrow_raw(listener_fd) },
        Interest::READ,
        Mode::Level,
    );

    // Keep `listener` alive for the lifetime of `event_loop`.
    let _socket_guard = SocketGuard {
        path: socket_path.to_path_buf(),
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

    let mut state = ServerState::new(loop_handle, shell_override);

    while !shutdown.load(Ordering::Relaxed) {
        event_loop
            .dispatch(Duration::from_millis(50), &mut state)
            .map_err(|e| io::Error::other(e.to_string()))?;
        state.flush_all_ptys_and_reap();
        state.flush_all_clients();
    }

    Ok(())
}

struct SocketGuard {
    path: PathBuf,
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iskra_proto::framing::{read_frame_blocking, write_frame_blocking};
    use iskra_proto::{WireKeyAction, WireKeyEvent};
    use iskra_vt::Key;
    use std::time::Instant;

    fn wait_for_socket(path: &Path) -> UnixStream {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Ok(s) = UnixStream::connect(path) {
                s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                return s;
            }
            assert!(Instant::now() < deadline, "server socket never appeared");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn frame_text(update: &iskra_proto::WireFrameUpdate) -> String {
        let mut s = String::new();
        for (_, row) in &update.dirty_rows {
            for cell in row {
                if !cell.text.is_empty() {
                    s.push_str(&cell.text);
                }
            }
            s.push('\n');
        }
        s
    }

    #[test]
    fn detach_and_reattach_preserves_terminal_state() {
        let sock = std::env::temp_dir().join(format!("iskra-test-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&sock);
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_srv = shutdown.clone();
        let sock_srv = sock.clone();

        let srv_thread = std::thread::spawn(move || {
            run_server(&sock_srv, shutdown_srv, Some("/bin/sh".to_string())).unwrap();
        });

        // Client 1 attaches, runs `echo slice1_ok`, verifies output, then detaches.
        let mut c1 = wait_for_socket(&sock);
        write_frame_blocking(
            &mut c1,
            &ClientMsg::Hello {
                protocol_version: PROTOCOL_VERSION,
            },
        )
        .unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut c1).unwrap(),
            Some(ServerMsg::Welcome {
                protocol_version: PROTOCOL_VERSION
            })
        );

        write_frame_blocking(
            &mut c1,
            &ClientMsg::Attach {
                session: Some("work".to_string()),
                cols: 80,
                rows: 24,
                cell_width_px: 10,
                cell_height_px: 20,
            },
        )
        .unwrap();
        let pane_id = match read_frame_blocking::<_, ServerMsg>(&mut c1).unwrap() {
            Some(ServerMsg::Attached { pane, .. }) => pane,
            other => panic!("expected Attached, got {other:?}"),
        };

        // Send `echo slice1_ok` + Enter via structured KeyInput / Paste.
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

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut saw_output = false;
        while Instant::now() < deadline {
            if let Ok(Some(ServerMsg::FrameUpdate(upd))) =
                read_frame_blocking::<_, ServerMsg>(&mut c1)
                && frame_text(&upd).contains("slice1_ok")
            {
                saw_output = true;
                break;
            }
        }
        assert!(saw_output, "client 1 did not observe echo output");

        // Detach Client 1 completely.
        write_frame_blocking(&mut c1, &ClientMsg::Detach).unwrap();
        drop(c1);

        // Client 2 reattaches to the same "work" session and must immediately see `slice1_ok`.
        let mut c2 = wait_for_socket(&sock);
        write_frame_blocking(
            &mut c2,
            &ClientMsg::Hello {
                protocol_version: PROTOCOL_VERSION,
            },
        )
        .unwrap();
        let _ = read_frame_blocking::<_, ServerMsg>(&mut c2).unwrap();

        write_frame_blocking(
            &mut c2,
            &ClientMsg::Attach {
                session: Some("work".to_string()),
                cols: 80,
                rows: 24,
                cell_width_px: 10,
                cell_height_px: 20,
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
            other => panic!("expected Attached on reattach, got {other:?}"),
        }

        match read_frame_blocking::<_, ServerMsg>(&mut c2).unwrap() {
            Some(ServerMsg::FrameUpdate(upd)) => {
                assert!(upd.full, "reattach must deliver full viewport frame");
                let text = frame_text(&upd);
                assert!(
                    text.contains("slice1_ok"),
                    "reattached screen missing preserved state; got:\n{text}"
                );
            }
            other => panic!("expected FrameUpdate on reattach, got {other:?}"),
        }

        shutdown.store(true, Ordering::Relaxed);
        srv_thread.join().unwrap();
    }
}
