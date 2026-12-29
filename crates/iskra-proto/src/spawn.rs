//! Detached startup of `iskra-server` inside its own transient systemd user scope (ADR-0033).
//!
//! POSIX `setsid()` / `process_group(0)` detaches `iskra-server` from a launcher's terminal and
//! job-control signals, but leaves it in the launcher's cgroup — typically `iskra-gui`'s desktop
//! app scope or `org.gnome.Shell@wayland.service`. Services and desktop app scopes under the
//! systemd user manager commonly carry `OOMPolicy=stop`, so a single OOM kill in one pane tears
//! down the server, every other session, and potentially the desktop shell itself.
//!
//! When the launcher runs under the systemd user manager (or lingering is enabled for the user),
//! [`SpawnServer`] starts `iskra-server` through `systemd-run --user --scope` in `app.slice` with
//! `OOMPolicy=continue` and `--collect`. Because `--scope` moves the process in-place and `exec`s
//! `iskra-server` directly, the daemon keeps the caller's environment, working directory,
//! session/process group, and redirected `stderr` log file (ADR-0021).
//!
//! A launcher outside the user manager without lingering, such as an SSH login in its
//! `session-*.scope`, spawns the server directly. Without lingering the user manager stops soon
//! after the last logout and would take the daemon with it, while the login's scope outlives
//! logout (unless `KillUserProcesses=yes`) and has `OOMPolicy=continue`. With lingering enabled,
//! moving the daemon into a user scope lets it survive `KillUserProcesses=yes` on SSH logout.
//!
//! When systemd is absent, disabled (`ISKRA_NO_SYSTEMD=1`), or `systemd-run`
//! fails before `iskra-server` listens (for example inside a sandbox or minimal SSH session), it
//! spawns `iskra-server` directly. A failure, unlike the other two, is noted in the server log.

use std::ffi::{CStr, OsString};
use std::fmt;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use crate::logs;

/// Set to any value other than `0` / `false` (or empty) to skip `systemd-run --user --scope` and
/// spawn `iskra-server` directly.
pub const ENV_NO_SYSTEMD: &str = "ISKRA_NO_SYSTEMD";

/// Monotonic sequence mixed into transient scope names so concurrent or rapid restarts from the
/// same process never collide on a systemd unit name.
static UNIT_SEQ: AtomicU64 = AtomicU64::new(1);

/// Sanitized socket stem used in transient scope unit names and descriptions.
fn sanitize_stem(socket_path: &Path) -> String {
    const MAX_LEN: usize = 48;
    let raw = socket_path
        .file_stem()
        .map(|s| s.to_string_lossy())
        .unwrap_or_default();
    let mut out = String::with_capacity(raw.len().min(MAX_LEN));
    for ch in raw.chars() {
        let mapped = if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            ch
        } else {
            '_'
        };
        out.push(mapped);
        if out.len() >= MAX_LEN {
            break;
        }
    }
    let trimmed = out.trim_matches(|c| matches!(c, '-' | '_' | '.'));
    if trimmed.is_empty() {
        "server".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Unique systemd `.scope` unit name for a daemon listening on `socket_path`.
///
/// Follows the systemd desktop-environment naming convention (`app-<app>-<instance>.scope`).
pub fn scope_unit_name(socket_path: &Path, caller_pid: u32, seq: u64) -> String {
    let stem = sanitize_stem(socket_path);
    format!("app-iskra-{stem}-{caller_pid}-{seq}.scope")
}

/// Human-readable unit description for `systemctl --user status` and `systemd-cgls`.
pub fn scope_description(socket_path: &Path) -> String {
    format!("iskra server ({})", sanitize_stem(socket_path))
}

/// Argument list passed to `systemd-run` to start `server_bin` in an isolated transient user
/// scope with `OOMPolicy=continue`.
pub fn systemd_run_args(
    server_bin: &Path,
    socket_path: &Path,
    unit: &str,
    description: &str,
) -> Vec<OsString> {
    vec![
        OsString::from("--user"),
        OsString::from("--scope"),
        OsString::from("--quiet"),
        OsString::from("--collect"),
        OsString::from("--slice=app.slice"),
        OsString::from(format!("--unit={unit}")),
        OsString::from(format!("--description={description}")),
        OsString::from("--property=OOMPolicy=continue"),
        OsString::from("--"),
        server_bin.as_os_str().to_os_string(),
        OsString::from("--socket"),
        socket_path.as_os_str().to_os_string(),
    ]
}

/// Locate an executable on absolute directories of `$PATH`, ignoring empty or relative entries
/// (such as `.`) to avoid CWD hijacking.
pub fn find_binary_on_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if !dir.is_absolute() {
            continue;
        }
        let cand = dir.join(name);
        if let Ok(meta) = std::fs::metadata(&cand)
            && meta.is_file()
            && (meta.permissions().mode() & 0o111) != 0
        {
            return Some(cand);
        }
    }
    None
}

