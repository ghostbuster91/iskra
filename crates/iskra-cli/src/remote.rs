//! `iskra remote <host>`, `iskra ensure-server` ([ADR-0014](../../../docs/adr/0014-remote-attach-over-ssh.md))
//! and `iskra connect-host` / `disconnect-host` ([ADR-0029](../../../docs/adr/0029-one-window-several-servers.md)).
//!
//! `remote` opens (or reuses) one OpenSSH control master to the host, runs `iskra ensure-server`
//! there to start the remote daemon and learn its socket, and adds a Unix-socket forward from a
//! local socket to it on the master. The GUI (or a command) then talks to the local socket; each
//! connection becomes its own channel on the master. No wire change: the remote server sees an
//! ordinary local client.

use std::fs::DirBuilder;
use std::io::Read;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use iskra_proto::peer::private_dir;
use iskra_proto::remote::{
    self, ENV_REMOTE, ENV_REMOTE_CONTROL, ENV_REMOTE_HOST_BIN, ENV_SSH, EnsuredServer, RemoteTarget,
};
use iskra_proto::spawn::SpawnServer;
use iskra_proto::{ClientMsg, PROTOCOL_VERSION, ServerMsg, WireHostOp, own_socket_path, visible};

use crate::{connect_handshake, fail, fail_code, find_sibling_binary, rpc_with_timeout};

/// How long a window may take to connect or drop a host. Connecting rides a master already open.
const HOST_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// An open forward from `local` to the remote server, on the master at `target.control`.
pub(crate) struct Tunnel {
    pub(crate) target: RemoteTarget,
    pub(crate) local: PathBuf,
    /// A connection through the forward. The master ends a minute after the last one closed, so
    /// it does not end while this is held.
    held: UnixStream,
}

fn ssh(target: &RemoteTarget) -> Command {
    Command::new(&target.ssh)
}

/// Run `cmd` in a session of its own: it has no terminal to prompt on or to be hung up with.
fn without_terminal(cmd: &mut Command) -> &mut Command {
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        })
    }
}

