# ADR-0021: Log Files and Crash Reports

- **Status:** Accepted
- **Date:** 2026-12-08

## Context

Every iskra process writes its diagnostics to `stderr` with `eprintln!`: config warnings, IPC
errors, the `ISKRA_DEBUG_*` output and, from the Rust runtime, panic messages. Nothing decided
where that `stderr` went:

- The GUI started the daemon with `stderr` inherited. A daemon lives for weeks and outlives the
  GUI that started it, so its `stderr` was whatever that one GUI happened to have: a terminal that
  has since closed, a launcher's pipe, the journal, or nothing.
- A daemon panic ends every session (ADR-0017). Its message went to that same `stderr`, with no
  backtrace unless `RUST_BACKTRACE` was set and no time. The GUI windows closed and nothing said
  why.
- The daemon stayed in the GUI's process group. `Ctrl+C` in the terminal a GUI was started from,
  or closing that terminal, signalled the daemon too.
- Only `iskra ensure-server` (the remote path, ADR-0014) gave the daemon a log, next to the
  socket in `$XDG_RUNTIME_DIR`, which is cleared at logout.

Two things constrain the fix. Tests and the Wayland smoke capture `stderr` (`> gui.log 2>&1`) and
a developer runs `ISKRA_DEBUG_KEYS=1 iskra-gui` in a terminal, so a process must not take its
`stderr` away from someone who is reading it. And the daemon's allowlist has no logging crate
(ADR-0017); none is needed for this.

## Decision

Processes keep writing to `stderr`. What changes is where `stderr` points when nobody chose a
place for it: a file in `$XDG_STATE_HOME/iskra/` (fallback `~/.local/state/iskra/`), mode `0600`
in a `0700` directory, opened for append. The code is `iskra_proto::logs`.

- **Whoever starts a daemon gives it its log.** The GUI's auto-start and `iskra ensure-server`
  open `<socket stem>.log` (`server-v34.log` for the default socket) and pass it as the daemon's
  `stderr`, and start the daemon in its own process group. The daemon does not redirect itself:
  one run by hand (`iskra-server`, `iskra server`, a service unit, the test suites) keeps the
  `stderr` it was given. The name follows the socket, so a daemon of another protocol version
  (ADR-0016) has its own file.
- **The GUI redirects its own `stderr` to `gui.log` when it is unwatched.** A terminal or a
  regular file counts as watched and is left alone; the null device, a pipe, a socket or a closed
  descriptor does not. All windows append to the one file.
- **A panic hook in the daemon and the GUI** writes a dated report with the thread, the message,
  the location and a forced backtrace, between `--- <program> panic <UTC time> pid <n> proto v<n>
  ---` and an end marker. It writes with `write_all` and ignores failure, because `eprintln!`
  panics again on a dead `stderr`. In a GUI whose `stderr` was left alone, the report is also
  appended to `gui.log`, so a GUI crash is always in that file.
- **Every run starts with a line** `--- <program> started <UTC time> pid <n> proto v<n> ---` (the
  daemon always, the GUI when it writes to its file), which separates runs in an appended file.
- **A file over 4 MiB is moved to `<name>.old`**, replacing the previous one, and writing
  continues in a new file. This happens when a file is opened and while a process runs: a daemon
  lives for weeks without its log being reopened, so the daemon and the GUI compare their
  `stderr` with the limit every 5 seconds (`StderrLog::maintain`) and repoint it with `dup2`. The
  check runs after a loop dispatch, never from a timer, so an idle process is not woken for it;
  an idle process writes nothing. It costs two system calls. The daemon does it only when its
  `stderr` is the log for its socket (same device and inode), so a daemon run by hand is left
  alone. A process whose log was moved aside by another one (two windows share `gui.log`)
  notices that its `stderr` is no longer the file under the log's name and follows it there.
- **`ISKRA_LOG=stderr`** turns the redirection off: the GUI keeps its `stderr` and the daemon it
  starts inherits it, to watch daemon debug output in the terminal. `iskra ensure-server` ignores
  it, since a daemon holding the ssh session's pipe would keep that session open.
- **The GUI says why it is closing.** When the server closes or resets the connection without a
  detach, the GUI sends a critical desktop notification and writes the same to `stderr`, both
  naming the daemon's log when that file exists, and waits up to a second for the notification to
  be delivered before it exits. A reset connection is how a dead daemon usually looks to a client
  with unread frames, so it is reported like a close rather than as a protocol error.

No wire change.

## Consequences

- After a crash there is one place to look, and it survives the terminal, the session and a
  reboot: `~/.local/state/iskra/server-v<N>.log` and `gui.log`.
- Anything written to descriptor 2 is captured, not only Rust output: what `libghostty-vt` prints
  before it aborts, and loader or driver messages in the GUI.
- **A fatal signal leaves no report.** A segfault or abort inside `libghostty-vt` is not a panic;
  the log ends without a panic block, and the evidence is the core dump
  (`coredumpctl list iskra-server`). A signal handler that writes a line is possible later.
- **`eprintln!` in the daemon can still panic** if writing to the log fails (a full disk). The
  log file removes the common case, a `stderr` that was a closed terminal, but the daemon-linked
  crates still use `eprintln!`. Replacing it with a write that ignores failure, and denying
  `clippy::print_stderr` there, would close this.
- Daemon debug output (`ISKRA_DEBUG_OSC`, `ISKRA_DEBUG_IPC`, the server half of
  `ISKRA_DEBUG_RENDER`) now lands in the daemon's log when the GUI started it. Follow the file, run
  `iskra-server` by hand, or set `ISKRA_LOG=stderr`.
- A daemon started by `cargo run -p iskra-gui` now survives `Ctrl+C` in that terminal, as it
  already survived closing the window. After changing server code, stop the old daemon.
- Disk use is bounded however long a process runs: a log and its `.old` stay near 8 MiB together,
  plus what is written within one 5-second interval. Only one earlier file is kept, so a daemon
  left on `ISKRA_DEBUG_IPC=all` holds the most recent output, not all of it; a crash report older
  than two rotations is gone.
- Two processes that decide to rotate the same file in the same instant can replace the `.old`
  one of them just made. That needs two windows passing the limit together; a lock was not worth
  it.
- Every window attached to a daemon that dies sends its own notification.
- The remote daemon's log moved from `<socket>.log` in the runtime directory to the state
  directory on that host.
- New code that starts a daemon must go through `iskra_proto::logs::open_server_log` and must not
  pass its own `stderr` on.