fn systemd_disabled() -> bool {
    std::env::var_os(ENV_NO_SYSTEMD).is_some_and(|v| {
        !v.is_empty() && !v.eq_ignore_ascii_case("0") && !v.eq_ignore_ascii_case("false")
    })
}

/// Whether `/proc/<pid>/cgroup` content places the process under a systemd user manager
/// (`user@<uid>.service`) rather than in a login session's scope.
fn under_user_manager(cgroup: &str) -> bool {
    cgroup
        .lines()
        .filter_map(|line| line.splitn(3, ':').nth(2))
        .flat_map(|path| path.split('/'))
        .any(|unit| {
            unit.strip_prefix("user@")
                .and_then(|s| s.strip_suffix(".service"))
                .is_some_and(|uid| !uid.is_empty() && uid.bytes().all(|b| b.is_ascii_digit()))
        })
}

/// Login name of the effective UID via thread-safe `getpwuid_r`.
fn current_username() -> Option<OsString> {
    let uid = iskra_os::current_uid();
    let mut cap = 1024usize;
    loop {
        let mut buf = vec![0u8; cap];
        let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: `pwd` and `buf` are valid writable storage of `cap` bytes for `getpwuid_r`.
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                pwd.as_mut_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE && cap < 64 * 1024 {
            cap *= 2;
            continue;
        }
        if rc != 0 || result.is_null() {
            return None;
        }
        // SAFETY: `rc == 0 && !result.is_null()` guarantees `pwd` was initialized by `getpwuid_r`
        // and `pw_name` points into `buf` as a NUL-terminated C string.
        let name_ptr = unsafe { (*pwd.as_ptr()).pw_name };
        if name_ptr.is_null() {
            return None;
        }
        let bytes = unsafe { CStr::from_ptr(name_ptr) }.to_bytes();
        return Some(OsString::from(std::ffi::OsStr::from_bytes(bytes)));
    }
}

/// Whether `systemd-logind` has lingering enabled for `username` under `linger_dir`
/// (`/var/lib/systemd/linger`).
fn user_lingers_in(linger_dir: &Path, username: &std::ffi::OsStr) -> bool {
    let bytes = username.as_bytes();
    if bytes.is_empty() || bytes == b"." || bytes == b".." || bytes.contains(&b'/') {
        return false;
    }
    linger_dir
        .join(username)
        .symlink_metadata()
        .is_ok_and(|meta| meta.is_file())
}

fn current_user_lingers() -> bool {
    let linger_dir = Path::new("/var/lib/systemd/linger");
    if !linger_dir.is_dir() {
        return false;
    }
    current_username().is_some_and(|name| user_lingers_in(linger_dir, &name))
}

/// Fast local check for whether the server belongs in a `systemd --user` scope and the manager
/// looks reachable, before attempting `systemd-run`.
fn systemd_user_available() -> bool {
    if systemd_disabled() || !Path::new("/run/systemd/system").is_dir() {
        return false;
    }
    let in_user_mgr =
        std::fs::read_to_string("/proc/self/cgroup").is_ok_and(|c| under_user_manager(&c));
    if !in_user_mgr && !current_user_lingers() {
        return false;
    }
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        let base = PathBuf::from(dir);
        if base.join("systemd/private").symlink_metadata().is_ok()
            || base.join("bus").symlink_metadata().is_ok()
        {
            return true;
        }
    }
    std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some_and(|v| !v.is_empty())
}

/// `None` when the server should be spawned directly; `Some(Err(reason))` when it should get a
/// scope but there is no `systemd-run` to make one.
fn detect_systemd_run() -> Option<Result<PathBuf, String>> {
    systemd_user_available().then(|| {
        find_binary_on_path("systemd-run").ok_or_else(|| "systemd-run is not on $PATH".to_string())
    })
}

