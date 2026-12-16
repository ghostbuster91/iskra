# iskra

A GPU terminal emulator for Linux/Wayland with a persistent multiplexer built in, made for running many coding agents side by side. Built in Rust on [`libghostty-vt`](https://ghostty.org), `wgpu` and Vulkan.

> **Status:** pre-release (`0.0.0`), Linux + Wayland only, used daily by its author. The wire protocol changes often; the client and daemon check `PROTOCOL_VERSION`, so a new client never talks to an old daemon.
>
> **Agents:** built for and tested with [Claude Code](#claude-code-plugin--hooks), the only harness with a full plugin (status, turns, fork / review / handoff). Any other agent can report its status through `OSC 7501` or `iskra set-status`, and Codex, opencode, kilo, qwen-code and pi have built-in defaults, but none of them has been tested. Reports and fixes are welcome.

![iskra workspace with Neovim, coding agent, and shell splits](docs/screenshots/workspace.png)

## Features

- A terminal and `tmux` in one program: sessions, tabs with stable slot numbers, split trees, zoom and a floating popup layer, owned by a per-user daemon, so closing the window never kills your shells
- Every byte parsed exactly once ([ADR-0001](docs/adr/0001-single-parse-client-server.md)): Kitty keyboard, Kitty graphics, OSC 7/8/9/52/133/777, DEC 2026 and focus events work without passthrough hacks
- GPU-drawn chrome: tabs, agent sidebar, popups, command palette, fuzzy pickers, Vi copy mode, `flash.nvim`-style jump labels and regex hints (URLs, `path:line:col`, Nix store paths, git SHAs, …)
- Agent-aware: `working` / `waiting` / `stalled` / `done` / `error` via the [`OSC 7501` Program Status Protocol](https://www.superlogical.com/rex/docs/build/program-status) ([setup](docs/workflows.md)) or `iskra set-status`, an attention queue, desktop notifications with **Show** / **Approve** buttons, inline reply notes (`c` / `C` in copy mode), and command output / agent reply history (`OSC 133` / `OSC 7502`)
- Scriptable from outside the process: every operation is a CLI verb with `--json` output, `iskra events --json` streams every state change ([ADR-0005](docs/adr/0005-event-stream-and-foundational-primitives.md)), and named `[commands]` can be bound to keys or launched from the command palette
- Remote attach: `iskra remote <host>` runs the GUI against a daemon on another machine over one ssh connection, so agents keep working on the server while you come and go ([ADR-0014](docs/adr/0014-remote-attach-over-ssh.md))
- `iskra wt` git worktree management, and Neovim follow mode (`iskra-follow.lua`), `smart-splits.nvim`, and `claudecode.nvim` shims in [`contrib/nvim`](contrib/nvim)
- TOML config with live reload, runtime font scaling, and 10 built-in themes plus any Ghostty or iTerm2 (`.itermcolors`) theme
- Ghostty-compatible shaders (`[shader] path`), run over the focused pane or the whole window and idle between keystrokes unless you ask otherwise; [Lantern Cursor](contrib/shaders) ships with it ([ADR-0019](docs/adr/0019-custom-shader-pass.md))
- Fast by design: zero-delay input, one frame in flight, content-addressed shaping caches, and a benchmark gate that fails the build on regressions ([docs/performance.md](docs/performance.md))

## Screenshots

| Window-wide Flash Jump | Window-wide Regex Hints |
| :---: | :---: |
| ![Window-wide Flash Jump labels across all visible splits](docs/screenshots/flash.png) | ![Window-wide Regex Hints highlighting paths and URLs across splits](docs/screenshots/hints.png) |
| **Kitty Graphics inside Splits** | **Command Palette** |
| ![Kitty graphics rendered natively inside a split with tab status pill](docs/screenshots/kitty-graphics.png) | ![GPU Command Palette with fuzzy search and keybinding hints](docs/screenshots/command-palette.png) |
| **Notification History** | **Agent Sidebar** |
| ![Notification History modal overlay](docs/screenshots/notification-history.png) | ![Agent Sidebar showing live workspace status and elapsed timer](docs/screenshots/sidebar.png) |

## Why

The usual setup is a GPU terminal running `tmux`, and that costs you:

- **Every byte is parsed twice.** `tmux` parses the program's output, then re-serializes it for the outer terminal to parse again. That adds latency, and modern protocols either need passthrough or break.
- **The interface is drawn with text cells.** Tab bars, popups and pickers are box-drawing characters in the grid.
- **The terminal knows nothing about agents.** With five Claude Code / Codex sessions open, nothing tells you which one is waiting for approval.

In `iskra` a daemon (`iskra-server`) owns every PTY and all layout, parses each stream once with `libghostty-vt`, and answers terminal queries itself. A thin Wayland client (`iskra-gui`) receives dirty rows over a Unix socket and draws them.

## How it compares

| | `iskra` | Terminal + `tmux` / Zellij | Ghostty | WezTerm | kitty | foot / Alacritty |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| Persistent, detachable sessions | ✅ built-in daemon, attachable over ssh (`iskra remote`) | ✅ (`tmux`/Zellij server) | ❌ | ✅ mux server / domains | ❌ | ❌ (needs `tmux`) |
| VT parsed once | ✅ | ❌ parsed twice | ✅ | ✅ | ✅ | ✅ (twice with `tmux`) |
| Interface drawn by | GPU (native widgets) | text cells | native toolkit | GPU + cells | GPU + cells | — |
| Kitty keyboard / graphics under mux | ✅ / ✅ | partial / passthrough | ✅ / ✅ (no mux) | ✅ / ✅ | ✅ / ✅ (no mux) | ✅ / ❌ |
| Agent status, attention queue, actionable notifications | ✅ (`OSC 7501`) | via plugins/scripts | ❌ | via Lua | ❌ | ❌ |
| Extensibility | CLI `--json` + event stream + TOML or Lua config with actions | CLI / plugins (WASM in Zellij) | config file | embedded Lua | Python kittens + remote control | config file |
| Platforms | Linux, Wayland only | everywhere | Linux, macOS | Linux, macOS, Windows | Linux, macOS | Linux (foot: Wayland) |

The closest relatives are WezTerm (built-in multiplexer, but cross-platform and extended with embedded Lua) and [Superlogical Rex](https://www.superlogical.com/rex/docs/) (persistent server, native client, `libghostty`, `OSC 7501`, but macOS-first with multi-user and resume features `iskra` deliberately skips). The daemon runs no user code, and Lua actions run in the GUI in bounded steps that never wait on I/O, so user code can never stall the render or PTY loop. More in [docs/primitives.md](docs/primitives.md#2-how-iskra-differs-from-superlogical-rex).

## Installing

All native dependencies (`libghostty-vt`, Wayland, xkbcommon, Vulkan, fontconfig/freetype/harfbuzz) come from the Nix flake.

### Nix

Run it straight from a checkout:

```sh
nix run .                        # the GUI
nix run .#cli -- config init     # the `iskra` CLI
```

Or add the flake to your system and install `packages.<system>.iskra`, which ships `iskra-gui`, `iskra-server`, the `iskra` CLI, a desktop entry, and the integrations under `$out/share/`. (`packages.<system>.cli` exposes just the `iskra` CLI from the same build, and `packages.<system>.claude-plugin` the Claude Code plugin directory.)

### Binary cache

CI builds `main` and release tags for x86_64-linux and aarch64-linux and pushes them to the `iskra` Cachix cache. Add it, and Nix downloads iskra instead of compiling it and running its tests:

```nix
# NixOS
nix.settings = {
  substituters = [ "https://iskra.cachix.org" ];
  trusted-public-keys = [ "iskra.cachix.org-1:o4ChzxpPp/If0vwEeQ2CfDnEU9Wn6VLSZDupGpfygiw=" ];
};
```

```sh
# Other systems: /etc/nix/nix.conf (or `cachix use iskra`)
extra-substituters = https://iskra.cachix.org
extra-trusted-public-keys = iskra.cachix.org-1:o4ChzxpPp/If0vwEeQ2CfDnEU9Wn6VLSZDupGpfygiw=
```

Running the flake itself (`nix run`, `nix build`) offers the cache for that one command; accept it when asked, or pass `--accept-flake-config`. Nix only uses it if your user is in `trusted-users`.

The cache only holds iskra built with the nixpkgs pinned in its own `flake.lock`, so don't make the flake's `nixpkgs` input follow yours (see [NixOS](#nixos)).

### NixOS

The flake's NixOS module installs iskra and wires up the integrations:

```nix
# flake.nix
inputs.iskra.url = "git+ssh://forgejo@git.typesafebrew.dev:2222/kasper/iskra.git";

# configuration.nix (with `inputs` in specialArgs)
imports = [ inputs.iskra.nixosModules.default ];
programs.iskra = {
  enable = true;
  # enableZshIntegration = true;  # default: programs.zsh.enable
  # defaultTerminal = true;       # sets $TERMINAL to iskra-gui
  # claudeCode.enable = true;     # `claude` loads the iskra plugin from the store
};
```

It installs the package (with its desktop entry), enables `hardware.graphics`, and sources the zsh integration.

iskra is built with the nixpkgs in its own `flake.lock`, the build the [binary cache](#binary-cache) holds. The price is a second nixpkgs, with iskra's own glibc and libraries. `inputs.iskra.inputs.nixpkgs.follows = "nixpkgs"` builds it with yours instead (nixos-unstable only, as iskra needs `libghostty-vt`), compiled and tested on your machine because the cache has no build to match. Switch to that if `iskra-gui` can't load your GPU drivers: they come from your nixpkgs, and once it moves to a newer glibc than iskra's lock has, the drivers need symbols iskra's glibc lacks.

The module writes nothing outside the store: point Nix-managed configs at the package instead, e.g. with Home Manager:

```nix
programs.neovim.extraLuaConfig = let nvim = "${osConfig.programs.iskra.package}/share/iskra/nvim"; in ''
  dofile("${nvim}/smart-splits-iskra.lua").setup()
  dofile("${nvim}/iskra-follow.lua").setup({ keymap = "<leader>if" })
  dofile("${nvim}/claudecode-iskra.lua").setup({ agent = "claude" })
'';
```

`claudeCode.enable` installs a `claude` that runs `claude --plugin-dir <store path> "$@"`, so the plugin always matches the installed iskra and nothing is registered in `~/.claude`. It wraps `claudeCode.package` (default `pkgs.claude-code`, which is unfree, so it needs `nixpkgs.config.allowUnfree`) and wins over another `claude` in `environment.systemPackages`. A `claude` in your user profile (Home Manager, `nix profile`, npm) comes earlier on `PATH`, so wrap that one instead, with `${osConfig.programs.iskra.package}/share/iskra/claude-plugin` (or `inputs.iskra.packages.<system>.claude-plugin` in standalone Home Manager).

Your settings stay in `~/.config/iskra/config.toml`. Fonts come from fontconfig, so add the font you set as `[font] family` to `fonts.packages`.

### Build from source

```sh
nix develop          # or: direnv allow
cargo build --release --workspace
```

The binaries land in `target/release/`. Run them from the dev shell, which provides the `LD_LIBRARY_PATH` the GUI needs. Nix is the primary supported build environment; building without Nix requires Rust (edition 2024), `pkg-config`, `libghostty-vt`, and development libraries for Wayland, `xkbcommon`, Vulkan, Fontconfig, FreeType, and HarfBuzz.

## Running

`iskra-gui` starts `iskra-server` automatically if it isn't already running, and attaches to the `main` session by default:

```sh
iskra-gui                                 # attach to the "main" session
iskra-gui --session work                  # attach to (or create) another session
iskra-gui --config ~/my-iskra.toml        # use a different config file
iskra attach work                         # same as iskra-gui --session work
```

Close the window and everything keeps running; start the GUI again to reattach.

If something goes wrong, the daemon's log is `~/.local/state/iskra/server-v<N>.log` and the GUI's is `gui.log` next to it; a crash leaves a backtrace there ([details](docs/architecture.md#logs-and-crashes)).

To use a daemon on another machine (same iskra version there, reachable over ssh):

```sh
iskra remote build-box                    # GUI attached to build-box's "main" session
iskra remote build-box -- iskra status    # one command against it
```

See [docs/workflows.md §6](docs/workflows.md#6-remote-attach-over-ssh-iskra-remote).

## Integrations

The integrations are shipped in `contrib/` and installed into the `iskra` Nix package (`$out/share/zsh/plugins/iskra/`, `$out/share/iskra/claude-plugin/`, `$out/share/iskra/nvim/`, `$out/share/iskra/shaders/`). Full details and manual hook configs live in [docs/workflows.md](docs/workflows.md).

### Shell integration (zsh)

Emits OSC 133 prompt marks and OSC 7 cwd (for prompt jumps, `iskra capture --last-output`, and tab names).

- **Home Manager:**
  ```nix
  programs.zsh.plugins = [{
    name = "iskra";
    src = "${inputs.iskra}/contrib/shell"; # or "${iskra}/share/zsh/plugins/iskra"
    file = "iskra.plugin.zsh";
  }];
  ```
- **NixOS:** the module above sources it when `programs.zsh.enable` is on, or by hand: `programs.zsh.interactiveShellInit = "source ${inputs.iskra}/contrib/shell/iskra.plugin.zsh";`
- **Non-Nix (`.zshrc`):** `source /path/to/iskra/contrib/shell/iskra.plugin.zsh`

Tab completion for the `iskra` CLI (commands, `iskra wt` options, worktree and branch names, and `iskra daemons`) comes with the Nix package. Without it, add `fpath=(/path/to/iskra/contrib/shell/site-functions $fpath)` to `.zshrc` before `compinit`.

### Claude Code plugin & hooks

Reports live agent status, turns (`OSC 7502`), session IDs (`fork` / `review` / `handoff`), and Neovim follow-mode edit events, plus `/iskra:merge`, `/iskra:supervise` (one agent watching over another until its task is done) and the `iskra` agent skill.

- **Home Manager / Nix:** use `inputs.iskra.packages.<system>.claude-plugin` (or `${iskra}/share/iskra/claude-plugin`), which pins every hook to that build's `iskra` binary (pass via `claude --plugin-dir`, symlink via `xdg.dataFile`, or reference its `hooks/*.sh` in `~/.claude/settings.json`).
- **Non-Nix (plugin):** `claude plugin marketplace add /path/to/iskra && claude plugin install iskra@iskra` (or `claude --plugin-dir /path/to/iskra/contrib/claude-plugin`).
- **Manual `~/.claude/settings.json`:** see [docs/workflows.md §4.6](docs/workflows.md#46-claude-code-plugin--hooks).

### Neovim shims

Drop-in Lua shims in [`contrib/nvim/`](contrib/nvim): `iskra-follow.lua` (`:IskraFollow` live edit following + flash), `smart-splits-iskra.lua` (`Ctrl+h/j/k/l` navigation + `Alt+h/j/k/l` resize across Neovim and iskra panes), and `claudecode-iskra.lua`. (Hint `OPEN` works with zero Neovim config.)

- **Home Manager (`programs.neovim.extraLuaConfig`):**
  ```nix
  programs.neovim.extraLuaConfig = ''
    dofile("${inputs.iskra}/contrib/nvim/iskra-follow.lua").setup({ enabled = false, keymap = "<leader>if" })
    dofile("${inputs.iskra}/contrib/nvim/smart-splits-iskra.lua").setup()
    dofile("${inputs.iskra}/contrib/nvim/claudecode-iskra.lua").setup({ agent = "claude" })
  '';
  ```
- **NixOS (`programs.neovim.configure.customRC`):** wrap the same `dofile(...)` calls in `lua << EOF ... EOF`, with `${config.programs.iskra.package}/share/iskra/nvim/...` as the path.
- **Non-Nix (`init.lua`):** `dofile("/path/to/iskra/contrib/nvim/iskra-follow.lua").setup({ enabled = false })` (and same for `smart-splits-iskra.lua` / `claudecode-iskra.lua`).

### Custom shaders

A shader written for Ghostty's `custom-shader` runs over the focused pane. Copy [`contrib/shaders/lantern-cursor.glsl`](contrib/shaders/lantern-cursor.glsl) (a gliding cursor with a trail, glow and embers) next to your config and name it:

```toml
[shader]
path = "shaders/lantern-cursor.glsl"      # relative to config.toml; `~/` works
```

`scope = "window"` runs it over the whole window, and `animation = "always"` keeps a shader that moves on its own going. [`contrib/shaders/README.md`](contrib/shaders/README.md) has the options and what to expect from other Ghostty shaders.

### Scripting

```sh
iskra status --json                       # sessions, tabs, panes, processes, agent states
iskra attention                           # agents waiting for you, most urgent first
iskra wait feat-auth --status done --timeout 1800
iskra send feat-auth "run cargo test" --enter
iskra capture feat-auth -n 80
iskra events --json --filter status,pane.exited
```

## Configuration

Config lives at `~/.config/iskra/config.toml` (override with `$ISKRA_CONFIG` or `--config`) and is reloaded live when you save it. Every key is optional, so a missing file means all defaults.

```sh
iskra config init                         # write the commented default config (--force to overwrite; --lua for config.lua)
iskra config validate                     # check it for unknown keys and bad values
iskra config path                         # print where iskra looks for it
iskra theme list                          # list built-in, imported and Ghostty themes
iskra theme import ~/Downloads/Foo.itermcolors  # add a Ghostty or iTerm2 theme
```

The full default config, with every section commented, is [`crates/iskra-config/config.default.toml`](crates/iskra-config/config.default.toml); it is exactly what `iskra config init` writes. The most commonly changed settings:

```toml
[font]
# family = "JetBrains Mono Nerd Font"     # default: auto-select a Nerd Font / monospace
size = 12.0

[theme]
# kanagawa, kanagawa-dragon, kanagawa-lotus, tokyo-night, catppuccin-mocha,
# catppuccin-latte, gruvbox-dark, gruvbox-light, rose-pine, nord,
# or any theme from `iskra theme list` (e.g. Ghostty's "Catppuccin Frappe")
name = "kanagawa"
# file = "~/Downloads/Dracula.itermcolors"  # or load a theme file directly

[keys]
leader = "ctrl+b"                         # "ctrl+a", "ctrl+space", or "none"

[keys.direct]
# "ctrl+shift+p" = "command_palette"      # "none" unbinds a default

[sidebar]
enabled = false                           # agent sidebar on startup

[flash]
scope = "window"                          # flash jump and hints label every visible pane; "pane" = focused only

[notifications]
agents = true                             # notify when an agent needs you
```

### Lua

The same settings can be written in Lua as `~/.config/iskra/config.lua`, which takes the place of `config.toml` when both exist. It returns a table shaped like the TOML file, and can use variables, conditions and modules:

```lua
local iskra = require("iskra")
local nord = iskra.themes.resolve("nord")

return {
  font = { size = iskra.hostname == "laptop" and 13 or 12 },
  theme = { name = "nord", chrome = { active_border = nord.palette[5] } },
  keys = require("keys"),                   -- keys.lua or lua/keys.lua beside config.lua
}
```

`iskra config init --lua` writes a commented starter ([`crates/iskra-lua/config.default.lua`](crates/iskra-lua/config.default.lua)). Saving the config or any module it requires reloads it; an error shows a toast with the file and line and keeps the last config that worked. The config runs in a sandbox (no `io`, no `os.execute`, 16 MiB, a bounded number of instructions), and only the GUI and CLI run it, never the daemon. For completion in your editor, point lua-language-server at `share/iskra/lua/iskra.meta.lua` from the package ([`contrib/lua/iskra.meta.lua`](contrib/lua/iskra.meta.lua)). A project's `.iskra.toml` stays TOML.

#### Actions

A `config.lua` can also register actions: Lua functions a key bound to `"lua:<name>"` runs, and that the command palette lists. An action creates tabs and panes, starts programs with variables of their own, types into panes, reads them, asks you with the palette's prompts, and changes the window's colors:

```lua
local iskra = require("iskra")

iskra.action("agent-workspace", {
  title = "Workspace: Agent + Review + Logs",
  run = function(ctx)
    local name = iskra.ui.input({ prompt = "Tab name", default = "work", required = true })
    if not name then return end                      -- Esc
    local agent = iskra.new_tab({ name = name, cwd = ctx.cwd }).pane
    local review = agent:split("horizontal", { cmd = "codex", env = { AGENT_PANE = agent.id } })
    review:split("vertical", { ratio = 0.6, cmd = { "docker", "compose", "logs", "-f" } })
    agent:send("claude\n")
    agent:focus()
  end,
})

iskra.action("alert", function()
  iskra.window.set_chrome({ active_border = "#e46876" })   -- until reset_chrome() or a reload
end)

return { keys = { leader_bindings = { W = "lua:agent-workspace" } } }
```

An action never blocks the window: whenever it waits for the daemon or for you, the window keeps drawing. A step of an action between two waits is limited like the config is, and a failure shows a "Lua error" toast with the file and line ([ADR-0023](docs/adr/0023-lua-actions-as-coroutines-in-the-gui.md); the whole API is in `iskra.meta.lua`).

#### Reactive events, per-session themes & `iskra do`

`config.lua` can also react to daemon and window events with `iskra.on(filter, fn)` — tinting borders when an agent enters `waiting`, giving `prod-*` sessions their own palette (`iskra.window.set_theme("rose-pine", { scope = "session" })`), or toasting on non-zero exits — and standalone scripts can reuse the exact same `iskra` Lua API from the shell with `iskra do`:

```lua
local iskra = require("iskra")

iskra.on("status.changed", function(ev)
  if ev.session ~= iskra.window.session_id() then return end
  if ev.state == "waiting" then
    iskra.window.set_chrome({ active_border = "#e0af68" })
  elseif ev.state == "working" or ev.state == "done" then
    iskra.window.reset_chrome()
  end
end)
```

```bash
iskra do ./scripts/dev-workspace.lua -- --branch feat/auth
iskra do -e 'local iskra = require("iskra"); print(iskra.overview()[1].name)'
iskra theme rose-pine --session prod
```

Event handlers run on the same bounded coroutine scheduler as actions and add no server subscriptions when unused ([ADR-0024](docs/adr/0024-lua-event-handlers-session-themes-and-do.md)).

## Keyboard Shortcuts

Defaults follow `tmux`: a `Ctrl+b` leader for multiplexing, plus `Ctrl+Shift` chords for the GUI-only features. Everything else passes through to the shell or editor.

Change the leader with `keys.leader` (e.g. `"ctrl+a"`, `"ctrl+space"` or `"none"`), and rebind or unbind anything under `[keys.direct]` and `[keys.leader_bindings]` in your config.

While the focused pane is scrolled back, the status bar says how far, e.g. `[-1,234 / 98,766 L · 1%]`: lines above the live screen, out of all the scrollback there is.

### Direct

| Shortcut | Action |
| --- | --- |
| `Ctrl+Shift+P` | Command Palette |
| `Ctrl+Shift+S` | Session Switcher |
| `Ctrl+Shift+A` | Jump to Next Agent Needing Attention |
| `Ctrl+Shift+B` | Toggle Sidebar |
| `Alt+1` - `Alt+9`, `Alt+0` | Go to Tab Slot 1 - 10 (creates it if empty) |
| `Alt+Left/Right/Up/Down` | Focus Pane Left / Right / Up / Down |
| `Ctrl+Left/Right/Up/Down` | Resize Pane |
| `Ctrl+Shift+C` / `Ctrl+Shift+V` | Copy / Paste |
| `Ctrl+Shift+F` | Search Scrollback |
| `Ctrl+Shift+X` | Vi Copy Mode |
| `Ctrl+Shift+Space` | Flash Jump Labels (every visible pane; `[flash] scope = "pane"` for the focused one) |
| `Ctrl+Shift+H` | Hints (URLs, paths, hashes, …), same scope |
| `Ctrl+Shift+Up` / `Ctrl+Shift+Down` | Jump to Previous / Next Prompt (OSC 133) or Agent Turn (OSC 7502) |
| `Shift+PgUp` / `Shift+PgDown` | Scroll Up / Down 10 lines (`"scroll_up:<lines>"` / `"scroll_down:<lines>"` for another amount) |
| `Shift+Home` / `Shift+End` | Jump to the Top / Bottom of Scrollback |
| `Ctrl+=` / `Ctrl+-` / `Ctrl+0` | Increase / Decrease / Reset Font Size |
| `Ctrl+Shift+R` | Reload Config |
| `Ctrl+Shift+O` | Toggle Diagnostic Overlay |

### Leader Sequences (`Ctrl+b`, then key)

| Key | Action |
| --- | --- |
| `%`, `\|`, `\` | Split Right |
| `"`, `-` | Split Down |
| `x` | Close Pane |
| `z` | Zoom / Unzoom Pane |
| `f`, `P` | Toggle Floating Popup |
| `h` / `j` / `k` / `l` | Focus Pane Left / Down / Up / Right |
| `;` | Focus the Last Pane, in any tab or session (again to come back) |
| `H` / `J` / `K` / `L`, `Ctrl`/`Alt`+arrows | Resize Pane |
| `S` | Swap Pane With… (label every pane in the tab, press one or click it; swaps immediately with 2 panes) |
| `=`, `E` | Equalize Pane Sizes in the Tab |
| `c` | New Tab |
| `n` / `p` | Next / Previous Tab |
| `1` - `9`, `0` | Go to Tab Slot 1 - 10 |
| `,` | Rename Tab |
| `&` | Close Tab |
| `w` | Session Switcher |
| `d` | Detach |
| `a` | Jump to Next Agent Needing Attention |
| `i` | Open Unified Inbox Modal (approvals, queued questions, agent mail, errors, finished turns) |
| `F` | Fork Agent Session in a Split |
| `W` | Fork Agent into a New Worktree (or open a fresh worktree when the pane has no agent) |
| `A` | Open a New Worktree Without Forking the Agent |
| `V` | Review Changes in a Separate Agent Split |
| `X` | Hand Off Agent Session to Another Agent |
| `M` | Merge / Finish Current Worktree (`iskra wt finish`) |
| `b` / `B` | Toggle / Focus Sidebar |
| `:` | Command Palette |
| `[` | Vi Copy Mode |
| Arrows | Vi Copy Mode, moving the cursor one step that way (bind `"left" = "focus_left"` etc. under `[keys.leader_bindings]` to focus panes instead) |
| `/` | Search Scrollback |
| `s` | Flash Jump Labels |
| `u` | Hints |
| `r` | Reload Config |
| `?`, `o` | Toggle Diagnostic Overlay |
| `Ctrl+b` | Send literal `Ctrl+b` to the terminal |

## Documentation

- [docs/architecture.md](docs/architecture.md): crate map, design goals, completed slices
- [docs/workflows.md](docs/workflows.md): agent status, sidebar, attention, `iskra wt`, Neovim, CLI
- [docs/primitives.md](docs/primitives.md): design philosophy and the Rex comparison
- [docs/performance.md](docs/performance.md): optimizations and invariants that must not regress
- [docs/adr/](docs/adr/README.md): architecture decision records

## Development

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
nix flake check                           # build, tests, fmt, clippy
nix run .#e2e-wayland                     # Wayland smoke test under headless sway
nix run .#bench -- --check baseline.json  # perf regression gate
```

## Acknowledgments

- [`libghostty-vt`](https://ghostty.org): the VT core that `iskra` is built on.
- [Rex](https://www.superlogical.com/rex/) by Superlogical: the project closest to `iskra` in design (a persistent server with a native client on `libghostty`, a `--json` CLI) and a big influence on it. Mitchell Hashimoto and Superlogical also created the [`OSC 7501` Program Status Protocol](https://www.superlogical.com/rex/docs/build/program-status) ([announcement](https://mitchellh.com/writing/program-status-osc7501)). It is an open, vendor-neutral protocol, and all of `iskra`'s agent status, sidebar and attention features are built on it.
- [btmux](https://github.com/btmux-dev/btmux) and [key-to-photon](https://github.com/buntec/key-to-photon): ideas for the rendering and input pipeline.
- [tuios](https://github.com/Gaurav-Gosain/tuios): inspired the unified Inbox modal (`Ctrl+b i`), one-key agent approvals (`[agents.approvals]`), queued `iskra ask-human` questions with verified human answers, and the server-side agent mailbox (`iskra mail`).

## License

Licensed under the [Apache License, Version 2.0](LICENSE).