fn master_alive(target: &RemoteTarget) -> bool {
    ssh(target)
        .args(target.control_args(&["-O", "check"]))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn close_master(target: &RemoteTarget, local: &Path) {
    let _ = ssh(target)
        .args(target.control_args(&["-O", "exit"]))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let _ = std::fs::remove_file(local);
}

fn wait_until(timeout: Duration, mut ok: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if ok() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Whether ssh may prompt when it opens a master.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MasterMode {
    /// In the terminal the command was typed in.
    Terminal,
    /// There is none: a window opens it (`--batch`).
    Batch,
}

/// The `-o` options of a new master. Windows, shells and transfers share it and none knows when the
/// last is done, so it ends on its own a minute after its last connection closed. Keepalives make a
/// link that died (suspend, network change) end it within a minute, instead of leaving connections
/// that never answer.
fn master_options(mode: MasterMode) -> Vec<&'static str> {
    let mut opts = vec![
        "StreamLocalBindUnlink=yes",
        "ServerAliveInterval=15",
        "ServerAliveCountMax=3",
        "ControlPersist=60",
    ];
    if mode == MasterMode::Batch {
        opts.extend(["BatchMode=yes", "ConnectTimeout=10"]);
    }
    opts
}

/// Why [`Tunnel::open`] failed.
#[derive(Debug)]
pub(crate) enum TunnelOpenError {
    /// Transient ssh/network/forward failure.
    Failed(String),
    /// The remote host runs another wire protocol version (ADR-0029, point 21).
    ProtocolMismatch(String),
}

impl TunnelOpenError {
    fn fail(self) -> ! {
        match self {
            Self::Failed(msg) => fail(msg),
            Self::ProtocolMismatch(msg) => fail_code(remote::EXIT_PROTOCOL_MISMATCH, msg),
        }
    }

    pub(crate) fn message(&self) -> &str {
        match self {
            Self::Failed(msg) | Self::ProtocolMismatch(msg) => msg,
        }
    }
}

impl From<String> for TunnelOpenError {
    fn from(msg: String) -> Self {
        Self::Failed(msg)
    }
}

/// How long a window waits for another program that is connecting to the same host.
const LOCK_TIMEOUT: Duration = Duration::from_secs(30);

/// One program at a time looks for a master and opens it: of two masters ssh keeps the second as a
/// plain connection that nothing would close. Held until the file is dropped.
fn lock_host(target: &RemoteTarget, mode: MasterMode) -> Result<std::fs::File, String> {
    let host = &target.host;
    let path = target.control.with_extension("lock");
    let failed = |e: std::io::Error| format!("{}: {e}", path.display());
    let file = std::fs::File::create(&path).map_err(failed)?;
    let patience = match mode {
        MasterMode::Batch => LOCK_TIMEOUT,
        MasterMode::Terminal => Duration::from_secs(1),
    };
    if !wait_until(patience, || file.try_lock().is_ok()) {
        if mode == MasterMode::Batch {
            return Err(format!(
                "another iskra is still connecting to {host}; it may be waiting for a password"
            ));
        }
        eprintln!("waiting for another iskra that is connecting to {host}");
        file.lock().map_err(failed)?;
    }
    Ok(file)
}

/// Open the master to `target` if none is running.
pub(crate) fn ensure_master(
    target: &RemoteTarget,
    mode: MasterMode,
) -> Result<(), TunnelOpenError> {
    if master_alive(target) {
        return Ok(());
    }
    let _lock = lock_host(target, mode)?;
    open_master(target, mode)
}

/// [`ensure_master`] for a caller that holds the host's lock.
fn open_master(target: &RemoteTarget, mode: MasterMode) -> Result<(), TunnelOpenError> {
    if master_alive(target) {
        return Ok(());
    }
    let batch = mode == MasterMode::Batch;
    let host = &target.host;
    // `-f` returns once authenticated, leaving the master in the background.
    let mut cmd = ssh(target);
    if batch {
        // `BatchMode` does not reach the ssh that a `ProxyJump` makes this one start.
        without_terminal(&mut cmd).env("SSH_ASKPASS_REQUIRE", "never");
    }
    cmd.args(["-f", "-N", "-M", "-S"]).arg(&target.control);
    for opt in master_options(mode) {
        cmd.args(["-o", opt]);
    }
    // A batch caller reads our stderr through a pipe until it closes. An OpenSSH older
    // than 8.7 keeps stderr open in the background master, so that caller would wait for
    // the master to end; it writes to a per-process file instead, read back when ssh fails.
    let ssh_log = target
        .control
        .with_extension(format!("ssh.{}.log", std::process::id()));
    let stderr = if batch {
        std::fs::File::create(&ssh_log)
            .map(Stdio::from)
            .map_err(|e| format!("cannot write {}: {e}", ssh_log.display()))?
    } else {
        Stdio::inherit()
    };
    let status = cmd
        .arg("--")
        .arg(host)
        .stdin(if batch {
            Stdio::null()
        } else {
            Stdio::inherit()
        })
        .stdout(Stdio::null())
        .stderr(stderr)
        .status()
        .map_err(|e| format!("cannot run {}: {e}", target.ssh))?;
    if !status.success() {
        let said = if batch {
            let raw = std::fs::read_to_string(&ssh_log).unwrap_or_default();
            let _ = std::fs::remove_file(&ssh_log);
            raw.lines()
                .map(str::trim)
                .rfind(|l| !l.is_empty())
                .map_or_else(String::new, |l| format!(": {l}"))
        } else {
            String::new()
        };
        return Err(TunnelOpenError::Failed(if batch {
            format!(
                "ssh to {host} failed ({status}){said}; if it asks for a password or a \
                 host key, run `iskra connect-host {host}` in a terminal"
            )
        } else {
            format!("ssh to {host} failed ({status})")
        }));
    }
    if batch {
        let _ = std::fs::remove_file(&ssh_log);
    }
    if !wait_until(Duration::from_secs(5), || master_alive(target)) {
        return Err(TunnelOpenError::Failed(format!(
            "ssh to {host} connected but its control socket {} never answered",
            target.control.display()
        )));
    }
    Ok(())
}

/// `iskra` on the remote starts its server if needed, and says where it listens.
fn ensure_remote_server(t: &RemoteTarget) -> Result<EnsuredServer, TunnelOpenError> {
    let out = ssh(t)
        .args(t.iskra_args(&["ensure-server"]))
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run {}: {e}", t.ssh))?;
    let said = String::from_utf8_lossy(&out.stderr);
    for line in said.lines() {
        eprintln!("{}: {}", t.host, visible(line).collect::<String>());
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let ensured = EnsuredServer::parse(&stdout).ok_or_else(|| {
        let failed = format!(
            "`{} ensure-server` on {} failed ({})",
            t.remote_bin, t.host, out.status
        );
        let last = said.lines().map(str::trim).rfind(|l| !l.is_empty());
        match last {
            Some(why)
                if !matches!(out.status.code(), Some(0 | 126 | 127))
                    && !why.contains("unknown command") =>
            {
                let why = why.strip_prefix("error: ").unwrap_or(why);
                format!("{failed}: {}", visible(why).collect::<String>())
            }
            // No iskra there, or one too old to know the command.
            _ => format!(
                "{failed}: install the same iskra version there, or point --remote-bin at it"
            ),
        }
    })?;
    if ensured.protocol != PROTOCOL_VERSION {
        return Err(TunnelOpenError::ProtocolMismatch(format!(
            "{} runs iskra protocol v{}, this machine v{PROTOCOL_VERSION}: install the same \
             iskra version on both",
            t.host, ensured.protocol
        )));
    }
    Ok(ensured)
}

/// Forward `local` to the server at `remote_socket`, and connect to it.
fn forward(
    target: &RemoteTarget,
    local: &Path,
    remote_socket: &Path,
) -> Result<UnixStream, String> {
    if let Ok(connected) = connect_handshake(local) {
        return Ok(connected);
    }
    let spec = format!("{}:{}", local.display(), remote_socket.display());
    // A master that has this forward already would answer OK and make no socket.
    let _ = ssh(target)
        .args(target.control_args(&["-O", "cancel", "-L", &spec]))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    // A stale socket left by a master that died.
    let _ = std::fs::remove_file(local);
    let status = ssh(target)
        .args(target.control_args(&["-O", "forward", "-L", &spec]))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()
        .map_err(|e| format!("cannot run {}: {e}", target.ssh))?;
    if !status.success() {
        return Err(format!("ssh refused to forward {spec} ({status})"));
    }
    let mut last = Err(String::new());
    wait_until(Duration::from_secs(5), || {
        last = connect_handshake(local);
        last.is_ok()
    });
    last.map_err(|e| {
        format!(
            "forwarded {} but the remote server didn't answer: {e}",
            local.display()
        )
    })
}

impl Tunnel {
    /// Open the master if none is running, make sure the remote server runs, and forward `local`
    /// to its socket. ssh prompts (passwords, host keys) use this process's terminal, where
    /// `mode` lets it prompt at all.
    pub(crate) fn open(
        target: RemoteTarget,
        local: PathBuf,
        mode: MasterMode,
    ) -> Result<Self, TunnelOpenError> {
        let _lock = lock_host(&target, mode)?;
        open_master(&target, mode)?;
        let ensured = ensure_remote_server(&target)?;
        let held = forward(&target, &local, &ensured.socket)?;
        Ok(Self {
            target,
            local,
            held,
        })
    }

    /// Environment for processes that use this tunnel. `ISKRA_PANE`/`ISKRA_TAB`/`ISKRA_SESSION`
    /// name local panes, so they're dropped.
    fn apply_env(&self, cmd: &mut Command) {
        cmd.env("ISKRA_SOCKET", &self.local)
            .env(ENV_REMOTE, &self.target.host)
            .env(ENV_REMOTE_CONTROL, &self.target.control)
            .env(ENV_SSH, &self.target.ssh)
            .env(ENV_REMOTE_HOST_BIN, &self.target.remote_bin)
            .env_remove("ISKRA_PANE")
            .env_remove("ISKRA_TAB")
            .env_remove("ISKRA_SESSION");
    }
}

/// `iskra ensure-server`: start the daemon if it isn't running and print `socket=… protocol=…`.
/// `iskra remote` runs this on the remote host over ssh.
pub(crate) fn ensure_server_main() -> ! {
    let socket = own_socket_path();
    match ensure_server(&socket, &find_sibling_binary("iskra-server")) {
        Ok(ensured) => {
            println!("{}", ensured.to_line());
            crate::daemons::print_others_note(&socket);
            std::process::exit(0);
        }
        Err(e) => fail(e),
    }
}

fn ensure_server(socket: &Path, server_bin: &Path) -> Result<EnsuredServer, String> {
    let ensured = EnsuredServer {
        socket: socket.to_path_buf(),
        protocol: PROTOCOL_VERSION,
    };
    if connect_handshake(socket).is_ok() {
        return Ok(ensured);
    }
    if let Some(dir) = socket.parent() {
        let _ = DirBuilder::new().recursive(true).mode(0o700).create(dir);
    }
    // Detached in its own session and logging to its server log (ADR-0021), so the daemon outlives
    // the ssh session. Over ssh it stays in the login's scope unless lingering is enabled; see
    // `iskra_proto::spawn`.
    SpawnServer::new(server_bin, socket)
        .timeout(Duration::from_secs(5))
        .spawn_and_wait(|| connect_handshake(socket))
        .map_err(|e| e.to_string())?;
    crate::send_lua_server_config(socket);
    Ok(ensured)
}

/// Not for users: what `--detach` leaves running, see [`hold`].
const HOLD: &str = "--hold";

/// Keep a connection open until the master ends, so that it does not end by itself: a shell set up
/// with `--detach` connects only now and then. One process per host does it.
fn hold(target: &RemoteTarget, local: &Path) -> Result<(), String> {
    let lock = target.control.with_extension("hold");
    let failed = |e: std::io::Error| format!("{}: {e}", lock.display());
    let file = std::fs::File::create(&lock).map_err(failed)?;
    if file.try_lock().is_err() {
        return Ok(());
    }
    let mut connected = connect_handshake(local)?;
    let mut buf = [0; 256];
    while connected.read(&mut buf).is_ok_and(|n| n > 0) {}
    Ok(())
}

/// Leave a process running that does [`hold`], on its own: the shell this runs in may end.
fn leave_holding(target: &RemoteTarget) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot find iskra: {e}"))?;
    let mut cmd = Command::new(exe);
    cmd.args(["remote", HOLD, &target.host])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    without_terminal(&mut cmd)
        .spawn()
        .map(drop)
        .map_err(|e| format!("cannot keep the connection open: {e}"))
}

/// The error for a command that acts on this machine, whatever server it talks to, when this shell's iskra talks to
/// another one (`iskra remote --detach`, `iskra remote <host> -- …`).
pub(crate) fn refuse_in_a_remote_shell(what: &str) -> Result<(), String> {
    match std::env::var(ENV_REMOTE) {
        Ok(host) if !host.is_empty() => Err(format!(
            "this shell's iskra talks to {host}, and {what} acts on the machine it runs on; run it \
             on {host}, for example in one of its panes"
        )),
        _ => Ok(()),
    }
}

struct Opts {
    host: String,
    session: String,
    remote_bin: Option<String>,
    detach: bool,
    close: bool,
    hold: bool,
    batch: bool,
    command: Vec<String>,
}

fn parse(args: &[String]) -> Result<Opts, String> {
    let mut opts = Opts {
        host: String::new(),
        session: "main".to_string(),
        remote_bin: None,
        detach: false,
        close: false,
        hold: false,
        batch: false,
        command: Vec::new(),
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--" => {
                opts.command = it.by_ref().cloned().collect();
            }
            "--session" | "-s" => {
                opts.session = it.next().ok_or("--session needs a name")?.clone();
            }
            "--remote-bin" => {
                opts.remote_bin = Some(it.next().ok_or("--remote-bin needs a path")?.clone());
            }
            "--detach" => opts.detach = true,
            "--close" => opts.close = true,
            "--batch" => opts.batch = true,
            HOLD => opts.hold = true,
            s if s.starts_with('-') => return Err(format!("unknown option {s}")),
            s if opts.host.is_empty() => opts.host = s.to_string(),
            s => return Err(format!("unexpected argument {s}")),
        }
    }
    if opts.host.is_empty() {
        return Err(
            "usage: iskra remote <host> [--session S] [--remote-bin PATH] [--batch] [--detach | --close] [-- cmd...]"
                .to_string(),
        );
    }
    if opts.detach && (opts.close || !opts.command.is_empty()) {
        return Err("--detach takes no command and can't be combined with --close".to_string());
    }
    if opts.close && !opts.command.is_empty() {
        return Err("--close takes no command".to_string());
    }
    Ok(opts)
}

