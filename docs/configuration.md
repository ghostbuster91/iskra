# Configuration

Config lives at `~/.config/iskra/config.toml` (override with `$ISKRA_CONFIG` or `--config`) and is reloaded live when you save it. Every key is optional, so a missing file means all defaults.

```sh
iskra config init                         # write the commented default config (--force to overwrite; --lua for config.lua)
iskra config validate                     # check it for unknown keys and bad values
iskra config path                         # print where iskra looks for it
iskra theme list                          # list built-in, imported and Ghostty themes
iskra theme import ~/Downloads/Foo.itermcolors  # add a Ghostty or iTerm2 theme
```

The full default config, with every section commented, is [`crates/iskra-config/config.default.toml`](../crates/iskra-config/config.default.toml); it is exactly what `iskra config init` writes. Each section there says which program reads it: the window, the daemon or the `iskra` CLI. That matters once a window shows [a session of another host](#whose-config-applies-on-a-remote-host). The most commonly changed settings:

```toml
[font]
# read by the window
# family = "JetBrains Mono Nerd Font"     # default: auto-select a Nerd Font / monospace
size = 12.0

[theme]
# read by the window and the daemon
# kanagawa, kanagawa-dragon, kanagawa-lotus, tokyo-night, catppuccin-mocha,
# catppuccin-latte, gruvbox-dark, gruvbox-light, rose-pine, nord,
# or any theme from `iskra theme list` (e.g. Ghostty's "Catppuccin Frappe")
name = "kanagawa"
# file = "~/Downloads/Dracula.itermcolors"  # or load a theme file directly; a relative path starts at the config's directory

[keys]
# read by the window
leader = "ctrl+b"                         # "ctrl+a", "ctrl+space", or "none"

[keys.direct]
# "ctrl+shift+p" = "command_palette"      # "none" unbinds a default

[terminal]
# read by the daemon; confirm_close by the window
shell_integration = true                  # load iskra's integration into the zsh of new panes (workflows §1.5)
restore_sessions = true                   # open your sessions again after a reboot (workflows, "After a reboot")
renumber_tabs = true                      # closing a tab renumbers the ones left; false keeps their numbers
confirm_close = "running"                 # ask before closing a pane or tab: "running" (a program runs in it), "always", "never"

[sidebar]
# read by the window
enabled = false                           # agent sidebar on startup

[mouse]
# read by the window
link_modifier = "ctrl"                    # held while clicking a link to open it; or "alt", "shift", "super"
path_modifier = "shift"                   # the same for a file path, opened as [open] says; "none" turns it off
focus_on_scroll = true                    # scrolling a pane with the wheel or a touchpad focuses it, as a click does

[editor]
# read by whoever opens the file: the window (click, hint) or the CLI (`iskra open`)
run = "nvim"                              # the editor `use = "editor"` starts (workflows §5)
in = "popup"                              # or "split_horizontal" (to the side), "split_vertical", "tab"

[[open.rules]]                            # where files and addresses open (see below)
# read by whoever opens the target: the window (click, hint) or the CLI (`iskra open`)
ext = ["csv", "tsv"]
run = ["vd", "{path}"]
in = "split_horizontal"

[window]
# read by the window
time_marks = false                        # a window starts with the times of commands shown (workflows, "Time marks")
failure_marks = true                      # a red bar beside commands that failed

[flash]
# read by the window
scope = "window"                          # flash jump and hints label every visible pane; "pane" = focused only

[notifications]
# read by the window
agents = true                             # notify when an agent needs you
command_finished_after = "10s"            # notify when a command this long finishes out of view; "off" never does

[history]
# read by the daemon; scope and widen_scope by the window
enabled = true                            # record the commands typed in zsh (workflows, "History of commands")
# ignore = ["*--password*"]               # patterns of commands that are not recorded
scope = "project"                         # where Ctrl+R in zsh searches first: "project", "directory", "session", "host", "all_hosts"
widen_scope = true                        # nothing matches there: go on to the next of these that has a match, up to "host"

[history.keys]                            # in that search; one key or an array of them
# read by the window
scope = ["tab", "ctrl+r"]                 # next scope
prev_scope = ["shift+tab", "ctrl+shift+r"]  # previous scope
failed = "alt+f"                          # only what failed
every_run = "alt+e"                       # every run, or one row for the same text
split = "alt+s"                           # a split where it ran, with the command on its prompt
output = "alt+o"                          # go to its output
copy = "alt+c"
delete = "alt+d"                          # pressed twice

[remote]
# read by the window
# hosts = ["build-box"]                   # other machines whose sessions this window shows too (workflows §6.1)
```

## Whose config applies on a remote host

**Keep the same config file on every host.** Each program takes its own keys from it, so with one
file everywhere you never have to know which of them reads a setting. Paths in it (`shell`,
`[projects] dirs`, a shader) have to exist on each machine; a `config.lua` can tell them apart
with `iskra.hostname`. After changing the file on a host, `iskra reload-config` there gives it to
that host's daemon. The rest of this section is for when the files differ, or a host has none.

No config file is copied to a host you reach with `iskra remote` or `[remote] hosts`
([workflows §6](workflows.md#6-remote-attach-over-ssh-iskra-remote)). Each program reads the config
of the machine it runs on:

- **The window** runs on your machine and reads your config, also while it shows a session of
  another host. A `config.lua`'s actions, event handlers and the functions of its `open` rules run in it too.
- **The daemon** runs on the host and reads the host's config. The window sends it one thing: the
  theme, the first time it shows that host.
- **The `iskra` CLI** reads the config of the machine it runs on. Typed in a pane of the host, that
  is the host. The window's own CLI work for a host (fork, review, hand off, merge a worktree, the
  project picker, layouts) runs on the host as well. `iskra open` is the exception: it has the
  window that shows its pane route the target, by your rules
  ([ADR-0039](adr/0039-iskra-open-is-routed-by-the-window.md)).

| Setting | On a session of another host |
|---|---|
| `[font]`, `[window]`, `[keys]`, `[sidebar]`, `[copy_mode]`, `[mouse]`, `[flash]`, `[shader]`, `[remote]` | yours |
| `[notifications]`, `[agents.approvals]` | yours |
| `[history] scope` and `widen_scope`, `[history.keys]`, `[terminal] confirm_close` | yours |
| `[theme]` | yours; the host's panes get its colors from the window |
| `[commands.*]` | yours; the command runs on the host |
| `[open]`, `[editor]` for a click, a hint, `iskra.open(...)`, or `iskra open` in a pane of the session on screen | yours; the editor and what a rule runs start on the host (`source.host` keeps a rule to some hosts), and `use = "desktop"` refuses a file of the host |
| `[terminal]` `scrollback_lines`, `shell`, `shell_integration`, `restore_sessions`, `new_tab_cwd`, `renumber_tabs` | the host's |
| `[graphics]`, `[agents] stall_after`, `[history] enabled` and `ignore` | the host's |
| `[worktree]`, `[projects]`, the other `[agents]` keys (adapters, `reviewer`, `review_prompt`, `handoff_*`) | the host's |
| `[layouts.*]` | the host's. The palette lists the names in your config; one the host's config does not have fails with a toast that names the host |
| `[open]`, `[editor]` for `iskra open` in a session of the host that no window shows | the host's |
| a project's `.iskra.toml` and `iskra trust` | the host's |

A host with no config has the defaults for its rows: no `[projects] dirs`, no layouts, `$SHELL`
as the shell. Put a config there for those. Text sent to an agent on another host is always pasted
inline, whatever `[agents] send_inline_max_bytes` says: a context file would be on your machine.

## Opening files and links (`[open]`)

Shift+click on a path, hint `OPEN`, Ctrl+click on a link, `iskra open <target>` and `iskra.open(...)` in Lua all go through the same rules ([ADR-0031](adr/0031-file-and-uri-opener-routing.md)). `[[open.rules]]` are tried in order, and the first that matches decides. When none matches, `default_file`, `default_dir` or `default_uri` decides:

```toml
[open]
default_file = { use = "editor" }   # a pane of the tab serving `open`, else the tab's Neovim, else [editor]
default_dir = { use = "cd" }        # `cd` at the prompt, else a new shell in the directory
default_uri = { use = "desktop" }   # xdg-open: http(s), ftp(s), mailto and file only
replace_popup = true                # a popup route replaces an open popup; false refuses it

[[open.rules]]
name = "images"
ext = ["png", "jpg", "webp"]
run = ["kitten", "icat", "--hold", "{path}"]
in = "popup"

[[open.rules]]
name = "app-links"
scheme = ["vscode", "ssh"]
use = "yank"                        # copy addresses the desktop is not trusted with

[[open.rules]]
name = "logs-here"
match = "**/logs/*.log"
source.cwd = "/home/me/work/api/**" # absolute; `~` is not expanded
source.host = "local"               # only on this machine: other hosts may have no lnav
run = ["lnav", "{path}"]
in = "tab"
tab_name = "{name}"
```

**Matching.** Every key given must match. A rule with none of them matches everything.

| Key | Matches |
| :--- | :--- |
| `kind` | `"file"`, `"dir"`, `"uri"` or `"any"`. Left out, it is `"uri"` when `scheme` names something other than `file`, `"file"` when `ext` is given, else `"any"`. |
| `ext` | The lowercase extension, without the dot. |
| `match` | Globs. Without a `/` they match the name (the last one in the path of an address: `*.pdf` takes `https://x.org/a.pdf?dl=1`), with one the whole path or address; for an address without one, like `mailto:*@x.org`, also all of it; `**/` crosses directories, `[a-z]` is a class. |
| `scheme` | The address's scheme (`https`, `mailto`, …; a path is `file`). |
| `source.cwd` | Globs on the absolute directory of the pane it was opened from. |
| `source.host` | The host of that pane. `"local"` is the machine that routes: yours for a click or an `iskra open` your window routes. Anything else is a glob on the name of another host, as `[remote] hosts` or `iskra remote <host>` has it; `"*"` is every other host. |

A `run` rule starts its program on the host of the pane, which may not have it: the new pane then says `cannot run` and leaves you in a shell. `source.host` keeps such a rule to the machines that have the program. In `config.lua` the two are one table: `source = { cwd = "/work/**", host = "local" }`.

**Doing.** Each rule has exactly one of these:

- `run = argv` starts the argv in a new pane, never through a shell. The placeholders are `{path}`, `{raw}`, `{uri}`, `{dir}`, `{name}`, `{stem}`, `{ext}`, `{line}`, `{col}`, `{scheme}` and `{source_pane}`. An argument that is exactly `"{+line}"` becomes `+<line>`, or is left out when there is no line. Without `{path}`, `{uri}` or `{raw}`, the path goes last. The new pane has `ISKRA_SOURCE_PANE`. Where it opens: `in` (`"popup"`, `"split_horizontal"`, `"split_vertical"`, `"tab"`; a split by default), `ratio`, `width` / `height` (popup, in percent), `focus`, `cwd`, `tab_name` (both take placeholders) and `env`.
- `use = "..."` runs a built-in:
  - `editor`: a pane of the tab serving `open` (such as Neovim with `iskra-follow.lua`), then a Neovim running in the tab, then `[editor]` in a new pane.
  - `editor_spawn`: `[editor]` in a new pane straight away.
  - `cd`: `cd` at the prompt of the pane it was opened from (a hint's origin), or a new shell in the directory when that pane is busy.
  - `desktop`: `xdg-open` (`open` on macOS), for the address schemes above only, and only for files of the window's own machine.
  - `yank`: copies the target.
  The placement keys apply to the pane a built-in starts.
- `rpc = "open"` calls a method of a pane in the tab that serves it ([ADR-0030](adr/0030-pane-structured-state-and-rpc.md)), with `{ path, line, col, uri, kind }`. As a table: `{ method = "open", scope = "session", fallback = { use = "editor_spawn" } }`.

In `config.lua`, `run` can also be a function that decides when the target is opened ([below](#rules-that-run-a-function)).

`iskra open` in a pane is routed by the window that shows the pane's session, with that window's rules, also when the pane is on another host. When no window shows the session (an agent in a session in the background, a script), or the window does not take the target within two seconds (its machine sleeps, the link to it is down), the rules of the machine `iskra open` runs on decide.

`iskra open --list` prints the rules of the machine it runs on, in order, and `iskra open <target>... --dry-run --json` says which rule matches and what it would run, asking the window as an open does. For `editor` and `cd` that is the new pane: a dry run does not look for a Neovim in the tab or for a free prompt, which are used first.

## Lua

The same settings can be written in Lua as `~/.config/iskra/config.lua`, which takes the place of `config.toml` when both exist (a window that is open follows at the next reload). It returns a table shaped like the TOML file, and can use variables, conditions and modules:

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

### Rules that run a function

In `config.lua` the `run` of a rule in `open.rules` can be a function. The rule stands in the list like any other: its match keys say what it takes, and `iskra open --list` shows it. The function gets the target (`path`, `uri`, `name`, `ext`, `dir`, `line`, …) and the context of the pane it was opened from, with `ctx.host`: `"local"`, or the name of the host the pane is on. It returns `false` to let the next rule have the target, an action table to have it carried out, or nothing once it has opened the target itself:

```lua
local function logs(target, ctx)
  if target.dir:find("/var/log/", 1, true) == 1 then
    return { run = { "lnav", "{path}" }, ["in"] = "tab" }
  end
  return false
end

return {
  open = {
    rules = {
      { name = "logs", ext = { "log" }, run = logs },
      { name = "tables", ext = { "csv" }, run = { "vd", "{path}" } },
    },
  },
}
```

Where the pane goes is the function's to say, in the table it returns: `in`, `ratio` and the other placement keys beside a function are refused when the config loads. `default_file`, `default_dir`, `default_uri` and the `fallback` of an `rpc` take a function as their `run` too. The table a function returns is settings only, with no function in it.

```lua
iskra.action("open-todo", function(ctx)
  local opened = iskra.open(ctx.cwd .. "/TODO.md", { ["in"] = "split_vertical" })
  iskra.window.toast("Opened", opened.rule or opened.action)
end)
```

`iskra.open(target, opts)` routes from an action, an event handler or an `iskra do` script, and returns `{ rule, action, pane }`. Without `pane` it opens from the focused pane; in a rule's function, from the pane the function's own target was opened from. These functions run in the GUI for clicks, hints and an `iskra open` the window routes, and in the CLI for an `iskra open` no window routes (`ctx.has_window` is false there), never in the daemon.

### Reactive events, per-session themes & `iskra do`

`config.lua` can also react to daemon and window events with `iskra.on(filter, fn)` — tinting borders when an agent enters `waiting`, giving `prod-*` sessions their own palette (`iskra.window.set_theme("rose-pine", { scope = "session" })`), or toasting on non-zero exits — and standalone scripts can reuse the exact same `iskra` Lua API from the shell with `iskra do`:

```lua
local iskra = require("iskra")

iskra.on({ "status.changed", "pane.exited" }, function(ev)
  if ev.session ~= iskra.window.session_id() then return end
  if ev.state == "waiting" then
    iskra.window.set_chrome({ active_border = "#e0af68" })
  else                                               -- nil when the status was cleared
    iskra.window.reset_chrome()
  end
end)
```

Saving the config takes back the theme, chrome and shader that handlers set. The new state of the config then gets `window.reloaded`, with the same fields as `session.attached`, so one handler can serve both:

```lua
iskra.on({ "session.attached", "window.reloaded" }, function(ev)
  if ev.session_name:match("^prod%-") then
    iskra.window.set_theme("rose-pine", { scope = "session" })
  end
end)
```

```bash
iskra do ./scripts/dev-workspace.lua -- --branch feat/auth
iskra do -e 'local iskra = require("iskra"); print(iskra.overview()[1].name)'
iskra theme rose-pine --session prod
```

Event handlers run on the same bounded coroutine scheduler as actions and add no server subscriptions when unused ([ADR-0024](adr/0024-lua-event-handlers-session-themes-and-do.md)).