/// Configuration for spawning a detached `iskra-server` and waiting until it is ready.
pub struct SpawnServer<'a> {
    server_bin: &'a Path,
    socket_path: &'a Path,
    inherit_stderr: bool,
    timeout: Duration,
    /// `None` = auto-detect `systemd-run` (tests set it).
    systemd_run: Option<PathBuf>,
    /// `None` = the log for `socket_path` in the state directory (tests set it).
    log_path: Option<PathBuf>,
}

/// Why spawning or waiting for `iskra-server` failed.
#[derive(Debug)]
pub enum SpawnError {
    /// Failed to start the `iskra-server` executable itself.
    Spawn { bin: PathBuf, source: io::Error },
    /// The server process exited before passing the readiness probe.
    ExitedPrematurely {
        socket: PathBuf,
        status: ExitStatus,
        log: Option<PathBuf>,
    },
    /// The server did not become ready within the timeout.
    TimedOut {
        socket: PathBuf,
        log: Option<PathBuf>,
        last_error: Option<String>,
    },
}

impl SpawnError {
    /// Convert into an `io::Error`, preserving the underlying `ErrorKind` where applicable.
    pub fn into_io_error(self) -> io::Error {
        let kind = match &self {
            Self::Spawn { source, .. } => source.kind(),
            Self::TimedOut { .. } => io::ErrorKind::TimedOut,
            Self::ExitedPrematurely { .. } => io::ErrorKind::Other,
        };
        io::Error::new(kind, self.to_string())
    }
}

impl fmt::Display for SpawnError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let log_hint = |log: &Option<PathBuf>| match log {
            Some(path) => format!(" (log: {})", path.display()),
            None => String::new(),
        };
        match self {
            Self::Spawn { bin, source } => write!(
                f,
                "failed to start {}: {source} (if using cargo, run `cargo build -p iskra-server` first)",
                bin.display()
            ),
            Self::ExitedPrematurely {
                socket,
                status,
                log,
            } => write!(
                f,
                "iskra-server exited prematurely with {status} before binding {}{}",
                socket.display(),
                log_hint(log),
            ),
            Self::TimedOut {
                socket,
                log,
                last_error,
            } => match last_error {
                Some(err) => write!(
                    f,
                    "timed out waiting for iskra-server at {}: {err}{}",
                    socket.display(),
                    log_hint(log),
                ),
                None => write!(
                    f,
                    "timed out waiting for iskra-server at {}{}",
                    socket.display(),
                    log_hint(log),
                ),
            },
        }
    }
}

impl std::error::Error for SpawnError {}

impl<'a> SpawnServer<'a> {
    pub fn new(server_bin: &'a Path, socket_path: &'a Path) -> Self {
        Self {
            server_bin,
            socket_path,
            inherit_stderr: false,
            timeout: Duration::from_secs(3),
            systemd_run: None,
            log_path: None,
        }
    }

    /// Leave the daemon on the caller's inherited `stderr` instead of opening `<socket stem>.log`
    /// (`ISKRA_LOG=stderr`).
    pub fn inherit_stderr(mut self, yes: bool) -> Self {
        self.inherit_stderr = yes;
        self
    }

