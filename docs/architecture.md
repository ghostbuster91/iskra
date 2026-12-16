# Architecture

`iskra` is a GPU terminal emulator for Linux/Wayland with a persistent multiplexer built in. It is written in Rust on top of [`libghostty-vt`](https://ghostty.org).

This document is the map: the design goals, how the processes and crates fit together, and how the project got here. The details live elsewhere:

- [docs/adr/](adr/README.md): architecture decision records
- [docs/performance.md](performance.md): every latency and throughput optimization, and the invariants that must not regress
- [docs/primitives.md](primitives.md): the foundational-primitives philosophy and the comparison with Rex
- [docs/workflows.md](workflows.md): agent status, the sidebar, `iskra wt`, Neovim and the CLI, from the user's side
- [docs/install.md](install.md), [docs/configuration.md](configuration.md), [docs/keybindings.md](keybindings.md): installing, configuring and the default shortcuts

## Goals

- **Parse every byte once.** No terminal-in-terminal re-serialization as with a terminal running `tmux`, while sessions stay persistent and detachable ([ADR-0001](adr/0001-single-parse-client-server.md)).
- **Modern protocols without passthrough.** Kitty keyboard and graphics, OSC 7/8/9/52/133/777/7501, focus events and synchronized output (DEC mode 2026) work the same in every pane.
- **Native chrome.** Tabs, the sidebar, popups, pickers and hint labels are drawn on the GPU, not with box-drawing characters in the grid ([ADR-0003](adr/0003-wayland-sctk-wgpu-cosmic-text.md)).
- **Wayland only, no toolkit.** No GTK or GNOME dependencies, low-latency Vulkan presentation, HarfBuzz shaping with ligatures and Nerd Fonts, and full XKB support including `AltGr` dead keys.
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

**The server** (`iskra-server`) is a single-threaded `calloop` daemon. It owns every PTY, every `iskra_vt::Terminal` and all session/tab/split/popup state. It answers terminal queries (DA, XTVERSION, OSC replies) itself, so they never wait on a client. It has no locks, no threads and no Wayland or GPU dependencies. Blocking work such as git or filesystem scans stays off its loop.

**The GUI** (`iskra-gui`) is a thin Wayland client with no PTYs. It receives dirty rows, layout updates and events, shapes and draws them, and sends back raw key events. The server encodes keys with the pane's live Kitty keyboard flags, so the GUI never needs to know what mode a program is in. The GUI starts the server if none is running.

**Geometry belongs to the server.** It computes every pane rectangle and resizes PTYs; the GUI only draws what it is told.

**What a client sees is separate from the layout** ([ADR-0015](adr/0015-pane-views-separate-from-layout.md)). A pane is a PTY, a terminal and a grid of one size; the layout arranges and sizes panes; a view is the set of panes one client is sent frames for. The GUI's view is whatever the layout of its attached session shows. Any client can also watch single panes (`ClientMsg::WatchPane`) and size a session without a window (`ClientMsg::ResizeSession`), with no attach. Every frame built for a pane goes to all of its viewers.

**Backpressure** is one frame in flight: the server sends the next `FrameUpdate` only after the GUI acknowledges the previous one, flushes interactive input immediately, and paces bursts at 4 ms. See [docs/performance.md](performance.md).

**The wire format** is versioned. Any change to it bumps `PROTOCOL_VERSION` in `crates/iskra-proto/src/lib.rs`, and the socket filename embeds that version, so a new client never talks to an old daemon.

## Crates

| Crate | Responsibility |
| :--- | :--- |
| **`iskra-proto`** | The wire contract shared by server, GUI and CLI: `ClientMsg` / `ServerMsg`, the `Wire*` types, length-prefixed `postcard` framing, the socket path and the event-type table. |
| **`iskra-vt`** | Safe wrapper over the `libghostty-vt` C library, found through `pkg-config` ([ADR-0002](adr/0002-rust-and-libghostty-vt-c-abi.md)). Exposes a `!Send`/`!Sync` `Terminal` with incremental dirty-row snapshots, key/mouse/focus/paste encoders, scrollback search and extraction, Kitty graphics storage, and `iskra`'s own OSC 133 and OSC 7501 handling. |
| **`iskra-server`** | The daemon described above: PTYs, terminals, layout ([ADR-0004](adr/0004-mux-domain-and-layout-model.md)), agent status and the event bus ([ADR-0005](adr/0005-event-stream-and-foundational-primitives.md)). |
| **`iskra-gui`** | The Wayland client: SCTK + xkbcommon input, `wgpu` rendering (`Mailbox`, frame latency 2), content-addressed row/run caches over `cosmic-text`, Kitty image compositing ([ADR-0006](adr/0006-kitty-graphics-forwarding.md)), copy mode, hints, the sidebar, the palette, the client-side title bar ([ADR-0012](adr/0012-client-side-title-bar.md)) and desktop notifications. The library half (`app::AppCore`, the renderer, shaping and all chrome logic) is free of window-system code and asks for platform work through `platform::PlatformEffect`; the binary half (`main.rs`, `wayland/`) is the Wayland shell that drives it. |
| **`iskra-config`** | Hand-written, zero-dependency TOML parser; the format-neutral config tree (`Value` / `Table`) and its validation (`Config::from_table`); built-in themes, Ghostty and iTerm2 theme import, and chrome palette derivation; keybinding and leader specs; agent adapter and context-file settings. |
| **`iskra-lua`** | `config.lua` & `iskra do`: evaluates Lua in a sandboxed Lua 5.4 state (memory cap, instruction budget, `require` confined to the config/script directory) and reads the returned config table into `iskra-config`'s tree. Keeps the state of a config that registered actions or event handlers and runs them as coroutines for the GUI ([ADR-0023](adr/0023-lua-actions-as-coroutines-in-the-gui.md), [ADR-0024](adr/0024-lua-event-handlers-session-themes-and-do.md)), and drives standalone `iskra do` scripts over a synchronous `ScriptHost`. Linked by `iskra-gui` and `iskra-cli` only, never by the daemon ([ADR-0022](adr/0022-client-side-lua-config.md)). |
| **`iskra-nvim`** | Zero-dependency Neovim socket discovery (`/proc` + `$XDG_RUNTIME_DIR/nvim.<pid>.<n>`), `SO_PEERCRED` verification, and non-blocking msgpack-rpc `nvim_exec_lua` notifications shared by `iskra-server` (`OpenInEditor`) and `iskra-cli` (`editor reveal`). |
| **`iskra-cli`** | The `iskra` binary: multiplexer verbs, `status` / `wait` / `send` / `capture`, `events --json`, `input` / `pick`, `set-status`, config and theme management, agent `fork` / `review` / `handoff`, and `iskra wt` worktree automation. Git logic lives only here, never in the daemon. |
| **`iskra-bench`** | Headless benchmarks over the real server, VT, IPC and shaping code, with a JSON regression gate (`nix run .#bench -- --check BASELINE`). |
| **`iskra-wlinput`** | Test tool: a virtual keyboard (real US keymap, real evdev codes) and pointer for the Wayland smoke, `nix run .#e2e-wayland`. Installed to `libexec/iskra`, not `bin`. |

## Layout model

A **session** holds **tabs**, and each tab holds a binary tree of **splits** with panes at the leaves, plus one floating **popup** layer ([ADR-0004](adr/0004-mux-domain-and-layout-model.md), `crates/iskra-server/src/layout.rs`).

- Tabs live in sparse, stable slots (`1`–`9`, `0` for 10) that are never renumbered when another tab closes.
- `SplitAxis::Horizontal` means left/right and `Vertical` means top/bottom, as in `tmux`.
- Splits divide the window in pixels, and each pane's grid is what fits inside `window.padding` on every side, so neighbouring panes' text never touches ([ADR-0013](adr/0013-pixel-layout-with-per-pane-padding.md)). Other windows on the session scale that layout to their own cell size.
- Sessions survive the GUI: closing the window detaches, and starting the GUI again reattaches.
- A session can also be headless (`iskra new-session`): pinned to a fixed size and hidden from the GUI, for scripted TUI testing. `iskra resize-session` changes that size later.

## Extension points

The daemon runs no scripts. The config can be Lua (`config.lua`), evaluated by the GUI and the CLI, which send the daemon its part of it ([ADR-0022](adr/0022-client-side-lua-config.md)); its actions and `iskra.on` event handlers run as coroutines in the GUI and ask the daemon for what they need the way any client does ([ADR-0023](adr/0023-lua-actions-as-coroutines-in-the-gui.md), [ADR-0024](adr/0024-lua-event-handlers-session-themes-and-do.md)), and `iskra do` runs standalone scripts with the same `iskra` Lua API over the CLI's socket. Everything outside the core talks to it the way any other program would:

- **CLI verbs with `--json` output** for every operation (see [docs/workflows.md](workflows.md)). Inside a pane the CLI picks up `ISKRA_SOCKET`, `ISKRA_SESSION`, `ISKRA_TAB` and `ISKRA_PANE`, so it acts on the right target by default.
- **The event stream**: `iskra events --json` streams `session.*`, `tab.*`, `pane.*`, `layout.changed`, `status.changed`, `agent.session_changed` and more, with server-side filtering. With no subscribers, emitting an event costs a single branch ([ADR-0005](adr/0005-event-stream-and-foundational-primitives.md)).
- **Agent status** through the [`OSC 7501` Program Status Protocol](https://www.superlogical.com/rex/docs/build/program-status) or `iskra set-status`. It drives the sidebar, the attention queue and notifications.
- **Agent sessions**: each pane can carry an opaque agent session id, and config-driven adapters describe how to fork, prompt and review each agent CLI ([ADR-0011](adr/0011-agent-session-identity-and-cli-adapters.md)).
- **`contrib/`**: the Claude Code plugin (status and session hooks plus the `/iskra:merge` skill), Neovim shims for `smart-splits.nvim` and `claudecode.nvim`, and a zsh plugin. They depend on CLI behavior and are kept in sync with it.

## Logs and crashes

Diagnostics go to `stderr`, and `stderr` goes to a file when nobody chose a place for it ([ADR-0021](adr/0021-log-files-and-crash-reports.md)). The files are in `$XDG_STATE_HOME/iskra/` (usually `~/.local/state/iskra/`):

| File | Written by |
| :--- | :--- |
| `server-v<N>.log` | A daemon that the GUI or `iskra ensure-server` started. Named after its socket, so each protocol version has its own. |
| `gui.log` | Every GUI window whose `stderr` is not a terminal or a regular file, which is the case when a launcher or the compositor starts it. A GUI panic is written here in any case. |
| `<name>.old` | The previous file. A log that passes 4 MiB is moved here and a new one started, also while the daemon or GUI keeps running, so a log and its `.old` stay near 8 MiB however long the process lives. |

Each run begins with `--- <program> started <UTC time> pid <n> proto v<n> ---`. A panic in the daemon or the GUI leaves a `--- <program> panic … ---` block with the message, the location and a backtrace. A crash from a signal (a segfault inside `libghostty-vt`) leaves no block; look for a core dump with `coredumpctl list iskra-server`.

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

## History

Work is done in slices, each a vertical feature merged as a whole. The protocol version at the end of each slice is given in parentheses.

| Slice | What it added |
| :--- | :--- |
| **0** | Single-pane spike: Wayland + `wgpu` + `cosmic-text` + `libghostty-vt`, and the latency guardrails in [ADR-0003](adr/0003-wayland-sctk-wgpu-cosmic-text.md). |
| **1** | The server/GUI/CLI split with dirty-row streaming, an auto-spawned daemon, and detach/reattach tested in `nix flake check`. |
| **2A** (v2) | Tabs, the split tree, the popup layer, focus-event routing, `ISKRA_*` environment injection and the multiplexer CLI verbs ([ADR-0004](adr/0004-mux-domain-and-layout-model.md)). |
| **2B** | Multi-pane GPU rendering: per-pane shaping caches, split borders, inactive-pane dimming, the tab strip, popup cards, click-to-focus, stable tab slots and `tmux`-compatible `Ctrl+b` bindings. |
| **3A** (v4) | Mouse selection and clipboard, SGR mouse reporting, zoom, tab rename, working-directory inheritance, and the first streaming pass: RLE frames, synchronized-output deferral, `FrameAck` pacing and the row/run caches. |
| **3B** (v7) | The OSC pipeline: clipboard, hyperlinks, notifications, progress bar, BEL attention, dark-mode reporting and OSC 133 prompt jumps. Also `iskra-bench` and a second round of throughput work (style-span wire compression, 4 ms burst pacing, batched cell reads). |
| **4A** (v8) | `config.toml` with live reload, 10 built-in themes, runtime font scaling, and configurable keys and leader. |
| **4B** (v9) | Scrollback search, Vi copy mode, `flash.nvim`-style jump labels, regex hints (URLs, paths, Nix hashes and store paths, SHAs, …) and the scrollbar. |
| **5** (v11) | Agent status over OSC 7501, `wait` / `send` / `capture`, the agent sidebar, the session switcher, `--json` output, declarative layouts, `iskra wt` and the Neovim shims. |
| **6** (v12) | The event stream and `iskra events` ([ADR-0005](adr/0005-event-stream-and-foundational-primitives.md)). |
| **Kitty graphics** (v15) | Image storage per pane, per-client image delivery ahead of the frames that use it, and GPU compositing at all three Kitty layers ([ADR-0006](adr/0006-kitty-graphics-forwarding.md)). Unicode-placeholder placements are not supported yet. |
| **Agent attention** (v17–18) | Time-in-state, the attention queue (`Ctrl+b a`, `iskra attention`), replying to a waiting agent from the sidebar, desktop notifications with **Show** / **Approve** actions, and opening hinted `path:line:col` in a Neovim in the same tab. |
| **7G.2** (v19) | Headless, pinned, hidden sessions and `iskra wait --screen-contains` for testing TUIs from scripts. |
| **7A.1** (v20) | Sending the last command's output to an agent as one bracketed paste, or as a context file when it is large. |
| **Theme import** | Ghostty and iTerm2 theme files, `iskra theme import`, and every theme in the palette picker with live preview. No wire change. |
| **8** (v21) | Agent session interop: per-pane agent session ids, config-driven agent adapters, `iskra fork` (into a split, tab, popup or new worktree), `iskra review` by a second agent, `iskra handoff`, merging forks back with `iskra wt finish` / `/iskra:merge`, and the Claude Code plugin ([ADR-0011](adr/0011-agent-session-identity-and-cli-adapters.md)). |
| **7A.3** (v23) | Agent turns: the Agent Turn Protocol ([`OSC 7502`](protocols/agent-turn-protocol.md)) and its `iskra set-turn` side channel (the Claude Code plugin reports turns from its hooks). Turn starts are tracked rows that prompt jumps stop at, and copy mode `y`/`o`/`a`, yank-last-output and send-to-agent pick a turn's clean reply text the way they pick OSC 133 output. Also `iskra capture --last-turn`, `iskra send --from-last-turn` and the `agent.turn_finished` event ([ADR-0010](adr/0010-agent-replies-in-band-as-content.md)). |
| **Pane rearranging** (v22) | Swapping the focused pane with any pane in its tab through a label picker (`Ctrl+b S`, `ClientMsg::SwapPanes`, `iskra swap <pane_id>`) and equalizing a tab's split ratios (`Ctrl+b =` / `E`, `ClientMsg::EqualizePanes`, `iskra equalize`). |
| **Title bar** | A GPU-drawn client-side title bar (move, resize edges, minimize/maximize/close, window menu) on compositors without server-side decorations such as GNOME; `window.titlebar = false` hides it ([ADR-0012](adr/0012-client-side-title-bar.md)). No wire change. |
| **7E.1** (v27) | Neovim follow mode: shared `iskra-nvim` crate, `ClientMsg::FindEditor` / `ServerMsg::EditorCandidates` (zero blocking I/O on the daemon), `iskra editor reveal` (`--from-claude-hook` for `Edit`/`MultiEdit`/`Write`/`Read`), `contrib/claude-plugin/hooks/agent-follow.sh`, and `contrib/nvim/iskra-follow.lua`. |
| **Pane padding** (v28) | Pixel layout: the server splits the window in pixels and pads every pane's grid by `window.padding` (`WireViewport`, `PanePlacement::area`), instead of packing cells edge to edge ([ADR-0013](adr/0013-pixel-layout-with-per-pane-padding.md)). |
| **Reply notes** | Notes on agent replies, after rex-annotate: copy mode `c` quotes the selection and asks for a note (`y`/`n`/`?`/`~` verdict shorthands), `C` or `Agent: Send Notes` pastes them all to the agent as one numbered, quoted list, and `Agent: Review Notes` / `Clear Notes` drop some or all. It reuses the send-to-agent path (target rules, `waiting` refusal, context files). |
| **Remote attach** | `iskra remote <host>` attaches the GUI (or runs a command) against `iskra-server` on another machine: one OpenSSH control master, `iskra ensure-server` on the remote, and a Unix-socket forward that every connection rides as its own channel. The GUI runs its CLI children on the remote and pastes agent context inline; `--detach` / `--close` share the connection with other shells ([ADR-0014](adr/0014-remote-attach-over-ssh.md)). No wire change. |
| **Supervisor skill** | `/iskra:supervise` in the Claude Code plugin: a supervisor/worker loop (after laiso/tj-loop) that wakes on `iskra wait --stalled`, checks a stalled worker's screen before nudging, sends at most one instruction per stop and hands judgment calls to the user. No wire change. |
| **7D.1** (v29) | Stall detection: a `working` agent with no status report for `[agents] stall_after` (default 10 min) is stalled. One one-shot timer per working pane, `quiet_since_ms` on the effective `WireAgentStatus`, the `status.stalled` event, attention order `waiting > error > stalled > done`, `iskra wait --stalled`, and a `◌ stalled 12m` sidebar badge. |
| **Pane views** (v30) | Frames and size without attaching: `ClientMsg::WatchPane` / `ServerMsg::WatchEnded`, `ClientMsg::ResizeSession` and `iskra resize-session`. Frame routing, pacing and backpressure follow a pane's viewers instead of the clients attached to its session, and a new viewer's full frame goes to all of them ([ADR-0015](adr/0015-pane-views-separate-from-layout.md)). |
| **Upgrades** (v31) | A frozen wire prefix (`Hello`/`Welcome`, `Inventory`, `Error`) that every version answers, so `iskra daemons`, `iskra status` and a GUI startup toast find sessions left on an older daemon's socket, with how to attach to or stop it ([ADR-0016](adr/0016-version-independent-daemon-discovery.md)). Also the checked dependency allowlist and the panic lints on daemon-linked crates ([ADR-0017](adr/0017-enforced-crate-boundaries-and-panic-free-daemon.md)). |
| **Request ids** (v33) | `ClientMsg::Request` / `ServerMsg::Reply` pair a `SendText` or `ExtractRange` with its answer on the shared connection ([ADR-0018](adr/0018-request-ids-for-replies.md)). Reply notes carry stable ids and leave their pane only once the server takes the paste; "Sent to agent" waits for the server. |
| **Custom shaders** | `[shader] path`: a Ghostty-compatible GLSL shader (`mainImage`, `iChannel0`, the cursor uniforms) compiled with naga and run over the focused pane between its content and the chrome. By default frames keep coming for `animation_secs` after the cursor moves and stop; `animation = "focused"` / `"always"` keep them coming, `scope = "window"` runs the shader over the whole window, and animation frames are paced to `max_fps` and replay the scene already on the GPU. Lantern Cursor ships in `contrib/shaders/` ([ADR-0019](adr/0019-custom-shader-pass.md)). No wire change. |
| **Named commands** | `[commands.<name>]` in `config.toml` names a command (`run`, and `in` = popup, split or tab); a key bound to `"run:<name>"` or the palette's `Command: Run <name>` runs it in a new pane through the existing `OpenPopup` / `SplitPane` / `NewTab`. Read only from the user's config, never a project `.iskra.toml`. No wire change. |
| **Key passthrough** (v34) | `[keys] passthrough = ["nvim"]`: a direct `Alt+Arrows` / `Ctrl+Arrows` focus or resize request carries its key (`WirePassthrough`), and the server writes it to the pane instead when the pane's foreground program is listed, like tmux's `is_vim`; `FocusMoved::forwarded`. `smart-splits-iskra.lua` `keys = "arrows"` hands back at Neovim's edge ([ADR-0020](adr/0020-pane-key-passthrough.md)). |
| **Notification history** | The GUI keeps the last 100 toasts it showed (`toasts::ToastLog`); the palette's `Help: Notification History` or a key bound to `toast_history` lists them, and `Enter` copies the full text of one. No wire change. |
| **Log files** | `iskra_proto::logs`: a daemon started by the GUI or `iskra ensure-server` gets `$XDG_STATE_HOME/iskra/server-v<N>.log` as its `stderr` and its own process group; the GUI writes to `gui.log` when its `stderr` is unwatched; a panic hook in both leaves a dated report with a backtrace; both keep their file under 4 MiB while they run; and a window that loses its daemon says so in a desktop notification naming the log ([ADR-0021](adr/0021-log-files-and-crash-reports.md)). No wire change. |
| **Window-wide flash and hints** | `[flash] scope = "window"` (the default): a flash jump or hint session started from a pane labels every visible pane (`flash::FlashView`, `FlashTarget::pane`), the focused pane's targets first. A pick in another pane moves focus and Copy Mode there (jump, `SELECT`) or acts from where you are (`YANK`, `PASTE`, `OPEN`, `SEND`). `scope = "pane"` keeps it to the focused pane. Copy mode `p` pastes the selection into the pane the jump came from (`CopyMode::came_from`) and returns there. No wire change. |
| **Hinted directories** (v35) | Hint `OPEN` on a directory types `cd` at the shell prompt of the pane the hints were started from: `ClientMsg::OpenInEditor::cd_pane`, `ServerMsg::EditorOpenResult::outcome` (`WireOpenOutcome`). The editor worker tells files from directories off the event loop; the server types only into a pane that was started as a shell, whose shell has the terminal and has not `exec`ed into another kind of program, and never a path holding a control character. |
| **Scrollback keys and position** | `scroll_top` / `scroll_bottom` actions (`Shift+Home` / `Shift+End`, and in the palette), `scroll_up:<lines>` / `scroll_down:<lines>` for a binding's own amount, and the status bar's scroll tag for the focused pane now gives the total and a percentage (`renderer::scroll_position_label`). No wire change. |
| **Command output history** (v36) | The palette's `Prompt: Command Output History` (action `output_history`) lists the focused pane's past OSC 133 commands; `Enter` copies the output of one. `WireRequest::ListCommandOutputs` / `ExtractCommandOutput`: the server tracks one row per listing (`iskra-server/src/outputs.rs`) to find the picked output after scrollback moved, and answers with an error rather than another command's text. |
| **Prompt jumps in copy mode** (v37) | Copy mode `{` / `}` move the cursor to the prompt or agent turn above or below, on screen or not, instead of only scrolling the view (`WireRequest::FindPrompt`), so `Y`, `O` and `a` act on the block jumped to. |
| **Sidebar keys** (v38) | `iskra focus left` past the leftmost pane (what Neovim runs at its last split) reaches the sidebar: the server tells the window used last with `ServerMsg::FocusEdge`. The resize keys set the focused sidebar's width, and `M` on a tab asks its agent to merge the worktree. `KeyFocus` says whether a pane, the sidebar or the switcher has the keyboard, and `LocalAction::with_sidebar_focus` what each action does with the sidebar focused; the agent, send-output and notes actions run for the selected tab. |
| **Notes on the server** (v39) | Reply notes moved from each GUI's memory to the pane in `iskra-server` (`WireRequest::AddNote` / `DropNotes`). The server gives them their ids and sends every window the pane's whole list when it changes, and the lists there are when a window attaches (`ServerMsg::PaneNotes`); the GUI only keeps a copy. |
| **Prompts that need an answer** (v40) | `WireUiPromptKind::Input` has `required`: the GUI keeps such a prompt open and says why when it is confirmed blank. The branch prompt of `iskra fork --wt --ask` sets it. |
| **Agent replies in the output history** (v41) | `output_history` lists the pane's completed agent turns among its commands, ordered by the rows they started on (`WirePastOutput`). A reply is picked by its turn's id and copied from the kept text, so it survives scrollback and resizes. |
| **Last pane** | `last_pane` (`Ctrl+b ;`) goes back and forth between the two panes focused last, across tabs and sessions. Each window keeps its own order (`iskra-gui::focus_history`), which also picks the agent that output is sent to. No wire change. |
| **Lua config** (v42) | `config.lua` beside (and instead of) `config.toml`: the same settings returned as a Lua table, with `require` for modules in the config directory and `require("iskra")` for the host name, environment and themes. The new `iskra-lua` crate evaluates it in a sandbox and reads it into the tree `config.toml` is read into (`Config::from_table`). The daemon never runs Lua: the GUI and `iskra reload-config` send it the theme, scrollback, shell, graphics and stall settings with `ClientMsg::ApplyServerConfig`, which a GUI reload of a `config.toml` now sends too. The GUI watches the modules a config requires (`PlatformEffect::WatchConfigFiles`); `iskra config init --lua` writes a starter, and `contrib/lua/iskra.meta.lua` gives lua-language-server the schema ([ADR-0022](adr/0022-client-side-lua-config.md)). |
| **Lua actions** (v43) | `iskra.action(name, { title, run })` in `config.lua` registers a function a key bound to `"lua:<name>"` or the command palette runs. The config's Lua state stays in `AppCore` (`iskra_lua::LuaRuntime`); each run is a coroutine that yields its requests (`Step::Waiting`), and the GUI resumes it with the answer, so the window never blocks. The mux verbs are now `WireRequest`s too (`NewSession`, `NewTab`, `SplitPane`, `OpenPopup`, `CapturePane`, `GetOverview`, ...), answered by request id, and those that start a pane take `env`. Actions address panes (`pane:split/send/capture/focus/close`), ask with the GUI's own prompts (`iskra.ui.input`/`pick`), and change the window (`iskra.window.toast`, `set_theme`, `set_chrome`, `set_shader` and their resets) over the config's colors until a reload ([ADR-0023](adr/0023-lua-actions-as-coroutines-in-the-gui.md)). |
| **Lua events, per-session themes & `iskra do`** (v44) | Reactive `iskra.on(filter, fn)` / `iskra.off(id)` handlers in `config.lua` for server events (synced dynamically via `SubscribeEvents`, zero extra overhead when unused) and client-local window events (`session.attached`, `window.focused`, `window.unfocused`), running on the GUI coroutine scheduler with storm guardrails; `iskra.window.session_id()` / `session_name()`. Per-session terminal theme overrides on `Session` (`ClientMsg::SetTheme` / `WireRequest::SetTheme { session, theme }`), exposed via `iskra.window.set_theme(t, { scope = "session" })`, `iskra.set_theme`, and `iskra theme <name\|reset> [--session S]`. Standalone `iskra do <script.lua> [-- args...]` and `iskra do -e <code>` in `iskra-cli` sharing the exact `iskra` Lua API over a synchronous `ScriptHost` with `iskra.wait` and `for ev in iskra.events(...) do` ([ADR-0024](adr/0024-lua-event-handlers-session-themes-and-do.md)). |
| **Project sessions & picker** (v45) | Optional `Session.cwd` root directory on `iskra-server` (`NewSession`/`SwitchSession`/`SetSessionCwd`, exposed on `SessionOverview`, `LayoutSnapshot`, `Attached`, `session.created`, and Lua `ctx.session.cwd` / `iskra.switch_session` / `iskra.set_session_cwd`). Configurable `[terminal] new_tab_cwd` (`"session"` default, `"pane"`, `"home"`) so project-session tabs start at the project root while splits stay in the focused pane's worktree. Separate GUI project picker (`Ctrl+b O`, `Session: Open Project…`) and `iskra projects <list\|open\|mkdir>` scanning `[projects] dirs` for `.git/` repos (skipping linked worktrees and empty dirs) with live `+ Create <name>` support, running off-loop via `CliRunner` for remote parity ([ADR-0025](adr/0025-session-root-cwd-and-project-picker.md)). |
| **Inbox modal, `ask-human` & agent mailbox** (v46) | Unified GPU Inbox modal (`Ctrl+b i`, action `open_inbox`, `iskra-gui/src/inbox.rs`) over `attention` agents, queued `iskra ask-human` questions, and server-side agent mailbox (`iskra-server/src/inbox.rs`, `iskra mail send\|ask\|reply\|list\|read\|dismiss`, `iskra inbox`). Shared `[agents.approvals]` per-app one-key approve/deny config (`claude-code`, `codex`, `opencode`, `kilo`, `qwen-code`, falling back to `[notifications.approve_keys]`), live waiting-pane preview in the Inbox, safe PTY mail delivery that queues while a target pane is `waiting` and auto-delivers when it leaves `waiting`, verified human provenance (`verified` / `from_human` stamped by the server for attached GUI clients), and `inbox.*` / `mail.*` server events ([ADR-0026](adr/0026-inbox-modal-ask-human-and-agent-mailbox.md)). |

## Acknowledgments

- [btmux](https://github.com/btmux-dev/btmux) shaped the client–server pipeline audit, style-span cell transmission (`WireCellRun::Span`), dirty-row-only GUI work, and the `IUTF8` / `ECHOK` / `IMAXBEL` PTY `termios` setup.
- [key-to-photon](https://github.com/buntec/key-to-photon) inspired the `server_key_to_frame_single_char` benchmark and the end-to-end typing-latency method.
- [tuios](https://github.com/Gaurav-Gosain/tuios) inspired the unified Inbox modal (`Ctrl+b i`), `[agents.approvals]` one-key approvals, queued `iskra ask-human` questions with verified human provenance, and the server-side agent mailbox (`iskra mail`).
