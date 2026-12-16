//! `iskra stdio`: bridge raw stdin/stdout bytes to the local `iskra-server` Unix socket.
//!
//! Designed to be invoked over SSH (`ssh -T -e none -- host iskra stdio`). No framing is
//! inspected here — `iskra-proto` length-prefixed `postcard` frames pass through unchanged.

use std::io;
use std::net::Shutdown;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::find_sibling_binary;

const BUF_CAP: usize = 64 * 1024;

/// Run `iskra stdio [--socket PATH] [--no-spawn]`.
pub(crate) fn run_stdio(default_socket: &Path, args: &[String]) -> Result<(), String> {
    let mut socket = default_socket.to_path_buf();
    let mut auto_spawn = true;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--socket" => {
                i += 1;
                let path = args
                    .get(i)
                    .ok_or_else(|| "usage: iskra stdio [--socket PATH] [--no-spawn]".to_string())?;
                socket = PathBuf::from(path);
            }
            "--no-spawn" => {
                auto_spawn = false;
            }
            other => {
                return Err(format!(
                    "unknown argument `{other}` (usage: iskra stdio [--socket PATH] [--no-spawn])"
                ));
            }
        }
        i += 1;
    }

    let stream = connect_or_spawn_server(&socket, auto_spawn)?;
    bridge_fds(libc::STDIN_FILENO, libc::STDOUT_FILENO, stream).map_err(|e| e.to_string())
}

fn connect_or_spawn_server(socket_path: &Path, auto_spawn: bool) -> Result<UnixStream, String> {
    match UnixStream::connect(socket_path) {
        Ok(s) => Ok(s),
        Err(e) if !auto_spawn => Err(format!("cannot connect to {}: {e}", socket_path.display())),
        Err(_) => {
            let mut child = spawn_detached_server(socket_path)?;
            let stream = wait_for_server(socket_path, &mut child, Duration::from_secs(3))?;
            crate::send_lua_server_config(socket_path);
            Ok(stream)
        }
    }
}

/// Spawn `iskra-server` detached in its own session (`setsid`) with null stdio so it survives
/// SSH disconnection and never keeps the SSH channel open after `iskra stdio` exits.
fn spawn_detached_server(socket_path: &Path) -> Result<Child, String> {
    let bin = find_sibling_binary("iskra-server");
    let stderr = match iskra_proto::logs::open_server_log(socket_path) {
        Some((file, _)) => Stdio::from(file),
        None => Stdio::null(),
    };
    let mut cmd = Command::new(&bin);
    cmd.arg("--socket")
        .arg(socket_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr);
    // SAFETY: `setsid` is async-signal-safe and detaches the server from the SSH session so
    // SIGHUP on disconnect does not terminate persistent multiplexer sessions.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.spawn().map_err(|e| {
        format!(
            "failed to start {}: {e} (if using cargo, run `cargo build -p iskra-server` first)",
            bin.display()
        )
    })
}

fn wait_for_server(
    socket_path: &Path,
    child: &mut Child,
    timeout: Duration,
) -> Result<UnixStream, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match UnixStream::connect(socket_path) {
            Ok(s) => return Ok(s),
            Err(e) if Instant::now() >= deadline => {
                return Err(format!(
                    "timed out waiting for iskra-server at {}: {e}",
                    socket_path.display()
                ));
            }
            Err(_) => {
                if let Ok(Some(status)) = child.try_wait() {
                    // Another concurrent client may have won the bind race.
                    if let Ok(s) = UnixStream::connect(socket_path) {
                        return Ok(s);
                    }
                    return Err(format!(
                        "iskra-server exited prematurely with {status} before binding {}",
                        socket_path.display()
                    ));
                }
                std::thread::sleep(Duration::from_millis(15));
            }
        }
    }
}

/// Restores original `O_NONBLOCK` flags on drop.
struct NonBlockingGuard {
    saved: Vec<(RawFd, libc::c_int)>,
}

impl NonBlockingGuard {
    fn set(fds: &[RawFd]) -> io::Result<Self> {
        let mut saved = Vec::with_capacity(fds.len());
        for &fd in fds {
            if saved.iter().any(|&(seen, _)| seen == fd) {
                continue;
            }
            // SAFETY: `fcntl(F_GETFL/F_SETFL)` on a valid fd.
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFL);
                if flags < 0 {
                    return Err(io::Error::last_os_error());
                }
                if (flags & libc::O_NONBLOCK) == 0 {
                    if libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    saved.push((fd, flags));
                }
            }
        }
        Ok(Self { saved })
    }
}

