//! Where iskra's processes leave their diagnostics, and what a panic leaves behind (ADR-0021).
//!
//! Every process writes diagnostics to `stderr`. This module decides where that `stderr` ends
//! up when nobody is watching it: a file under `$XDG_STATE_HOME/iskra/` that survives the
//! terminal, the session and a reboot.
//!
//! - Whoever starts a daemon ([`open_server_log`]) hands it `<socket stem>.log` as its `stderr`.
//! - The GUI points its own `stderr` at `gui.log` ([`redirect_unwatched_stderr`]) unless it is a
//!   terminal or a regular file, which means someone is already watching or capturing it.
//! - [`install_panic_hook`] writes a dated report with a backtrace, whatever `RUST_BACKTRACE` is.
//!
//! - A process that lives long calls [`StderrLog::maintain`] now and then, which keeps its file
//!   bounded while it runs.
//!
//! `ISKRA_LOG=stderr` keeps everything on the inherited `stderr`.

use std::backtrace::Backtrace;
use std::fs::{DirBuilder, File, Metadata, OpenOptions};
use std::io::{self, Write};
use std::mem::ManuallyDrop;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::PROTOCOL_VERSION;

/// A log larger than this is moved to `<name>.old`, replacing the previous one: when it is
/// opened, and while a process writes to it ([`StderrLog::maintain`]). A log and its `.old`
/// together stay near twice this.
pub const MAX_LOG_BYTES: u64 = 4 * 1024 * 1024;

/// How often a running process looks at its log ([`StderrLog::maintain`]). The file can pass
/// [`MAX_LOG_BYTES`] by what is written in one interval.
pub const CHECK_INTERVAL: Duration = Duration::from_secs(5);

/// The directory holding the logs: `$XDG_STATE_HOME/iskra`, or `$HOME/.local/state/iskra`.
/// `None` when neither variable is set.
pub fn log_dir() -> Option<PathBuf> {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty());
    match var("XDG_STATE_HOME") {
        Some(state) => Some(PathBuf::from(state).join("iskra")),
        None => var("HOME").map(|home| PathBuf::from(home).join(".local/state/iskra")),
    }
}

/// The log file name of the daemon listening on `socket`: `server-v34.sock` → `server-v34.log`.
/// A daemon of another protocol version has another socket name, so it keeps its own log.
pub fn server_log_file_name(socket: &Path) -> String {
    match socket.file_stem() {
        Some(stem) if !stem.is_empty() => format!("{}.log", stem.to_string_lossy()),
        _ => "server.log".to_string(),
    }
}

/// Where the daemon listening on `socket` logs when iskra started it.
pub fn server_log_path(socket: &Path) -> Option<PathBuf> {
    log_dir().map(|dir| dir.join(server_log_file_name(socket)))
}

/// Where the GUI logs when nobody watches its `stderr`. Every window appends to the same file.
pub fn gui_log_path() -> Option<PathBuf> {
    log_dir().map(|dir| dir.join("gui.log"))
}

/// Open `path` for appending, private to the user, creating its directory. A file that has
/// outgrown [`MAX_LOG_BYTES`] is first moved to `<path>.old`, replacing the previous one.
pub fn open(path: &Path) -> io::Result<File> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    }
    if std::fs::metadata(path).is_ok_and(|meta| meta.len() > MAX_LOG_BYTES) {
        let mut old = path.as_os_str().to_owned();
        old.push(".old");
        // Failing to rotate is no reason to go without a log.
        let _ = std::fs::rename(path, old);
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
}

/// The log to hand a daemon for `socket` as its `stderr`, and its path for messages. `None`
/// when there is no state directory or the file can't be opened.
pub fn open_server_log(socket: &Path) -> Option<(File, PathBuf)> {
    let path = server_log_path(socket)?;
    let file = open(&path).ok()?;
    Some((file, path))
}

/// `ISKRA_LOG=stderr`: leave every process on the `stderr` it inherited, as before ADR-0021.
/// For watching a daemon's debug output in the terminal the GUI was started from.
pub fn stderr_kept() -> bool {
    std::env::var_os("ISKRA_LOG").is_some_and(|v| v == "stderr")
}

