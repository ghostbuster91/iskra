# Configuration

Config lives at `~/.config/iskra/config.toml` (override with `$ISKRA_CONFIG` or `--config`) and is reloaded live when you save it. Every key is optional, so a missing file means all defaults.

```sh
iskra config init                         # write the commented default config (--force to overwrite; --lua for config.lua)
iskra config validate                     # check it for unknown keys and bad values
iskra config path                         # print where iskra looks for it
iskra theme list                          # list built-in, imported and Ghostty themes
iskra theme import ~/Downloads/Foo.itermcolors  # add a Ghostty or iTerm2 theme
```

The full default config, with every section commented, is [`crates/iskra-config/config.default.toml`](../crates/iskra-config/config.default.toml); it is exactly what `iskra config init` writes. The most commonly changed settings:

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

[terminal]
renumber_tabs = true                      # closing a tab renumbers the ones left; false keeps their numbers
confirm_close = "running"                 # ask before closing a pane or tab: "running" (a program runs in it), "always", "never"

[sidebar]
enabled = false                           # agent sidebar on startup

[mouse]
link_modifier = "ctrl"                    # held while clicking a link to open it; or "alt", "shift", "super"
path_modifier = "shift"                   # the same for a file path, opened in [editor]; "none" turns it off

[editor]
run = "nvim"                              # what a clicked path opens in (workflows §5)
in = "popup"                              # or "split_horizontal" (to the side), "split_vertical", "tab"

[flash]
scope = "window"                          # flash jump and hints label every visible pane; "pane" = focused only

[notifications]
agents = true                             # notify when an agent needs you
command_finished_after = "10s"            # notify when a command this long finishes out of view; "off" never does

[remote]
# hosts = ["build-box"]                   # other machines whose sessions this window shows too (workflows §6.1)
```

## Lua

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

`iskra config init --lua` writes a commented starter ([`crates/iskra-lua/config.default.lua`](../crates/iskra-lua/config.default.lua)). Saving the config or any module it requires reloads it; an error shows a toast with the file and line and keeps the last config that worked. The config runs in a sandbox (no `io`, no `os.execute`, 16 MiB, a bounded number of instructions), and only the GUI and CLI run it, never the daemon. For completion in your editor, point lua-language-server at `share/iskra/lua/iskra.meta.lua` from the package ([`contrib/lua/iskra.meta.lua`](../contrib/lua/iskra.meta.lua)). A project's `.iskra.toml` stays TOML.

### Actions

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

An action never blocks the window: whenever it waits for the daemon or for you, the window keeps drawing. A step of an action between two waits is limited like the config is, and a failure shows a "Lua error" toast with the file and line ([ADR-0023](adr/0023-lua-actions-as-coroutines-in-the-gui.md); the whole API is in `iskra.meta.lua`).

### Reactive events, per-session themes & `iskra do`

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

Event handlers run on the same bounded coroutine scheduler as actions and add no server subscriptions when unused ([ADR-0024](adr/0024-lua-event-handlers-session-themes-and-do.md)).

