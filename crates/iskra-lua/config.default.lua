-- iskra configuration (`~/.config/iskra/config.lua`)
--
-- The same settings as config.toml, in Lua: return a table shaped like the TOML file. Lua adds
-- variables, conditions and modules: `require("name")` loads `name.lua` or `lua/name.lua` from
-- this directory. Edits to this file and to the modules it requires are hot-reloaded by
-- `iskra-gui` (or via `iskra reload-config` / `Ctrl+Shift+R`).
--
-- Editor completion: point lua-language-server at share/iskra/lua/iskra.meta.lua from the iskra
-- package (contrib/lua/ in the source).
--
-- Three programs read this file: the window (`iskra-gui`), the `iskra` CLI, and through them the
-- daemon that owns the panes (`iskra-server`), which never runs Lua. Every section says which. It
-- matters when the window shows a session of another host (`iskra remote`, `remote.hosts`): the
-- window reads the file on your machine, the daemon and the CLI use the one on the host. With the
-- same file on every host there is nothing to keep apart (docs/configuration.md, "Whose config
-- applies on a remote host").

local iskra = require("iskra")

-- `iskra.hostname`, `iskra.env("NAME")` and `iskra.config_dir` tell where the config runs;
-- `iskra.themes.list()` names every theme and `iskra.themes.resolve(name)` gives its colors.
-- For example, a bigger font on one machine:
--   size = iskra.hostname == "my-laptop" and 13.0 or 12.0,

-- Actions: Lua run from a key bound to "lua:<name>" (see `keys` below) or from the command
-- palette. They open tabs and panes, type into them, ask with the palette's prompts and change
-- the window's colors, without ever blocking the window. For example:
--
-- iskra.action("review", {
--   title = "Workspace: Agent + Reviewer",
--   run = function(ctx)
--     local agent = iskra.new_tab({ name = "review", cwd = ctx.cwd }).pane
--     agent:split("horizontal", { cmd = "codex", env = { AGENT_PANE = agent.id } })
--     agent:send("claude\n")
--     agent:focus()
--   end,
-- })
--
-- and `leader_bindings = { R = "lua:review" }`.

return {
  -- Read by the window.
  font = {
    -- Leave unset to auto-select JetBrains Mono Nerd Font / monospace.
    -- family = "JetBrains Mono Nerd Font",
    size = 12.0,
    line_height = 1.25,
  },

  -- Read by the window.
  window = {
    -- Space between each pane's edge and its text, on every side (logical px).
    padding = 6.0,
    width = 1000,
    height = 680,
    -- Window title bar (drawn by iskra on compositors without server-side decorations).
    titlebar = true,
    -- Show when each shell command ran at the right edge of its pane (Ctrl+b t switches it).
    time_marks = false,
    -- Draw a red bar in the padding beside each shell command that failed.
    failure_marks = true,
  },

  -- Read by the daemon; `confirm_close` by the window.
  terminal = {
    -- Rows of scrollback per pane; 0 keeps none.
    scrollback_lines = 100000,
    -- shell = "/run/current-system/sw/bin/zsh",
    -- Load iskra's shell integration into the zsh that new panes start.
    shell_integration = true,
    -- Open your sessions again when the daemon starts, after a reboot or an upgrade.
    restore_sessions = true,
    -- "session" (the session's root dir when set, else the focused pane's, or the main checkout
    -- when that is in a linked git worktree), "pane" (always the focused pane's), or "home".
    new_tab_cwd = "session",
    -- Closing a tab renumbers the ones left (1, 2, 3 without 2 become 1, 2); false keeps 1, 3.
    renumber_tabs = true,
  },

  -- Read by the window and the daemon; the daemon of another host gets the window's.
  theme = {
    -- Built-in themes: kanagawa, kanagawa-dragon, kanagawa-lotus, tokyo-night,
    -- catppuccin-mocha, catppuccin-latte, gruvbox-dark, gruvbox-light, rose-pine, nord.
    -- `name` also finds Ghostty / iTerm2 themes; `iskra theme list` shows everything.
    name = "kanagawa",
    -- file = "~/Downloads/Dracula.itermcolors",
    -- Optional color overrides on top of the selected theme:
    -- foreground = "#dcd7ba",
    -- color4 = "#7e9cd8",
    chrome = {
      -- All GPU chrome colors are derived from the theme; override any of them:
      -- active_border = iskra.themes.resolve("kanagawa").palette[5],
      -- inactive_dim_alpha = 0.22,
    },
  },

  -- Read by the window.
  keys = {
    -- Prefix key for tmux-style multiplexing ("ctrl+b", "ctrl+a", "ctrl+space", or "none").
    leader = "ctrl+b",
    -- Programs that get the direct pane focus/resize keys instead of iskra (see workflows.md §5).
    -- passthrough = { "nvim" },
    direct = {
      -- ["ctrl+shift+r"] = "reload_config",
      -- ["shift+page_up"] = "scroll_up",
      -- ["ctrl+shift+p"] = "command_palette",
    },
    leader_bindings = {
      -- ["g"] = "run:lazygit",
      -- [";"] = "last_pane",
    },
  },

  -- Read by the window.
  sidebar = {
    enabled = false,
    width_cols = 28,
  },

  -- Read by the window.
  copy_mode = {
    exit_on_mouse_copy = false,
  },

  -- Read by the window.
  mouse = {
    -- The modifier to hold while clicking a link to open it: "ctrl", "alt", "shift" or "super".
    link_modifier = "ctrl",
    -- The same for a file path, which opens as `open` says; or "none".
    path_modifier = "shift",
    -- Scrolling a pane with the wheel or a touchpad focuses it, as a click does.
    focus_on_scroll = true,
  },

  -- The editor `use = "editor"` starts when no pane of the tab takes the file. `{path}`, `{line}`
  -- and `{col}` in `run` are replaced; without them `+<line>` and the path are added at the end.
  -- Read by the window: for a click, a hint, and `iskra open` in a pane of the session it shows.
  -- `iskra open` anywhere else is routed by the CLI, with the config of the machine it runs on.
  editor = {
    run = "nvim",
    -- "popup" (floating), "split_horizontal" (to the side), "split_vertical" (below) or "tab".
    ["in"] = "popup",
  },

  -- Where `iskra open`, Shift+click on a path, hint OPEN, Ctrl+click on a link and
  -- `iskra.open(...)` send a file, directory or address. `rules` are tried in order; when
  -- none matches, the defaults decide. A rule's `run` may be a function (below). Built-ins:
  -- "editor" (a pane serving `open`, a Neovim of the tab, else `editor`), "editor_spawn",
  -- "cd", "desktop" (xdg-open) and "yank". The full list of keys and placeholders is in
  -- config.default.toml and docs/configuration.md.
  -- Read by the window: for a click, a hint, and `iskra open` in a pane of the session it shows.
  -- `iskra open` anywhere else is routed by the CLI, with the config of the machine it runs on.
  open = {
    default_file = { use = "editor" },
    default_dir = { use = "cd" },
    default_uri = { use = "desktop" },
    -- A popup route while a popup is open replaces it; false refuses instead.
    replace_popup = true,
    -- rules = {
    --   { name = "csv", ext = { "csv", "tsv" }, run = { "vd", "{path}" }, ["in"] = "split_horizontal" },
    --   { name = "images", ext = { "png", "jpg" }, run = { "kitten", "icat", "--hold", "{path}" }, ["in"] = "popup" },
    -- },
  },

  -- Read by the window.
  flash = {
    -- "window" (every visible pane) or "pane" (the focused one).
    scope = "window",
  },

  -- Read by the window.
  notifications = {
    -- Desktop notification when an agent needs you while the iskra window is unfocused.
    agents = true,
    agent_states = { "waiting", "error", "done" },
    -- Key the "Approve" button sends, by OSC 7501 `app=`; "none" removes the button.
    approve_keys = {
      ["claude-code"] = "1",
      claude = "1",
      codex = "y",
    },
  },

  -- Read by the CLI; `stall_after` by the daemon. Text the window sends to an agent follows the
  -- window's `send_inline_max_bytes` and `context_dir`.
  agents = {
    send_inline_max_bytes = 16384,
    -- context_dir = "~/.cache/iskra/context",
    -- reviewer = "codex",
    handoff_turns = 6,
    handoff_max_bytes = 8192,
    -- "90s", "10m", "1h", or "off".
    stall_after = "10m",
  },

  -- Read by the daemon.
  graphics = {
    enabled = true,
    storage_limit_mb = 320,
    allow_file = true,
    allow_temp_file = true,
    allow_shared_mem = true,
  },

  -- Read by the window.
  shader = {
    -- path = "shaders/lantern-cursor.glsl",
    scope = "pane",
    animation = "cursor",
    animation_secs = 2.0,
  },

  -- Read by the CLI.
  worktree = {
    dir = "../{project}__worktrees",
    default_agent = "claude",
    merge_strategy = "rebase",
    -- copy_files = { ".env" },
  },

  -- Read by the CLI, which the window's project picker runs.
  projects = {
    -- dirs = { "~/workspace" },
    depth = 1,
    git_only = true,
    -- default_dir = "~/workspace",
  },

  -- Read by the daemon; `scope`, `widen_scope` and `keys` by the window.
  history = {
    -- Record the commands typed in zsh. One typed with a space in front never is.
    enabled = true,
    -- ignore = { "*--password*", "export *_TOKEN=*" },
    -- Where Ctrl+R in zsh searches first, whether it goes on to the next scope that has a match
    -- (up to "host") when nothing matches there, and the keys in that search, one or several for each.
    scope = "project",
    widen_scope = true,
    keys = {
      scope = { "tab", "ctrl+r" },
      prev_scope = { "shift+tab", "ctrl+shift+r" },
      failed = "alt+f",
      every_run = "alt+e",
      split = "alt+s",
      output = "alt+o",
      copy = "alt+c",
      delete = "alt+d",
    },
  },

  -- Read by the window.
  remote = {
    -- Other machines whose sessions this window shows too, as `ssh` takes them. Each is reached in
    -- the background, where ssh may not ask for a password.
    -- hosts = { "build-box", "gpu" },
  },

  -- Named commands, run from a key bound to "run:<name>" or from the command palette.
  -- Read by the window; a command runs on the host of the session it shows.
  commands = {
    -- lazygit = { run = "lazygit" },
    -- log = { run = { "sh", "-c", "git log --oneline | less" }, ["in"] = "split_vertical" },
  },

  -- Layouts for `iskra layout-apply <name>` and `iskra wt add --layout <name>`.
  -- Read by the CLI. The window lists their names in the command palette; the one picked there
  -- is opened by the CLI on the host of the session, from that host's config.
  layouts = {
    -- dev = {
    --   panes = {
    --     { command = "nvim", focus = true },
    --     { split = "horizontal", ratio = 0.55, command = "<agent>" },
    --   },
    -- },
  },
}

-- Optional: register custom workspace actions (bind with "lua:<name>" or run from the palette)
-- and reactive event handlers. See share/iskra/lua/iskra.meta.lua for the full API.
--
-- iskra.action("agent-workspace", {
--   title = "Workspace: Agent + Shell",
--   run = function(ctx)
--     local tab = iskra.new_tab({ name = "work", cwd = ctx.cwd })
--     tab.pane:split("horizontal", { ratio = 0.6, env = { AGENT_PANE = tab.pane.id } })
--   end,
-- })
--
-- The `run` of a rule in `open.rules` may be a function that decides in Lua: return false to
-- let the next rule have the target, an action table ({ run = {...}, ["in"] = "tab" },
-- { use = "yank" }, ...) to have it carried out, or nothing once it opened the target itself.
--
-- open = { rules = { {
--   ext = { "log" },
--   run = function(target, ctx)
--     if target.dir:find("/var/log/", 1, true) == 1 then
--       return { run = { "lnav", "{path}" }, ["in"] = "tab" }
--     end
--     return false
--   end,
-- } } }
--
-- iskra.on("status.changed", function(ev)
--   if ev.session ~= iskra.window.session_id() then return end
--   if ev.state == "waiting" then
--     iskra.window.set_chrome({ active_border = "#e0af68" })
--   elseif ev.state == "working" or ev.state == "done" then
--     iskra.window.reset_chrome()
--   end
-- end)
