# iskra — Foundational Primitives

`iskra` is designed as a **modern `tmux` with a native Linux GPU frontend**: a small, rock-solid set of composable primitives that external tools, editors, shell scripts, and AI coding agents can build on cleanly — rather than a monolithic everything-app. How that compares with Rex, Muxy, tuios and other similar projects is in [docs/comparison.md](comparison.md).

---

## The Foundational Primitives Philosophy

Traditional `tmux` endured for decades because its core model was simple and scriptable (`sessions → windows → panes` + CLI control verbs). Where `tmux` shows its age is the **VT-in-VT double-parsing boundary** and text-cell-only UI chrome.

`iskra` keeps `tmux`'s composable-kernel philosophy while modernizing the substrate around four orthogonal primitives:

### Pillar 1: Single-Parse Modern VT Substrate (`iskra-vt` / `libghostty-vt`)
- Raw PTY bytes are parsed **once** inside `iskra-server` ([ADR-0001](adr/0001-single-parse-client-server.md)).
- Modern terminal protocols work natively without passthrough hacks: Kitty keyboard protocol, `OSC 7` (CWD), `OSC 8` (hyperlinks), `OSC 9`/`777` (notifications & progress), `OSC 52` (clipboard), `OSC 133` (semantic prompts), DEC mode 2026 (synchronized output), standard **`OSC 7501`** (Program Status Protocol), and Kitty graphics rendering.

### Pillar 2: Symmetric Control Plane — Commands In + Event Stream Out
- **Commands In (`iskra <verb> --json`):** Every layout, pane, tab, session, status, capture, and send operation is addressable over structured RPC, with deterministic `--json` output from every verb that returns something.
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

## What stays out

`iskra` is a Linux/Wayland terminal and persistent multiplexer for keyboard, Neovim, and coding-agent workflows — not a network-transparent workspace OS.

- **Panes stay PTY-backed terminals.** `iskra` does not add non-terminal graphical blocks (built-in file browsers, code editors, web views, or data/media viewers), a retained-DOM or surface UI protocol, or a general-purpose GUI widget toolkit ([ADR-0003](adr/0003-wayland-sctk-wgpu-cosmic-text.md)). Existing tools (`nvim`, `yazi`, `lazygit`, shells, coding agents) stay ordinary programs running in panes.
- **No user code or block SDK in the daemon.** `iskra-server` stays a small, single-threaded, panic-free `calloop` daemon ([ADR-0017](adr/0017-enforced-crate-boundaries-and-panic-free-daemon.md), [ADR-0022](adr/0022-client-side-lua-config.md)).
- **Richer interoperability goes through the control plane.** Capabilities that terminals traditionally lack — opening sibling panes, routing file opens, exposing structured state or RPC methods from a running editor/TUI to an agent, or moving files across remote hosts — belong in the CLI/IPC control plane, client-side Lua, and external tools rather than turning panes into custom GUI applications.
