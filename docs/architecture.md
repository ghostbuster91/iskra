# iskra — Architecture & Exploration Map

`iskra` is a native Linux GPU-accelerated terminal emulator with built-in persistent multiplexing, built on `libghostty-vt`.

Architecture decisions and empirical guardrails are tracked in [docs/adr/README.md](adr/README.md), the foundational-primitives philosophy and comparison with Rex live in [docs/primitives.md](primitives.md), and the full catalog of latency/throughput optimizations lives in [docs/performance.md](performance.md).

## Goals

- **Single-parse pipeline:** Eliminate VT-in-VT dual parsing (`terminal + tmux`) while keeping persistent, detachable sessions ([ADR-0001](adr/0001-single-parse-client-server.md)).
- **Clean Kitty keyboard protocol:** Native progressive keyboard enhancement without manual escape-sequence hacks (e.g. `S-Enter` / `C-Enter` workarounds).
- **Native UI chrome:** GPU-rendered floating popups, collapsible sidebars, tab bars, and regex hint overlays instead of ASCII box-drawn cells ([ADR-0003](adr/0003-wayland-sctk-wgpu-cosmic-text.md)).
- **Modern OSC & terminal protocol support:** First-class handling of OSC 7, 8, 9/99/777, 52, 133, custom agent-status sequences, focus events, synchronized output (mode 2026), and Kitty graphics.
- **Compositor-agnostic Linux Wayland + NVIDIA:** Zero GNOME/GTK dependencies, low-latency Vulkan presentation, Fontdb/HarfBuzz shaping (ligatures + Nerd Fonts), and full XKB / Polish `AltGr` dead-key support.
- **Workflow-native extensibility:** Clean CLI/IPC for `workmux`, `smart-splits.nvim`, and editor–agent bridges (`claudecode.nvim`), plus optional out-of-band Lua scripting that never touches the hot render loop.

---

## Core Invariant: Single-Parse Client–Server

`iskra` separates **session ownership** from **rendering** without re-serializing VT streams ([ADR-0001](adr/0001-single-parse-client-server.md)):

```text
                    (postcard RPC over Unix socket / SSH)
┌───────────────────────────┐                     ┌──────────────────────────┐
│        iskra-server       │ ── FrameUpdate ───► │        iskra-gui         │
│                           │    dirty rows +     │                          │
│  PTY ──► libghostty-vt    │    image blobs +    │  SCTK/Wayland + wgpu     │
│          (parse ONCE)     │    OSC events       │  Row-cached cosmic-text  │
│            │              │                     │                          │
│  KeyEncoder ◄─────────────┼── WireKeyEvent ─────│  Native GPU Chrome:      │
│  (uses live Kitty flags)  │   (key/mods/text/   │  sidebars, popups,       │
│                           │    press/release)   │  tabs, hint overlays     │
│  Sessions / Splits /      │                     └──────────────────────────┘
│  Floating Layers / CLI    │ ◄── iskra CLI ───── (workmux, smart-splits.nvim,
└───────────────────────────┘                      claudecode.nvim, scripts)
```

---

## Workspace Crates

