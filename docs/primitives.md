# iskra — Foundational Primitives & Comparison with Rex

`iskra` is designed as a **modern `tmux` with a native Linux GPU frontend**: a small, rock-solid set of composable primitives that external tools, editors, shell scripts, and AI coding agents can build on cleanly — rather than a monolithic everything-app.

---

## 1. The Foundational Primitives Philosophy

Traditional `tmux` endured for decades because its core model was simple and scriptable (`sessions → windows → panes` + CLI control verbs). Where `tmux` shows its age is the **VT-in-VT double-parsing boundary** and text-cell-only UI chrome.

`iskra` keeps `tmux`'s composable-kernel philosophy while modernizing the substrate around four orthogonal primitives:

### Pillar 1: Single-Parse Modern VT Substrate (`iskra-vt` / `libghostty-vt`)
- Raw PTY bytes are parsed **once** inside `iskra-server` ([ADR-0001](adr/0001-single-parse-client-server.md)).
- Modern terminal protocols work natively without passthrough hacks: Kitty keyboard protocol, `OSC 7` (CWD), `OSC 8` (hyperlinks), `OSC 9`/`777` (notifications & progress), `OSC 52` (clipboard), `OSC 133` (semantic prompts), DEC mode 2026 (synchronized output), standard **`OSC 7501`** (Program Status Protocol), and Kitty graphics rendering.

### Pillar 2: Symmetric Control Plane — Commands In + Event Stream Out
- **Commands In (`iskra <verb> --json`):** Every layout, pane, tab, session, status, capture, and send operation is addressable over structured RPC with deterministic `--json` output.
- **Events Out (`iskra events --json`):** Every meaningful server lifecycle and terminal transition (`session.*`, `client.*`, `tab.*`, `pane.*`, `layout.*`, `status.*`, `agent.*`, `config.*`) streams in real time as newline-delimited JSON ([ADR-0005](adr/0005-event-stream-and-foundational-primitives.md)).
- **Why symmetry matters:** Instead of embedding every workflow or desktop integration inside `iskra-server`'s single-threaded `calloop` loop, users and tools compose external scripts in **any language** (`jq` + shell, Rust, Python, Lua, Neovim). When nobody subscribes to events, the daemon pays zero allocation and zero syscall overhead.

### Pillar 3: Composable Native GPU UI Primitives (`iskra-gui`)
- Pixel-accurate Wayland + Vulkan (`wgpu`) chrome: split trees, floating PTY popups, collapsible agent sidebar, modal fuzzy switcher, **Command Palette (`Ctrl+Shift+P` / `Ctrl+b :`)**, Vi copy mode, `flash.nvim`-style jump labels, and GPU regex hints.
- **Scriptable UI primitives (`iskra input` / `iskra pick`, also aliased as `iskra ui input` / `iskra ui pick`):** External CLI tools, shell scripts, and coding agents can invoke `iskra`'s native GPU text input and fuzzy choice picker overlays directly (non-blocking, with `--json`, `--multi`, `--password`, `--allow-custom`, and `-d` detail delimiters), modernizing `tmux display-popup` + `fzf` patterns.

### Pillar 4: Transport-Agnostic Binary Protocol (`iskra-proto`)
- Length-prefixed `postcard` framing with dirty-row diffing, `WireCellRun::Span` compression, and 1-in-flight `FrameAck` pacing decouples the daemon from presentation.
- Local Unix domain sockets come first; remote attach (`iskra remote <host>`, [ADR-0014](adr/0014-remote-attach-over-ssh.md)) forwards that same socket over an OpenSSH control master, without rewriting VT handling or rendering.
- A client's view is not tied to the layout ([ADR-0015](adr/0015-pane-views-separate-from-layout.md)): it can watch any pane's frames (`WatchPane`) and size a session (`ResizeSession`) without attaching, so presentations other than "one window, one session" need no second VT parser.

---

## 2. How `iskra` Differs from Superlogical Rex