/// How `host` is reached, and the local socket forwarded to its server.
pub(crate) fn target_for(
    host: &str,
    remote_bin: Option<String>,
) -> Result<(RemoteTarget, PathBuf), String> {
    let dir = remote::remote_dir();
    // Whoever owns the directory can answer for the host.
    dir.parent()
        .map_or(Ok(()), private_dir)
        .and_then(|()| private_dir(&dir))
        .map_err(|e| format!("cannot use {}: {e}", dir.display()))?;
    let (local, control) = remote::remote_paths(&dir, host);
    let target = RemoteTarget {
        host: host.to_string(),
        control,
        ssh: remote::ssh_program(),
        remote_bin: remote_bin.unwrap_or_else(|| remote::remote_bin(host)),
    };
    Ok((target, local))
}

fn parse_host_arg<'a>(verb: &str, args: &'a [String]) -> Result<&'a str, String> {
    match args {
        [raw] => {
            let host = raw.trim();
            if host.is_empty() || host.starts_with('-') {
                Err(format!("usage: iskra {verb} <host>"))
            } else {
                Ok(host)
            }
        }
        _ => Err(format!("usage: iskra {verb} <host>")),
    }
}

/// `iskra connect-host <host>` and `iskra disconnect-host <host>`: have the open window show
/// `host`'s sessions too, or stop. Connecting logs in from here first, where ssh can ask for a
/// password or about a host key; the window then reuses that master.
pub(crate) fn host_main(op: WireHostOp, socket: &Path, args: &[String]) -> ! {
    let verb = match op {
        WireHostOp::Connect => "connect-host",
        WireHostOp::Disconnect => "disconnect-host",
    };
    let host = parse_host_arg(verb, args).unwrap_or_else(|e| fail(e));
    // The window asked would be one of that host's, not this machine's.
    if let Ok(remote) = std::env::var(ENV_REMOTE)
        && !remote.is_empty()
    {
        fail(format!(
            "this shell's iskra talks to {remote}; run `iskra {verb}` in a shell of the machine \
             the window is on"
        ));
    }
    if op == WireHostOp::Connect {
        // Fail before prompting over ssh if no local daemon is running.
        if let Err(e) = connect_handshake(socket) {
            fail(e);
        }
        let (target, local) = target_for(host, None).unwrap_or_else(|e| fail(e));
        if let Err(e) = Tunnel::open(target, local, MasterMode::Terminal) {
            e.fail();
        }
    }
    let request = ClientMsg::RequestHost {
        host: host.to_string(),
        op,
    };
    match rpc_with_timeout(socket, request, Some(HOST_REQUEST_TIMEOUT)) {
        Ok(ServerMsg::Ok) => {
            match op {
                WireHostOp::Connect => println!("{host} connected"),
                WireHostOp::Disconnect => println!("{host} disconnected"),
            }
            std::process::exit(0);
        }
        Ok(ServerMsg::Error { message }) => fail(message),
        Ok(other) => fail(format!("unexpected reply: {other:?}")),
        Err((124, _)) => fail_code(124, "the window did not answer in time"),
        Err((_, e)) => fail(e),
    }
}