| Crate | Responsibility |
| :--- | :--- |
| **`iskra-proto`** | Length-prefixed `postcard` RPC + streaming contract (`ClientMsg`, `ServerMsg`, `WireFrameUpdate`, `WireKeyEvent`, `WireTheme`, `FrameReader`/`FrameWriter`) shared across server, GUI, and CLI. |
| **`iskra-config`** | Zero-dependency TOML 1.0 config parser (`~/.config/iskra/config.toml`), 10 built-in dark/light theme presets plus Ghostty / iTerm2 theme files (`theme_file.rs`) with automatic GPU chrome palette derivation, and keybinding/leader spec parser. |
| **`iskra-vt`** | Thin, safe Rust FFI wrapper over `pkgs.libghostty-vt` (`pkg-config`, [ADR-0002](adr/0002-rust-and-libghostty-vt-c-abi.md)). Exposes `!Send`/`!Sync` `Terminal`, incremental dirty-row snapshotting, `KeyEncoder`, focus/paste encoders, and VT query callbacks. |
| **`iskra-server`** | Single-threaded `calloop` headless daemon owning all PTYs, `iskra_vt::Terminal` instances, session/layout state, and the Unix domain socket. Zero Wayland/GPU dependencies. |
| **`iskra-gui`** | Thin, PTY-free Wayland (`SCTK` + `xkbcommon`) + `wgpu` (`Mailbox`, frame latency 2) + content-addressed row/run/ASCII cached `cosmic-text` client with minimal instanced GPU chrome ([ADR-0003](adr/0003-wayland-sctk-wgpu-cosmic-text.md)). Auto-spawns `iskra-server` if needed. |
| **`iskra-cli`** | `iskra` binary (`attach`, `ls`, `kill-session`, `server`, and upcoming `ctl` verbs for `workmux` / `smart-splits.nvim`). |
| **`iskra-bench`** | Deterministic headless benchmark & JSON regression-gate runner (`nix run .#bench -- [--save FILE] [--check BASELINE]`) covering VT parsing/snapshotting, RLE/postcard IPC, `TextEngine` caches, and end-to-end `FrameAck` server throughput. |

---

## Build Progress & Next Exploration Branches

### Completed Slices

