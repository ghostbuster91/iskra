# Architecture

`iskra` is a GPU terminal emulator for Linux/Wayland and macOS with a persistent multiplexer built in. It is written in Rust on top of [`libghostty-vt`](https://ghostty.org).

This document is the map: the design goals and how the processes and crates fit together. The details live elsewhere:

- [docs/adr/](adr/README.md): architecture decision records
- [docs/performance.md](performance.md): every latency and throughput optimization, and the invariants that must not regress
- [docs/primitives.md](primitives.md): the foundational-primitives philosophy
- [docs/comparison.md](comparison.md): how `iskra` differs from Rex, Muxy, tuios and other similar projects
- [docs/workflows.md](workflows.md): agent status, the sidebar, `iskra wt`, Neovim and the CLI, from the user's side
- [docs/install.md](install.md), [docs/configuration.md](configuration.md), [docs/keybindings.md](keybindings.md): installing, configuring and the default shortcuts

## Goals

- **Parse every byte once.** No terminal-in-terminal re-serialization as with a terminal running `tmux`, while sessions stay persistent and detachable ([ADR-0001](adr/0001-single-parse-client-server.md)).
- **Modern protocols without passthrough.** Kitty keyboard and graphics, OSC 7/8/9/52/133/777/7501, focus events and synchronized output (DEC mode 2026) work the same in every pane.
- **Native chrome.** Tabs, the sidebar, popups, pickers and hint labels are drawn on the GPU, not with box-drawing characters in the grid ([ADR-0003](adr/0003-wayland-sctk-wgpu-cosmic-text.md)).
- **No toolkit.** On Linux, Wayland only: no GTK or GNOME dependencies, low-latency Vulkan presentation, HarfBuzz shaping with ligatures and Nerd Fonts, and full XKB support including `AltGr` dead keys. On macOS, AppKit and Metal directly ([ADR-0040](adr/0040-macos-appkit-shell-and-os-crate.md)).
- **Extended from outside the process.** Every operation is a CLI verb and every state change is an event, so integrations (`workmux`-style worktree flows, `smart-splits.nvim`, `claudecode.nvim`, agent hooks) never run inside the render or PTY loop.
- **Fast by default.** Latency and throughput are features, guarded by a benchmark gate ([docs/performance.md](performance.md)).

## Core invariant: one parse, on the server

`iskra` separates owning sessions from drawing them, without re-serializing the VT stream ([ADR-0001](adr/0001-single-parse-client-server.md)):

```text
                     length-prefixed postcard over a Unix socket
┌───────────────────────────┐                      ┌──────────────────────────┐
│       iskra-server        │ ── FrameUpdate ────► │        iskra-gui         │
│                           │    dirty rows,       │                          │
│  PTY ──► libghostty-vt    │    images, events    │  SCTK/Wayland + wgpu     │
│          (parsed ONCE)    │                      │  cached cosmic-text      │
│                           │ ◄── FrameAck ─────── │  shaping                 │
│  KeyEncoder ◄─────────────┼──── WireKeyEvent ─── │                          │
│  (live Kitty flags)       │     key, mods, text  │  GPU chrome: tabs,       │
│                           │                      │  sidebar, popups, hints  │
│  sessions, tabs, splits,  │                      └──────────────────────────┘
│  popups, agent status     │ ◄── iskra CLI ────── scripts, editors, agent hooks
└───────────────────────────┘     (--json, events)
```

**The server** (`iskra-server`) is a single-threaded `calloop` daemon. It owns every PTY, every `iskra_vt::Terminal` and all session/tab/split/popup state. It answers terminal queries (DA, XTVERSION, OSC replies) itself, so they never wait on a client. It has no locks and no Wayland or GPU dependencies, and threads only for writing to the disk and other work that can block, which share no state with the loop. Blocking work such as git or filesystem scans stays off its loop. `SIGTERM`, `SIGINT` and `SIGHUP` end the loop, so it stops in order and removes its socket.

**The GUI** (`iskra-gui`) is a thin Wayland client with no PTYs. It receives dirty rows, layout updates and events, shapes and draws them, and sends back raw key events. The server encodes keys with the pane's live Kitty keyboard flags, so the GUI never needs to know what mode a program is in. The GUI (and `iskra ensure-server` / `iskra stdio`) starts the server if none is running — in its own transient systemd user scope (`app.slice`, `OOMPolicy=continue`, `--collect`) when the launcher runs under the systemd user manager or lingering is enabled for the user, so an OOM kill in a pane never trips `OOMPolicy=stop` on the GUI's or compositor's unit and lingering remote daemons survive `KillUserProcesses=yes`. Otherwise it is a direct detached spawn (`ISKRA_NO_SYSTEMD=1` forces that): a server started over ssh without lingering stays in the login session's scope, because the user manager stops after the last logout unless lingering is on ([ADR-0033](adr/0033-server-in-its-own-systemd-scope.md)).

One window can talk to several servers: its own, and the daemons of other hosts reached through `iskra remote` ([ADR-0029](adr/0029-one-window-several-servers.md)). It is attached to one of them, the one whose session is on screen, and is sent frames by that one alone; the others give it their overview, events and Inbox for the sidebar, the attention queue and the Inbox. A server id exists only in the GUI (`servers::ServerId`), never on the wire, and no daemon knows of another: `iskra connect-host` reaches the window through the local daemon, which only passes the host's name on (`ClientMsg::RequestHost`). A message about the session on screen (frames, layout, prompts, clipboard) is dropped unless it came from the shown server (`app::hosts::delivery`).

**Geometry belongs to the server.** It computes every pane rectangle and resizes PTYs; the GUI only draws what it is told.

**What a client sees is separate from the layout** ([ADR-0015](adr/0015-pane-views-separate-from-layout.md)). A pane is a PTY, a terminal and a grid of one size; the layout arranges and sizes panes; a view is the set of panes one client is sent frames for. The GUI's view is whatever the layout of its attached session shows. Any client can also watch single panes (`ClientMsg::WatchPane`) and size a session without a window (`ClientMsg::ResizeSession`), with no attach. Every frame built for a pane's live screen goes to all the viewers that follow it.

**Scroll position belongs to a client** ([ADR-0027](adr/0027-per-client-scroll-position.md)). The terminal's own viewport stays on the live screen. A client that scrolls into a pane's history gets a view of its own on the server: a tracked row, the rows that client holds, and frames built for it alone. Other viewers of the pane stay where they are, typing (a key the pane is sent, or a paste) takes only the typist back to the bottom, Enter alone takes a window back without being sent, and a view stays on the text it showed while output arrives. Copy mode holds the client's view of its pane (`ClientMsg::HoldView`), so output arriving while it is open goes below the text being read, even when it was opened at the bottom.

**Backpressure** is one frame in flight: the server sends the next `FrameUpdate` when the GUI acknowledges the previous one (or after 50 ms without an answer), flushes interactive input immediately, and paces bursts at the refresh rate of the display (4 ms when it is not known). See [docs/performance.md](performance.md).

**The wire format** is versioned. Any change to it bumps `PROTOCOL_VERSION` in `crates/iskra-proto/src/lib.rs`, and the socket filename embeds that version, so a new client never talks to an old daemon.

## Crates

| Crate | Responsibility |
| :--- | :--- |
| **`iskra-os`** | What differs between Linux and macOS below the GUI, with `libc` as its only dependency: socket peer credentials, another process's working directory, name, binary and children and its parent, session and terminal, non-blocking pipes and sockets, opening a file without blocking on it, and the program that opens things on the desktop ([ADR-0040](adr/0040-os-crate.md)). |
| **`iskra-proto`** | The wire contract shared by server, GUI and CLI: `ClientMsg` / `ServerMsg`, the `Wire*` types, length-prefixed `postcard` framing, the socket path and the event-type table. |
| **`iskra-vt`** | Safe wrapper over the `libghostty-vt` C library, found through `pkg-config` ([ADR-0002](adr/0002-rust-and-libghostty-vt-c-abi.md)). Exposes a `!Send`/`!Sync` `Terminal` with incremental dirty-row snapshots, key/mouse/focus/paste encoders, scrollback search and extraction, Kitty graphics storage and Unicode-placeholder decoding, and `iskra`'s own OSC 133 and OSC 7501 handling. |
| **`iskra-server`** | The daemon described above: PTYs, terminals, layout ([ADR-0004](adr/0004-mux-domain-and-layout-model.md)), agent status and the event bus ([ADR-0005](adr/0005-event-stream-and-foundational-primitives.md)). |
| **`iskra-gui`** | The client. A library that knows no window system (`AppCore`), and a binary that puts a window around it: the Wayland shell (`wayland/`) or the AppKit one (`macos/`), over a shared `shell.rs`. SCTK + xkbcommon input, `wgpu` rendering (`Mailbox`, frame latency 2), content-addressed row/run caches over `cosmic-text`, Kitty image compositing ([ADR-0006](adr/0006-kitty-graphics-forwarding.md)), copy mode, hints, the sidebar, the palette, the client-side title bar ([ADR-0012](adr/0012-client-side-title-bar.md)) and desktop notifications. The library half (`app::AppCore`, the renderer, shaping and all chrome logic) is free of window-system code and asks for platform work through `platform::PlatformEffect`; the binary half (`main.rs`, `wayland/`) is the Wayland shell that drives it. |
| **`iskra-config`** | Hand-written, zero-dependency TOML parser; the format-neutral config tree (`Value` / `Table`) and its validation (`Config::from_table`); built-in themes, Ghostty and iTerm2 theme import, and chrome palette derivation; keybinding and leader specs; agent adapter and context-file settings; the `[open]` router (target parsing, rule matching, placeholder expansion) that the GUI and `iskra open` both run ([ADR-0031](adr/0031-file-and-uri-opener-routing.md)); `iskra open` asks the window that shows its pane to route first ([ADR-0039](adr/0039-iskra-open-is-routed-by-the-window.md)). |
| **`iskra-lua`** | `config.lua` & `iskra do`: evaluates Lua in a sandboxed Lua 5.4 state (memory cap, instruction budget, `require` confined to the config/script directory) and reads the returned config table into `iskra-config`'s tree. Keeps the state of a config that registered actions or event handlers and runs them as coroutines for the GUI ([ADR-0023](adr/0023-lua-actions-as-coroutines-in-the-gui.md), [ADR-0024](adr/0024-lua-event-handlers-session-themes-and-do.md)), and drives standalone `iskra do` scripts over a synchronous `ScriptHost`. Linked by `iskra-gui` and `iskra-cli` only, never by the daemon ([ADR-0022](adr/0022-client-side-lua-config.md)). |
| **`iskra-nvim`** | Neovim socket discovery (`$XDG_RUNTIME_DIR/nvim.<pid>.<n>`), peer-credential verification, and msgpack-rpc `nvim_exec_lua` calls that never block on a busy Neovim for long, shared by `iskra-server` (`OpenInEditor`) and `iskra-cli` (`editor reveal`). |
| **`iskra-fuzzy`** | The fuzzy matcher the palette and the command history share, so that both rank alike. No dependencies. |
| **`iskra-history`** | The history of shell commands ([ADR-0038](adr/0038-command-history.md)): an SQLite database (the C library, found through `pkg-config`), searching it, importing `.zsh_history` and zsh-histdb, which project a directory belongs to, and the patterns of commands to leave out. Blocking and without IPC; linked by `iskra-server`, which has a thread for it. |
| **`iskra-transfer`** | Files and directories as one byte stream, for `iskra upload` / `download` and pastes into remote panes, and the directory pasted files are kept in ([ADR-0032](adr/0032-file-transfer-over-the-ssh-master.md)). No dependencies; linked by `iskra-gui` and `iskra-cli` only. |
| **`iskra-version`** | The `--version` line of `iskra`, `iskra-gui` and `iskra-server`: the workspace version and the commit, which its build script takes from `ISKRA_COMMIT` (set by the flake) or from git. No dependencies. |
| **`iskra-cli`** | The `iskra` binary: multiplexer verbs, `status` / `wait` / `send` / `capture`, `events --json`, `input` / `pick`, `set-status`, `open`, `upload` / `download`, config and theme management, agent `fork` / `review` / `handoff`, and `iskra wt` worktree automation. Git logic lives only here, never in the daemon. |
| **`iskra-bench`** | Headless benchmarks over the real server, VT, IPC and shaping code, with a JSON regression gate (`nix run .#bench -- --check BASELINE`). |
| **`iskra-wlinput`** | Test tool: a virtual keyboard (real US keymap, real evdev codes) and pointer for the Wayland smoke, `nix run .#e2e-wayland`, and keys for the one under GNOME's compositor, `nix run .#e2e-mutter`. Installed to `libexec/iskra`, not `bin`. Does nothing off Linux. |

## Layout model

A **session** holds **tabs**, and each tab holds a binary tree of **splits** with panes at the leaves, plus one floating **popup** layer ([ADR-0004](adr/0004-mux-domain-and-layout-model.md), `crates/iskra-server/src/layout.rs`).

- Tabs live in numbered, sparse slots (`1`–`9`, `0` for 10): `Alt+5` opens tab 5 whether or not there is a tab 4. Closing a tab renumbers the ones left in its session to `1..N`, and each one that changed number reports `tab.moved`. With `[terminal] renumber_tabs = false` a tab keeps its number until it is moved.
- `SplitAxis::Horizontal` means left/right and `Vertical` means top/bottom, as in `tmux`.
- Splits divide the window in pixels, and each pane's grid is what fits inside `window.padding` on every side, so neighbouring panes' text never touches ([ADR-0013](adr/0013-pixel-layout-with-per-pane-padding.md)). Other windows on the session scale that layout to their own cell size.
- Sessions survive the GUI: closing the window detaches, and starting the GUI again reattaches.
- A session can also be headless (`iskra new-session`): pinned to a fixed size and hidden from the GUI, for scripted TUI testing. `iskra resize-session` changes that size later.

## Extension points

The daemon runs no scripts. The config can be Lua (`config.lua`), evaluated by the GUI and the CLI, which send the daemon its part of it ([ADR-0022](adr/0022-client-side-lua-config.md)); its actions and `iskra.on` event handlers run as coroutines in the GUI and ask the daemon for what they need the way any client does ([ADR-0023](adr/0023-lua-actions-as-coroutines-in-the-gui.md), [ADR-0024](adr/0024-lua-event-handlers-session-themes-and-do.md)), and `iskra do` runs standalone scripts with the same `iskra` Lua API over the CLI's socket. Everything outside the core talks to it the way any other program would:

- **CLI verbs** for every operation, with `--json` output from those that return something (see [docs/workflows.md](workflows.md)). Inside a pane the CLI picks up `ISKRA_SOCKET`, `ISKRA_SESSION`, `ISKRA_TAB` and `ISKRA_PANE`, so it acts on the right target by default.
- **The event stream**: `iskra events --json` streams `session.*`, `tab.*`, `pane.*`, `layout.changed`, `status.changed`, `agent.session_changed` and more, with server-side filtering. With no subscribers, emitting an event costs a single branch ([ADR-0005](adr/0005-event-stream-and-foundational-primitives.md)).
- **Shell integration**: the server loads the zsh plugin from `contrib/shell` into the shells it starts (`crates/iskra-server/src/shell.rs`), so commands are marked with `OSC 133` without setup ([ADR-0034](adr/0034-shell-integration-loaded-by-the-server.md)).
- **Command history**: zsh reports each command on a socket beside the daemon's (`server-v<N>.history`). A thread (`crates/iskra-server/src/history.rs`) reads it, passes the reports through the event loop, which knows sessions and settings, and writes `~/.local/state/iskra/history.db`. It also answers `SearchHistory`, `ImportHistory` (in batches, between other work) and `DeleteFromHistory` ([ADR-0038](adr/0038-command-history.md)). `Ctrl+R` in zsh asks for a command over the same socket and keeps its connection open; the event loop shows the search as a prompt in the window (`WireUiPromptKind::History`, the way of `iskra pick`), and the answer goes back over that connection. With no window it closes unanswered and zsh searches its own history. The text also names the command in `ServerMsg::CommandFinished`, for the notification, if it is here by then. `crates/iskra-gui/src/history_search.rs` is the search in the window, which asks every server of its scope and merges the answers. The event loop never touches the database, and nothing read from a terminal's output is recorded.
- **Session restore**: the server saves its sessions, tabs, splits and directories in `~/.local/state/iskra/sessions/` and opens them again when it starts (`crates/iskra-server/src/restore.rs`; `kept.rs` keeps a pane that was killed in what is saved for 5 s, [ADR-0036](adr/0036-sessions-restored-at-start.md)).
- **Time marks**: the server keeps when the commands of a pane ran and sends those on screen with its frames; each window decides whether to draw them, and marks the ones that failed ([ADR-0035](adr/0035-time-marks.md)).
- **Agent status** through the [`OSC 7501` Program Status Protocol](https://www.superlogical.com/rex/docs/build/program-status) or `iskra set-status`. It drives the sidebar, the attention queue and notifications.
- **Agent sessions**: each pane can carry an opaque agent session id, and config-driven adapters describe how to fork, prompt, review and resume each agent CLI ([ADR-0011](adr/0011-agent-session-identity-and-cli-adapters.md)). One reported by the agent's own process is saved with the pane and resumed after a restart by `iskra resume` (`crates/iskra-server/src/conversation.rs`, [ADR-0037](adr/0037-conversations-resumed-after-a-restore.md)).
- **Structured pane state & RPC** (`iskra pane`): any program in a pane (or a sidecar client connected to `$ISKRA_SOCKET`) can publish bounded JSON state (`iskra pane set-state`) or register named RPC methods (`iskra pane serve`), while agents query `iskra pane state` / `iskra pane caps` and invoke `iskra pane call` locally or across hosts over `iskra remote` with zero plugin code inside `iskra-server` ([ADR-0030](adr/0030-pane-structured-state-and-rpc.md)).
- **`contrib/`**: the Claude Code plugin (status and session hooks plus the `/iskra:merge` skill), the Pi extension (`contrib/pi`, TypeScript that Pi loads; it shares the plugin's skills), the Antigravity CLI plugin (`contrib/agy`, one hook script), Neovim shims for `smart-splits.nvim` and `claudecode.nvim`, and a zsh plugin. They depend on CLI behavior and are kept in sync with it.

## Logs and crashes

Diagnostics go to `stderr`, and `stderr` goes to a file when nobody chose a place for it ([ADR-0021](adr/0021-log-files-and-crash-reports.md)). The files are in `$XDG_STATE_HOME/iskra/` (usually `~/.local/state/iskra/`):

| File | Written by |
| :--- | :--- |
| `server-v<N>.log` | A daemon that the GUI or `iskra ensure-server` started. Named after its socket, so each protocol version has its own. |
| `gui.log` | Every GUI window whose `stderr` is not a terminal or a regular file, which is the case when a launcher or the compositor starts it. A GUI panic is written here in any case. |
| `<name>.old` | The previous file. A log that passes 4 MiB is moved here and a new one started, also while the daemon or GUI keeps running, so a log and its `.old` stay near 8 MiB however long the process lives. |

Each run begins with `--- <program> started <UTC time> pid <n> proto v<n> ---`. A panic in the daemon or the GUI leaves a `--- <program> panic … ---` block with the message, the location and a backtrace. A crash from a signal (a segfault inside `libghostty-vt`) leaves no block; look for a core dump with `coredumpctl list iskra-server`.

A daemon that should have got its own systemd scope but didn't has a line `--- iskra-server starts without its own systemd scope <UTC time>: <reason> … ---` before its start line, after whatever `systemd-run` printed.

When the daemon goes away, each attached window sends a desktop notification naming the daemon's log before it closes.

A daemon started by hand (`iskra-server`, `iskra server`) keeps the `stderr` it was given. `ISKRA_LOG=stderr` makes the GUI and the daemon it starts do the same.

## Debugging

Each subsystem has an opt-in environment flag. It is read once at startup and costs nothing when unset. The flags write to `stderr`: for the GUI that is the terminal it was started from, and for a daemon the GUI started it is the daemon's log file (see above).

| Flag | Where | Logs to `stderr` |
| :--- | :--- | :--- |
| `ISKRA_DEBUG_KEYS=1` | `iskra-gui` | Wayland key codes, keysyms, UTF-8, modifiers and raw XKB masks, leader transitions, and how each key was handled. |
| `ISKRA_DEBUG_MOUSE=1` | `iskra-gui` | Button presses, pane and cell coordinates, the program's mouse-tracking state, and `Shift` bypass. |
| `ISKRA_DEBUG_OSC=1` | `iskra-server` | Clipboard writes, pwd changes, hyperlink queries, notifications, progress reports, BEL and OSC 133 prompt marks. |
| `ISKRA_DEBUG_IPC=1` | `iskra-server`, `iskra-gui` | Connections, disconnects with their reason, and each protocol message by name and size, plus server error text and event names. Frames, frame acks, key/mouse/scroll input and image data are skipped unless set to `all`. Payloads are never logged. |
| `ISKRA_DEBUG_RENDER=1` | `iskra-gui`, `iskra-server` | Per-frame GPU phase timings, IPC decode, cache hit rates, and server-side VT/snapshot/sync-deferral timings. |

`Ctrl+b ?` (or `Ctrl+Shift+O`) also opens an in-window overlay with the session, viewport size, tab and pane counts, live Kitty keyboard flags and the key reference.

## Acknowledgments

- [btmux](https://github.com/btmux-dev/btmux) shaped the client–server pipeline audit, style-span cell transmission (`WireCellRun::Span`), dirty-row-only GUI work, and the `IUTF8` / `ECHOK` / `IMAXBEL` PTY `termios` setup.
- [key-to-photon](https://github.com/buntec/key-to-photon) inspired the `server_key_to_frame_single_char` benchmark and the end-to-end typing-latency method.
- [tuios](https://github.com/Gaurav-Gosain/tuios) inspired the unified Inbox modal (`Ctrl+b i`), `[agents.approvals]` one-key approvals, queued `iskra ask-human` questions with verified human provenance, and the server-side agent mailbox (`iskra mail`).