[Superlogical Rex](https://www.superlogical.com/rex/docs/) shares important DNA with `iskra`: both separate a persistent background server from a native GPU client, both build on `libghostty`, both expose a `--json` CLI, and both adopt the standard **`OSC 7501` Program Status Protocol** so coding agents work cleanly without bundling an LLM into the terminal.

Beyond that shared foundation, the two projects make intentionally different design bets:

| Dimension | `iskra` | Superlogical Rex |
| :--- | :--- | :--- |
| **Target Platform & GUI** | **Linux-first native Wayland + Vulkan (`wgpu`)** client (compositor-agnostic, zero GTK/GNOME). | **macOS-first native client**; Linux, FreeBSD, and Windows are server-only during beta. |
| **Extensibility Model** | **Out-of-process composition + optional client-side Lua:** symmetric CLI (`--json`) + `iskra events --json` stream, plus `config.toml` or sandboxed `config.lua` (`iskra.action`, `iskra.on`, `iskra.window.*`, and standalone `iskra do` scripts) evaluated by the GUI/CLI only (never the daemon, [ADR-0022](adr/0022-client-side-lua-config.md)–[0024](adr/0024-lua-event-handlers-session-themes-and-do.md)), with automatic `inotify` live hot-reload. | **Embedded Lua runtime** (`init.lua`, `rex do` scripts, `rex.on` handlers, `rex.action`, key modes, manual `rex config reload`) + executable non-terminal **Block Plugins**. |
| **Session Restore / `OSC 7577`** | **Deliberately skips `OSC 7577`.** Prefers fast declarative `[layouts.*]` and `iskra wt` over auto-re-executing arbitrary commands via trust rules after a reboot. | Implements **`OSC 7577` (Program Resume Protocol)** with MAC-authenticated restart payloads and opt-in Resume Rules to revive apps across server restarts. |
| **Server Deployment Scope** | **Lean single-user daemon** (zero root, zero PAM, zero embedded web server). Remote attach over OpenSSH (`iskra remote <host>`, [ADR-0014](adr/0014-remote-attach-over-ssh.md)): a control master plus a Unix-socket forward, no network code in the daemon. | Personal, **Shared** (`rex` user), and PAM-backed **Login** multi-user servers; native Tailscale/SSH, auto port forwarding, drag-and-drop remote uploads, and WebSocket web clients. |
| **Built-In Navigation & Workflows** | Command Palette (`Ctrl+Shift+P`), scriptable `iskra input`/`iskra pick`, native `flash.nvim` jump/selection, GPU regex hints (URLs, Nix SRI hashes, paths, SHAs), floating PTY popups, and lightweight `iskra wt` git worktree manager in `iskra-cli`. | Command Palette, Quick Terminal (dropdown), Quick Look previews, self-describing `rex api` JSON-Schema discovery, and `rex skill setup` agent installer. |
| **What Clients Receive** | **Typed dirty rows from one server-side parse.** Clients are thin and never run a VT parser; a client picks the panes it views ([ADR-0015](adr/0015-pane-views-separate-from-layout.md)). Each viewer has its own scroll position ([ADR-0027](adr/0027-per-client-scroll-position.md)). | **The full PTY stream.** Every client runs a full terminal emulator, which gives per-client selection at the cost of one parse per client. |
| **Performance Philosophy** | Single-threaded zero-lock `calloop` daemon + zero-dependency `iskra-config` / `iskra-cli` JSON + headless regression benchmarks (`iskra-bench`, `vtebench`, `notcurses`). | Multi-platform server + native Apple/libghostty client architecture focused on cross-device reach. |

### Why `iskra` Intentionally Skips Certain Rex Features

1. **No `OSC 7577` Program Resume Protocol:** Automatically re-executing processes on server restart introduces a non-trivial security/trust-policy surface (secret rotation, MAC validation, per-app trust rules) for something already solved more predictably by declarative `[layouts.*]` + `iskra wt` + agent-native `--resume` flags when you actually want them.
2. **No Multi-User PAM Login Server or Embedded Web Server:** `iskra-server` stays a minimal per-user process owned by your UID. Keeping root/PAM/HTTP out of the multiplexer keeps the attack surface and maintenance burden small.
3. **Zero User Code in the Daemon:** Out-of-process `iskra events --json` + `iskra <verb>` lets you compose in any language, and optional Lua (`config.lua`, `iskra.action`, `iskra.on`, `iskra do`) runs strictly in the clients in sandboxed, bounded steps ([ADR-0022](adr/0022-client-side-lua-config.md)–[0024](adr/0024-lua-event-handlers-session-themes-and-do.md)), so `iskra-server`'s main loop stays free of embedded VMs and stalls.

---

## 3. Core Primitives Roadmap

With single-parse VT, multi-pane GPU chrome, `OSC 7501`, and the general event stream (`iskra events --json`) in place, the remaining foundational primitives are:

1. **General Event Stream (`iskra events --json`)** — *Implemented* ([ADR-0005](adr/0005-event-stream-and-foundational-primitives.md), see [docs/workflows.md](workflows.md)).
2. **Command Palette & Scriptable Native UI Primitives (`iskra input` / `iskra pick`)** — *Implemented* (`PROTOCOL_VERSION = 13`, see [docs/workflows.md](workflows.md)).
3. **Kitty Graphics Protocol Rendering** — *Implemented* (`PROTOCOL_VERSION = 15`, [ADR-0006](adr/0006-kitty-graphics-forwarding.md)), including Unicode-placeholder (virtual) placements (`U=1`, decoded on the server into ordinary placements), and zstd-compressed image chunks for GUIs attached through `iskra remote` (`PROTOCOL_VERSION = 50`, [ADR-0028](adr/0028-compressed-image-chunks-for-remote-clients.md)).
4. **Agent Session Identity** — *Implemented* (`PROTOCOL_VERSION = 21`, [ADR-0011](adr/0011-agent-session-identity-and-cli-adapters.md)): an opaque per-pane `WireAgentSession` reported by agent hooks, plus CLI agent adapters, on which `iskra fork` / `review` / `handoff` are built.
5. **Stall Detection** — *Implemented* (`PROTOCOL_VERSION = 29`, see [docs/workflows.md §1.1](workflows.md#11-stalled-agents)): a `working` agent with no status report for `[agents] stall_after` is flagged (`quiet_since_ms`, `status.stalled`, `iskra wait --stalled`), so supervisors and the attention queue can react to stuck agents without polling.
6. **Remote Transport over SSH** — *Implemented* (no wire change, [ADR-0014](adr/0014-remote-attach-over-ssh.md), see [docs/workflows.md §6](workflows.md#6-remote-attach-over-ssh-iskra-remote)): `iskra remote <host>` holds one OpenSSH control master with a Unix-socket forward to the remote daemon, so the GUI and every CLI call speak the unchanged `iskra-proto` protocol over it. One window can show several hosts' sessions at once (`[remote] hosts`, [ADR-0029](adr/0029-one-window-several-servers.md)). The frozen `Hello`/`Inventory`/`Error` prefix (`PROTOCOL_VERSION = 31`, [ADR-0016](adr/0016-version-independent-daemon-discovery.md)) lets a mismatched client explain the version difference instead of failing to decode.
7. **Pane Views** — *Implemented* (`PROTOCOL_VERSION = 30`, [ADR-0015](adr/0015-pane-views-separate-from-layout.md)): frames and size addressed by pane and session, without attaching. Each client has its own scroll position ([ADR-0027](adr/0027-per-client-scroll-position.md)).
