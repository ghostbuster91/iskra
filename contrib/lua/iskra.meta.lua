---@meta iskra
-- Type definitions of iskra's `config.lua` for lua-language-server (LuaLS): completion and type
-- checks for the table the config returns and for `require("iskra")`. Point LuaLS at this file,
-- e.g. in `~/.config/iskra/.luarc.json`:
--
--   { "workspace.library": ["/run/current-system/sw/share/iskra/lua"] }
--
-- (the iskra package installs it to `share/iskra/lua/iskra.meta.lua`). Annotate the returned
-- table with `---@type iskra.Config`. The settings are the ones of `config.toml`; see the
-- starter written by `iskra config init --lua` for what each does.

---@class iskra.Config
---@field font? iskra.FontConfig
---@field window? iskra.WindowConfig
---@field terminal? iskra.TerminalConfig
---@field theme? iskra.ThemeConfig
---@field keys? iskra.KeysConfig
---@field sidebar? iskra.SidebarConfig
---@field copy_mode? iskra.CopyModeConfig
---@field flash? iskra.FlashConfig
---@field notifications? iskra.NotificationsConfig
---@field agents? iskra.AgentsConfig
---@field graphics? iskra.GraphicsConfig
---@field shader? iskra.ShaderConfig
---@field worktree? iskra.WorktreeConfig
---@field layouts? table<string, iskra.Layout> Layouts for `iskra layout-apply <name>`.
---@field commands? table<string, iskra.Command> Commands a key bound to `"run:<name>"` runs.

---@class iskra.FontConfig
---@field family? string Unset: JetBrains Mono Nerd Font, else monospace.
---@field size? number Points, 6 to 48.
---@field line_height? number 0.9 to 2.5.

---@class iskra.WindowConfig
---@field padding? number Logical px around each pane's text, 0 to 64.
---@field width? integer At least 240.
---@field height? integer At least 160.
---@field titlebar? boolean

---@class iskra.TerminalConfig
---@field scrollback_lines? integer Rows kept per pane; 0 keeps none.
---@field shell? string Unset: the login shell.

---@alias iskra.Color string `#rrggbb`

---@class iskra.ThemeConfig
---@field name? string A built-in, Ghostty or iTerm2 theme (`iskra theme list`).
---@field file? string A Ghostty theme or `.itermcolors` file, instead of `name`.
---@field foreground? iskra.Color
---@field background? iskra.Color
---@field cursor? iskra.Color
---@field palette? iskra.Color[] Up to 16 ANSI colors.
---@field color0? iskra.Color
---@field color1? iskra.Color
---@field color2? iskra.Color
---@field color3? iskra.Color
---@field color4? iskra.Color
---@field color5? iskra.Color
---@field color6? iskra.Color
---@field color7? iskra.Color
---@field color8? iskra.Color
---@field color9? iskra.Color
---@field color10? iskra.Color
---@field color11? iskra.Color
---@field color12? iskra.Color
---@field color13? iskra.Color
---@field color14? iskra.Color
---@field color15? iskra.Color
---@field chrome? iskra.ChromeConfig

---@class iskra.ChromeConfig
---@field tab_bar_bg? iskra.Color
---@field tab_bar_border? iskra.Color
---@field active_border? iskra.Color
---@field inactive_border? iskra.Color
---@field accent? iskra.Color
---@field leader_bg? iskra.Color
---@field selection_bg? iskra.Color
---@field inactive_dim_alpha? number 0 to 0.65.

---@class iskra.KeysConfig
---@field leader? string A chord like `"ctrl+b"`, or `"none"`.
---@field direct? table<string, string> Chord to action (`"none"` unbinds).
---@field leader_bindings? table<string, string> Key after the leader to action.
---@field passthrough? string[] Programs that get the pane focus/resize keys.

---@class iskra.SidebarConfig
---@field enabled? boolean
---@field width_cols? integer 16 to 60.

---@class iskra.CopyModeConfig
---@field exit_on_mouse_copy? boolean

---@class iskra.FlashConfig
---@field scope? "window"|"pane"

---@class iskra.NotificationsConfig
---@field agents? boolean
---@field agent_states? ("waiting"|"error"|"done")[]
---@field approve_keys? table<string, string> By OSC 7501 `app=`; `"*"` for any, `"none"` for no button.

---@class iskra.AgentsConfig
---@field send_inline_max_bytes? integer
---@field context_dir? string
---@field reviewer? string
---@field review_prompt? string
---@field handoff_turns? integer 1 to 50.
---@field handoff_max_bytes? integer 512 to 262144.
---@field stall_after? string|integer `"90s"`, `"10m"`, `"1h"`, `"off"`, or seconds.
---@field adapters? table<string, iskra.AgentAdapter>

---@class iskra.AgentAdapter
---@field bin? string
---@field fork? string[]
---@field prompt? string[]
---@field review? string[]

---@class iskra.GraphicsConfig
---@field enabled? boolean
---@field storage_limit_mb? integer
---@field allow_file? boolean
---@field allow_temp_file? boolean
---@field allow_shared_mem? boolean

---@class iskra.ShaderConfig
---@field path? string A GLSL file; relative to the config's directory.
---@field scope? "pane"|"window"
---@field animation? "cursor"|"focused"|"always"
---@field animation_secs? number
---@field max_fps? integer 0 follows the display.

---@class iskra.WorktreeConfig
---@field dir? string
---@field base_branch? string
---@field default_agent? string
---@field default_layout? string
---@field merge_strategy? "merge"|"rebase"|"squash"
---@field copy_files? string[]
---@field symlink_files? string[]
---@field post_create? string[]

---@class iskra.Layout
---@field panes iskra.LayoutPane[]

---@class iskra.LayoutPane
---@field split? "horizontal"|"vertical"|"h"|"v"
---@field target? integer 0-based index of an earlier pane to split.
---@field ratio? number 0.1 to 0.9.
---@field command? string `"<agent>"` is the configured agent.
---@field focus? boolean

---@class iskra.Command
---@field run string|string[] A command line, or an argv list.
---@field ["in"]? "popup"|"split_horizontal"|"split_vertical"|"tab"

---@class iskra.Theme
---@field name string
---@field foreground iskra.Color
---@field background iskra.Color
---@field cursor iskra.Color
---@field palette iskra.Color[] The 16 ANSI colors; `palette[1]` is color0.

---`require("iskra")`: what a config can ask about where it runs.
---@class iskra
---@field config_dir string The directory of this config file; modules load from it and its `lua/`.
---@field hostname? string This machine's host name.
local iskra = {}

---An environment variable, or `nil` when it is not set.
---@param name string
---@return string?
function iskra.env(name) end

---A config with every section present and empty, to fill in: `cfg.font.size = 13`.
---@return iskra.Config
function iskra.config() end

iskra.themes = {}

---The name of every theme `theme.name` can be.
---@return string[]
function iskra.themes.list() end

---A theme's colors. Raises an error for an unknown theme.
---@param name string
---@return iskra.Theme
function iskra.themes.resolve(name) end

return iskra