/// Whether `stderr` already goes somewhere a person chose: a terminal, or a regular file
/// (`2>file`). The null device, a pipe or a socket from a launcher, and a closed descriptor
/// don't count.
pub fn stderr_is_watched() -> bool {
    // SAFETY: `isatty` only inspects descriptor 2.
    let terminal = unsafe { libc::isatty(libc::STDERR_FILENO) == 1 };
    terminal || stderr_metadata().is_some_and(|meta| meta.is_file())
}

/// Point this process's `stderr` at `path`, unless it is watched ([`stderr_is_watched`]) or
/// kept ([`stderr_kept`]). Returns the log when `stderr` now goes there.
pub fn redirect_unwatched_stderr(path: Option<PathBuf>) -> Option<StderrLog> {
    if stderr_kept() || stderr_is_watched() {
        return None;
    }
    let path = path?;
    let file = open(&path).ok()?;
    point_stderr_at(file).then_some(StderrLog { path })
}

/// Move `file` onto descriptor 2 so `stderr` stays open on it after this call returns.
///
/// If descriptor 2 was closed before `file` was opened, Linux allocates descriptor 2 to `file`
/// itself; `dup2(2, 2)` is a no-op and dropping `file` would close it again. Taking ownership
/// avoids that and clears `FD_CLOEXEC` so children inherit `stderr` just as `dup2` guarantees.
fn point_stderr_at(file: File) -> bool {
    let fd = file.as_raw_fd();
    if fd == libc::STDERR_FILENO {
        // SAFETY: `fd` is an open descriptor owned by `file`.
        let ok = unsafe { libc::fcntl(fd, libc::F_SETFD, 0) != -1 };
        if ok {
            let _ = file.into_raw_fd();
        }
        return ok;
    }
    loop {
        // SAFETY: `file` is an open descriptor; `dup2` atomically replaces descriptor 2 with a
        // duplicate of it (with `FD_CLOEXEC` cleared).
        let rc = unsafe { libc::dup2(fd, libc::STDERR_FILENO) };
        if rc == libc::STDERR_FILENO {
            return true;
        }
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return false;
        }
    }
}

/// What descriptor 2 is open on. `None` when it is closed.
fn stderr_metadata() -> Option<Metadata> {
    // SAFETY: descriptor 2 is only borrowed for one `fstat`; `ManuallyDrop` keeps the `File`
    // from closing it.
    let stderr = ManuallyDrop::new(unsafe { File::from_raw_fd(libc::STDERR_FILENO) });
    stderr.metadata().ok()
}

fn same_file(a: &Metadata, b: &Metadata) -> bool {
    a.dev() == b.dev() && a.ino() == b.ino()
}

/// This process's `stderr`, known to be a log file of this module.
///
/// A process holds its log open for as long as it runs, so the size check made when the file
/// was opened is not enough for a daemon that runs for weeks: [`Self::maintain`] repeats it.
#[derive(Debug, Clone)]
pub struct StderrLog {
    path: PathBuf,
}

