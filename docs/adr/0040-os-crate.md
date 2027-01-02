# ADR-0040: `iskra-os`: One Crate for What Linux and macOS Answer Differently

- **Status:** Accepted
- **Date:** 2027-01-02

## Context

The daemon and the CLI asked Linux directly. `/proc/<pid>/{cwd,comm,exe,stat,task}` for a pane's working directory, foreground program and children; `SO_PEERCRED` for who is on a socket; `pipe2` and `SOCK_CLOEXEC`. The same few calls were repeated in `iskra-proto`, `iskra-nvim`, `iskra-server`, `iskra-cli`, `iskra-vt` and (through `/proc/self`, to avoid a `libc` dependency) `iskra-config`.

A port to macOS is in the works on the `macos` branch. macOS has none of these, so every new use of `/proc` on `main` was one more thing to port there.

## Decision

1. **`iskra-os`, a crate with `libc` and nothing else, holds what differs below the GUI.** Peer credentials (`SO_PEERCRED`; `getpeereid` + `LOCAL_PEERPID`), process lookups (`/proc`; `libproc`), the current uid, the host name, non-blocking close-on-exec pipes and sockets, noticing that the reader of a pipe is gone, holding a file open without blocking on it (`O_PATH` and `/proc/self/fd`; `O_NONBLOCK` and `/dev/fd`), and the desktop's opener (`xdg-open`; `open`). Every other crate calls it.
2. **A question goes in with both answers**, not behind a `cfg` at the call site.
3. **It links into the daemon**, so it carries the panic lints of [ADR-0017](0017-enforced-crate-boundaries-and-panic-free-daemon.md).
4. **`iskra-proto` may depend on it and on nothing else of ours.** Its `forbidden-transitive` entry is `iskra-*` with `!iskra-os`; a leading `!` lets a crate through that another entry matches. The architecture check also reads `[target.'cfg(..)'.dependencies]` tables into the same allowlist.

## Consequences

- iskra still runs on Linux only. What the port needs besides this crate, the window above all, is not here.
- CI on `main` has no macOS runner, so nothing there compiles the macOS half. The `macos` branch does.
- A replaced binary cannot be told from the original on macOS unless its file is gone, so `iskra daemons` may offer the companions of a newer build there.
- macOS names a script run through its `#!` line after the interpreter, where Linux names it after the script.