/// `iskra remote <host> …`.
pub(crate) fn main(args: &[String]) -> ! {
    let opts = parse(args).unwrap_or_else(|e| fail(e));
    let (target, local) =
        target_for(&opts.host, opts.remote_bin.clone()).unwrap_or_else(|e| fail(e));

    if opts.close {
        if !master_alive(&target) {
            fail(format!(
                "no iskra remote connection to {} is open",
                opts.host
            ));
        }
        close_master(&target, &local);
        std::process::exit(0);
    }

    if opts.hold {
        hold(&target, &local).unwrap_or_else(|e| fail(e));
        std::process::exit(0);
    }

    let mode = if opts.batch {
        MasterMode::Batch
    } else {
        MasterMode::Terminal
    };
    let tunnel = Tunnel::open(target, local, mode).unwrap_or_else(|e| e.fail());

    if opts.detach {
        let t = &tunnel.target;
        // A window (`--batch`) keeps connections of its own.
        if !opts.batch {
            leave_holding(t).unwrap_or_else(|e| fail(e));
        }
        println!(
            "export ISKRA_SOCKET={}",
            remote::shell_quote(&tunnel.local.display().to_string())
        );
        println!("export {ENV_REMOTE}={}", remote::shell_quote(&t.host));
        println!(
            "export {ENV_REMOTE_CONTROL}={}",
            remote::shell_quote(&t.control.display().to_string())
        );
        println!("export {ENV_SSH}={}", remote::shell_quote(&t.ssh));
        println!(
            "export {ENV_REMOTE_HOST_BIN}={}",
            remote::shell_quote(&t.remote_bin)
        );
        println!("unset ISKRA_PANE ISKRA_TAB ISKRA_SESSION");
        eprintln!(
            "# connected to {}; close with: iskra remote {} --close",
            t.host, t.host
        );
        std::process::exit(0);
    }

    let mut cmd = if opts.command.is_empty() {
        let mut gui = Command::new(find_sibling_binary("iskra-gui"));
        gui.arg("--session")
            .arg(&opts.session)
            .arg("--socket")
            .arg(&tunnel.local);
        gui
    } else {
        let mut c = Command::new(&opts.command[0]);
        c.args(&opts.command[1..]);
        c
    };
    tunnel.apply_env(&mut cmd);
    let mut child = cmd
        .spawn()
        .unwrap_or_else(|e| fail(format!("cannot run {:?}: {e}", cmd.get_program())));
    // Ctrl+C reaches the child (same process group), which may go on after it.
    // SAFETY: setting a signal disposition to SIG_IGN has no handler to race with.
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_IGN);
    }
    let code = match child.wait() {
        Ok(status) => status.code().unwrap_or(1),
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    };
    drop(tunnel.held);
    std::process::exit(code);
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use iskra_server::testing::TestServer;

    /// A stand-in for OpenSSH: the "remote" is this machine, the master is a sleeping process
    /// whose pid sits in the control path, and `-O forward -L a:b` symlinks `a` to `b` (connecting
    /// to a symlink reaches the socket it points at).
    /// Whether the script is the first process of a session, which has no terminal. Without
    /// `/proc` a process that leads its group stands for it: nothing but `setsid` makes this
    /// one do that.
    #[cfg(target_os = "linux")]
    const LEADS_ITS_SESSION: &str = r#"[ "$(cut -d' ' -f6 "/proc/$$/stat")" = $$ ]"#;
    #[cfg(not(target_os = "linux"))]
    const LEADS_ITS_SESSION: &str = r#"[ "$(ps -o pgid= -p $$ | tr -d ' ')" = $$ ]"#;

    fn fake_ssh() -> String {
        FAKE_SSH.replace("LEADS_ITS_SESSION", LEADS_ITS_SESSION)
    }

    const FAKE_SSH: &str = r#"#!/bin/sh
