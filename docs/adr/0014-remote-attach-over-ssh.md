# ADR-0014: Remote Attach over an OpenSSH Control Master and Unix-Socket Forward

- **Status:** Accepted
- **Date:** 2026-12-06

## Context

`iskra-server` is a persistent per-user daemon, so the natural place for long-running agents is a
server that keeps running on another machine (a workstation, a cloud VM) while the GUI comes and
goes. Superlogical Rex is built around exactly that, and the 2026-12-05 write-up of it (laiso,
"#28 Rex") argues that a headless remote server is worth more than the client app. iskra listed
"Remote Transport over SSH" as its last foundational primitive (`docs/primitives.md`).

Constraints:

- **No wire change.** The protocol is already length-prefixed `postcard` frames over a byte stream,
  with a `Hello`/`Welcome` handshake that refuses a different `PROTOCOL_VERSION`.
- **No network code in the daemon** (ADR-0001, ADR-0005): no listener on TCP, no TLS, no auth,
  no PAM. Authentication, host keys, agent forwarding, jump hosts and `~/.ssh/config` already work
  in OpenSSH.
- The GUI and CLI both open **many short connections** (each `iskra <verb>` is one RPC, the GUI
  holds one long one). One SSH handshake per CLI call would be slow.
- Several GUI features run the `iskra` CLI as a child process (`fork`, `review`, `handoff`,
  `wt finish`, `layout-apply`). They read git state, transcripts and worktrees where the panes
  live, not where the window is.

## Decision

`iskra remote <host>` (in `iskra-cli`, `crates/iskra-cli/src/remote.rs`):

1. Opens an OpenSSH **control master**: `ssh -f -N -M -S <ctl> -o ControlPersist=no
   -o StreamLocalBindUnlink=yes host`, or reuses one that `-O check` finds alive. ssh's own
   prompts (passwords, host keys) use the terminal.
2. Runs `iskra ensure-server` **on the remote** through the master. It starts the daemon in its
   own process group if none is listening, and prints `socket=<path> protocol=<v>`. A different
   protocol version is refused before anything connects, with a message to install the same
   iskra version on both machines.
3. Adds a **Unix-socket forward** on the master: `ssh -S <ctl> -O forward -L <local.sock>:<remote.sock>`.
   Every connection to the local socket becomes its own SSH channel on the one TCP connection, so
   CLI calls cost a channel open, not a handshake.
4. Runs `iskra-gui --socket <local.sock>`, or `-- <cmd>`, with `ISKRA_SOCKET`, `ISKRA_REMOTE`
   (the host) and `ISKRA_REMOTE_CONTROL` (the master) set and the local `ISKRA_PANE`/`TAB`/`SESSION`
   removed. When it exits, a master this process started is closed and the local socket removed.
   `--detach` leaves the master running and prints `export` lines for other shells; `--close`
   ends it.

Sockets live in `$XDG_RUNTIME_DIR/iskra/remote/`, named after the host (shortened, plus a hash,
to stay under the 108-byte `sun_path` limit), never derived from `$ISKRA_SOCKET`, which `--detach`
points at the forward.

The GUI, when `ISKRA_REMOTE` is set:

- connects without ever spawning a local server on the forwarded path,
- shows `iskra [host:session]` in the window title,
- runs its CLI children **on the remote** through the master
  (`ssh -S <ctl> -T host -- 'iskra' 'fork' '%12' …`, via `agent_cli::CliRunner`),
- pastes send-to-agent payloads inline, never into a local context file the remote agent can't read.

Shared helpers (paths, shell quoting, the `ensure-server` line) live in `iskra_proto::remote`.

## Consequences

- **Zero daemon and wire changes**; the remote server sees ordinary local clients. Anything that
  works locally works remotely, including `iskra events`, `wait`, `send`, and agent hooks, which
  run on the remote and talk to its server directly.
- **SSH does the security.** No new listener, credentials or trust store. `~/.ssh/config`
  (ports, keys, `ProxyJump`) applies unchanged.
- **Latency:** `FrameAck` backpressure keeps one frame in flight, so over a WAN the frame rate is
  bounded by the round-trip time. Input is still flushed immediately. Typing over a high-latency
  link feels like any remote terminal; this ADR doesn't add prediction.
- **A dropped connection ends the GUI** (the server closes on EOF). The remote sessions keep
  running in the daemon; run `iskra remote <host>` again to reattach.
  *(Amended 2026-12-18: every master gets `ServerAliveInterval=15`/`ServerAliveCountMax=3`, so a
  dead link ends within a minute. `--batch` opens one that never prompts (`BatchMode`,
  `ConnectTimeout=10`) and ends by itself a minute after its last channel (`ControlPersist=60`);
  a window that shows other hosts too opens them that way, [ADR-0029](0029-one-window-several-servers.md).
  There, a lost host is retried and the window stays.)*
  *(Amended 2026-12-27: every master has `ControlPersist=60` and no process closes one except with
  `--close`. A window, a shell or an upload may be using a master another one opened, and
  `ssh -O exit` cuts them all off. `iskra remote` holds one connection to the forward while its window
  or command runs, and `--detach` leaves a process that holds one until the master ends: a listening
  forward alone does not keep a master alive.)*
- **Host-local GUI features stay local:** opening a hinted file path or `file://` URL, desktop
  notifications and the clipboard act on the machine with the window. That is right for the
  clipboard and notifications; opening remote file paths locally is a known limitation.
  *(Amended 2026-12-28: since [ADR-0031](0031-file-and-uri-opener-routing.md) a file opens in the
  editor on the pane's host, and the desktop's opener takes only files of the window's own machine.)*
- **Daemon lifetime on the remote** follows the user's session rules there: with systemd-logind's
  `KillUserProcesses=yes`, run `loginctl enable-linger` on the remote so the daemon survives
  logout.
- **Both machines need the same iskra version** (the protocol check says so).
- Tested at two levels: `iskra-cli` unit tests drive the tunnel logic against a fake `ssh`
  (`-L` forwards become symlinks) and a real `TestServer`; `nix run .#e2e-wayland` attaches the
  real `iskra-gui` through `iskra remote` over a loopback `sshd`.
