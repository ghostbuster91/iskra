//! Linux pseudo-terminal (PTY) lifecycle management owned by `iskra-server`.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::ffi::{CString, OsString};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::ptr;
use std::rc::Rc;
use std::time::{Duration, Instant};

use iskra_proto::log_line;

/// Upper bound on buffered writes queued for a single PTY whose foreground process is not
/// draining stdin. Prevents unbounded daemon memory growth from repeated large `Paste`/`SendText`.
/// The longest paste, with room for the marks around it.
const MAX_PENDING_WRITE_BYTES: usize = iskra_proto::MAX_PASTE_BYTES + 1024;

/// How long a program may read nothing before its input waits for the daemon's ordinary turns.
const QUICK_FLUSH_FOR: Duration = Duration::from_millis(250);

pub struct PtySpawnConfig<'a> {
    pub cols: u16,
    pub rows: u16,
    pub pixel_w: u16,
    pub pixel_h: u16,
    pub program: Option<&'a str>,
    pub args: &'a [String],
    pub cwd: Option<&'a str>,
    /// Where to start when `cwd` cannot be entered, best first. The child says so in the pane.
    pub or_cwd: &'a [String],
    pub extra_env: &'a [(&'a str, String)],
    /// `program` is a shell somebody configured: when it cannot be run, `$SHELL` or `/bin/sh` runs
    /// in its place, so that there is a terminal to repair the setting in.
    pub is_shell: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PtyExitStatus {
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
}

pub struct Pty {
    master: Rc<OwnedFd>,
    child_pid: libc::pid_t,
    /// File name of the program the child was started as.
    program_name: String,
    pending_write: Vec<u8>,
    pending_write_offset: usize,
    /// Since when the terminal takes none of `pending_write`.
    refused_since: Option<Instant>,
    exit_status: Option<PtyExitStatus>,
    reap_handed_off: bool,
    /// Set until the child is seen to have run its program; see [`Pty::starting_cwd`].
    starting: Cell<Option<Starting>>,
}

/// A child that was told where to start and may still be between `fork` and `exec`.
struct Starting {
    /// Read end of a close-on-exec pipe whose write end only the child holds: it reads as
    /// "would block" until the child runs its program (or dies), and as end of file after.
    exec_pipe: OwnedFd,
    /// The directory the child was told to start in.
    cwd: Option<String>,
    program: String,
}

/// What a child writes to [`Starting::exec_pipe`]: it could not go to its directory.
const NO_CWD: u8 = 0;
/// It could not run its program.
const NO_EXEC: u8 = 1;

