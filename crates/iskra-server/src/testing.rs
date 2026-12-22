//! In-process server fixture for tests and benchmarks: a real daemon (real PTYs, real socket) on
//! its own thread, in its own temporary directory, shut down when dropped.
//!
//! Compiled for this crate's tests and, for other crates, behind the `testing` feature.

use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use iskra_proto::framing::{read_frame_blocking, write_frame_blocking};
use iskra_proto::rows_blob::{BorrowedRun, RowBlobIter};
use iskra_proto::{ClientMsg, PROTOCOL_VERSION, PaneId, ServerMsg, WireFrameUpdate};

use crate::server::{ServerOptions, run_server_with_options};

/// How long [`TestServer::connect`] and [`wait_until`] wait before failing the test.
pub const WAIT_TIMEOUT: Duration = Duration::from_secs(3);

static NEXT_SERVER: AtomicU64 = AtomicU64::new(0);

/// A running `iskra-server` with `/bin/sh` panes and the default configuration.
///
/// Nothing is shared between two instances: each has its own directory holding the socket and
/// the config file, and looks for Neovim sockets and `~` there instead of in `$XDG_RUNTIME_DIR`
/// and `$HOME`. Dropping it stops the server, joins its thread (re-raising a panic from it) and
/// removes the directory.
pub struct TestServer {
    dir: PathBuf,
    socket: PathBuf,
    shutdown: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl TestServer {
    /// Start a server with the default configuration.
    pub fn start() -> Self {
        Self::spawn(None)
    }

    /// Start a server whose config file ([`Self::config_path`]) holds `toml`.
    pub fn start_with_config(toml: &str) -> Self {
        Self::spawn(Some(("config.toml", toml)))
    }

    /// Start a server told to use a `config.lua` holding `lua`, as a daemon iskra-gui starts
    /// for a Lua user is. It never evaluates it: it starts with the defaults, and a client sends
    /// the settings (ADR-0022).
    pub fn start_with_lua_config(lua: &str) -> Self {
        Self::spawn(Some(("config.lua", lua)))
    }

    fn spawn(config: Option<(&str, &str)>) -> Self {
        let n = NEXT_SERVER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("iskra-test-{}-{n}", std::process::id()));
        // Left over from an earlier process that had the same pid.
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .unwrap_or_else(|e| panic!("create {}: {e}", dir.display()));
        // Named like a real daemon's socket so `iskra_proto::daemons` finds it in `dir`.
        let socket = dir.join(iskra_proto::daemons::socket_file_name(PROTOCOL_VERSION));
        let config_path = config.map(|(file, contents)| {
            let path = dir.join(file);
            std::fs::write(&path, contents).expect("write test config");
            path
        });

        let options = ServerOptions {
            shell_override: Some("/bin/sh".to_string()),
            config_path,
            runtime_dir: Some(dir.clone()),
            home: Some(dir.clone()),
            stderr_log: None,
        };
        let shutdown = Arc::new(AtomicBool::new(false));
        let thread = std::thread::spawn({
            let socket = socket.clone();
            let shutdown = shutdown.clone();
            move || {
                run_server_with_options(&socket, shutdown, options).expect("run_server");
            }
        });
        Self {
            dir,
            socket,
            shutdown,
            thread: Some(thread),
        }
    }

    /// The server's private directory. It doubles as the runtime directory and home the server
    /// was started with, and is removed on drop.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Where [`Self::start_with_config`] wrote the config; rewrite it and send
    /// `ClientMsg::ReloadConfig` to change it live.
    pub fn config_path(&self) -> PathBuf {
        self.dir.join("config.toml")
    }

    /// Where [`Self::start_with_lua_config`] wrote the config.
    pub fn lua_config_path(&self) -> PathBuf {
        self.dir.join("config.lua")
    }

    /// Ask the server to stop without waiting for it, so a test can watch its clients lose
    /// it. Dropping the fixture still joins the thread.
    pub fn stop(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        // The loop only looks at the flag after a dispatch; a connection wakes it.
        let _ = UnixStream::connect(&self.socket);
    }