impl StderrLog {
    /// `Some` when this process's `stderr` is the file at `path`, as it is for a daemon whose
    /// starter opened its log ([`open_server_log`]). `None` for any other `stderr`.
    pub fn at(path: PathBuf) -> Option<Self> {
        let ours = stderr_metadata()?;
        let meta = std::fs::metadata(&path).ok()?;
        same_file(&ours, &meta).then_some(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Keep the log bounded: once it has outgrown [`MAX_LOG_BYTES`], move it to `<path>.old`
    /// and continue in a new file. If another process moved it aside meanwhile (two windows
    /// share `gui.log`), continue in the file that took its place rather than in the old one.
    ///
    /// Two system calls when there is nothing to do. Call it every [`CHECK_INTERVAL`] from a
    /// loop that is running anyway: a process that is idle writes nothing.
    pub fn maintain(&self) {
        let Some(ours) = stderr_metadata() else {
            return;
        };
        let in_place = std::fs::metadata(&self.path).is_ok_and(|meta| same_file(&ours, &meta));
        if in_place && ours.len() <= MAX_LOG_BYTES {
            return;
        }
        // `open` moves an oversized file aside before it creates the new one.
        let Ok(file) = open(&self.path) else {
            return;
        };
        if point_stderr_at(file) {
            let _ = writeln!(
                io::stderr(),
                "--- log continued {} pid {}; earlier lines are in {}.old ---",
                utc_timestamp(SystemTime::now()),
                std::process::id(),
                self.path.display()
            );
        }
    }
}

/// Write the line that separates one run of `program` from the last in an appended log.
pub fn announce(program: &str) {
    let _ = writeln!(
        io::stderr(),
        "--- {program} started {} pid {} proto v{PROTOCOL_VERSION} ---",
        utc_timestamp(SystemTime::now()),
        std::process::id()
    );
}

/// `eprintln!` for the daemon: a line that cannot be written (a full disk, a terminal that has gone)
/// is lost, where `eprintln!` would panic and end every session.
#[macro_export]
macro_rules! log_line {
    ($($arg:tt)*) => {
        $crate::logs::write_line(&mut ::std::io::stderr().lock(), ::std::format_args!($($arg)*))
    };
}

/// What [`log_line!`](crate::log_line) does, for any writer.
pub fn write_line(out: &mut impl Write, line: std::fmt::Arguments<'_>) {
    let _ = writeln!(out, "{line}");
}

/// Replace the panic hook with one that writes a dated report and a backtrace to `stderr`,
/// and appends the same report to `also` (for a process whose `stderr` is not its log).
///
/// The report never goes through `eprintln!`, which would panic again on a dead `stderr`.
pub fn install_panic_hook(program: &'static str, also: Option<PathBuf>) {
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let report = format!(
            "--- {program} panic {} pid {} proto v{PROTOCOL_VERSION} ---\n\
             thread '{}' {info}\n\
             stack backtrace:\n{}\n\
             --- end of {program} panic ---\n",
            utc_timestamp(SystemTime::now()),
            std::process::id(),
            thread.name().unwrap_or("<unnamed>"),
            Backtrace::force_capture(),
        );
        let _ = io::stderr().write_all(report.as_bytes());
        if let Some(path) = &also
            && let Ok(mut file) = open(path)
        {
            let _ = file.write_all(report.as_bytes());
        }
    }));
}

