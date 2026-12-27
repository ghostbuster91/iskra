# ADR-0016: Version-Independent Daemon Discovery

- **Status:** Accepted
- **Date:** 2026-12-06

## Context

Each protocol version listens on its own socket, `server-v{PROTOCOL_VERSION}.sock`, so a new client never talks to a daemon it cannot decode. The version changes often (30 versions so far). After an upgrade that bumps it (on NixOS, every `nixos-rebuild` with such a change), the new GUI spawns a fresh daemon on the new socket. The old daemon keeps running with all its sessions on the old socket, and nothing points to it. Its sessions are invisible and unreachable, and the only way to stop it is to find its pid by hand.

muxy solves this with a full version negotiation: it keeps a compatible server, and otherwise leaves the old one alive until its terminals end and asks the user before killing anything. iskra needs less than that. It needs a way for a client of any version to find out that another daemon exists, what it holds, and how to reach or stop it.

## Decision

**A frozen wire prefix.** `postcard` encodes an enum variant as its index. The first variants of `ClientMsg` and `ServerMsg` keep their index and fields forever:

| index | `ClientMsg` | `ServerMsg` |
| :--- | :--- | :--- |
| 0 | `Hello { protocol_version: u32 }` | `Welcome { protocol_version: u32 }` |
| 1 | `Inventory` | `Inventory(Inventory)` |
| 2 | | `Error { message: String }` |

`Hello`/`Welcome` have been variant 0 with one `u32` since v1, so every daemon ever shipped answers a `Hello` in its own version with a `Welcome`. `Inventory` (from v31, `daemons::INVENTORY_SINCE`) returns the daemon's protocol version and, per session, its name, tab count, pane count and attached clients. The server answers it with or without a handshake. A `Hello` with the wrong version gets the frozen `Error`, so from v31 on a mismatched client reads a reason instead of a misdecoded frame. `stable_wire_prefix_never_changes` in `iskra-proto` pins the bytes; new variants go after the prefix.

**Discovery** (`iskra_proto::daemons`). Scan `default_socket_dir()` (ignoring `ISKRA_SOCKET`) for `server-v{N}.sock`. For each one, connect with a 250 ms timeout. Refused means **dead** (a stale file). For N ≥ 31 send `Inventory`; for older daemons send `Hello { N }` and expect `Welcome`. The pid comes from `SO_PEERCRED`, so it is known for daemons of any version.

**Surfaces:**

- **`iskra daemons [--json]`** lists every daemon with its version, pid, state and sessions, and collapses dead sockets into one line. For a daemon older than v31 it runs that daemon's own `iskra ls`. It prints an attach command using that daemon's own `iskra-gui`. Both binaries are found next to `/proc/<pid>/exe`, which on Nix is the old store path and is kept alive by the running process. Nothing is offered when the executable was replaced (`(deleted)`), because its siblings then belong to another build.
- **`iskra daemons stop <vN|old> [--yes]`** lists what will end, asks on a terminal (`--yes` otherwise), checks the pid runs an `iskra-server` binary, sends `SIGTERM`, waits for the socket to refuse connections and removes it. It refuses to stop the daemon the CLI itself talks to. **`iskra daemons prune`** removes dead socket files.
- **`iskra status` / `iskra ls`** print a one-line note on stderr when other daemons hold sessions (`iskra ensure-server` too, so that `iskra remote` and `iskra connect-host` tell of those on the host), e.g. `note: 1 session on an older iskra-server (v30); see iskra daemons`.
- **`iskra-gui`** shows the same line as a startup toast. The probe runs once, after connecting locally, and only if no config-error toast is already shown.

`PROTOCOL_VERSION` 30 → 31.

## Consequences

- An upgrade no longer hides sessions. The old daemon keeps running until the user attaches to it with its own GUI, or stops it after confirming. One whose last session has ended goes on too, but only `iskra daemons` still tells of it. Nothing is killed automatically.
- The frozen prefix is a permanent constraint: `Inventory`'s fields can never change. Anything richer goes in a new variant after the prefix, or in a new frozen variant that daemons of that version and later answer.
- Daemons from v30 and earlier can't list their sessions to a newer client. Their own `iskra ls` covers that while their store path exists.
- Probing costs one connect and one round trip per socket file, and the current daemon is skipped. A hung daemon costs at most 250 ms, on the CLI's status/ls path and once at GUI startup. None of it touches the daemon's hot path.
- This also pairs with remote attach over SSH ([ADR-0014](0014-remote-attach-over-ssh.md)): when client and remote server versions drift independently, the frozen `Hello`/`Inventory`/`Error` prefix lets a client explain the mismatch instead of failing to decode.