impl Pty {
    pub fn spawn(cfg: &PtySpawnConfig<'_>) -> io::Result<Self> {
        let mut master_fd: libc::c_int = -1;
        let mut slave_fd: libc::c_int = -1;
        let mut ws = libc::winsize {
            ws_row: cfg.rows.max(1),
            ws_col: cfg.cols.max(1),
            ws_xpixel: cfg.pixel_w,
            ws_ypixel: cfg.pixel_h,
        };

        let rc = unsafe {
            libc::openpty(
                &mut master_fd,
                &mut slave_fd,
                ptr::null_mut(),
                // Mutable on macOS, const on Linux; neither writes through them.
                ptr::null_mut(),
                &raw mut ws,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }

        // Configure standard UTF-8 terminal line-discipline flags (`IUTF8`, `ECHOK`, `IMAXBEL`)
        // that `openpty(..., NULL, ...)` leaves unset on Linux.
        // Technique credited to `btmux` (<https://github.com/btmux-dev/btmux>, `src/pty/unix.rs`).
        configure_termios(master_fd);

        let default_shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
        let program = cfg.program.unwrap_or(&default_shell);
        let program_name = program.rsplit('/').next().unwrap_or(program).to_string();
        let prog_c = CString::new(program).unwrap_or_else(|_| c"/bin/sh".to_owned());
        let mut argv_c: Vec<CString> = Vec::with_capacity(1 + cfg.args.len());
        argv_c.push(prog_c.clone());
        for a in cfg.args {
            if let Ok(c) = CString::new(a.as_str()) {
                argv_c.push(c);
            }
        }
        let mut argv_ptrs: Vec<*const libc::c_char> = argv_c.iter().map(|s| s.as_ptr()).collect();
        argv_ptrs.push(ptr::null());

        let not_run = NotRun::new(program);
        let fallbacks: Vec<CString> = if cfg.is_shell {
            [default_shell.as_str(), "/bin/sh"]
                .into_iter()
                .filter(|shell| *shell != program)
                .filter_map(|shell| CString::new(shell).ok())
                .collect()
        } else {
            Vec::new()
        };

        let cwd_c = cfg.cwd.and_then(|d| CString::new(d).ok());
        // Tried by the child, which may wait for a file system that hangs; the daemon must not.
        let or_cwd: Vec<(CString, Vec<u8>)> = cfg
            .or_cwd
            .iter()
            .filter(|dir| Some(dir.as_str()) != cfg.cwd)
            .filter_map(|dir| Some((CString::new(dir.as_str()).ok()?, no_cwd_line(cfg.cwd?, dir))))
            .collect();
        // Lets the parent tell a child that has not reached `chdir` and `exec` yet from one that
        // has (`starting_cwd`). Without it the pane keeps working; only that answer is missing.
        let exec_pipe = exec_pipe();
        let exec_w = exec_pipe.as_ref().map_or(-1, |(_, w)| w.as_raw_fd());
        // Build the complete child environment in the parent BEFORE `fork()` so the post-fork
        // child never allocates or acquires glibc env/malloc locks (which would deadlock when
        // background threads such as `iskra-editor-open` or `TestServer` exist).
        let env_map = pane_env(std::env::vars_os(), cfg.extra_env);
        let mut env_c: Vec<CString> = Vec::with_capacity(env_map.len());
        for (k, v) in env_map {
            let mut entry = Vec::with_capacity(k.len() + 1 + v.len());
            entry.extend_from_slice(k.as_bytes());
            entry.push(b'=');
            entry.extend_from_slice(v.as_bytes());
            if let Ok(c) = CString::new(entry) {
                env_c.push(c);
            }
        }
        let mut envp_ptrs: Vec<*const libc::c_char> = env_c.iter().map(|s| s.as_ptr()).collect();
        envp_ptrs.push(ptr::null());

        let pid = unsafe { libc::fork() };
        if pid < 0 {
            unsafe {
                libc::close(master_fd);
                libc::close(slave_fd);
            }
            return Err(io::Error::last_os_error());
        }

        if pid == 0 {
            unsafe {
                libc::close(master_fd);
                libc::setsid();
                libc::ioctl(slave_fd, libc::TIOCSCTTY as _, 0);
                libc::dup2(slave_fd, libc::STDIN_FILENO);
                libc::dup2(slave_fd, libc::STDOUT_FILENO);
                libc::dup2(slave_fd, libc::STDERR_FILENO);
                if slave_fd > libc::STDERR_FILENO {
                    libc::close(slave_fd);
                }

                libc::signal(libc::SIGINT, libc::SIG_DFL);
                libc::signal(libc::SIGQUIT, libc::SIG_DFL);
                libc::signal(libc::SIGTERM, libc::SIG_DFL);
                libc::signal(libc::SIGHUP, libc::SIG_DFL);
                libc::signal(libc::SIGPIPE, libc::SIG_DFL);
                libc::signal(libc::SIGTSTP, libc::SIG_DFL);
                libc::signal(libc::SIGTTIN, libc::SIG_DFL);
                libc::signal(libc::SIGTTOU, libc::SIG_DFL);
                libc::signal(libc::SIGCHLD, libc::SIG_DFL);

                if let Some(ref dir) = cwd_c
                    && libc::chdir(dir.as_ptr()) != 0
                {
                    // It starts somewhere else after all; a byte says so.
                    if exec_w >= 0 {
                        libc::write(exec_w, [NO_CWD].as_ptr().cast(), 1);
                    }
                    for (dir, line) in &or_cwd {
                        if libc::chdir(dir.as_ptr()) == 0 {
                            libc::write(libc::STDERR_FILENO, line.as_ptr().cast(), line.len());
                            break;
                        }
                    }
                }

                exec_with_env(prog_c.as_ptr(), argv_ptrs.as_ptr(), envp_ptrs.as_ptr());
                let line = not_run.line(io::Error::last_os_error().raw_os_error().unwrap_or(0));
                libc::write(libc::STDERR_FILENO, line.as_ptr().cast(), line.len());
                if exec_w >= 0 {
                    libc::write(exec_w, [NO_EXEC].as_ptr().cast(), 1);
                }
                for shell in &fallbacks {
                    let argv = [shell.as_ptr(), ptr::null()];
                    exec_with_env(shell.as_ptr(), argv.as_ptr(), envp_ptrs.as_ptr());
                }
                libc::_exit(127);
            }
        }

        unsafe {
            libc::close(slave_fd);
            let flags = libc::fcntl(master_fd, libc::F_GETFL);
            if flags >= 0 {
                libc::fcntl(master_fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            }
            let fd_flags = libc::fcntl(master_fd, libc::F_GETFD);
            if fd_flags >= 0 {
                libc::fcntl(master_fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
            }
        }

        let master = Rc::new(unsafe { OwnedFd::from_raw_fd(master_fd) });
        // Dropping the write end here leaves the child's copy as the only one.
        let starting = exec_pipe.map(|(exec_pipe, _write_end)| Starting {
            exec_pipe,
            cwd: cfg
                .cwd
                .filter(|c| std::path::Path::new(c).is_absolute())
                .map(str::to_string),
            program: program.to_string(),
        });
        Ok(Self {
            master,
            child_pid: pid,
            program_name,
            pending_write: Vec::new(),
            pending_write_offset: 0,
            refused_since: None,
            exit_status: None,
            reap_handed_off: false,
            starting: Cell::new(starting),
        })
    }

    /// The directory the child was told to start in, while it has not run its program yet.
    ///
    /// Between `fork` and `exec` the child is still a copy of the daemon in the daemon's own
    /// directory, and `/proc/<pid>/cwd` says so. A client that asks about a pane it has just
    /// created would be told the daemon's directory. One non-blocking `read`, and nothing once
    /// the child has been seen past `exec`.
    pub fn starting_cwd(&self) -> Option<String> {
        let mut starting = self.starting.take()?;
        let mut told = [0u8; 2];
        let n = unsafe {
            libc::read(
                starting.exec_pipe.as_raw_fd(),
                told.as_mut_ptr().cast(),
                told.len(),
            )
        };
        let told = &told[..usize::try_from(n).unwrap_or(0)];
        if told.contains(&NO_EXEC) {
            log_line!("[iskra-server] cannot run `{}`", starting.program);
        }
        let waiting = n < 0
            && matches!(
                io::Error::last_os_error().kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            );
        if !waiting {
            if told == [NO_CWD] {
                // It is somewhere else, and has not run its program yet.
                starting.cwd = None;
                self.starting.set(Some(starting));
            }
            // End of file: the program runs (or the child is gone), so `/proc` is right now.
            return None;
        }
        let cwd = starting.cwd.clone();
        self.starting.set(Some(starting));
        cwd
    }

    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.master.as_fd()
    }

    pub fn master_fd(&self) -> Rc<OwnedFd> {
        Rc::clone(&self.master)
    }

    /// Send `SIGHUP` to an unreaped child and attempt one immediate `WNOHANG` reap.
    /// Returns `Some(pid)` if the child has not yet been reaped so the caller can track and reap
    /// it asynchronously without leaking a zombie.
    pub fn terminate_and_take_unreaped_pid(&mut self) -> Option<libc::pid_t> {
        if self.exit_status.is_some() || self.reap_handed_off {
            return None;
        }
        self.reap_handed_off = true;
        unsafe {
            libc::kill(self.child_pid, libc::SIGHUP);
            let mut status: libc::c_int = 0;
            let r = libc::waitpid(self.child_pid, &mut status, libc::WNOHANG);
            if r == 0 {
                return Some(self.child_pid);
            }
        }
        None
    }

    pub fn resize(&self, cols: u16, rows: u16, pixel_w: u16, pixel_h: u16) {
        let ws = libc::winsize {
            ws_row: rows.max(1),
            ws_col: cols.max(1),
            ws_xpixel: pixel_w,
            ws_ypixel: pixel_h,
        };
        unsafe {
            libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ as _, &ws);
        }
    }

    /// Read up to `max` bytes with a single non-blocking `read(2)` straight into `out`'s spare
    /// capacity (no intermediate stack buffer). `Ok(Some(0))` = would block, `Ok(None)` = EOF.
    pub fn read_chunk(&self, out: &mut Vec<u8>, max: usize) -> io::Result<Option<usize>> {
        out.clear();
        out.reserve(max);
        loop {
            let spare = out.spare_capacity_mut();
            let n = unsafe {
                libc::read(
                    self.master.as_raw_fd(),
                    spare.as_mut_ptr().cast(),
                    spare.len().min(max),
                )
            };
            if n > 0 {
                // SAFETY: the kernel initialized the first `n` bytes of the spare capacity.
                unsafe { out.set_len(n as usize) };
                return Ok(Some(n as usize));
            }
            if n == 0 {
                return Ok(None);
            }
            let err = io::Error::last_os_error();
            match err.kind() {
                io::ErrorKind::WouldBlock => return Ok(Some(0)),
                io::ErrorKind::Interrupted => continue,
                _ if err.raw_os_error() == Some(libc::EIO) => return Ok(None),
                _ => return Err(err),
            }
        }
    }

    /// Queue bytes to write to the PTY master. Returns `false`, with none of them written, if the
    /// pending write buffer would exceed [`MAX_PENDING_WRITE_BYTES`] even after attempting a
    /// non-blocking flush.
    pub fn queue_write(&mut self, data: &[u8]) -> bool {
        if data.is_empty() {
            return true;
        }
        if data.len() > MAX_PENDING_WRITE_BYTES {
            return false;
        }
        // Fast path: when no bytes are buffered, write directly to the PTY fd without allocating
        // or copying into `pending_write`.
        if self.pending_write_offset >= self.pending_write.len() {
            let mut off = 0usize;
            while off < data.len() {
                let n = unsafe {
                    libc::write(
                        self.master.as_raw_fd(),
                        data[off..].as_ptr().cast(),
                        data.len() - off,
                    )
                };
                if n > 0 {
                    off += n as usize;
                } else if n == 0 {
                    break;
                } else {
                    let err = io::Error::last_os_error();
                    match err.kind() {
                        io::ErrorKind::WouldBlock => break,
                        io::ErrorKind::Interrupted => continue,
                        _ => return true,
                    }
                }
            }
            if off >= data.len() {
                return true;
            }
            self.pending_write.clear();
            self.pending_write_offset = 0;
            self.refused_since = None;
            self.pending_write.extend_from_slice(&data[off..]);
            return true;
        }

        let unread = self.pending_write.len() - self.pending_write_offset;
        if unread.saturating_add(data.len()) > MAX_PENDING_WRITE_BYTES {
            let _ = self.flush_writes();
            let unread = self.pending_write.len() - self.pending_write_offset;
            if unread.saturating_add(data.len()) > MAX_PENDING_WRITE_BYTES {
                return false;
            }
        }
        self.pending_write.extend_from_slice(data);
        let _ = self.flush_writes();
        true
    }

    pub fn has_pending_writes(&self) -> bool {
        self.pending_write_offset < self.pending_write.len()
    }

    /// Whether the rest of the input is worth another try within a millisecond: a program that
    /// reads makes room all the time, one that is stopped or hangs may not for hours.
    pub fn wants_quick_flush(&self, now: Instant) -> bool {
        self.has_pending_writes()
            && self
                .refused_since
                .is_none_or(|since| now.duration_since(since) < QUICK_FLUSH_FOR)
    }

    pub fn flush_writes(&mut self) -> io::Result<()> {
        let written_before = self.pending_write_offset;
        while self.pending_write_offset < self.pending_write.len() {
            let slice = &self.pending_write[self.pending_write_offset..];
            let n =
                unsafe { libc::write(self.master.as_raw_fd(), slice.as_ptr().cast(), slice.len()) };
            if n > 0 {
                self.pending_write_offset += n as usize;
            } else if n == 0 {
                break;
            } else {
                let err = io::Error::last_os_error();
                match err.kind() {
                    io::ErrorKind::WouldBlock => break,
                    io::ErrorKind::Interrupted => continue,
                    _ => return Err(err),
                }
            }
        }
        if self.pending_write_offset > written_before {
            self.refused_since = None;
        } else if self.has_pending_writes() {
            self.refused_since.get_or_insert_with(Instant::now);
        }
        if self.pending_write_offset >= self.pending_write.len() {
            self.pending_write.clear();
            self.pending_write_offset = 0;
            if self.pending_write.capacity() > 256 * 1024 {
                self.pending_write.shrink_to(64 * 1024);
            }
        } else if self.pending_write_offset > 64 * 1024 {
            self.pending_write.drain(..self.pending_write_offset);
            self.pending_write_offset = 0;
        }
        Ok(())
    }

    pub fn try_reap(&mut self) -> Option<PtyExitStatus> {
        if let Some(st) = self.exit_status {
            return Some(st);
        }
        // Closes the start pipe of a pane whose directory nobody asks for, and logs a program
        // that could not be run.
        let _ = self.starting_cwd();
        let mut status: libc::c_int = 0;
        let res = unsafe { libc::waitpid(self.child_pid, &mut status, libc::WNOHANG) };
        if res == self.child_pid {
            let parsed = if libc::WIFEXITED(status) {
                PtyExitStatus {
                    exit_code: Some(libc::WEXITSTATUS(status)),
                    signal: None,
                }
            } else if libc::WIFSIGNALED(status) {
                PtyExitStatus {
                    exit_code: None,
                    signal: Some(libc::WTERMSIG(status)),
                }
            } else {
                PtyExitStatus {
                    exit_code: None,
                    signal: None,
                }
            };
            self.exit_status = Some(parsed);
            Some(parsed)
        } else {
            None
        }
    }

    /// The exit status of a child that has closed its terminal. It becomes available moments
    /// after that, so this waits for it, up to 20 ms: a program can also close its terminal and
    /// go on.
    pub fn reap_soon(&mut self) -> Option<PtyExitStatus> {
        const TRIES: u32 = 200;
        for _ in 0..TRIES {
            if let Some(status) = self.try_reap() {
                return Some(status);
            }
            std::thread::sleep(std::time::Duration::from_micros(100));
        }
        None
    }

    pub fn child_exited(&mut self) -> bool {
        self.try_reap().is_some()
    }

    /// Process group currently in the terminal's foreground (`tcgetpgrp`), if any.
    pub fn foreground_pgid(&self) -> Option<i32> {
        let pgid = unsafe { libc::tcgetpgrp(self.master.as_raw_fd()) };
        (pgid > 0).then_some(pgid)
    }

    /// File name of the program the initial child was started as (`zsh` for `/usr/bin/zsh`).
    pub fn program_name(&self) -> &str {
        &self.program_name
    }

    /// PID of the initial child process spawned inside this PTY.
    pub fn child_pid(&self) -> libc::pid_t {
        self.child_pid
    }

    /// Best-effort current working directory of the foreground process group (or shell child)
    /// as the OS reports it, used to inherit CWD on split/new-tab when OSC 7 is absent.
    /// Does not call `stat(2)`/`is_dir()` so stale NFS/FUSE mounts can never stall the event loop.
    pub fn current_cwd(&self) -> Option<String> {
        if let Some(cwd) = self.starting_cwd() {
            return Some(cwd);
        }
        let fg_pgrp = unsafe { libc::tcgetpgrp(self.master.as_raw_fd()) };
        [fg_pgrp, self.child_pid]
            .into_iter()
            .filter_map(|pid| u32::try_from(pid).ok())
            .filter_map(iskra_os::process_cwd)
            .find(|path| path.is_absolute())
            .map(|path| path.to_string_lossy().into_owned())
    }

    /// Best-effort foreground process name as the OS reports it (queried lazily for
    /// layout/overview snapshots, never on the hot PTY/render path).
    pub fn foreground_process(&self) -> Option<String> {
        [self.foreground_leader(), self.first_process()]
            .into_iter()
            .flatten()
            .find_map(iskra_os::process_name)
    }

    fn foreground_leader(&self) -> Option<u32> {
        self.foreground_pgid().and_then(|pid| pid.try_into().ok())
    }

    fn first_process(&self) -> Option<u32> {
        u32::try_from(self.child_pid).ok().filter(|pid| *pid > 0)
    }

    /// Whether a program in the terminal's foreground has a name that `wanted` takes. More than
    /// the leader of its process group is there when `git` runs an editor, and the leader may be
    /// gone from `cmd | nvim -`.
    pub fn runs_in_foreground(&self, wanted: impl Fn(&str) -> bool) -> bool {
        /// Enough for an editor below a few wrappers, and quick to look through.
        const MAX_LOOKED_AT: usize = 200;
        if self.foreground_process().is_some_and(|name| wanted(&name)) {
            return true;
        }
        let (Some(group), Some(first)) = (self.foreground_leader(), self.first_process()) else {
            return false;
        };
        if group == first {
            // The shell, at its prompt.
            return false;
        }
        let mut found = vec![first];
        let mut at = 0;
        while let Some(&pid) = found.get(at).filter(|_| at < MAX_LOOKED_AT) {
            at += 1;
            if iskra_os::process_stat(pid).is_some_and(|p| p.group == group)
                && iskra_os::process_name(pid).is_some_and(|name| wanted(&name))
            {
                return true;
            }
            found.extend(iskra_os::child_pids(pid));
        }
        false
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        if self.exit_status.is_none() && !self.reap_handed_off {
            unsafe {
                libc::kill(self.child_pid, libc::SIGHUP);
                let mut status: libc::c_int = 0;
                libc::waitpid(self.child_pid, &mut status, libc::WNOHANG);
            }
        }
    }
}

/// Variables that describe the terminal, multiplexer, editor or agent a program runs in. The
/// daemon has those of wherever it was started from, which say nothing about its panes.
const OF_THE_LAUNCHER: &[&str] = &[
    "ALACRITTY_LOG",
    "ALACRITTY_SOCKET",
    "ALACRITTY_WINDOW_ID",
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_SSE_PORT",
    "GHOSTTY_BIN_DIR",
    "GHOSTTY_RESOURCES_DIR",
    "GHOSTTY_SHELL_FEATURES",
    "GNOME_TERMINAL_SCREEN",
    "GNOME_TERMINAL_SERVICE",
    "INSIDE_EMACS",
    "ISKRA_PANE",
    "ISKRA_RESUME",
    "ISKRA_SESSION",
    "ISKRA_SOURCE_PANE",
    "ISKRA_TAB",
    "KITTY_INSTALLATION_DIR",
    "KITTY_LISTEN_ON",
    "KITTY_PID",
    "KITTY_PUBLIC_KEY",
    "KITTY_WINDOW_ID",
    "KONSOLE_DBUS_SERVICE",
    "KONSOLE_DBUS_SESSION",
    "KONSOLE_DBUS_WINDOW",
    "KONSOLE_VERSION",
    "NVIM",
    "NVIM_LISTEN_ADDRESS",
    "STY",
    "TERMINAL_EMULATOR",
    "TERM_SESSION_ID",
    "TMUX",
    "TMUX_PANE",
    "VTE_VERSION",
    "WEZTERM_PANE",
    "WEZTERM_UNIX_SOCKET",
    "WINDOWID",
    "WT_SESSION",
    "ZELLIJ",
    "ZELLIJ_PANE_ID",
    "ZELLIJ_SESSION_NAME",
    "ZSH_TMUX_AUTOSTART",
];

/// The environment of a pane's program: the daemon's without [`OF_THE_LAUNCHER`], what iskra says
/// about itself, then `added`.
fn pane_env(
    inherited: impl Iterator<Item = (OsString, OsString)>,
    added: &[(&str, String)],
) -> BTreeMap<OsString, OsString> {
    let own = [
        ("TERM", "xterm-256color"),
        ("COLORTERM", "truecolor"),
        ("TERM_PROGRAM", "iskra"),
        ("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION")),
    ];
    let added = added.iter().map(|(k, v)| (*k, v.as_str()));
    inherited
        .filter(|(name, _)| !OF_THE_LAUNCHER.iter().any(|of| name == of))
        .chain(
            own.into_iter()
                .chain(added)
                .map(|(k, v)| (OsString::from(k), OsString::from(v))),
        )
        .collect()
}