echo "$*" >> "$(dirname "$0")/ssh.log"
ctl=""; op=""; fwd=""; master=0
while [ $# -gt 0 ]; do
  case "$1" in
    -S) ctl="$2"; shift 2 ;;
    -O) op="$2"; shift 2 ;;
    -L) fwd="$2"; shift 2 ;;
    -o) shift 2 ;;
    -M) master=1; shift ;;
    -f|-N|-T) shift ;;
    --) shift; shift; break ;;
    -*) echo "fake ssh: unexpected option $1" >&2; exit 255 ;;
    *) shift; break ;;
  esac
done
case "$op" in
  check) [ -f "$ctl" ] && kill -0 "$(cat "$ctl")" 2>/dev/null; exit $? ;;
  forward)
    # As OpenSSH does: a forward it has is granted, and nothing is made.
    grep -qxF "$fwd" "$ctl.fwd" 2>/dev/null && exit 0
    echo "$fwd" >> "$ctl.fwd"
    ln -s "${fwd#*:}" "${fwd%%:*}"; exit $? ;;
  cancel)
    grep -qxF "$fwd" "$ctl.fwd" 2>/dev/null || exit 255
    rm -f "$ctl.fwd" "${fwd%%:*}"; exit 0 ;;
  exit) kill "$(cat "$ctl")"; rm -f "$ctl" "$ctl.fwd"; exit 0 ;;
