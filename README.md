# iskra

**A GPU terminal for Linux/Wayland (and, experimentally, macOS) with `tmux` built in, that knows which of your coding agents is waiting for you.**

One program instead of a terminal plus a multiplexer. Sessions, tabs, splits and popups live in a daemon that survives closing the window, every byte is parsed once, and the interface is drawn by the GPU instead of with box-drawing characters. Written in Rust on [`libghostty-vt`](https://ghostty.org) and `wgpu`.

![iskra workspace with Neovim, coding agent, and shell splits](docs/screenshots/workspace.png)

Try it:

```sh
nix run github:ghostbuster91/iskra
```

> **Status:** a young project, used daily by its author. Linux + Wayland only, installed through Nix. The wire protocol still changes between versions; the client and daemon check it, so a new client never talks to an old daemon.
>
> **Agents:** built for and tested with [Claude Code](#agents), with a full plugin (status, turns, fork / review / handoff). [Pi](docs/workflows.md#48-pi-extension) has an extension that does the same; it is new, and has been tried but not used daily. [Antigravity CLI](docs/workflows.md#49-antigravity-cli-plugin) has a smaller plugin (conversation and turns). Any other agent can report its status through `OSC 7501` or `iskra set-status`, and Codex, opencode, kilo and qwen-code have built-in defaults, but none of them has been tested. Reports and fixes are welcome.

## Why

The usual setup is a GPU terminal running `tmux`, and that costs you:

- **Every byte is parsed twice.** `tmux` parses the program's output, then re-serializes it for the outer terminal to parse again. That adds latency, and modern protocols either need passthrough or break.
- **The interface is drawn with text cells.** Tab bars, popups and pickers are box-drawing characters in the grid.
- **The terminal knows nothing about agents.** With five Claude Code sessions open, nothing tells you which one is waiting for approval.

In `iskra` a daemon (`iskra-server`) owns every PTY and all layout, parses each stream once with `libghostty-vt`, and answers terminal queries itself. A thin Wayland client (`iskra-gui`) receives dirty rows over a Unix socket and draws them.

## What you get

- **Sessions that outlive the window.** Sessions, numbered tabs, split trees, zoom and a floating popup layer, all owned by a per-user daemon. Close the window and your shells keep running. After a reboot the layout comes back, with a shell in each pane's directory and Claude Code in the conversation it was in.
- **Modern protocols that just work.** Kitty keyboard and graphics, hyperlinks, clipboard, shell prompt marks and synchronized output, with no passthrough hacks, because nothing sits between the program and the parser.
- **Agents at a glance.** A sidebar shows each agent as `working`, `waiting`, `stalled`, `done` or `error`. One key jumps to the next agent that needs you, desktop notifications carry an **Approve** button, and an Inbox collects approvals, questions and finished turns.
- **A worktree per task.** `iskra wt` creates a git worktree with its own tab, pane layout, copied files and setup commands, then merges it and cleans up. It replaces [workmux](https://github.com/raine/workmux) for that workflow, with no `tmux` underneath. workmux's agent sandboxes have no counterpart here.
- **Fork, review, hand off.** Fork an agent's conversation into a split or a fresh git worktree, have a second agent review the changes, and merge the worktree back, each on one key.
- **Everything on the keyboard.** Command palette, fuzzy pickers, Vi copy mode, `flash.nvim`-style jump labels, and hints that pick URLs, `path:line:col`, git SHAs and Nix store paths off the screen.
- **A history that knows where a command ran.** `Ctrl+R` in zsh searches the commands of this project, directory, session, host or all connected hosts, with their exit codes and durations. Failed commands get a red bar beside them, and `Ctrl+b t` shows when each one ran.
- **Paths and links that open where you want.** Shift+click a path to open it at its line in your editor. `[open]` rules send any file or address to a program, a pane or your own Lua.
- **Scriptable from outside.** Every operation is a CLI verb, with `--json` output wherever it returns something, `iskra events --json` streams every state change, and the config can be Lua with your own actions and event handlers.
- **Remote attach.** `iskra remote <host>` runs the window against a daemon on another machine over one ssh connection, so agents keep working on the server while you come and go. With `[remote] hosts`, one window shows sessions of several machines, and its sidebar, attention queue and Inbox cover the agents on all of them. Files and screenshots dropped or pasted on a remote pane are copied to its machine first.
- **Fast by design.** Zero-delay input, one frame in flight, content-addressed shaping caches, and a benchmark gate that fails the build on regressions ([docs/performance.md](docs/performance.md)).
- **Yours to restyle.** Live-reloaded config, 10 built-in themes plus any Ghostty or iTerm2 theme, and Ghostty-compatible shaders.

## Screenshots

| Window-wide Flash Jump | Window-wide Regex Hints |
| :---: | :---: |
| ![Window-wide Flash Jump labels across all visible splits](docs/screenshots/flash.png) | ![Window-wide Regex Hints highlighting paths and URLs across splits](docs/screenshots/hints.png) |
| **Kitty Graphics inside Splits** | **Command Palette** |
| ![Kitty graphics rendered natively inside a split with tab status pill](docs/screenshots/kitty-graphics.png) | ![GPU Command Palette with fuzzy search and keybinding hints](docs/screenshots/command-palette.png) |
| **Notification History** | **Agent Sidebar** |
| ![Notification History modal overlay](docs/screenshots/notification-history.png) | ![Agent Sidebar showing live workspace status and elapsed timer](docs/screenshots/sidebar.png) |

## How it compares

| | `iskra` | Terminal + `tmux` / Zellij | Ghostty | WezTerm | kitty | foot / Alacritty |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| Persistent, detachable sessions | ✅ built-in daemon, attachable over ssh (`iskra remote`) | ✅ (`tmux`/Zellij server) | ❌ | ✅ mux server / domains | ❌ | ❌ (needs `tmux`) |
| VT parsed once | ✅ | ❌ parsed twice | ✅ | ✅ | ✅ | ✅ (twice with `tmux`) |
| Interface drawn by | GPU (native widgets) | text cells | native toolkit | GPU + cells | GPU + cells | — |
| Kitty keyboard / graphics under mux | ✅ / ✅ | partial / passthrough | ✅ / ✅ (no mux) | ✅ / ✅ | ✅ / ✅ (no mux) | ✅ / ❌ |
| Agent status, attention queue, actionable notifications | ✅ (`OSC 7501`) | via plugins/scripts | ❌ | via Lua | ❌ | ❌ |
| Extensibility | CLI `--json` + event stream + TOML or Lua config with actions | CLI / plugins (WASM in Zellij) | config file | embedded Lua | Python kittens + remote control | config file |
| Platforms | Linux (Wayland), macOS (experimental) | everywhere | Linux, macOS | Linux, macOS, Windows | Linux, macOS | Linux (foot: Wayland) |

Several newer projects share `iskra`'s idea, a daemon that keeps sessions alive and knows what your agents are doing. Most of them do more. `iskra` keeps to a small, deliberate set of features for one platform:

| | What it is | Main difference from `iskra` |
| :--- | :--- | :--- |
| [Rex](https://www.superlogical.com/rex/) | Persistent server with native apps, on `libghostty` | Apps for macOS and iOS, with Windows in alpha; on Linux it is server-only for now |
| [Muxy](https://github.com/muxy-app/muxy) | Multiplexer with desktop and phone apps, on `libghostty` | The closest design, with many more features and platforms; its Linux app is experimental |
| [Nex](https://github.com/huacnlee/nex) | Clone of Rex for macOS, Windows and Linux | Follows Rex's design and speaks its protocol |
| [tuios](https://github.com/Gaurav-Gosain/tuios) | Multiplexer and window manager that runs inside your terminal | Works in the terminal you already use, on almost any system |
| [Unpeel](https://github.com/unpeel-com/unpeel) | Agent-first session host with Mac, iPhone and iPad apps | Made for steering agents from a Mac or phone; Linux hosts sessions |
| [Diri](https://github.com/cristicretu/diri) | Desktop app for running coding agents, as chats or terminals | An agent workspace first, a terminal second |
| [Hyla](https://github.com/smallnest/hyla) | Desktop terminal for running many coding agents | Built around racing and orchestrating agents |

[docs/comparison.md](docs/comparison.md) compares them in detail, including when one of them is the better choice.

## Install

iskra installs through its Nix flake, which brings every native dependency with it. CI pushes each build to the `iskra` Cachix cache, so you download it instead of compiling it.

```sh
nix run github:ghostbuster91/iskra                      # try the GUI
nix run github:ghostbuster91/iskra#cli -- config init   # the `iskra` CLI
```

On NixOS, the module installs it and wires up the integrations:

```nix
# flake.nix
inputs.iskra.url = "github:ghostbuster91/iskra";

# configuration.nix (with `inputs` in specialArgs)
imports = [ inputs.iskra.nixosModules.default ];
programs.iskra = {
  enable = true;
  # claudeCode.enable = true;     # `claude` loads the iskra plugin
};
```

[docs/install.md](docs/install.md) covers the binary cache, the module's options, building from source, and the zsh, Claude Code, Pi, Neovim and shader integrations.

## First steps

`iskra-gui` starts the daemon if it isn't running and attaches to the `main` session:

```sh
iskra-gui                      # attach to the "main" session
iskra-gui --session work       # attach to (or create) another session
iskra remote build-box         # attach to a daemon on another machine
```

Close the window and everything keeps running; start the GUI again to reattach.

Defaults follow `tmux`, with a `Ctrl+b` leader, plus `Ctrl+Shift` chords for the GUI features:

| Shortcut | Action |
| --- | --- |
| `Ctrl+b %` / `Ctrl+b "` | Split Right / Down |
| `Ctrl+b c`, `Alt+1` - `Alt+9` | New Tab, Go to Tab Slot |
| `Ctrl+b f` | Toggle Floating Popup |
| `Ctrl+Shift+P` | Command Palette |
| `Ctrl+Shift+S` | Session Switcher |
| `Ctrl+Shift+B` | Toggle Agent Sidebar |
| `Ctrl+Shift+A` | Jump to Next Agent Needing Attention |
| `Ctrl+b i` | Inbox |
| `Ctrl+b O` | Project Picker |
| `Ctrl+R` in zsh | Search the Command History |
| `Ctrl+b t` | Time Marks: When Each Command Ran |
| `Ctrl+Shift+Space` | Flash Jump Labels |
| `Ctrl+Shift+H` | Hints (URLs, paths, hashes, …) |
| `Ctrl+Shift+X` | Vi Copy Mode |
| `Ctrl+b d` | Detach |

Every shortcut, and how to rebind them: [docs/keybindings.md](docs/keybindings.md).

## Agents

With Claude Code, install the plugin and status, turns and session IDs are reported for you:

```sh
claude plugin marketplace add /path/to/iskra && claude plugin install iskra@iskra
```

(On NixOS, `programs.iskra.claudeCode.enable = true` does the same from the store.) Pi reports its status itself, and `pi install /path/to/iskra/contrib/pi` adds the rest. Any other program can report itself with the [`OSC 7501` Program Status Protocol](https://www.superlogical.com/rex/docs/build/program-status) or `iskra set-status`.

Agents, and you, can drive everything from the shell:

```sh
iskra status --json                       # sessions, tabs, panes, processes, agent states
iskra attention                           # agents waiting for you, most urgent first
iskra wait feat-auth --status done --timeout 1800
iskra send feat-auth "run cargo test" --enter
iskra capture feat-auth -n 80
iskra events --json --filter status,pane.exited
```

[docs/workflows.md](docs/workflows.md) has the full tour: the sidebar and Inbox, fork / review / handoff, `iskra wt` worktrees, supervising one agent with another, and Neovim follow mode.

## Configuration

Config lives at `~/.config/iskra/config.toml` and reloads when you save it. Every key is optional.

```sh
iskra config init                         # write the commented default config
iskra theme list                          # built-in, imported and Ghostty themes
```

```toml
[font]
size = 12.0

[theme]
name = "kanagawa"                         # or tokyo-night, catppuccin-mocha, gruvbox-dark, nord, …

[keys]
leader = "ctrl+b"                         # "ctrl+a", "ctrl+space", or "none"

[sidebar]
enabled = true                            # agent sidebar on startup
```

The same config can be written in Lua (`config.lua`), where it can also register actions bound to keys and react to events, such as tinting the window border when an agent starts waiting. [docs/configuration.md](docs/configuration.md) has both.

## Documentation

- [docs/install.md](docs/install.md): Nix, NixOS module, binary cache, building from source, integrations
- [docs/keybindings.md](docs/keybindings.md): every default shortcut
- [docs/configuration.md](docs/configuration.md): TOML and Lua config, actions, event handlers
- [docs/workflows.md](docs/workflows.md): agent status, sidebar, attention, `iskra wt`, Neovim, CLI
- [docs/architecture.md](docs/architecture.md): crate map, design goals, extension points
- [docs/primitives.md](docs/primitives.md): design philosophy
- [docs/comparison.md](docs/comparison.md): `iskra` next to Rex, Muxy, tuios and other similar projects
- [docs/performance.md](docs/performance.md): optimizations and invariants that must not regress
- [docs/adr/](docs/adr/README.md): architecture decision records

## Development

```sh
nix develop                               # or: direnv allow
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
nix flake check                           # build, tests, fmt, clippy
nix run .#e2e-wayland                     # Wayland smoke test under headless sway
nix run .#e2e-mutter                      # keyboard smoke test under GNOME's compositor
nix run .#bench -- --check baseline.json  # perf regression gate
```

## Acknowledgments

- [`libghostty-vt`](https://ghostty.org): the VT core that `iskra` is built on.
- [Rex](https://www.superlogical.com/rex/) by Superlogical: the project closest to `iskra` in design (a persistent server with a native client on `libghostty`, a `--json` CLI) and a big influence on it. Mitchell Hashimoto and Superlogical also created the [`OSC 7501` Program Status Protocol](https://www.superlogical.com/rex/docs/build/program-status) ([announcement](https://mitchellh.com/writing/program-status-osc7501)). It is an open, vendor-neutral protocol, and all of `iskra`'s agent status, sidebar and attention features are built on it.
- [workmux](https://github.com/raine/workmux) by raine: the workflow that `iskra wt` follows, with one worktree, one tab and one agent per task. The split of work in a merge comes from it too: the agent commits and resolves conflicts (`/iskra:merge`), and the CLI merges and cleans up.
- [btmux](https://github.com/btmux-dev/btmux) and [key-to-photon](https://github.com/buntec/key-to-photon): ideas for the rendering and input pipeline.
- [tuios](https://github.com/Gaurav-Gosain/tuios): inspired the unified Inbox modal (`Ctrl+b i`), one-key agent approvals (`[agents.approvals]`), queued `iskra ask-human` questions with verified human answers, and the server-side agent mailbox (`iskra mail`).

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