    /// A connection that has completed the `Hello`/`Welcome` handshake, with a read timeout of
    /// [`WAIT_TIMEOUT`]. Waits for the socket to appear.
    pub fn connect(&self) -> UnixStream {
        let mut stream = wait_until("server socket to accept connections", || {
            self.assert_running();
            UnixStream::connect(&self.socket).ok()
        });
        stream
            .set_read_timeout(Some(WAIT_TIMEOUT))
            .expect("set read timeout");
        write_frame_blocking(
            &mut stream,
            &ClientMsg::Hello {
                protocol_version: PROTOCOL_VERSION,
            },
        )
        .expect("send Hello");
        assert_eq!(
            read_frame_blocking::<_, ServerMsg>(&mut stream).expect("read Welcome"),
            Some(ServerMsg::Welcome {
                protocol_version: PROTOCOL_VERSION
            })
        );
        stream
    }

    /// Poll `CapturePane` until the pane's viewport contains `needle`; returns that capture.
    pub fn wait_capture_contains(&self, pane: PaneId, needle: &str) -> String {
        let mut ctl = self.connect();
        wait_until(&format!("pane {} to show {needle:?}", pane.0), || {
            write_frame_blocking(&mut ctl, &ClientMsg::CapturePane { pane, lines: None })
                .expect("send CapturePane");
            match read_frame_blocking::<_, ServerMsg>(&mut ctl) {
                Ok(Some(ServerMsg::CapturedText { text, .. })) if text.contains(needle) => {
                    Some(text)
                }
                _ => None,
            }
        })
    }

    /// Fail now if the server thread has already died (its own panic is on stderr).
    fn assert_running(&self) {
        if self.thread.as_ref().is_some_and(JoinHandle::is_finished) {
            panic!("iskra-server thread exited before the test finished");
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop();
        let joined = self.thread.take().map(JoinHandle::join);
        let _ = std::fs::remove_dir_all(&self.dir);
        if let Some(Err(panic)) = joined
            && !std::thread::panicking()
        {
            std::panic::resume_unwind(panic);
        }
    }
}

/// A program called `name` in `dir`, for tests of what the server does with a pane's foreground
/// program: `bash` under another name, to be run as `<path> -c '<commands>; :'` (the `:` keeps
/// the shell there while its commands run, in place of becoming the last one).
///
/// A link and not a `#!` script, which is named after its interpreter on macOS (see
/// `iskra_os::process_name`).
pub fn program_named(dir: &Path, name: &str) -> PathBuf {
    let bash = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .map(|dir| dir.join("bash"))
        .find(|candidate| candidate.is_file())
        .unwrap_or_else(|| panic!("the tests need `bash` on PATH"));
    let link = dir.join(name);
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(&bash, &link)
        .unwrap_or_else(|e| panic!("link {} to {}: {e}", link.display(), bash.display()));
    link
}

/// Call `probe` every 10 ms until it returns `Some`, panicking with `what` after
/// [`WAIT_TIMEOUT`]. `what` completes the sentence "timed out waiting for …".
pub fn wait_until<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    loop {
        if let Some(found) = probe() {
            return found;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The text of the rows carried by one frame update, one line per row.
pub fn frame_text(update: &WireFrameUpdate) -> String {
    let mut s = String::new();
    for (_, runs) in RowBlobIter::new(&update.rows_blob) {
        for run in runs {
            match run {
                BorrowedRun::SingleAscii { byte, .. } => s.push(byte as char),
                BorrowedRun::AsciiSpan { bytes, .. } => {
                    for &b in bytes {
                        s.push(b as char);
                    }
                }
                BorrowedRun::Utf8Span { text, .. } => s.push_str(text),
                BorrowedRun::Cell { text, .. } if !text.is_empty() => s.push_str(text),
                _ => {}
            }
        }
        s.push('\n');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drop_stops_the_server_and_removes_its_directory() {
        let srv = TestServer::start_with_config("[theme]\nname = \"nord\"\n");
        let other = TestServer::start();
        assert_ne!(srv.socket(), other.socket());
        assert!(srv.config_path().is_file());

        let mut ctl = srv.connect();
        write_frame_blocking(&mut ctl, &ClientMsg::ListSessions).unwrap();
        assert!(matches!(
            read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap(),
            Some(ServerMsg::Sessions(_))
        ));

        let (dir, socket) = (srv.dir().to_path_buf(), srv.socket().to_path_buf());
        drop(srv);
        assert!(!dir.exists());
        assert!(UnixStream::connect(&socket).is_err());
        // The server is gone, so the client sees end of stream rather than a timeout.
        assert_eq!(read_frame_blocking::<_, ServerMsg>(&mut ctl).unwrap(), None);
        // Its neighbour is unaffected.
        drop(other.connect());
    }
}