/// What the pane says when it starts in `instead`.
fn no_cwd_line(cwd: &str, instead: &str) -> Vec<u8> {
    let shown = |dir: &str| dir.replace(char::is_control, "?");
    format!(
        "iskra: cannot go to `{}`, starting in `{}`\n",
        shown(cwd),
        shown(instead)
    )
    .into_bytes()
}

/// What the pane says when `program` could not be run, for an error number the child sees. Made
/// before `fork`: the child must not allocate.
struct NotRun {
    missing: Vec<u8>,
    denied: Vec<u8>,
    other: Vec<u8>,
}

impl NotRun {
    fn new(program: &str) -> Self {
        let line = |why: &str| format!("iskra: cannot run `{program}`: {why}\n").into_bytes();
        Self {
            missing: line("no such program"),
            denied: line("permission denied"),
            other: line("it is not a program this system can run"),
        }
    }

    fn line(&self, errno: libc::c_int) -> &[u8] {
        match errno {
            libc::ENOENT | libc::ENOTDIR => &self.missing,
            libc::EACCES | libc::EPERM => &self.denied,
            _ => &self.other,
        }
    }
}

/// `execvpe`: replace this process with `prog` (looked up on `PATH`), given `envp` as its whole
/// environment. Returns only on failure. Called between `fork` and `exec`, so it must not
/// allocate.
///
/// # Safety
/// `prog` is a NUL-terminated string, and `argv` and `envp` are NULL-terminated arrays of such
/// strings, all alive for the call.
#[cfg(target_os = "linux")]
unsafe fn exec_with_env(
    prog: *const libc::c_char,
    argv: *const *const libc::c_char,
    envp: *const *const libc::c_char,
) {
    unsafe { libc::execvpe(prog, argv, envp) };
}