    /// Maximum time to wait for the spawned daemon to pass the readiness probe.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Spawn `iskra-server` (in its own systemd user scope when available, falling back cleanly
    /// to direct spawn) and poll `probe` until it returns `Ok(value)`.
    pub fn spawn_and_wait<T, E, F>(&self, mut probe: F) -> Result<T, SpawnError>
    where
        F: FnMut() -> Result<T, E>,
        E: fmt::Display,
    {
        let systemd_run = match &self.systemd_run {
            Some(bin) => Some(Ok(bin.clone())),
            None => detect_systemd_run(),
        };

        // Why the server gets no scope although it should have one.
        let unscoped = match systemd_run {
            None => None,
            Some(Err(reason)) => Some(reason),
            Some(Ok(systemd_run)) => {
                let (stderr, log) = self.open_stderr(None);
                match self.spawn_scoped(&systemd_run, stderr) {
                    Err(e) => Some(format!("cannot run {}: {e}", systemd_run.display())),
                    Ok(mut child) => match wait_for_ready(
                        &mut child,
                        self.socket_path,
                        log.as_deref(),
                        self.timeout,
                        &mut probe,
                    ) {
                        Ok(val) => return Ok(val),
                        // `systemd-run` may have failed to reach `systemd --user` (sandbox, broken
                        // session bus, unsupported flag) before `exec`ing `iskra-server`. Fall
                        // back once to a direct spawn.
                        Err(SpawnError::ExitedPrematurely { status, .. }) => {
                            Some(format!("the start through systemd-run ended with {status}"))
                        }
                        // The child is still running, so don't spawn a duplicate daemon.
                        Err(err) => return Err(err),
                    },
                }
            }
        };

        let (stderr, log) = self.open_stderr(unscoped.as_deref());
        let mut child = self
            .spawn_direct(stderr)
            .map_err(|source| SpawnError::Spawn {
                bin: self.server_bin.to_path_buf(),
                source,
            })?;
        wait_for_ready(
            &mut child,
            self.socket_path,
            log.as_deref(),
            self.timeout,
            &mut probe,
        )
    }

    /// The daemon's `stderr`, and its log's path for messages. `unscoped` is written there first,
    /// after whatever `systemd-run` itself printed.
    fn open_stderr(&self, unscoped: Option<&str>) -> (Stdio, Option<PathBuf>) {
        let note = unscoped.map(|reason| {
            format!(
                "--- iskra-server starts without its own systemd scope {}: {reason}. \
                 Running out of memory in one pane can end every session (ADR-0033) ---\n",
                logs::utc_timestamp(SystemTime::now())
            )
        });
        let note = note.as_deref().unwrap_or_default().as_bytes();
        if self.inherit_stderr {
            let _ = io::stderr().write_all(note);
            return (Stdio::inherit(), None);
        }
        let log = match &self.log_path {
            Some(path) => logs::open(path).ok().map(|file| (file, path.clone())),
            None => logs::open_server_log(self.socket_path),
        };
        match log {
            Some((mut file, path)) => {
                let _ = file.write_all(note);
                (Stdio::from(file), Some(path))
            }
            None => (Stdio::null(), None),
        }
    }

    fn spawn_scoped(&self, systemd_run: &Path, stderr: Stdio) -> io::Result<Child> {
        let seq = UNIT_SEQ.fetch_add(1, Ordering::Relaxed);
        let unit = scope_unit_name(self.socket_path, std::process::id(), seq);
        let description = scope_description(self.socket_path);
        let mut cmd = Command::new(systemd_run);
        cmd.args(systemd_run_args(
            self.server_bin,
            self.socket_path,
            &unit,
            &description,
        ));
        configure_detached(&mut cmd, stderr);
        cmd.spawn()
    }

    fn spawn_direct(&self, stderr: Stdio) -> io::Result<Child> {
        let mut cmd = Command::new(self.server_bin);
        cmd.arg("--socket").arg(self.socket_path);
        configure_detached(&mut cmd, stderr);
        cmd.spawn()
    }
}