impl Drop for NonBlockingGuard {
    fn drop(&mut self) {
        for &(fd, flags) in &self.saved {
            // SAFETY: Restoring previously queried flags on the same fd.
            unsafe {
                let _ = libc::fcntl(fd, libc::F_SETFL, flags);
            }
        }
    }
}

struct ByteBuf {
    buf: Vec<u8>,
    read_pos: usize,
    write_pos: usize,
}

impl ByteBuf {
    fn new(cap: usize) -> Self {
        Self {
            buf: vec![0u8; cap],
            read_pos: 0,
            write_pos: 0,
        }
    }

    fn is_empty(&self) -> bool {
        self.read_pos >= self.write_pos
    }

    fn len(&self) -> usize {
        self.write_pos - self.read_pos
    }

    fn is_full(&self) -> bool {
        self.len() >= self.buf.len()
    }

    fn clear(&mut self) {
        self.read_pos = 0;
        self.write_pos = 0;
    }

    fn compact(&mut self) {
        if self.read_pos > 0 {
            let unread = self.write_pos - self.read_pos;
            if unread > 0 {
                self.buf.copy_within(self.read_pos..self.write_pos, 0);
            }
            self.read_pos = 0;
            self.write_pos = unread;
        }
    }

    /// Read available bytes from non-blocking `fd`. Returns `Ok(true)` on EOF / reset.
    fn read_from(&mut self, fd: RawFd) -> io::Result<bool> {
        loop {
            if self.is_full() {
                return Ok(false);
            }
            if self.write_pos == self.buf.len() {
                self.compact();
            }
            let room = self.buf.len() - self.write_pos;
            if room == 0 {
                return Ok(false);
            }
            // SAFETY: `write_pos + room <= buf.len()` and `fd` is open.
            let n = unsafe {
                libc::read(
                    fd,
                    self.buf[self.write_pos..]
                        .as_mut_ptr()
                        .cast::<libc::c_void>(),
                    room,
                )
            };
            if n > 0 {
                self.write_pos += n as usize;
            } else if n == 0 {
                return Ok(true);
            } else {
                let err = io::Error::last_os_error();
                match err.kind() {
                    io::ErrorKind::Interrupted => continue,
                    io::ErrorKind::WouldBlock => return Ok(false),
                    io::ErrorKind::ConnectionReset | io::ErrorKind::BrokenPipe => return Ok(true),
                    _ => return Err(err),
                }
            }
        }
    }

    /// Flush buffered bytes to non-blocking `fd` until empty or `WouldBlock`.
    fn write_to(&mut self, fd: RawFd) -> io::Result<()> {
        while self.read_pos < self.write_pos {
            let len = self.write_pos - self.read_pos;
            // SAFETY: `read_pos + len == write_pos <= buf.len()` and `fd` is open.
            let n = unsafe {
                libc::write(
                    fd,
                    self.buf[self.read_pos..].as_ptr().cast::<libc::c_void>(),
                    len,
                )
            };
            if n > 0 {
                self.read_pos += n as usize;
            } else if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "peer closed during write",
                ));
            } else {
                let err = io::Error::last_os_error();
                match err.kind() {
                    io::ErrorKind::Interrupted => continue,
                    io::ErrorKind::WouldBlock => break,
                    _ => return Err(err),
                }
            }
        }
        if self.read_pos >= self.write_pos {
            self.clear();
        }
        Ok(())
    }
}

fn is_peer_closed(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset | io::ErrorKind::WriteZero
    )
}