/// macOS has no `execvpe`: point `environ` at `envp` and let `execvp` hand it on. The child is
/// about to be replaced, so nothing else sees the swap.
///
/// # Safety
/// As above.
#[cfg(target_os = "macos")]
unsafe fn exec_with_env(
    prog: *const libc::c_char,
    argv: *const *const libc::c_char,
    envp: *const *const libc::c_char,
) {
    unsafe {
        *libc::_NSGetEnviron() = envp.cast_mut().cast();
        libc::execvp(prog, argv);
    }
}

/// A non-blocking, close-on-exec pipe as (read end, write end).
fn exec_pipe() -> Option<(OwnedFd, OwnedFd)> {
    iskra_os::nonblocking_pipe().ok()
}

/// Enable `IUTF8`, `ECHOK`, and `IMAXBEL` on a newly opened PTY master so UTF-8 backspace and
/// shells such as `fish` behave properly. Credited to `btmux` (<https://github.com/btmux-dev/btmux>).
fn configure_termios(fd: libc::c_int) {
    unsafe {
        let mut attrs: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut attrs) == 0 {
            attrs.c_iflag |= libc::IUTF8 | libc::IMAXBEL;
            attrs.c_lflag |= libc::ECHOK;
            libc::tcsetattr(fd, libc::TCSANOW, &attrs);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start(program: &str, is_shell: bool) -> Pty {
        start_in(program, is_shell, None, &[])
    }

    fn start_in(program: &str, is_shell: bool, cwd: Option<&str>, or_cwd: &[String]) -> Pty {
        Pty::spawn(&PtySpawnConfig {
            cols: 80,
            rows: 24,
            pixel_w: 0,
            pixel_h: 0,
            program: Some(program),
            args: &[],
            cwd,
            or_cwd,
            extra_env: &[],
            is_shell,
        })
        .expect("a pty")
    }

    /// Read what the pane shows until `done` says so.
    fn read_until(pty: &mut Pty, what: &str, mut done: impl FnMut(&mut Pty, &str) -> bool) {
        let since = Instant::now();
        let mut shown = Vec::new();
        loop {
            let mut buf = [0u8; 4096];
            let n = unsafe {
                libc::read(
                    pty.master_fd().as_raw_fd(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                )
            };
            shown.extend_from_slice(&buf[..usize::try_from(n).unwrap_or(0)]);
            let text = String::from_utf8_lossy(&shown).into_owned();
            if done(pty, &text) {
                return;
            }
            assert!(
                since.elapsed() < Duration::from_secs(10),
                "waiting for {what}: {text:?}"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn a_command_that_cannot_run_says_so_and_ends_with_127() {
        let mut pty = start("/no/such/program", false);
        read_until(&mut pty, "the reason", |_, text| {
            text.contains("cannot run `/no/such/program`: no such program")
        });
        read_until(&mut pty, "its end", |pty, _| pty.child_exited());
        assert_eq!(pty.try_reap().and_then(|st| st.exit_code), Some(127));
    }

    #[test]
    fn a_pane_whose_directory_is_gone_starts_in_the_next_best_one_and_says_so() {
        let next = std::env::temp_dir().canonicalize().expect("a directory");
        let next = next.to_string_lossy().into_owned();
        let or_cwd = ["/no/such/either".to_string(), next.clone()];
        let mut pty = start_in("pwd", false, Some("/no/such/dir"), &or_cwd);
        let said = format!("cannot go to `/no/such/dir`, starting in `{next}`\r\n{next}\r\n");
        read_until(&mut pty, "the reason and the directory", |_, text| {
            text.contains(&said)
        });
    }

    #[test]
    fn input_nobody_reads_is_not_tried_again_every_millisecond() {
        let mut pty = Pty::spawn(&PtySpawnConfig {
            cols: 80,
            rows: 24,
            pixel_w: 0,
            pixel_h: 0,
            program: Some("/bin/sh"),
            args: &[
                "-c".to_string(),
                "stty raw -echo; echo ready; exec cat >/dev/null".to_string(),
            ],
            cwd: None,
            or_cwd: &[],
            extra_env: &[],
            is_shell: false,
        })
        .expect("a pty");
        read_until(&mut pty, "the program to start", |_, shown| {
            shown.contains("ready")
        });
        // SAFETY: a child of this test, not reaped before the pty is dropped.
        let signal = |pty: &Pty, signal| unsafe { libc::kill(pty.child_pid, signal) };
        signal(&pty, libc::SIGSTOP);
        assert!(pty.queue_write(&vec![b'x'; 512 * 1024]));
        let later = |pty: &Pty| pty.wants_quick_flush(Instant::now() + Duration::from_secs(1));
        crate::testing::wait_until("the terminal to be full", || {
            pty.flush_writes().expect("write");
            (!later(&pty)).then_some(())
        });
        assert!(pty.has_pending_writes());

        signal(&pty, libc::SIGCONT);
        let mut quick_again = false;
        // As often as the server tries: macOS takes 1 KiB at a time.
        let deadline = Instant::now() + crate::testing::WAIT_TIMEOUT;
        while pty.has_pending_writes() {
            assert!(Instant::now() < deadline, "the program did not read it all");
            std::thread::sleep(Duration::from_millis(1));
            pty.flush_writes().expect("write");
            quick_again |= later(&pty);
        }
        assert!(quick_again, "a program that reads again is served quickly");
    }

    #[test]
    fn another_shell_runs_when_the_configured_one_cannot() {
        let mut pty = start("/no/such/zsh -l", true);
        read_until(&mut pty, "the reason", |_, text| {
            text.contains("cannot run `/no/such/zsh -l`")
        });
        let pid = u32::try_from(pty.child_pid()).expect("a pid");
        let this = std::env::current_exe().expect("this test");
        read_until(&mut pty, "a shell", |pty, text| {
            assert!(!pty.child_exited(), "{text:?}");
            iskra_os::process_exe(pid).is_some_and(|exe| exe.path != this)
        });
    }

    #[test]
    fn a_pane_does_not_get_the_terminal_the_daemon_was_started_from() {
        let vars = |list: &[(&str, &str)]| -> Vec<(OsString, OsString)> {
            list.iter().map(|(k, v)| (k.into(), v.into())).collect()
        };
        let daemon = vars(&[
            ("HOME", "/home/u"),
            ("TERM", "tmux-256color"),
            ("TMUX", "/tmp/tmux-1000/default,1,0"),
            ("NVIM", "/run/nvim.1.0"),
            ("ISKRA_TAB", "7"),
        ]);
        let env = pane_env(daemon.into_iter(), &[("ISKRA_PANE", "3".to_string())]);
        let expected = vars(&[
            ("COLORTERM", "truecolor"),
            ("HOME", "/home/u"),
            ("ISKRA_PANE", "3"),
            ("TERM", "xterm-256color"),
            ("TERM_PROGRAM", "iskra"),
            ("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION")),
        ]);
        assert_eq!(env.into_iter().collect::<Vec<_>>(), expected);
    }
}
