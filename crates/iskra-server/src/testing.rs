//! In-process server fixture for tests and benchmarks: a real daemon (real PTYs, real socket) on
//! its own thread, in its own temporary directory, shut down when dropped.
//!
//! Compiled for this crate's tests and, for other crates, behind the `testing` feature.

use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use iskra_proto::framing::{read_frame_blocking, write_frame_blocking};
use iskra_proto::rows_blob::{BorrowedRun, RowBlobIter};
use iskra_proto::{ClientMsg, PROTOCOL_VERSION, PaneId, ServerMsg, WireFrameUpdate};

use crate::server::{ServerOptions, run_server_with_options};

/// How long [`TestServer::connect`] and [`wait_until`] wait before failing the test.
/// Long: with many tests at once a zsh that sets up its completion needs seconds to start.
pub const WAIT_TIMEOUT: Duration = Duration::from_secs(10);

static NEXT_SERVER: AtomicU64 = AtomicU64::new(0);
static NEXT_HOME: AtomicU64 = AtomicU64::new(0);

/// A home directory for the shells of a test, removed when dropped.
pub struct TestHome(PathBuf);

impl TestHome {
    /// A home holding `files`: paths below it, and their contents.
    pub fn with(files: &[(&str, &str)]) -> Self {
        let n = NEXT_HOME.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("iskra-home-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for (name, contents) in files {
            let path = dir.join(name);
            std::fs::create_dir_all(path.parent().expect("below home")).expect("create home");
            std::fs::write(&path, contents).expect("write startup file");
        }
        Self(dir)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A running `iskra-server` with `/bin/sh` panes and the default configuration.
///
/// Nothing is shared between two instances: each has its own directory holding the socket and
/// the config file, and looks for Neovim sockets and `~` there instead of in `$XDG_RUNTIME_DIR`
/// and `$HOME`. Dropping it stops the server, joins its thread (re-raising a panic from it) and
/// removes the directory.
pub struct TestServer {
    dir: PathBuf,
    socket: PathBuf,
    shell: String,
    config: Option<PathBuf>,
    shutdown: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl TestServer {
    /// Start a server with the default configuration.
    pub fn start() -> Self {
        Self::spawn(None, "/bin/sh")
    }

    /// Start a server whose panes run the real zsh with `toml` as the server's config file and
    /// `home` as the shell's `$HOME`, so that it reads no startup file (and writes no history) of
    /// whoever runs the test. Of the system's files only `/etc/zshenv` is read.
    pub fn start_with_zsh(home: &TestHome, toml: &str) -> Self {
        Self::spawn_with_zsh(home, ("config.toml", toml))
    }

    /// [`Self::start_with_zsh`] with an empty `config.lua`, as [`Self::start_with_lua_config`].
    pub fn start_with_zsh_and_lua_config(home: &TestHome) -> Self {
        Self::spawn_with_zsh(home, ("config.lua", "return {}"))
    }

    fn spawn_with_zsh(home: &TestHome, config: (&str, &str)) -> Self {
        let shell = home.path().join("bin/zsh");
        std::fs::create_dir_all(home.path().join("bin")).expect("create bin");
        write_script(
            &shell,
            &format!(
                "#!/bin/sh\nHOME='{}' exec zsh -o no_global_rcs \"$@\"\n",
                home.path().display()
            ),
        );
        Self::spawn(Some(config), shell.to_str().expect("UTF-8 temp dir"))
    }

    /// Start a server whose panes run `shell`.
    pub fn start_with_shell(shell: &Path) -> Self {
        Self::spawn(None, shell.to_str().expect("UTF-8 temp dir"))
    }

    /// Start a server whose config file ([`Self::config_path`]) holds `toml`.
    pub fn start_with_config(toml: &str) -> Self {
        Self::spawn(Some(("config.toml", toml)), "/bin/sh")
    }

    /// Start a server told to use a `config.lua` holding `lua`, as a daemon iskra-gui starts
    /// for a Lua user is. It never evaluates it: it starts with the defaults, and a client sends
    /// the settings (ADR-0022).
    pub fn start_with_lua_config(lua: &str) -> Self {
        Self::spawn(Some(("config.lua", lua)), "/bin/sh")
    }

    fn spawn(config: Option<(&str, &str)>, shell: &str) -> Self {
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

        let mut server = Self {
            dir,
            socket,
            shell: shell.to_string(),
            config: config_path,
            shutdown: Arc::default(),
            thread: None,
        };
        server.launch();
        server
    }

    fn launch(&mut self) {
        let options = {
            let (shell, config, dir) = (self.shell.clone(), self.config.clone(), self.dir.clone());
            let saved_sessions = self.saved_sessions_path();
            let history = self.history_path();
            move || ServerOptions {
                shell_override: Some(shell.clone()),
                config_path: config.clone(),
                runtime_dir: Some(dir.clone()),
                home: Some(dir.clone()),
                stderr_log: None,
                saved_sessions: Some(saved_sessions.clone()),
                history: Some(history.clone()),
            }
        };
        self.shutdown = Arc::new(AtomicBool::new(false));
        self.thread = Some(std::thread::spawn({
            let socket = self.socket.clone();
            let shutdown = self.shutdown.clone();
            move || {
                let deadline = Instant::now() + WAIT_TIMEOUT;
                loop {
                    match run_server_with_options(&socket, shutdown.clone(), options()) {
                        // After a restart: a pane that another test's server is starting in this
                        // process has a copy of the last server's lock until its `exec`.
                        Err(e)
                            if e.kind() == std::io::ErrorKind::AddrInUse
                                && Instant::now() < deadline =>
                        {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        ended => return ended.expect("run_server"),
                    }
                }
            }
        }));
        // CLI code under test connects once and does not wait for a server to come up.
        wait_until("server socket to accept connections", || {
            self.assert_running();
            UnixStream::connect(&self.socket).ok()
        });
    }

    /// Stop the server as `SIGTERM` does and wait for it to end, with its directory kept.
    pub fn shut_down(&mut self) {
        self.stop();
        if let Some(Err(panic)) = self.thread.take().map(JoinHandle::join) {
            std::panic::resume_unwind(panic);
        }
    }

    /// Stop the server and start another in the same directory, as after a reboot.
    pub fn restart(&mut self) {
        if self.thread.is_some() {
            self.shut_down();
        }
        self.launch();
    }

    /// Where the server saves its sessions.
    pub fn saved_sessions_path(&self) -> PathBuf {
        let file = iskra_proto::daemons::saved_sessions_file_name(&self.socket);
        self.dir.join("sessions").join(file)
    }

    /// The database the server keeps the history of shell commands in.
    pub fn history_path(&self) -> PathBuf {
        self.dir.join("history.db")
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

    /// Poll `CapturePane` until the pane's viewport contains `needle`; returns that capture. A
    /// capture has one line per row, so `needle` (a long temp path) may go on in the next one.
    pub fn wait_capture_contains(&self, pane: PaneId, needle: &str) -> String {
        let mut ctl = self.connect();
        wait_until(&format!("pane {} to show {needle:?}", pane.0), || {
            write_frame_blocking(&mut ctl, &ClientMsg::CapturePane { pane, lines: None })
                .expect("send CapturePane");
            match read_frame_blocking::<_, ServerMsg>(&mut ctl) {
                Ok(Some(ServerMsg::CapturedText { text, .. }))
                    if text.contains(needle) || text.replace('\n', "").contains(needle) =>
                {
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

/// Make `path` an executable script of `text`. A process of its own writes it: a child that another
/// test forks at that moment inherits the files this process has open, and Linux does not run a
/// program that is open for writing.
pub fn write_script(path: &Path, text: &str) {
    let written = Command::new("/bin/sh")
        .args(["-c", r#"printf %s "$2" > "$1" && chmod 755 "$1""#, "sh"])
        .arg(path)
        .arg(text)
        .status();
    assert!(
        written.as_ref().is_ok_and(|s| s.success()),
        "cannot write {}: {written:?}",
        path.display()
    );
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