/// `time` in UTC as `2026-12-08T09:30:00Z`; times before 1970 read as 1970.
pub fn utc_timestamp(time: SystemTime) -> String {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Days since 1970-01-01 to a civil date (Howard Hinnant's `civil_from_days`), with the era
    // starting on 0000-03-01 so a leap day is the last day of its year.
    let z = days + 719_468;
    let (era, doe) = (z / 146_097, z % 146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3_600,
        rem % 3_600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;
    use std::time::Duration;

    use super::*;

    /// A fresh private directory under the system temp dir, removed on drop.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("iskra-logs-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_daemon_log_is_named_after_its_socket() {
        assert_eq!(
            server_log_file_name(Path::new("/run/user/1000/iskra/server-v34.sock")),
            "server-v34.log"
        );
        assert_eq!(
            server_log_file_name(Path::new("/tmp/x/mine.sock")),
            "mine.log"
        );
        assert_eq!(server_log_file_name(Path::new("/")), "server.log");
    }

    #[test]
    fn timestamps_are_utc_calendar_dates() {
        let at = |secs| utc_timestamp(UNIX_EPOCH + Duration::from_secs(secs));
        assert_eq!(at(0), "1970-01-01T00:00:00Z");
        assert_eq!(at(951_782_399), "2000-02-28T23:59:59Z");
        assert_eq!(at(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(at(1_700_000_000), "2023-11-14T22:13:20Z");
        assert_eq!(at(1_709_251_199), "2024-02-29T23:59:59Z");
        assert_eq!(at(1_709_251_200), "2024-03-01T00:00:00Z");
        assert_eq!(at(1_735_689_599), "2024-12-31T23:59:59Z");
    }

    #[test]
    fn a_log_is_private_and_appended_to() {
        let tmp = TempDir::new("append");
        let path = tmp.0.join("state/iskra/server-v1.log");

        open(&path).unwrap().write_all(b"first\n").unwrap();
        open(&path).unwrap().write_all(b"second\n").unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first\nsecond\n");
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
    }

    #[test]
    fn an_oversized_log_is_kept_as_old_and_started_afresh() {
        let tmp = TempDir::new("rotate");
        let path = tmp.0.join("gui.log");
        let old = tmp.0.join("gui.log.old");

        let mut first = open(&path).unwrap();
        first.write_all(b"crash report\n").unwrap();
        // At the limit the file stays; one byte over, the next open moves it aside.
        first.set_len(MAX_LOG_BYTES).unwrap();
        drop(open(&path).unwrap());
        assert!(!old.exists());
        first.set_len(MAX_LOG_BYTES + 1).unwrap();

        open(&path).unwrap().write_all(b"next run\n").unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "next run\n");
        let kept = std::fs::read(&old).unwrap();
        assert_eq!(kept.len() as u64, MAX_LOG_BYTES + 1);
        assert!(kept.starts_with(b"crash report\n"));
    }

    const CRASH_ENV: &str = "ISKRA_LOGS_TEST_CRASH_DIR";

    /// Not a test of its own: the process [`a_panic_leaves_a_dated_report_with_a_backtrace`]
    /// starts. It logs the way the GUI does when a launcher gave it no `stderr`, then panics.
    #[test]
    fn crash_child() {
        let Some(dir) = std::env::var_os(CRASH_ENV).map(PathBuf::from) else {
            return;
        };
        let redirected = redirect_unwatched_stderr(Some(dir.join("stderr.log")));
        assert_eq!(
            redirected.as_ref().map(StderrLog::path),
            Some(dir.join("stderr.log").as_path())
        );
        announce("iskra-test");
        install_panic_hook("iskra-test", Some(dir.join("also.log")));
        panic!("boom for the log");
    }

    /// Run one test of this binary in a process of its own, with the `stderr` a desktop
    /// launcher hands a program: nobody reads it. A test can't repoint the `stderr` it shares
    /// with every other test.
    fn run_child(test: &str, env: &str, dir: &Path) -> std::process::ExitStatus {
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--test-threads=1"])
            .env(env, dir)
            .env_remove("ISKRA_LOG")
            .env_remove("RUST_BACKTRACE")
            .stderr(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap()
    }

    #[test]
    fn a_panic_leaves_a_dated_report_with_a_backtrace() {
        let tmp = TempDir::new("crash");
        let status = run_child("logs::tests::crash_child", CRASH_ENV, &tmp.0);
        assert!(!status.success(), "the child was meant to panic");

        let log = std::fs::read_to_string(tmp.0.join("stderr.log")).unwrap();
        let pid_and_proto = format!("proto v{PROTOCOL_VERSION} ---");
        let started = log.lines().next().unwrap();
        assert!(started.starts_with("--- iskra-test started 20"), "{log}");
        assert!(started.ends_with(&pid_and_proto), "{log}");
        assert!(log.contains("--- iskra-test panic 20"), "{log}");
        assert!(log.contains("panicked at "), "{log}");
        assert!(log.contains("logs.rs"), "{log}");
        assert!(log.contains("boom for the log"), "{log}");
        assert!(log.contains("stack backtrace:\n"), "{log}");
        assert!(
            log.contains("crash_child"),
            "no frames in the backtrace: {log}"
        );
        assert!(log.contains("--- end of iskra-test panic ---"), "{log}");

        // The copy holds the report alone.
        let also = std::fs::read_to_string(tmp.0.join("also.log")).unwrap();
        assert!(also.starts_with("--- iskra-test panic 20"), "{also}");
        assert!(also.contains("boom for the log"), "{also}");
    }

    const LONG_RUN_ENV: &str = "ISKRA_LOGS_TEST_LONG_RUN_DIR";

    /// Not a test of its own: the process [`a_running_process_keeps_its_log_bounded`] starts.
    /// It stands for a daemon that keeps writing to the log its starter gave it.
    #[test]
    fn long_run_child() {
        let Some(dir) = std::env::var_os(LONG_RUN_ENV).map(PathBuf::from) else {
            return;
        };
        let path = dir.join("server-v1.log");
        let say = |line: &str| writeln!(io::stderr(), "{line}").unwrap();

        // No log yet, and a `stderr` that is something else: nothing to maintain.
        assert!(StderrLog::at(path.clone()).is_none());
        drop(open(&path).unwrap());
        assert!(StderrLog::at(path.clone()).is_none());

        // As the starter does it: the log is this process's `stderr` from now on.
        assert!(point_stderr_at(open(&path).unwrap()));
        let log = StderrLog::at(path.clone()).expect("stderr is the log");

        say("first");
        log.maintain();
        say("still the first file");

        // The process writes past the limit without ever being restarted.
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(MAX_LOG_BYTES + 1)
            .unwrap();
        log.maintain();
        say("after the limit");

        // Another process sharing the log moved it aside, as two windows do with `gui.log`.
        std::fs::rename(&path, dir.join("moved-by-another.log")).unwrap();
        say("into the file that was moved");
        log.maintain();
        say("back in the log");
    }

    #[test]
    fn a_running_process_keeps_its_log_bounded() {
        let tmp = TempDir::new("long-run");
        let status = run_child("logs::tests::long_run_child", LONG_RUN_ENV, &tmp.0);
        assert!(status.success(), "the child failed an assertion of its own");

        let read = |name: &str| std::fs::read(tmp.0.join(name)).unwrap();
        let lines = |name: &str| -> Vec<String> {
            String::from_utf8_lossy(&read(name))
                .lines()
                .map(str::to_string)
                .collect()
        };

        // What was written up to the limit is kept as `.old`, whole.
        let old = read("server-v1.log.old");
        assert!(old.starts_with(b"first\nstill the first file\n"));
        assert_eq!(old.len() as u64, MAX_LOG_BYTES + 1);

        // The file that took its place says where the earlier lines went, then carries on.
        let second = lines("moved-by-another.log");
        assert_eq!(second.len(), 3, "{second:?}");
        assert!(second[0].starts_with("--- log continued 20"), "{second:?}");
        assert!(second[0].contains("server-v1.log.old"), "{second:?}");
        assert_eq!(
            second[1..],
            ["after the limit", "into the file that was moved"]
        );

        // After another process moved that one aside, writing continues under the log's name.
        let current = lines("server-v1.log");
        assert_eq!(current.len(), 2, "{current:?}");
        assert!(
            current[0].starts_with("--- log continued 20"),
            "{current:?}"
        );
        assert_eq!(current[1], "back in the log");
    }

    const CLOSED_STDERR_ENV: &str = "ISKRA_LOGS_TEST_CLOSED_STDERR_DIR";

    /// Not a test of its own: started by [`redirect_unwatched_stderr_works_when_stderr_is_closed`].
    #[test]
    fn closed_stderr_child() {
        let Some(dir) = std::env::var_os(CLOSED_STDERR_ENV).map(PathBuf::from) else {
            return;
        };
        // Simulate a launcher that closed fd 2 before exec.
        unsafe {
            libc::close(libc::STDERR_FILENO);
        }
        let path = dir.join("gui.log");
        let log = redirect_unwatched_stderr(Some(path.clone())).expect("redirected closed stderr");
        assert_eq!(log.path(), path.as_path());
        writeln!(io::stderr(), "after closed stderr").unwrap();
        let flags = unsafe { libc::fcntl(libc::STDERR_FILENO, libc::F_GETFD) };
        assert_ne!(flags, -1);
        assert_eq!(flags & libc::FD_CLOEXEC, 0, "stderr must not be cloexec");
    }

    #[test]
    fn redirect_unwatched_stderr_works_when_stderr_is_closed() {
        let tmp = TempDir::new("closed-stderr");
        let status = run_child(
            "logs::tests::closed_stderr_child",
            CLOSED_STDERR_ENV,
            &tmp.0,
        );
        assert!(status.success(), "the child failed an assertion");
        let content = std::fs::read_to_string(tmp.0.join("gui.log")).unwrap();
        assert_eq!(content, "after closed stderr\n");
    }

    #[test]
    fn a_line_that_cannot_be_written_is_lost() {
        let mut full = std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .unwrap();
        write_line(&mut full, format_args!("no {}", "room"));
        let mut out = Vec::new();
        write_line(&mut out, format_args!("a {}", 1));
        assert_eq!(out, b"a 1\n");
    }
}