fn configure_detached(cmd: &mut Command, stderr: Stdio) {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(stderr);
    // SAFETY: `setsid` is async-signal-safe. Giving the daemon its own session (and therefore its
    // own process group, `pgid == sid == pid`, with no controlling terminal) keeps `Ctrl+C` and
    // `SIGHUP` aimed at the GUI or an SSH session from hitting it.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

fn wait_for_ready<T, E, F>(
    child: &mut Child,
    socket_path: &Path,
    log: Option<&Path>,
    timeout: Duration,
    probe: &mut F,
) -> Result<T, SpawnError>
where
    F: FnMut() -> Result<T, E>,
    E: fmt::Display,
{
    let deadline = Instant::now() + timeout;
    loop {
        match probe() {
            Ok(val) => return Ok(val),
            Err(e) => {
                if Instant::now() >= deadline {
                    return Err(SpawnError::TimedOut {
                        socket: socket_path.to_path_buf(),
                        log: log.map(Path::to_path_buf),
                        last_error: Some(e.to_string()),
                    });
                }
            }
        }
        if let Ok(Some(status)) = child.try_wait() {
            // Another concurrently launched client may have won the startup race and bound
            // `socket_path` right before our spawned daemon exited with `AddrInUse`.
            if let Ok(val) = probe() {
                return Ok(val);
            }
            return Err(SpawnError::ExitedPrematurely {
                socket: socket_path.to_path_buf(),
                status,
                log: log.map(Path::to_path_buf),
            });
        }
        std::thread::sleep(Duration::from_millis(15));
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("iskra-spawn-{name}-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// Written by a child: a file this process has open for writing leaks into whatever another
    /// test forks meanwhile, and running it then fails with "Text file busy".
    fn write_script(path: &Path, body: &str) {
        let status = Command::new("sh")
            .args(["-c", r#"printf %s "$2" > "$1" && chmod 755 "$1""#, "sh"])
            .arg(path)
            .arg(body)
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn only_launchers_under_the_user_manager_get_a_scope() {
        for cgroup in [
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-iskra-1.scope\n",
            "0::/user.slice/user-1000.slice/user@1000.service/session.slice/org.gnome.Shell@user.service\n",
            "1:name=systemd:/user.slice/user-1000.slice/user@1000.service/x.scope\n0::/\n",
        ] {
            assert!(under_user_manager(cgroup), "{cgroup}");
        }
        for cgroup in [
            "0::/user.slice/user-1000.slice/session-3.scope\n",
            "0::/user.slice/user-1000.slice/user@.service/x.scope\n",
            "0::/user.slice/user-1000.slice/user@alice.service/x.scope\n",
            "0::/system.slice/sshd.service\n",
            "0::/\n",
            "",
        ] {
            assert!(!under_user_manager(cgroup), "{cgroup}");
        }
    }

    #[test]
    fn linger_check_recognizes_regular_user_entries_and_rejects_traversal() {
        let tmp = TempDir::new("linger");
        fs::write(tmp.0.join("alice"), b"").unwrap();
        fs::create_dir(tmp.0.join("diruser")).unwrap();

        assert!(user_lingers_in(&tmp.0, std::ffi::OsStr::new("alice")));
        assert!(!user_lingers_in(&tmp.0, std::ffi::OsStr::new("bob")));
        assert!(!user_lingers_in(&tmp.0, std::ffi::OsStr::new("diruser")));
        assert!(!user_lingers_in(&tmp.0, std::ffi::OsStr::new("")));
        assert!(!user_lingers_in(&tmp.0, std::ffi::OsStr::new(".")));
        assert!(!user_lingers_in(&tmp.0, std::ffi::OsStr::new("..")));
        assert!(!user_lingers_in(&tmp.0, std::ffi::OsStr::new("../alice")));
    }

    #[test]
    fn scope_unit_names_are_valid_readable_and_unique() {
        assert_eq!(
            scope_unit_name(Path::new("/run/user/1000/iskra/server-v58.sock"), 42, 1),
            "app-iskra-server-v58-42-1.scope"
        );
        assert_eq!(
            scope_unit_name(Path::new("/tmp/my weird/sock name!.sock"), 7, 2),
            "app-iskra-sock_name-7-2.scope"
        );
        assert_eq!(
            scope_unit_name(Path::new("/"), 9, 3),
            "app-iskra-server-9-3.scope"
        );
        let long = format!("/tmp/{}.sock", "a".repeat(80));
        let unit = scope_unit_name(Path::new(&long), 1, 1);
        assert!(unit.ends_with(".scope"));
        assert!(unit.len() < 100, "unit name too long: {unit}");
        assert_eq!(
            scope_description(Path::new("/run/user/1000/iskra/server-v58.sock")),
            "iskra server (server-v58)"
        );
    }

    #[test]
    fn systemd_run_args_configure_isolated_user_scope() {
        let args = systemd_run_args(
            Path::new("/usr/bin/iskra-server"),
            Path::new("/run/user/1000/iskra/server-v58.sock"),
            "app-iskra-server-v58-100-1.scope",
            "iskra server (server-v58)",
        );
        let strs: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            strs,
            [
                "--user",
                "--scope",
                "--quiet",
                "--collect",
                "--slice=app.slice",
                "--unit=app-iskra-server-v58-100-1.scope",
                "--description=iskra server (server-v58)",
                "--property=OOMPolicy=continue",
                "--",
                "/usr/bin/iskra-server",
                "--socket",
                "/run/user/1000/iskra/server-v58.sock",
            ]
        );
    }

    // The stand-in for the server reads `/proc`, as only a system with systemd has to.
    #[cfg(target_os = "linux")]
    #[test]
    fn scoped_spawn_passes_flags_detaches_session_and_runs_server() {
        let tmp = TempDir::new("scoped");
        let args_log = tmp.0.join("systemd-run.args");
        let ready_file = tmp.0.join("ready");
        let fake_systemd_run = tmp.0.join("fake-systemd-run");
        let fake_server = tmp.0.join("fake-server");
        let sock = tmp.0.join("server-v58.sock");

        write_script(
            &fake_systemd_run,
            &format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$@\" > '{}'\n\
                 while [ \"$#\" -gt 0 ]; do\n\
                   if [ \"$1\" = \"--\" ]; then shift; break; fi\n\
                   shift\n\
                 done\n\
                 exec \"$@\"\n",
                args_log.display()
            ),
        );
        write_script(
            &fake_server,
            &format!(
                "#!/bin/sh\n\
                 read pid comm state ppid pgrp sid rest < /proc/self/stat\n\
                 printf '%s %s %s %s %s\\n' \"$pid\" \"$pgrp\" \"$sid\" \"$1\" \"$2\" > '{}'\n",
                ready_file.display()
            ),
        );

        let mut spawner = SpawnServer::new(&fake_server, &sock).timeout(Duration::from_secs(3));
        spawner.systemd_run = Some(fake_systemd_run);
        let log = tmp.0.join("server.log");
        spawner.log_path = Some(log.clone());

        let info = spawner
            .spawn_and_wait(|| {
                fs::read_to_string(&ready_file).and_then(|s| {
                    if s.ends_with('\n') {
                        Ok(s)
                    } else {
                        Err(io::Error::new(io::ErrorKind::WouldBlock, "not ready"))
                    }
                })
            })
            .expect("scoped spawn succeeds");

        let recorded_args: Vec<String> = fs::read_to_string(&args_log)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        assert!(recorded_args.contains(&"--user".to_string()));
        assert!(recorded_args.contains(&"--scope".to_string()));
        assert!(recorded_args.contains(&"--quiet".to_string()));
        assert!(recorded_args.contains(&"--collect".to_string()));
        assert!(recorded_args.contains(&"--slice=app.slice".to_string()));
        assert!(recorded_args.contains(&"--property=OOMPolicy=continue".to_string()));
        assert!(
            recorded_args
                .iter()
                .any(|a| a.starts_with("--unit=app-iskra-server-v58-") && a.ends_with(".scope")),
            "missing unit arg: {recorded_args:?}"
        );

        let fields: Vec<&str> = info.split_whitespace().collect();
        assert_eq!(fields.len(), 5, "unexpected info: {info:?}");
        // `setsid()` gives the daemon its own session and process group (`pid == pgrp == sid`).
        assert_eq!(fields[0], fields[1], "not its own process group: {info:?}");
        assert_eq!(fields[0], fields[2], "not its own session: {info:?}");
        assert_eq!(fields[3], "--socket");
        assert_eq!(fields[4], sock.to_string_lossy());
        assert_eq!(fs::read_to_string(&log).unwrap(), "");
    }

    #[test]
    fn falls_back_to_direct_spawn_and_logs_it_when_systemd_run_fails() {
        let tmp = TempDir::new("fallback");
        let ready_file = tmp.0.join("ready");
        let fake_systemd_run = tmp.0.join("failing-systemd-run");
        let fake_server = tmp.0.join("fake-server");
        let sock = tmp.0.join("server-v58.sock");

        write_script(
            &fake_systemd_run,
            "#!/bin/sh\necho 'Failed to connect to user scope bus' >&2\nexit 1\n",
        );
        write_script(
            &fake_server,
            &format!(
                "#!/bin/sh\nprintf 'direct %s %s\\n' \"$1\" \"$2\" > '{}'\n",
                ready_file.display()
            ),
        );

        let mut spawner = SpawnServer::new(&fake_server, &sock).timeout(Duration::from_secs(3));
        spawner.systemd_run = Some(fake_systemd_run);
        let log = tmp.0.join("server.log");
        spawner.log_path = Some(log.clone());

        let info = spawner
            .spawn_and_wait(|| {
                fs::read_to_string(&ready_file).and_then(|s| {
                    if s.ends_with('\n') {
                        Ok(s)
                    } else {
                        Err(io::Error::new(io::ErrorKind::WouldBlock, "not ready"))
                    }
                })
            })
            .expect("direct fallback succeeds");

        assert_eq!(info.trim(), format!("direct --socket {}", sock.display()));
        let log = fs::read_to_string(&log).unwrap();
        let (cause, note) = log.split_once('\n').unwrap();
        assert_eq!(cause, "Failed to connect to user scope bus");
        assert!(note.contains("without its own systemd scope"), "{log}");
        assert!(note.contains("exit status: 1"), "{log}");
    }

    #[test]
    fn whoever_loses_the_race_to_start_the_server_connects_to_the_winner() {
        let tmp = TempDir::new("race");
        let pid_file = tmp.0.join("pid");
        let loser = tmp.0.join("fake-server");
        write_script(
            &loser,
            &format!("#!/bin/sh\necho $$ > '{}'\nexit 1\n", pid_file.display()),
        );
        let sock = tmp.0.join("server-v58.sock");
        let mut spawner = SpawnServer::new(&loser, &sock).timeout(Duration::from_secs(5));
        let no_systemd = tmp.0.join("failing-systemd-run");
        write_script(
            &no_systemd,
            "#!/bin/sh
exit 1
",
        );
        spawner.systemd_run = Some(no_systemd);
        spawner.log_path = Some(tmp.0.join("server.log"));
        // The winner listens from the moment the loser is seen to have ended: signalling it
        // fails once it was waited for.
        let connected = spawner.spawn_and_wait(|| {
            let pid = fs::read_to_string(&pid_file).map_err(|e| e.to_string())?;
            let pid: libc::pid_t = pid.trim().parse().map_err(|_| "no pid yet".to_string())?;
            // SAFETY: signal 0 only asks whether the process is there.
            match unsafe { libc::kill(pid, 0) } {
                0 => Err("nobody listens".to_string()),
                _ => Ok("the winner"),
            }
        });
        assert_eq!(connected.expect("the winner's socket"), "the winner");
    }

    #[test]
    fn a_scoped_start_that_takes_too_long_is_not_followed_by_another() {
        let tmp = TempDir::new("slow-scope");
        let slow_systemd_run = tmp.0.join("slow-systemd-run");
        let fake_server = tmp.0.join("fake-server");
        let started = tmp.0.join("started");
        write_script(&slow_systemd_run, "#!/bin/sh\nexec sleep 2\n");
        write_script(
            &fake_server,
            &format!("#!/bin/sh\n: > '{}'\n", started.display()),
        );
        let sock = tmp.0.join("server-v58.sock");
        let mut spawner = SpawnServer::new(&fake_server, &sock).timeout(Duration::from_millis(200));
        spawner.systemd_run = Some(slow_systemd_run);
        spawner.log_path = Some(tmp.0.join("server.log"));
        let err = spawner
            .spawn_and_wait::<(), _, _>(|| Err("not listening"))
            .unwrap_err();
        assert!(matches!(err, SpawnError::TimedOut { .. }), "got {err:?}");
        assert!(
            !started.exists(),
            "a second one could take the first's socket"
        );
    }

    #[test]
    fn missing_server_binary_reports_spawn_error_after_fallback() {
        let tmp = TempDir::new("missing-bin");
        let fake_systemd_run = tmp.0.join("failing-systemd-run");
        let sock = tmp.0.join("server-v58.sock");
        let missing = tmp.0.join("no-such-iskra-server");

        write_script(&fake_systemd_run, "#!/bin/sh\nexit 127\n");

        let mut spawner = SpawnServer::new(&missing, &sock).timeout(Duration::from_secs(1));
        spawner.systemd_run = Some(fake_systemd_run);
        spawner.log_path = Some(tmp.0.join("server.log"));

        let err = spawner
            .spawn_and_wait::<(), _, _>(|| Err("not listening"))
            .unwrap_err();
        assert!(matches!(err, SpawnError::Spawn { .. }), "got {err:?}");
        assert!(
            err.to_string().contains("no-such-iskra-server"),
            "unexpected message: {err}"
        );
    }
}