/// Full-duplex raw byte bridge between `(in_fd, out_fd)` and `stream`.
///
/// Propagates `in_fd` EOF as a half-close (`Shutdown::Write`) on `stream` while continuing to
/// forward server bytes to `out_fd`. Exits cleanly as soon as `stream` reaches EOF (after
/// flushing buffered bytes to `out_fd`) or `out_fd` closes (`EPIPE`/`POLLERR`).
pub(crate) fn bridge_fds(in_fd: RawFd, out_fd: RawFd, stream: UnixStream) -> io::Result<()> {
    stream.set_nonblocking(true)?;
    let _nb_guard = NonBlockingGuard::set(&[in_fd, out_fd])?;
    let sock_fd = stream.as_raw_fd();
    // The client going away has to end the bridge even while there is nothing to send it.
    let out_reader = iskra_os::ReaderGone::watch(out_fd);

    let mut in_to_sock = ByteBuf::new(BUF_CAP);
    let mut sock_to_out = ByteBuf::new(BUF_CAP);

    let mut in_eof = false;
    let mut sock_write_shutdown = false;
    let mut sock_eof = false;

    loop {
        if in_eof && in_to_sock.is_empty() && !sock_write_shutdown {
            let _ = stream.shutdown(Shutdown::Write);
            sock_write_shutdown = true;
        }
        if sock_eof && sock_to_out.is_empty() {
            return Ok(());
        }

        let in_events = if !in_eof && !in_to_sock.is_full() {
            libc::POLLIN
        } else {
            0
        };
        let out_events = if !sock_to_out.is_empty() {
            libc::POLLOUT
        } else {
            0
        };
        let mut sock_events = 0;
        if !sock_eof && !sock_to_out.is_full() {
            sock_events |= libc::POLLIN;
        }
        if !in_to_sock.is_empty() && !sock_write_shutdown {
            sock_events |= libc::POLLOUT;
        }

        let mut pfds = [
            libc::pollfd {
                fd: if in_events == 0 { -1 } else { in_fd },
                events: in_events,
                revents: 0,
            },
            libc::pollfd {
                fd: out_fd,
                events: out_events,
                revents: 0,
            },
            libc::pollfd {
                fd: if sock_events == 0 { -1 } else { sock_fd },
                events: sock_events,
                revents: 0,
            },
            out_reader.pollfd(),
        ];

        // SAFETY: `pfds` is a valid 4-element array of `pollfd`.
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }

        // 1. Output fd: client gone or ready to accept buffered server bytes.
        let out_rev = pfds[1].revents;
        if (out_rev & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0
            || out_reader.is_gone(pfds[3].revents)
        {
            return Ok(());
        }
        if (out_rev & libc::POLLOUT) != 0
            && let Err(e) = sock_to_out.write_to(out_fd)
        {
            if is_peer_closed(&e) {
                return Ok(());
            }
            return Err(e);
        }

        // 2. Socket fd: flush client->server, then read server->client and immediately flush.
        let sock_rev = pfds[2].revents;
        if (sock_rev & libc::POLLNVAL) != 0 {
            return Err(io::Error::from_raw_os_error(libc::EBADF));
        }
        if !in_to_sock.is_empty()
            && !sock_write_shutdown
            && (sock_rev & (libc::POLLOUT | libc::POLLERR | libc::POLLHUP)) != 0
            && let Err(e) = in_to_sock.write_to(sock_fd)
        {
            if is_peer_closed(&e) {
                in_eof = true;
                in_to_sock.clear();
                sock_write_shutdown = true;
            } else {
                return Err(e);
            }
        }
        if !sock_eof
            && !sock_to_out.is_full()
            && (sock_rev & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0
        {
            if sock_to_out.read_from(sock_fd)? {
                sock_eof = true;
            }
            if !sock_to_out.is_empty()
                && let Err(e) = sock_to_out.write_to(out_fd)
            {
                if is_peer_closed(&e) {
                    return Ok(());
                }
                return Err(e);
            }
        }

        // 3. Input fd: read client->server and immediately flush.
        let in_rev = pfds[0].revents;
        if (in_rev & libc::POLLNVAL) != 0 {
            in_eof = true;
        }
        if !in_eof
            && !in_to_sock.is_full()
            && (in_rev & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0
        {
            if in_to_sock.read_from(in_fd)? {
                in_eof = true;
            }
            if !in_to_sock.is_empty()
                && !sock_write_shutdown
                && let Err(e) = in_to_sock.write_to(sock_fd)
            {
                if is_peer_closed(&e) {
                    in_eof = true;
                    in_to_sock.clear();
                    sock_write_shutdown = true;
                } else {
                    return Err(e);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::os::fd::{FromRawFd, OwnedFd};

    fn make_pipe() -> (std::fs::File, std::fs::File) {
        let mut fds = [0 as RawFd; 2];
        // SAFETY: `fds` is a valid 2-int array.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // SAFETY: `pipe` just returned two fresh open fds.
        unsafe {
            (
                std::fs::File::from(OwnedFd::from_raw_fd(fds[0])),
                std::fs::File::from(OwnedFd::from_raw_fd(fds[1])),
            )
        }
    }

    #[test]
    fn bridges_full_duplex_and_half_close_cleanly() {
        let (in_read, mut in_write) = make_pipe();
        let (mut out_read, out_write) = make_pipe();
        let (srv_bridge, mut srv_peer) = UnixStream::pair().unwrap();

        let bridge = std::thread::spawn(move || {
            let res = bridge_fds(in_read.as_raw_fd(), out_write.as_raw_fd(), srv_bridge);
            drop(in_read);
            drop(out_write);
            res
        });

        // Large payload (> BUF_CAP) exercises backpressure and compaction in both directions.
        let payload: Vec<u8> = (0..(200 * 1024)).map(|i| (i % 251) as u8).collect();
        let expected = payload.clone();

        let echo = std::thread::spawn(move || {
            let mut got = Vec::new();
            srv_peer.read_to_end(&mut got).unwrap();
            assert_eq!(got, expected);
            // After seeing half-close from stdin EOF, server writes reply and closes. (Not
            // `shutdown`: macOS answers ENOTCONN to it once the peer has shut down its side.)
            srv_peer.write_all(&got).unwrap();
            drop(srv_peer);
        });

        let writer = std::thread::spawn(move || {
            in_write.write_all(&payload).unwrap();
            drop(in_write); // stdin EOF -> half-close socket write side
        });

        let mut returned = Vec::new();
        out_read.read_to_end(&mut returned).unwrap();
        writer.join().unwrap();
        echo.join().unwrap();
        bridge.join().unwrap().unwrap();
        assert_eq!(returned.len(), 200 * 1024);
        assert_eq!(
            returned,
            (0..(200 * 1024))
                .map(|i| (i % 251) as u8)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn exits_promptly_when_stdout_closes() {
        let (in_read, _in_write_kept_open) = make_pipe();
        let (out_read, out_write) = make_pipe();
        let (srv_bridge, _srv_peer_kept_open) = UnixStream::pair().unwrap();

        let bridge = std::thread::spawn(move || {
            let res = bridge_fds(in_read.as_raw_fd(), out_write.as_raw_fd(), srv_bridge);
            drop(in_read);
            drop(out_write);
            res
        });

        // Closing the reader side of stdout must wake poll with POLLERR and exit immediately.
        drop(out_read);
        bridge.join().unwrap().unwrap();
    }

    #[test]
    fn bridges_real_protocol_frames_to_test_server() {
        use iskra_proto::framing::{read_frame_blocking, write_frame_blocking};
        use iskra_proto::{ClientMsg, PROTOCOL_VERSION, ServerMsg};
        use iskra_server::testing::TestServer;

        let server = TestServer::start();
        let sock = server.socket().to_path_buf();
        // Wait until the server is accepting connections.
        drop(server.connect());

        let (in_read, mut in_write) = make_pipe();
        let (mut out_read, out_write) = make_pipe();
        let stream = connect_or_spawn_server(&sock, false).unwrap();

        let bridge = std::thread::spawn(move || {
            let res = bridge_fds(in_read.as_raw_fd(), out_write.as_raw_fd(), stream);
            drop(in_read);
            drop(out_write);
            res
        });

        write_frame_blocking(
            &mut in_write,
            &ClientMsg::Hello {
                protocol_version: PROTOCOL_VERSION,
            },
        )
        .unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut out_read).unwrap(),
            Some(ServerMsg::Welcome {
                protocol_version: PROTOCOL_VERSION,
            })
        );

        write_frame_blocking(&mut in_write, &ClientMsg::ListSessions).unwrap();
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut out_read).unwrap(),
            Some(ServerMsg::Sessions(Vec::new()))
        );

        drop(in_write);
        drop(out_read);
        bridge.join().unwrap().unwrap();
    }

    #[test]
    fn no_spawn_rejects_missing_socket() {
        let missing =
            std::env::temp_dir().join(format!("iskra-stdio-missing-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&missing);
        let err = run_stdio(&missing, &["--no-spawn".to_string()]).unwrap_err();
        assert!(err.contains("cannot connect"), "unexpected error: {err}");
        assert!(!missing.exists());
    }
}