esac
if [ "$master" = 1 ]; then
  LEADS_ITS_SESSION &&
    echo "no terminal, askpass: $SSH_ASKPASS_REQUIRE" >> "$(dirname "$0")/ssh.log"
  nohup sleep 600 >/dev/null 2>&1 &
  echo $! > "$ctl"
  exit 0
fi
exec sh -c "$*"
"#;

    /// Written by a child: a file this process has open for writing leaks into whatever another
    /// test forks meanwhile, and running it then fails with "Text file busy".
    pub(crate) fn write_script(path: &Path, body: &str) {
        let status = Command::new("sh")
            .args(["-c", r#"printf %s "$2" > "$1" && chmod 755 "$1""#, "sh"])
            .arg(path)
            .arg(body)
            .status()
            .unwrap();
        assert!(status.success());
    }

    struct Fixture {
        dir: PathBuf,
        /// Kept alive for the test; its socket is what the fake remote reports.
        _server: TestServer,
    }

    impl Fixture {
        fn new(name: &str, remote_protocol: u32) -> Self {
            let server = TestServer::start();
            let dir =
                std::env::temp_dir().join(format!("iskra-remote-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let write_exe = |name: &str, body: &str| {
                write_script(&dir.join(name), body);
            };
            write_exe("ssh", &fake_ssh());
            // The remote `iskra`: answers `ensure-server` for the test server.
            write_exe(
                "remote-iskra",
                &format!(
                    "#!/bin/sh\n[ \"$1\" = ensure-server ] || exit 2\necho 'Welcome to box'\necho 'socket={} protocol={remote_protocol}'\n",
                    server.socket().display()
                ),
            );
            Self {
                dir,
                _server: server,
            }
        }

        fn target(&self) -> RemoteTarget {
            RemoteTarget {
                host: "box".to_string(),
                control: self.dir.join("box.ctl"),
                ssh: self.dir.join("ssh").display().to_string(),
                remote_bin: self.dir.join("remote-iskra").display().to_string(),
            }
        }

        fn local(&self) -> PathBuf {
            self.dir.join("box.sock")
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn tunnels_share_a_master_and_none_closes_it() {
        let fx = Fixture::new("open", PROTOCOL_VERSION);
        let open = || Tunnel::open(fx.target(), fx.local(), MasterMode::Terminal).expect("open");
        let answers = || crate::rpc(&fx.local(), ClientMsg::ListSessions);
        let first = open();
        let second = open();
        assert!(matches!(answers(), Ok(ServerMsg::Sessions(_))));
        drop(first);
        assert!(matches!(answers(), Ok(ServerMsg::Sessions(_))));
        drop(second);
        assert!(master_alive(&fx.target()));

        let log = std::fs::read_to_string(fx.dir.join("ssh.log")).unwrap();
        assert_eq!(log.matches("-O forward -L").count(), 1, "{log}");
        for opt in ["ServerAliveInterval=15", "ControlPersist=60"] {
            assert!(log.contains(opt), "{opt} missing: {log}");
        }
        // Forwards of the user's own ssh config may fail.
        assert!(!log.contains("ExitOnForwardFailure"), "{log}");
        assert!(!log.contains("BatchMode"), "{log}");
        assert!(!log.contains("no terminal"), "{log}");
        assert!(
            log.contains("-- "),
            "remote command went through ssh: {log}"
        );
        close_master(&fx.target(), &fx.local());
        assert!(!master_alive(&fx.target()));
        assert!(!fx.local().exists());
    }

    #[test]
    fn programs_that_connect_at_once_share_one_master() {
        let fx = Fixture::new("race", PROTOCOL_VERSION);
        // Logging in takes a while.
        let slow = fake_ssh().replace("  nohup sleep", "  sleep 0.5; nohup sleep");
        write_script(&fx.dir.join("ssh"), &slow);
        let opened = std::thread::scope(|s| {
            let open = || Tunnel::open(fx.target(), fx.local(), MasterMode::Batch).map(drop);
            [s.spawn(open), s.spawn(open)].map(|t| t.join().unwrap())
        });
        close_master(&fx.target(), &fx.local());
        assert!(opened.iter().all(Result::is_ok), "{opened:?}");
        let log = std::fs::read_to_string(fx.dir.join("ssh.log")).unwrap();
        assert_eq!(log.matches("-N -M").count(), 1, "{log}");
    }

    #[test]
    fn a_forward_whose_socket_is_gone_is_made_again() {
        let fx = Fixture::new("again", PROTOCOL_VERSION);
        let open = || Tunnel::open(fx.target(), fx.local(), MasterMode::Terminal);
        drop(open().expect("open"));
        std::fs::remove_file(fx.local()).unwrap();
        let again = open();
        close_master(&fx.target(), &fx.local());
        again.expect("open again");
    }

    #[test]
    fn a_batch_tunnel_never_prompts() {
        let fx = Fixture::new("batch", PROTOCOL_VERSION);
        drop(Tunnel::open(fx.target(), fx.local(), MasterMode::Batch).expect("open tunnel"));
        let log = std::fs::read_to_string(fx.dir.join("ssh.log")).unwrap();
        for opt in ["BatchMode=yes", "ConnectTimeout=10", "ControlPersist=60"] {
            assert!(log.contains(opt), "{opt} missing: {log}");
        }
        // Nor does an ssh it starts itself, to a jump host.
        assert!(log.contains("no terminal, askpass: never"), "{log}");
        close_master(&fx.target(), &fx.local());
    }

    #[test]
    fn a_batch_tunnel_that_cannot_log_in_says_why_and_how_to_open_it() {
        let fx = Fixture::new("batchfail", PROTOCOL_VERSION);
        write_script(
            &fx.dir.join("ssh"),
            "#!/bin/sh\necho 'box: Permission denied (publickey).' >&2\nexit 255\n",
        );
        let err = Tunnel::open(fx.target(), fx.local(), MasterMode::Batch)
            .err()
            .expect("must fail");
        assert!(matches!(err, TunnelOpenError::Failed(_)), "{err:?}");
        assert!(
            err.message().contains("Permission denied (publickey)"),
            "{err:?}"
        );
        assert!(err.message().contains("iskra connect-host box"), "{err:?}");
    }

    #[test]
    fn a_host_whose_server_does_not_start_says_why() {
        let fx = Fixture::new("nostart", PROTOCOL_VERSION);
        let failure = |remote_iskra: &str| {
            write_script(&fx.dir.join("remote-iskra"), remote_iskra);
            let opened = Tunnel::open(fx.target(), fx.local(), MasterMode::Batch);
            opened.err().expect("must fail").message().to_string()
        };
        let full = failure("#!/bin/sh\necho 'error: no space left on device' >&2\nexit 1\n");
        let old = failure("#!/bin/sh\necho 'error: unknown command `ensure-server`' >&2\nexit 1\n");
        let missing = failure("#!/bin/sh\necho 'sh: iskra: not found' >&2\nexit 127\n");
        close_master(&fx.target(), &fx.local());
        assert!(full.contains("no space left on device"), "{full}");
        assert!(!full.contains("install"), "{full}");
        for told in [old, missing] {
            assert!(told.contains("install the same iskra version"), "{told}");
        }
    }

    #[test]
    fn refuses_a_remote_with_another_protocol() {
        let fx = Fixture::new("version", PROTOCOL_VERSION + 1);
        let err = Tunnel::open(fx.target(), fx.local(), MasterMode::Terminal)
            .err()
            .expect("must refuse");
        assert!(
            matches!(err, TunnelOpenError::ProtocolMismatch(_)),
            "{err:?}"
        );
        assert!(
            err.message()
                .contains(&format!("protocol v{}", PROTOCOL_VERSION + 1)),
            "{err:?}"
        );
        close_master(&fx.target(), &fx.local());
    }

    #[test]
    fn ensure_server_reports_a_running_server_without_starting_another() {
        let server = TestServer::start();
        assert!(wait_until(Duration::from_secs(5), || connect_handshake(
            server.socket()
        )
        .is_ok()));
        let ensured = ensure_server(server.socket(), Path::new("/nonexistent/iskra-server"))
            .expect("running server is reported");
        assert_eq!(ensured.socket, server.socket());
        assert_eq!(ensured.protocol, PROTOCOL_VERSION);
        assert_eq!(EnsuredServer::parse(&ensured.to_line()), Some(ensured));
    }

    #[test]
    fn parses_remote_arguments() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let o = parse(&args(&["box", "-s", "dev", "--", "iskra", "status"])).unwrap();
        assert_eq!((o.host.as_str(), o.session.as_str()), ("box", "dev"));
        assert_eq!(o.command, ["iskra", "status"]);
        assert!(parse(&args(&[])).is_err());
        assert!(parse(&args(&["box", "--detach", "--", "x"])).is_err());
        assert!(parse(&args(&["box", "--bogus"])).is_err());
        let o = parse(&args(&["box", "--detach", "--batch"])).unwrap();
        assert!(o.detach && o.batch);
    }

    #[test]
    fn parses_host_arguments() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(parse_host_arg("connect-host", &args(&["box"])), Ok("box"));
        assert_eq!(
            parse_host_arg("connect-host", &args(&["  box  "])),
            Ok("box")
        );
        for bad in [
            &[][..],
            &[""],
            &["   "],
            &["-oProxyCommand=x"],
            &[" -oProxyCommand=x"],
            &["box", "extra"],
        ] {
            assert!(
                parse_host_arg("connect-host", &args(bad)).is_err(),
                "expected error for {bad:?}"
            );
        }
    }
}
