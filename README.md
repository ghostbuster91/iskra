# iskra

`iskra` is a GPU terminal emulator for Linux/Wayland with a persistent multiplexer built in. It is meant for running many coding agents side by side.

You get a terminal and `tmux` in one program, without running one inside the other. A per-user daemon (`iskra-server`) owns every shell, every PTY and all of the session/tab/split layout. Each terminal stream is parsed exactly once, by [`libghostty-vt`](https://ghostty.org). A thin Wayland + Vulkan client (`iskra-gui`) gets dirty rows over a Unix socket and draws them. If you close the window, your sessions keep running. Reattach later and they are all still there.

> **Status:** pre-release (`0.0.0`), Linux + Wayland only, used daily by its author. The wire protocol changes often. The client and daemon check `PROTOCOL_VERSION`, so a new client never talks to an old daemon.

## Why

The usual setup is a GPU terminal running `tmux`. That setup has costs:

- **Every byte is parsed twice.** `tmux` parses the program's output, then re-serializes it as a second VT stream for the outer terminal to parse again. This adds latency, and modern protocols get lost along the way: the Kitty keyboard protocol, graphics, OSC 52/8/133, and synchronized output either need passthrough hacks or don't work.
- **The interface is drawn with text cells.** Tab bars, popups and pickers are made of box-drawing characters inside the terminal grid.
- **The terminal knows nothing about agents.** When you run five Claude Code / Codex sessions, nothing tells you which one is waiting for approval.

`iskra` solves all three in one place:

- **Single-parse pipeline** ([ADR-0001](docs/adr/0001-single-parse-client-server.md)). The daemon parses each stream once, answers terminal queries itself, and encodes keys with the pane's live Kitty keyboard flags. Kitty keyboard, Kitty graphics, OSC 7/8/9/52/133/777, DEC 2026 and focus events work without passthrough.
- **Native GPU interface.** Tabs, the agent sidebar, floating popups, the command palette, fuzzy pickers, Vi copy mode, `flash.nvim`-style jump labels and regex hints are drawn by the GPU, not as cells.
- **Agent-aware.** Agents report `working` / `waiting` / `done` / `error` through the standard [`OSC 7501` Program Status Protocol](docs/workflows.md) or `iskra set-status`. `iskra` shows that state in a sidebar and on tab pills, with time spent in each state. It keeps an attention queue (`Ctrl+b a` jumps to the agent that has waited longest). Desktop notifications have **Show** and **Approve** buttons. You can answer a waiting agent from the sidebar, or send the output of a command to an agent.
- **Scriptable.** Every operation is a CLI verb with `--json` output. Every state change is streamed by `iskra events --json` ([ADR-0005](docs/adr/0005-event-stream-and-foundational-primitives.md)). Scripts in any language can drive it, so `iskra` does not embed a scripting VM.
- **Fast by design.** Typed input is sent with no delay. Only one frame is in flight at a time. Shaping caches are keyed by content. A headless benchmark suite fails the build on regressions ([docs/performance.md](docs/performance.md)).

## How it compares

| | `iskra` | Terminal + `tmux` / Zellij | Ghostty | WezTerm | kitty | foot / Alacritty |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| Persistent, detachable sessions | ✅ built-in daemon | ✅ (`tmux`/Zellij server) | ❌ | ✅ mux server / domains | ❌ | ❌ (needs `tmux`) |
| VT parsed once | ✅ | ❌ parsed twice | ✅ | ✅ | ✅ | ✅ (twice with `tmux`) |
| Interface drawn by | GPU (native widgets) | text cells | native toolkit | GPU + cells | GPU + cells | — |
| Kitty keyboard / graphics under mux | ✅ / ✅ | partial / passthrough | ✅ / ✅ (no mux) | ✅ / ✅ | ✅ / ✅ (no mux) | ✅ / ❌ |
| Agent status, attention queue, actionable notifications | ✅ (`OSC 7501`) | via plugins/scripts | ❌ | via Lua | ❌ | ❌ |
| Extensibility | CLI `--json` + event stream + TOML | CLI / plugins (WASM in Zellij) | config file | embedded Lua | Python kittens + remote control | config file |
| Platforms | Linux, Wayland only | everywhere | Linux, macOS | Linux, macOS, Windows | Linux, macOS | Linux (foot: Wayland) |

In short:

- **vs. terminal + `tmux` / Zellij.** `iskra` uses the same model: sessions → tabs → splits, a `Ctrl+b` leader, detach/attach, and CLI verbs for scripts. The multiplexer is part of the terminal instead of a second terminal inside it. That removes the double parsing and the protocol passthrough problems, and the interface is GPU-drawn instead of cell-drawn.
- **vs. Ghostty.** `iskra` uses Ghostty's VT core (`libghostty-vt`), but not its application. `iskra` adds persistent sessions, a multiplexer you can script, and agent tooling. It has no GTK dependency and works on any Wayland compositor.
- **vs. WezTerm.** WezTerm is the closest in design: it also has a built-in multiplexer with detachable domains. WezTerm is cross-platform and extended with embedded Lua. `iskra` targets only Linux/Wayland and is extended from outside the process (CLI + event stream), so user code can never stall the render or PTY loop. It also ships agent workflows built in.
- **vs. kitty.** Both have GPU rendering, the Kitty keyboard and graphics protocols, and remote control. kitty has no persistent sessions, so closing the window kills your shells.
- **vs. foot / Alacritty.** Both are excellent lean terminals, but they expect you to bring `tmux` for sessions, which brings back the double-parsing setup.
- **vs. [Superlogical Rex](https://www.superlogical.com/rex/docs/).** Rex shares the most with `iskra`: a persistent server, a native client, `libghostty`, `--json` CLI and `OSC 7501`. Rex is macOS-first, extended with embedded Lua, and supports multi-user/web servers and program resume (`OSC 7577`). `iskra` is Linux/Wayland-first and a lean single-user daemon. It deliberately skips resume and multi-user features. See [docs/primitives.md](docs/primitives.md#2-how-iskra-differs-from-superlogical-rex).

## Features at a glance

- Sessions, tabs with stable slot numbers, split trees, zoom, a floating popup layer, and `tmux`-compatible `Ctrl+b` keybindings ([ADR-0004](docs/adr/0004-mux-domain-and-layout-model.md))
- Agent sidebar, fuzzy session switcher, command palette (`Ctrl+Shift+P`), and native `iskra input` / `iskra pick` overlays for scripts
- Full-scrollback search, Vi copy mode, `flash.nvim`-style jump/select, and regex hints (URLs, paths with `:line:col`, Nix hashes and store paths, git SHAs, …) that can open a file in a Neovim running in the same tab
- OSC 133 prompt jumping, plus sending the output of the last command to an agent
- Kitty graphics ([ADR-0006](docs/adr/0006-kitty-graphics-forwarding.md)), OSC 8 hyperlinks, OSC 52 clipboard, OSC 9;4 progress bar, and desktop notifications over D-Bus
- `iskra wt`: lightweight git worktree management
- Neovim integration: `smart-splits.nvim` and `claudecode.nvim` shims in [`contrib/nvim`](contrib/nvim)
- TOML config with live reload, 10 built-in themes, and runtime font scaling
- Headless sessions for automating TUIs (`iskra new-session`, `iskra wait --screen-contains`)

## Getting started

All native dependencies come from the Nix flake.

```bash
nix run .                                 # run the GUI (starts iskra-server automatically)

# or, in the dev shell
nix develop                               # or: direnv allow
cargo run -p iskra-gui
cargo run -p iskra-cli -- status          # the `iskra` CLI
```

Config lives at `~/.config/iskra/config.toml`. Run `iskra config init` to create one, and `iskra theme list` to see the themes.

To show agent status, add the hook in [`contrib/hooks/agent-status.sh`](contrib/hooks/agent-status.sh) to your agent. The Claude Code snippet is in [docs/workflows.md](docs/workflows.md).

A few CLI examples:

```bash
iskra status --json                       # sessions, tabs, panes, processes, agent states
iskra attention                           # agents waiting for you, most urgent first
iskra wait feat-auth --status done --timeout 1800
iskra send feat-auth "run cargo test" --enter
iskra capture feat-auth -n 80
iskra events --json --filter status,pane.exited
```

## Documentation

- [docs/architecture.md](docs/architecture.md): crate map, design goals, completed slices
- [docs/workflows.md](docs/workflows.md): agent status, sidebar, attention, `iskra wt`, Neovim, CLI
- [docs/primitives.md](docs/primitives.md): design philosophy and the Rex comparison
- [docs/performance.md](docs/performance.md): optimizations and invariants that must not regress
- [docs/adr/](docs/adr/README.md): architecture decision records
- [docs/plans/](docs/plans/): upcoming work

## Development

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
nix flake check                           # build, tests, fmt, clippy
nix run .#bench -- --check baseline.json  # perf regression gate
```

## Acknowledgments

`iskra` is built on [`libghostty-vt`](https://ghostty.org). Its pipeline also draws on ideas from [btmux](https://github.com/btmux-dev/btmux) and [key-to-photon](https://github.com/buntec/key-to-photon).