- **Slice 0 (on `main`):** Single-pane Wayland + `wgpu` + `cosmic-text` + `libghostty-vt` spike validated on GNOME Wayland + NVIDIA (`ADR-0003` latency guardrails established).
- **Slice 1 (on `main`):** Split into `iskra-proto` + `iskra-server` + thin `iskra-gui` + `iskra` CLI with incremental dirty-row streaming, auto-spawning daemon, `Ctrl+Shift+D` detach, and end-to-end detach/reattach integration tests passing inside `nix flake check`.
- **Slice 2A (on `main`):** Multi-tab, binary `SplitNode` tree, floating popup layer, `FocusLost`/`FocusGained` routing, `ISKRA_*` PTY env injection, `LayoutSnapshot` protocol (v2), and `iskra` CLI mux subcommands ([ADR-0004](adr/0004-mux-domain-and-layout-model.md)).
- **Slice 2B (on `main`):** Multi-pane GPU scene rendering in `iskra-gui` — per-pane `(pane_id, row_idx)` shaping cache, crisp 1–2px split borders, inactive pane dimming, native GPU bottom tab strip with click-to-switch pills and `PREFIX` indicator, floating PTY popup cards, click-to-focus & per-pane scroll, sparse stable tab slots (`1..=9`, `0`→`10`, no renumbering on close), and tmux-compatible `Ctrl+b` leader keybinds (`%`/`"`, `c`/`n`/`p`/`1..0`, `x`, `d`, `f`, arrows/`hjkl`, `Ctrl+Arrows`/`HJKL`, plus direct `Alt+Arrows` pane switching and `Alt+1..0` tab jumping/creation).
- **Slice 3A (`slice3/selection-mouse-ux`):** Daily-driver input, UX & scroll/render performance — cell-grid text selection (drag, double-click word, triple-click line, GPU highlight) + Wayland clipboard copy (`Ctrl+Shift+C`), SGR/X10 mouse reporting via `libghostty-vt` `GhosttyMouseEncoder` (`Shift` bypasses for local selection), pane zoom (`Ctrl+b z` + `ZOOM` indicator), interactive tab rename (`Ctrl+b ,`), automatic CWD inheritance (OSC 7 + `/proc/<pid>/cwd`), `iskra zoom` / `iskra rename-tab` CLI verbs, `ISKRA_DEBUG_MOUSE=1`, plus end-to-end streaming & shaping optimization (`PROTOCOL_VERSION = 4`, RLE blank-cell wire frames, DEC mode 2026 synchronized output deferral, `FrameAck` 1-in-flight pacing, content-addressed row cache + O(1) ASCII/char/ligature run caches, triple-buffered `Mailbox` frame latency 2, and `ISKRA_DEBUG_RENDER=1` GUI+server telemetry).
- **Slice 3B (`slice3/osc-protocols`):** Modern OSC & terminal protocol pipeline (`PROTOCOL_VERSION = 7`) — `libghostty-vt` effect callbacks wired end-to-end: `OSC 52` / `OSC 1337` clipboard write → Wayland clipboard, `OSC 8` clickable hyperlinks (`Ctrl+hover` URI preview in tab bar + `Ctrl+click` open via `xdg-open`), `OSC 9`/`777` desktop notifications (in-window GPU toast + background tab attention dot + desktop notification when unfocused), `OSC 9;4` GPU progress bar above tab strip, `BEL` tab attention, `OSC 7` cached CWD callback, `CSI ? 996 n` dark color-scheme reporting, `OSC 133` semantic prompt jumping (`Ctrl+Shift+Up`/`Down`), `ISKRA_DEBUG_OSC=1`, headless benchmark & regression gate (`iskra-bench`), plus key-to-frame / throughput pipeline optimizations (inline stack `CellText`, batched `ghostty_row_get_multi`/`ghostty_cell_get_multi` + 64-slot per-row `style_id` caching, zero-alloc `WireCellRun::Char` + `WireCellRun::Span` style-span wire compression, 4 ms burst frame pacing with 0 ms interactive flush, zero-copy `postcard::to_io` framing, incremental per-row hashes & decoration fast-skip, horizontal background quad merging, PTY `IUTF8`/`ECHOK`/`IMAXBEL` termios setup, and throttled child reaping).
- **Slice 4A (`main`):** Configuration, Themes & Dynamic Font Scaling (`PROTOCOL_VERSION = 8`) — zero-dependency `iskra-config` TOML loader (`~/.config/iskra/config.toml` / `$ISKRA_CONFIG` / `--config`), 10 built-in dark & light themes (`kanagawa`, `kanagawa-dragon`, `kanagawa-lotus`, `tokyo-night`, `catppuccin-mocha`, `catppuccin-latte`, `gruvbox-dark`, `gruvbox-light`, `rose-pine`, `nord`) with per-color & `[theme.chrome]` overrides and automatic dark/light GPU chrome palette derivation, dynamic `CSI ? 996 n` dark/light reporting in `iskra-vt`, configurable `terminal.scrollback_lines` & `terminal.shell`, runtime font scaling (`Ctrl+=`/`Ctrl+-`/`Ctrl+0` + numpad variants) and configurable font family/size/line-height/padding, configurable leader key & `[keys.direct]`/`[keys.leader_bindings]` overrides (including `"none"` unbinds), Linux `inotify` live hot-reload in `iskra-gui` (`calloop`-integrated, handles atomic Vim/Neovim saves), `ClientMsg::SetTheme` & `ClientMsg::ReloadConfig` + `ServerMsg::ConfigReloaded`, and `iskra config <path|init|validate|themes>` / `iskra theme <name|list>` / `iskra reload-config` CLI verbs.
- **Slice 4B (`main`):** Scrollback Search, Vi Copy Mode, `flash.nvim`-style Jump & Selection, and GPU Regex Hints (`PROTOCOL_VERSION = 9`) — `libghostty-vt` full-scrollback smart-case search (`ghostty_formatter_terminal_new` + `ghostty_grid_ref_*`), arbitrary scrollback range extraction (`Char`/`Line`/`Block`), and live `WireScrollbar` metadata streamed on `WireFrameUpdate`; Vi Copy Mode (`Ctrl+b [` / `Ctrl+Shift+X`) with absolute-row cursor & visual selection (`v`/`V`/`Ctrl+v`, `o` swap, word/line/inline-find motions, `gg`/`G`, `Ctrl+u`/`d`/`b`/`f`, `{`/`}` OSC 133 prompt jump, `y`/`Enter`/`Ctrl+Shift+C` yank with cross-scrollback server extraction); `flash.nvim`-style incremental jump labels (`Ctrl+Shift+Space` / `Ctrl+b s` / `s` in Copy Mode) with collision-free next-char label exclusion, cursor-proximity home-row labels, and inclusive forward/backward flash selection inside visual mode; GPU Regex Hints (`Ctrl+Shift+H` / `Ctrl+b u` / `S` in Copy Mode) detecting URLs, Nix SRI hashes (`sha256-`/`sha512-`), `/nix/store/` paths, file paths (`:line[:col]`), UUIDs, IPv4, git SHAs, and emails with 1-/2-char prefix-free home-row badges and `Tab`-cycled `YANK`/`PASTE`/`OPEN`/`SELECT` actions; full-scrollback Search (`Ctrl+Shift+F` / `Ctrl+b /` / `/` & `?` in Copy Mode, `n`/`N`, `Ctrl+S` handoff to Flash); sleek GPU right-edge scrollbar & `[-NL]` scroll-offset pill; all actions configurable in `config.toml`.
- **Slice 5 (`main`):** Native Agent Runtime, Collapsible GPU Sidebar, Mux/Neovim Parity & Lightweight `iskra wt` (`PROTOCOL_VERSION = 11`, see [docs/workflows.md](workflows.md)) — server-tracked per-pane/tab hierarchical Program Status Protocol (`OSC 7501` spec-compliant: `key=value` colon wire format, Base64 UTF-8 `title`/`msg`, `state=idle|working|blocked|done|error|clear`, `kind=permission|question|auth`, `progress=0..100`, `app` ancestor inheritance, `/`-separated hierarchical `id` records with recursive `clear`, and `OSC 7501;?` capability probe response) ingested via both `iskra set-status` IPC and zero-overhead streaming `OSC 7501` in `iskra-vt`, lazy Linux `/proc/<fg_pgrp>/comm` process metadata, zero-polling event-driven `iskra wait`, safe `iskra send` (refuses `waiting`/`blocked` panes with exit 3 unless `--force`) & `iskra send-keys`, full-scrollback tail `iskra capture -n`, live `SwitchSession` / `CloseTab` / `SelectTabById` / `MoveTab` / `SwapPane` / `SubscribeOverview` RPCs; collapsible left-docked GPU Agent Sidebar (`Ctrl+b b` / `Ctrl+Shift+B`, `Ctrl+b B` keyboard navigation with `Tab` jump-to-agent and `/` filter, cleanly reserving viewport width with zero pane overlap), modal fuzzy Session/Workspace Switcher (`Ctrl+b w` / `Ctrl+Shift+S` with on-the-fly session creation), and colored agent-status badges on bottom tab pills; `--json` CLI output (`ls`/`layout`/`status`/`wt`), declarative `[layouts.*]` & `[worktree]` config (with project-local `.iskra.toml` override), lightweight native `iskra wt <add|list|open|close|remove|merge|path>` strictly in `iskra-cli`, plus drop-in Neovim shims (`contrib/nvim/smart-splits-iskra.lua`, `contrib/nvim/claudecode-iskra.lua`) and `contrib/hooks/agent-status.sh`.
- **Slice 6 (`main`):** General Real-Time Event Stream (`PROTOCOL_VERSION = 12`, see [ADR-0005](adr/0005-event-stream-and-foundational-primitives.md) & [docs/primitives.md](primitives.md)) — zero-overhead server pub/sub event bus (`ClientMsg::SubscribeEvents` / `ServerMsg::Event(WireEvent)`) streaming monotonic, timestamped `session.*`, `client.*`, `tab.*`, `pane.*` (including child `exit_code`/`signal`), `layout.changed`, `status.changed`, and `config.reloaded` events with server-side session and type/category filtering, slow-subscriber buffer protection, and `iskra events [--json] [--session S] [--filter ...] [--count N] [--timeout SEC] [--list-types]` NDJSON CLI streaming.
- **Kitty Graphics (`main`):** Kitty graphics protocol rendering (`PROTOCOL_VERSION = 15`, see [ADR-0006](adr/0006-kitty-graphics-forwarding.md)) — `libghostty-vt` image storage enabled per pane with `[graphics]` config (storage limit, file/temp-file/shm media), pure-Rust PNG decode hook, generation-gated placement refresh in `iskra-server`, per-client `ImageData` delivery (4 MiB chunks, always ahead of the referencing `FrameUpdate`) and `ImageDrop`, plus per-image `wgpu` textures composited in `iskra-gui` at the three Kitty z-layers with CPU-side pane clipping. Unicode-placeholder placements are deferred.
- **Agent Attention (`feat/agent-attention`):** (`PROTOCOL_VERSION = 17`, see [docs/workflows.md](workflows.md)) — `state_since_ms` on every status record (kept across same-state re-reports), time-in-state labels on sidebar rows and tab pills, `ClientMsg::QueryAttention` / `ServerMsg::AttentionQueue` ordering `waiting > error > done` by longest wait (`Ctrl+b a` / `Ctrl+Shift+A` jump across sessions, `iskra attention [--json]`), and `ClientMsg::ReplyToWaiting` so the focused sidebar can answer a waiting agent (`1`–`9`/`y`, or `r` reply mode) with a live preview of its screen, delivered only while the agent is still `waiting`.
- **Agent Notifications & Editor Open (`feat/agent-attention`):** (`PROTOCOL_VERSION = 18`) — `iskra-gui` subscribes to `status.changed`/`pane.exited` events and shows freedesktop D-Bus notifications (`zbus`, background thread bridged into calloop) when an agent enters a `[notifications] agent_states` state while unfocused, with **Show** (focus pane across sessions + xdg-activation raise using the daemon's `ActivationToken` or a self-requested token) and **Approve** (`ReplyToWaiting` with the per-app `approve_keys` key) actions, retracted when the state changes; OSC 9/777 notifications move from `notify-send` to the same path. `ClientMsg::OpenInEditor` opens hinted `path[:line[:col]]` in a Neovim running in the same tab via its default `$XDG_RUNTIME_DIR/nvim.<pid>.0` socket and one msgpack-rpc `nvim_exec_lua` notification, replying `EditorOpenResult` so the GUI focuses that pane or falls back to yanking.
- **Slice 7G.2 Headless TUI Harness (`feat/agent-attention`):** (`PROTOCOL_VERSION = 19`, see [docs/workflows.md](workflows.md)) — `ClientMsg::NewSession { name, cols, rows, cwd, command, pinned, hidden }` creates a client-less session running a command; `pinned` keeps attaching/resizing GUIs from changing its size, and `hidden` (carried as `SessionOverview::hidden` and `WireEvent::session_hidden`) keeps it out of the GUI sidebar, session switcher, attention queue and notifications. CLI: `iskra new-session`, `iskra wait --screen-contains TEXT [--stable MS]` (50 ms `CapturePane` poll on one connection, CLI-side so the server is untouched), and F1–F12/Insert key names for `send-keys`.
- **Slice 7A.1 Send Output to Agent (`feat/agent-attention`):** (`PROTOCOL_VERSION = 20`, see [docs/workflows.md](workflows.md)) — `ClientMsg::SendText` gains `bracketed` (encoded with `Terminal::encode_paste`, DEC 2004 aware) so a payload lands as one paste, with `refuse_if_waiting` checked race-free on the server. GUI triggers: Copy Mode `a`, palette `Agent: Send Last Command Output` (`send_last_output`), hint action `SEND`; target chosen in `iskra-gui/src/agent_send.rs` (same-tab agent by focus recency, else single agent or picker). Payload and context-file rules (`[agents] send_inline_max_bytes`, `context_dir` with `~`/`$VAR` expansion and agent-cwd-relative paths, `0600` files pruned after a day) live in `iskra-config/src/agents.rs`, shared with `iskra send --from-last-output`.
- **Theme import (`feat/theme-import`):** (no wire change) — `iskra-config/src/theme_file.rs` parses Ghostty theme files and iTerm2 `.itermcolors` plists (hand-written, still zero-dependency) and resolves `theme.name` through built-ins → `$XDG_CONFIG_HOME/iskra/themes` → `$XDG_CONFIG_HOME/ghostty/themes` → `$XDG_DATA_DIRS/ghostty/themes` (case-insensitive fallback). New `theme.file` key, `ThemePalette::selection` (theme selection color, below `[theme.chrome] selection_bg`), `iskra theme import <file> [--name N] [--force]` (stored in Ghostty format), `iskra theme list` / `config themes` over the whole catalog, and the palette theme picker lists every theme (external files are only read when picked).

### Planned: Slice 7 — Agent Workflow Loop

Plan in [docs/plans/slice-7-agent-workflow-loop.md](plans/slice-7-agent-workflow-loop.md): send command blocks to agents and an `iskra` Claude Code plugin with skill and hooks (7A), approvals and question answers as a request/response protocol over Claude Code's `PermissionRequest`/`PreToolUse` hooks (7B), annotations, prompt queue and worktree review (7C), stall detection, away digest and cost meter (7D), Neovim follow mode (7E; `iskra mcp` deferred), per-worktree env, a sandbox wrapper, focus-aware CPU weight and parked agents (7F), plus a headless TUI harness and exploratory recording/replay (7G).

### Slice 8 — Agent Session Interop (`feat/agent-session-interop`)

(`PROTOCOL_VERSION = 21`, [ADR-0011](adr/0011-agent-session-identity-and-cli-adapters.md), plan in [docs/plans/slice-8-agent-session-interop.md](plans/slice-8-agent-session-interop.md), usage in [docs/workflows.md](workflows.md) §4.5) — per-pane opaque `WireAgentSession { app, id, transcript, cwd }` set by `ClientMsg::SetAgentSession` (validated, shown on the pane overview, `agent.session_changed` event, dropped with the pane) and reported by `iskra set-agent-session --from-claude-hook` on `SessionStart`/`SessionEnd`; config-driven agent adapters (`iskra-config/src/agent_adapters.rs`, `[agents.adapters.<app>]` with `fork`/`prompt`/`review` argv templates); a zero-dependency JSON parser in `iskra-cli/src/json_parse.rs` (7B.0). CLI: `iskra fork` (split/tab/popup), `iskra fork --wt [BRANCH]` / `iskra wt add --fork` (worktree at the source `HEAD`, uncommitted tracked + untracked work carried without touching the source, orientation prompt, lineage in `<git-dir>/iskra-fork.toml` shown by `wt list`), `iskra review` (another installed agent, read-only via plan mode / read-only sandbox, scope `worktree`/`staged`/`branch`, branch scope by default inside a linked worktree), `iskra handoff` (markdown brief from the Claude Code transcript, git state or screen tail, written as a 7A.1 context file; to a new agent pane, an existing pane as a refused-if-waiting bracketed paste, or a new worktree). `wt add` is split into `create_worktree` / `open_worktree_tab`, and layouts expand `<agent>` to a full argv (`AgentLaunch`). GUI: `Ctrl+b F`/`W`/`V`/`X` and palette `Agent: Fork Session`, `… into Worktree…`, `Cross-Review Changes`, `Hand Off…` run the CLI (`--ask` prompts through `iskra input`/`pick`), with failures shown as toasts. Merging forks back (workmux-style): `iskra wt finish` / `Ctrl+b M` types `/iskra:merge` into the worktree's Claude Code pane; the skill commits, rebases and runs `iskra wt merge`, which now merges into the recorded `branch.<fork>.iskra-base` in whichever worktree has it checked out, refuses up front on a dirty fork or one with no new commits, and stashes the target's uncommitted changes only when they are superseded (identical to the carried snapshot `refs/iskra/carried/<fork>` or to the fork's tip), refusing otherwise. `contrib/claude-plugin/` packages the status hooks, the session hook and the skill as a Claude Code plugin (flake output `claude-plugin`, hooks pinned to the build's `iskra`; repo-root `.claude-plugin/marketplace.json`). Open: Codex session discovery and `--fork` flags, `/compact` id behaviour.

### Upcoming Exploration Branches (for `maker`)

1. **Multiplexer Domain Model & `workmux` Compatibility (Slice 2)**
   - Data model for `Session → Workspace/Tab → SplitTree`, plus `FloatingLayer` (modal popups) and `PinnedDock` (persistent sidebar).
   - Audit `raine/workmux`'s `Multiplexer` trait so `iskra ctl` covers every primitive needed for a first-class `workmux` backend, plus `smart-splits.nvim` and `claudecode.nvim` focus hooks.

2. **Multi-Pane GPU Layout & Native Chrome (Slice 2–3)**
   - Viewport clipping/scissoring for split trees, 1–2px crisp split borders, inactive-pane dimming, tab strip, collapsible agent sidebar, floating PTY popup frames (`workmux dashboard`/`add`), and GPU regex hint badges (`tmux-thumbs` replacement including Nix `sha256` patterns).

3. **Modern OSC & Protocol Map (Slice 3)**
   - Wire `libghostty-vt` effect callbacks through `iskra-proto`:
     - **Server-handled:** `OSC 7` (cwd), `OSC 133` (prompt/command marks), custom agent-status protocol (e.g. `OSC 7501`).
     - **Forwarded to GUI:** `OSC 52` (Wayland clipboard write), `OSC 8` (clickable hyperlinks), `OSC 9`/`99`/`777` (desktop notifications / progress bar), and Kitty graphics placements/image chunks.

4. **Selection, Mouse Reporting & Text Input Polish**
   - Mouse selection + `wl_data_device` copy (`Ctrl+Shift+C`), SGR mouse reporting (`libghostty-vt` `mouse/encoder.h`) for `nvim`/TUIs, and `zwp_text_input_v3` IME if needed beyond `xkb_compose`.

5. **Extensibility & Configuration Boundary (Slice 3)**
   - Static config (TOML/KDL) + optional embedded Lua (`mlua` / LuaJIT) strictly on the cold control path (keybinds, layout builders, sidebar/tab formatting, OSC hooks), with hot reload.

---

## Debugging & Diagnostic Hooks (QoL Convention)

Every subsystem should expose lightweight, **zero-overhead-when-disabled** opt-in environment flags (`ISKRA_DEBUG_*=1`, read once at startup) so keyboard, layout, protocol, and rendering issues can be diagnosed live without recompiling:

| Flag | Status | Purpose |
| :--- | :--- | :--- |
| `ISKRA_DEBUG_KEYS=1` | Implemented (`iskra-gui`) | Logs Wayland `raw_code`, mapped `Key`, `keysym`, `utf8`, `Modifiers` + raw XKB masks, `Ctrl+b` leader transitions, and `KeyDisposition` to `stderr`. |
| `ISKRA_DEBUG_MOUSE=1` | Implemented (`iskra-gui`) | Logs pointer button press/release, pane-local coordinates, cell coordinates, `app_mouse` tracking state, and `Shift` bypass to `stderr`. |
| `ISKRA_DEBUG_IPC=1` | Planned | Logs client/server `ClientMsg` / `ServerMsg` summaries and disconnects (excluding noisy cell payloads). |
| `ISKRA_DEBUG_LAYOUT=1` | Planned | Logs server split-tree geometry recalculations (`LayoutSnapshot` rects) and focus event routing (`CSI I`/`CSI O`). |
| `ISKRA_DEBUG_OSC=1` | Implemented (`iskra-server`) | Logs OSC 52 clipboard writes, OSC 7 pwd changes, OSC 8 hyperlink queries, OSC 9/777 notifications, OSC 9;4 progress reports, BEL, and OSC 133 prompt jumps to `stderr`. |
| `ISKRA_DEBUG_RENDER=1` | Implemented (`iskra-gui`, `iskra-server`) | Logs timestamped per-frame GPU phase timings (`scene`/`acq`/`sub`/`pres`), IPC decode, row/run cache hits, and server-side `vt`/`snap`/`wait`/sync-defer telemetry to `stderr`. |

In addition, `Ctrl+b ?` (or `Ctrl+Shift+O`) opens an in-window GPU diagnostic overlay showing the active session, viewport dimensions, tab/pane counts, live Kitty keyboard flags, and keybind reference.

---

## Acknowledgments & Credits

- **[btmux](https://github.com/btmux-dev/btmux):** Inspired our low-latency client–server pipeline audit, contiguous style-span cell transmission (`WireCellRun::Span`), dirty-row incremental GUI work (avoiding untouched-row re-hashing/scanning on single-keystroke echoes), and explicit `IUTF8`/`ECHOK`/`IMAXBEL` PTY `termios` configuration (`src/pty/unix.rs`).
- **[key-to-photon](https://github.com/buntec/key-to-photon):** Inspired our single-character `server_key_to_frame_single_char` benchmark in `iskra-bench` and end-to-end typing-latency methodology.
