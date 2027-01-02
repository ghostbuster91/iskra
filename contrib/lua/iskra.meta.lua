---@meta iskra
-- Type definitions of iskra's `config.lua` for lua-language-server (LuaLS): completion and type
-- checks for the table the config returns and for `require("iskra")`, its actions included.
-- Point LuaLS at this file, e.g. in `~/.config/iskra/.luarc.json`:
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
---@field mouse? iskra.MouseConfig
---@field editor? iskra.EditorConfig
---@field open? iskra.OpenConfig
---@field flash? iskra.FlashConfig
---@field notifications? iskra.NotificationsConfig
---@field agents? iskra.AgentsConfig
---@field graphics? iskra.GraphicsConfig
---@field shader? iskra.ShaderConfig
---@field worktree? iskra.WorktreeConfig
---@field projects? iskra.ProjectsConfig
---@field history? iskra.HistoryConfig
---@field remote? iskra.RemoteConfig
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
---@field time_marks? boolean Show when each shell command ran, from the start. Default false.
---@field failure_marks? boolean Mark shell commands that failed with a bar in the padding. Default true.

---@class iskra.TerminalConfig
---@field scrollback_lines? integer Rows kept per pane; 0 keeps none.
---@field shell? string Unset: the login shell.
---@field shell_integration? boolean Load iskra's integration into the zsh of new panes. Default true.
---@field restore_sessions? boolean Open the sessions again when the daemon starts. Default true.
---@field new_tab_cwd? "session"|"pane"|"home" Where new tabs start when no explicit `cwd` is given.
---@field renumber_tabs? boolean Closing a tab renumbers the ones left to 1..N. Default true.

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
---@field direct? table<string, string> Chord to action (`"none"` unbinds; `"lua:<name>"` runs an `iskra.action`).
---@field leader_bindings? table<string, string> Key after the leader to action (`"lua:<name>"` too).
---@field passthrough? string[] Programs that get the pane focus/resize keys.

---@class iskra.SidebarConfig
---@field enabled? boolean
---@field width_cols? integer 16 to 60.

---@class iskra.CopyModeConfig
---@field exit_on_mouse_copy? boolean

---@class iskra.MouseConfig
---@field link_modifier? "ctrl"|"alt"|"shift"|"super" Held while clicking a link to open it.
---@field path_modifier? "ctrl"|"alt"|"shift"|"super"|"none" Held while clicking a file path to open it as `open` says.
---@field focus_on_scroll? boolean Scrolling a pane with the wheel or a touchpad focuses it, as a click does.

---@class iskra.EditorConfig
---@field run? string|string[] A command line, or an argv list. `{path}`, `{line}` and `{col}` are replaced.
---@field ["in"]? "popup"|"split_horizontal"|"split_vertical"|"tab"

---@alias iskra.Placement "popup"|"split_horizontal"|"split_vertical"|"tab"

---@class iskra.OpenAction One of `run`, `use` or `rpc`, with where a new pane goes.
---@field run? string|string[]|iskra.OpenerFn Start it in a new pane. In the config (not in what a function returns) also a function that decides when the target is opened; the placement keys do not go with one. Placeholders: `{path}` `{raw}` `{uri}` `{dir}` `{name}` `{stem}` `{ext}` `{line}` `{col}` `{scheme}` `{source_pane}`; an argument `"{+line}"` is `+<line>` or left out.
---@field use? "editor"|"editor_spawn"|"cd"|"desktop"|"yank" A built-in.
---@field rpc? string|{ method: string, scope?: "tab"|"session", fallback?: iskra.OpenAction } Call a method of a pane serving it (ADR-0030).
---@field ["in"]? iskra.Placement
---@field ratio? number Split ratio, 0.1 to 0.9.
---@field width? integer Popup width in percent.
---@field height? integer Popup height in percent.
---@field focus? boolean Default true.
---@field cwd? string The new pane's directory; placeholders are replaced.
---@field tab_name? string For `in = "tab"`; placeholders are replaced.
---@field env? table<string, string> Variables for the new pane.

---@class iskra.OpenMatch What a rule matches; everything given must match.
---@field kind? "file"|"dir"|"uri"|"any"
---@field match? string|string[] Globs: without `/` on the name, with one on the whole path; `**` crosses directories.
---@field ext? string|string[]
---@field scheme? string|string[]
---@field source? iskra.OpenSource Where it must be opened from.

---@class iskra.OpenSource Every one given must match.
---@field cwd? string|string[] Globs on the directory of the pane it was opened from.
---@field host? string|string[] The host of that pane: "local" for the machine that routes, else globs on the name of another host as `remote.hosts` has it ("*": every other host).

---@class iskra.OpenRule: iskra.OpenMatch, iskra.OpenAction
---@field name? string

---@class iskra.OpenConfig
---@field rules? iskra.OpenRule[] Tried in order; the first that matches decides.
---@field default_file? iskra.OpenAction Default `{ use = "editor" }`.
---@field default_dir? iskra.OpenAction Default `{ use = "cd" }`.
---@field default_uri? iskra.OpenAction Default `{ use = "desktop" }`.
---@field replace_popup? boolean A popup route while a popup is open replaces it (default true); false refuses.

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
---@field resume? string[] After a reboot. `{}` turns it off.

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

---@class iskra.ProjectsConfig
---@field dirs? string[] Parent directories scanned for projects (`Ctrl+b O` / `iskra projects`).
---@field depth? integer Max subdirectory depth under each root, 1 to 4 (default 1).
---@field git_only? boolean Only list `.git/` repositories (skips linked worktrees and empty dirs; default true).
---@field default_dir? string Where new projects created from the picker go (defaults to `dirs[1]`).

---@class iskra.RemoteConfig
---@field hosts? string[] Other machines whose sessions the window shows too, as `ssh` takes them.

---@class iskra.HistoryConfig
---@field enabled? boolean Record the commands typed in zsh. Default true.
---@field ignore? string[] Commands not to record: `*` is any text, `?` one character, over the whole command.
---@field scope? "project"|"directory"|"session"|"host"|"all_hosts" What a search (`Ctrl+R`) looks at first. Default "project".
---@field widen_scope? boolean Go on to the next scope that has a match, up to "host", when nothing matches there. Default true.
---@field keys? iskra.HistoryKeys

---@class iskra.HistoryKeys Keys of the search, one or several for each.
---@field scope? string|string[] The next scope. Default { "ctrl+r", "tab" }.
---@field prev_scope? string|string[] The previous scope. Default { "ctrl+shift+r", "shift+tab" }.
---@field failed? string|string[] Only what failed. Default "alt+f".
---@field every_run? string|string[] Every run, or one row for each command. Default "alt+e".
---@field split? string|string[] Open a split in the directory it ran in. Default "alt+s".
---@field output? string|string[] Go to its output. Default "alt+o".
---@field copy? string|string[] Default "alt+c".
---@field delete? string|string[] Default "alt+d".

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

---`require("iskra")`: what a config or `iskra do` script can ask about where it runs.
---@class iskra
---@field config_dir string The directory of this config file (or script directory in `iskra do`); modules load from it and its `lua/`.
---@field hostname? string This machine's host name.
---@field session? string Inherited `ISKRA_SESSION` when running under `iskra do`.
---@field tab? integer Inherited `ISKRA_TAB` when running under `iskra do`.
---@field pane_id? integer Inherited `ISKRA_PANE` when running under `iskra do`.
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

-- Actions (ADR-0023). `iskra.action` registers one while the config loads; a key bound to
-- `"lua:<name>"`, or the command palette, runs it in the GUI. The functions below that create,
-- address or ask wait for the daemon or the user without blocking the window, and can only be
-- called while an action runs. One step of an action (up to its next wait) may run a million
-- Lua instructions; a failure is shown as a "Lua error" toast.

---@class iskra.ActionSpec
---@field title? string Shown in the command palette instead of `Lua: <name>`.
---@field run fun(ctx: iskra.ActionContext)

---@class iskra.ActionContext Where the action was started.
---@field session? { id: integer, name: string, cwd?: string }
---@field tab? iskra.Tab The window's active tab, with `slot` and `name`.
---@field pane? iskra.Pane The focused pane, with what is known about it.
---@field cwd? string The focused pane's directory.

---@class iskra.AgentStatus
---@field state "idle"|"working"|"waiting"|"done"|"error"
---@field app? string
---@field title? string
---@field message string

---@alias iskra.Cmd string|string[] A program: words split like a `[commands]` `run`, or an argv list.

---@class iskra.SpawnOptions
---@field cwd? string Unset: the directory of the pane it is opened from.
---@field cmd? iskra.Cmd Unset: the configured shell.
---@field env? table<string, string|number> Added to the program's environment; `ISKRA_*` cannot be given.

---@class iskra.Pane
---@field id integer
---@field title? string Filled in `ctx.pane` and in `iskra.overview()`.
---@field cwd? string
---@field foreground? string The program in the foreground.
---@field focused? boolean
---@field agent? iskra.AgentStatus
---@field state_keys? string[] Sorted structured state keys present on this pane (in `iskra.overview()`).
---@field rpc_methods? string[] Sorted RPC method names registered on this pane (in `iskra.overview()`).
local Pane = {}

---@class iskra.PaneMethod
---@field name string
---@field description? string
---@field params_schema? any

---@class iskra.PaneCaps
---@field pane integer
---@field state table<string, any>
---@field methods iskra.PaneMethod[]

---@class iskra.SplitOptions: iskra.SpawnOptions
---@field ratio? number The share this pane keeps, 0 to 1 (default 0.5).
---@field focus? boolean Default false.

---Split this pane: `"horizontal"` puts the new one beside it, `"vertical"` below it.
---@param axis "horizontal"|"vertical"
---@param opts? iskra.SplitOptions
---@return iskra.Pane
function Pane:split(axis, opts) end

---Type `text` into the pane (`"\n"` is Enter). With `paste`, send it as one bracketed paste
---when the program asked for those. With `unless_waiting`, refuse while its agent waits.
---@param text string
---@param opts? { paste?: boolean, unless_waiting?: boolean }
---@return boolean sent
---@return string? reason Why it was refused.
function Pane:send(text, opts) end

---The pane's text: the screen, or its last `lines` lines with scrollback.
---@param opts? { lines?: integer }
---@return string
function Pane:capture(opts) end

---Inspect the pane's structured JSON state (filtered to `keys` if given) and registered RPC methods.
---@param keys? string|string[]
---@return iskra.PaneCaps
function Pane:caps(keys) end

---Read structured JSON state on the pane. Passing a single key string returns that key's value
---directly (or `nil`); passing `nil` or a list of keys returns a table of key/value pairs.
---@param keys? string|string[]
---@return any
function Pane:state(keys) end

---Set or merge structured JSON state keys on the pane. Pass `{ replace = true }` to replace all keys.
---@param entries table<string, any>
---@param opts? { replace?: boolean }
function Pane:set_state(entries, opts) end

---Clear all structured state on the pane, or remove the named key(s): none for an empty list.
---@param keys? string|string[]
function Pane:clear_state(keys) end

---Invoke a named RPC method registered on the pane and return its decoded JSON result.
---An error when it does not answer in `timeout` seconds (30 by default).
---@param method string
---@param params? any
---@param opts? { timeout?: number }
---@return any
function Pane:call(method, params, opts) end

---Focus the pane, selecting its tab.
function Pane:focus() end

function Pane:close() end

---@class iskra.Tab
---@field id integer
---@field session? integer
---@field pane? iskra.Pane Its first pane (a new tab), or its active one (the overview).
---@field slot? integer
---@field name? string
---@field active? boolean
---@field panes? iskra.Pane[] In `iskra.overview()`.
local Tab = {}

---@param name string
function Tab:rename(name) end

function Tab:close() end

---@class iskra.Session
---@field id integer
---@field name string
---@field cwd? string Optional root directory of the session.
---@field attached integer Windows showing it.
---@field tabs iskra.Tab[]
---@field popup? iskra.Pane

---Register an action.
---@param name string Letters, digits, `_`, `-` and `.`.
---@param spec fun(ctx: iskra.ActionContext)|iskra.ActionSpec
function iskra.action(name, spec) end

---A handle on the pane with this id.
---@param id integer
---@return iskra.Pane
function iskra.pane(id) end

---Run a built-in action, as a key bound to it would (`"toggle_sidebar"`, `"equalize"`, ...): on what
---the window shows by then, also when that is a session of another host than the run started on.
---@param name string
function iskra.action_run(name) end

---@class iskra.NewTabOptions: iskra.SpawnOptions
---@field name? string
---@field session? string Unset: the window's session.
---@field focus? boolean Default true.

---@param opts? iskra.NewTabOptions
---@return iskra.Tab
function iskra.new_tab(opts) end

---A session of its own, running until closed; the window stays where it is.
---@param opts { name: string, cwd?: string, cmd?: iskra.Cmd, env?: table<string, string|number> }
---@return { id: integer, name: string, tab: iskra.Tab, pane: iskra.Pane }
function iskra.new_session(opts) end

---@class iskra.OpenTarget What an opener is asked to open.
---@field raw string As it was given.
---@field kind "file"|"dir"|"uri"
---@field path string The absolute path; the address itself for a `uri`.
---@field uri string The address, or `file://` for a path.
---@field name string
---@field stem string
---@field ext string Lowercase, without the dot.
---@field dir string
---@field scheme string
---@field line integer 0 when not given.
---@field col integer

---@class iskra.OpenerContext: iskra.ActionContext
---@field focus boolean Whether the opened pane should take the focus.
---@field host string "local" when the pane it was opened from is on the machine that runs the opener, else the name of its host as `remote.hosts` has it.
---@field has_window boolean False when the `iskra` CLI runs the opener: for an `iskra open`, or an `iskra.open` of an `iskra do` script, that no window routes.

---What a rule of `open.rules` (or a default, or an `rpc` fallback) has as its `run` to decide
---in Lua. It returns false (or `{ pass = true }`) to let the next rule have the target, an
---action table to have it carried out, or the pane, or nothing, once it opened the target itself.
---@alias iskra.OpenerFn fun(target: iskra.OpenTarget, ctx: iskra.OpenerContext): (false|{ pass: true }|iskra.OpenAction|iskra.Pane|nil)

---@class iskra.OpenOptions
---@field pane? iskra.Pane|integer Opened from this pane (default: in an opener the pane its target was opened from, else the focused one).
---@field line? integer
---@field col? integer
---@field ["in"]? iskra.Placement Over the rule's placement.
---@field focus? boolean
---@field rule? string Use the rule of this name.

---Open a file, directory or address as `open` says, and wait for it.
---@param target string
---@param opts? iskra.OpenOptions
---@return { rule?: string, action: string, pane?: iskra.Pane }
function iskra.open(target, opts) end

---Open the floating popup (replacing an open one).
---@param opts? { width?: integer, height?: integer, session?: string, cwd?: string, cmd?: iskra.Cmd, env?: table<string, string|number> } Width and height in percent of the window (85 and 80).
---@return iskra.Pane
function iskra.popup(opts) end

function iskra.close_popup() end

---Every session, its tabs and their panes.
---@return iskra.Session[]
function iskra.overview() end

iskra.ui = {}

---Ask for text. `nil` when the user cancels.
---@param opts? { prompt?: string, default?: string, placeholder?: string, password?: boolean, required?: boolean }
---@return string?
function iskra.ui.input(opts) end

---@alias iskra.PickItem string|{ value?: string, label?: string, detail?: string }

---Ask the user to pick from `items`: the value and its 1-based index, both lists with `multi`;
---`nil` when the user cancels.
---@param opts { items: iskra.PickItem[], prompt?: string, placeholder?: string, query?: string, multi?: boolean, allow_custom?: boolean }
---@return string|string[]|nil value
---@return integer|integer[]|nil index
function iskra.ui.pick(opts) end

-- The window the action runs for. These never wait; a config reload undoes them.
iskra.window = {}

---@param title string
---@param body? string
---@param opts? { seconds?: number }
function iskra.window.toast(title, body, opts) end

---Show a theme: a name, or colors as in `theme = { ... }` (`name` is the one to start from).
---By default (`scope = "global"`), terminal colors update globally across sessions without an
---override; pass `{ scope = "session" }` to override only this window's session. The tab bar,
---borders and sidebar have that theme too while the window shows the session.
---@param theme string|iskra.ThemeConfig
---@param opts? { scope?: "global"|"session" }
function iskra.window.set_theme(theme, opts) end

---Back to the config's theme, also in every session this window gave a theme of its own.
function iskra.window.reset_theme() end

---The id of the session this window is attached to, or `nil` before attach.
---@return integer?
function iskra.window.session_id() end

---The name of the session this window is attached to, or `nil` before attach.
---@return string?
function iskra.window.session_name() end

---Lay chrome colors over the config's `theme.chrome`, like `{ active_border = "#e46876" }`.
---@param chrome iskra.ChromeConfig
function iskra.window.set_chrome(chrome) end

function iskra.window.reset_chrome() end

---Use another shader file (as `shader.path`), or none with `nil`.
---@param path string?
function iskra.window.set_shader(path) end

function iskra.window.reset_shader() end

-- Reactive events (ADR-0024). Register handlers in `config.lua` with `iskra.on(filter, fn)`.
-- Server events (`status.changed`, `pane.exited`, `tab.*`, ...) subscribe on the daemon only when
-- registered; client-local events (`session.attached`, `window.focused`, `window.unfocused`,
-- `window.reloaded`) fire locally with no server subscription. A reload of the config takes back the
-- theme, chrome and shader set by handlers: set them again on `window.reloaded`. Each invocation runs as a coroutine under the same budget
-- as an action.

---@alias iskra.EventFilter
---| "*"
---| "session.attached"
---| "window.focused"
---| "window.unfocused"
---| "window.reloaded"
---| "session.*"
---| "session.created"
---| "session.closed"
---| "client.*"
---| "client.attached"
---| "client.detached"
---| "tab.*"
---| "tab.created"
---| "tab.closed"
---| "tab.selected"
---| "tab.renamed"
---| "tab.moved"
---| "pane.*"
---| "pane.created"
---| "pane.exited"
---| "pane.focused"
---| "pane.title_changed"
---| "pane.pwd_changed"
---| "pane.bell"
---| "pane.notification"
---| "pane.progress"
---| "pane.command_finished"
---| "pane.state_changed"
---| "pane.capabilities_changed"
---| "layout.changed"
---| "status.*"
---| "status.changed"
---| "status.stalled"
---| "agent.*"
---| "agent.session_changed"
---| "agent.turn_finished"
---| "inbox.*"
---| "inbox.question_added"
---| "inbox.question_resolved"
---| "mail.*"
---| "mail.sent"
---| "mail.delivered"
---| "mail.updated"
---| "config.reloaded"
---| string

---@class iskra.Event
---@field type string Exact event name, e.g. `"status.changed"`, `"pane.exited"`, `"session.attached"`.
---@field seq? integer Monotonic server event sequence number (server events only).
---@field timestamp_ms? integer Server event timestamp in epoch ms (server events only).
---@field session? integer Session id.
---@field session_name? string Session name.
---@field session_hidden? boolean
---@field tab? integer Tab id (tab/pane/layout/status events).
---@field slot? integer 1-based tab slot.
---@field old_slot? integer Previous 1-based tab slot (`tab.moved`).
---@field new_slot? integer New 1-based tab slot (`tab.moved`).
---@field name? string Tab name.
---@field custom? boolean `tab.renamed`: named by the user, not after its program.
---@field attached_clients? integer `client.*`: windows now showing the session.
---@field pane? integer Pane id.
---@field previous_pane? integer Previously focused pane id (`pane.focused`).
---@field floating? boolean
---@field cwd? string
---@field title? string
---@field body? string
---@field exit_code? integer
---@field duration_ms? integer `pane.command_finished`: how long the command ran, when the shell marked its start (`OSC 133;C`).
---@field signal? integer
---@field zoomed? boolean
---@field pane_count? integer
---@field cleared? boolean (`status.changed`)
---@field record_id? string (`status.changed`)
---@field state? "idle"|"working"|"waiting"|"done"|"error"|"none"|"normal"|"indeterminate"|"paused" `nil` in a `status.changed` that cleared the pane's last status.
---@field app? string
---@field message? string
---@field progress? integer
---@field kind? "permission"|"question"|"auth"|"message"|"reply" What a `waiting` agent asks for, or the kind of a mail (`mail.sent`).
---@field stalled? boolean
---@field quiet_since_ms? integer
---@field status? iskra.AgentStatus
---@field effective? iskra.AgentStatus
---@field changed? string[] `pane.state_changed`: state keys added or updated.
---@field removed? string[] `pane.state_changed`: state keys removed.
---@field methods? string[] `pane.capabilities_changed`: sorted RPC method names now registered on the pane.
---@field agent_session? { app: string, id: string, transcript?: string, cwd?: string } `agent.session_changed`: `nil` when it ended.
---@field turn? { app?: string, prompt?: string, bytes: integer, truncated: boolean } `agent.turn_finished`.
---@field id? integer The question (`inbox.*`) or the message (`mail.*`).
---@field question? string `inbox.question_added`.
---@field answered? boolean `inbox.question_resolved`: `false` when it was dismissed.
---@field verified? boolean `inbox.question_resolved`: answered in a window, not by a program.
---@field from_pane? integer `mail.sent`.
---@field to_pane? integer `mail.sent`, `mail.delivered`: `nil` for mail to the user.
---@field from_human? boolean `mail.sent`.
---@field delivery? string `mail.sent`: how it gets to the pane, such as `"pending"` or `"delivered"`.
---@field read? boolean `mail.updated`.
---@field dismissed? boolean `mail.updated`.

---Register an event handler for one event name, a category glob (`"pane.*"`), or a list of filters.
---Returns a handler id that can be passed to `iskra.off(id)`.
---@param filter iskra.EventFilter|iskra.EventFilter[]
---@param fn fun(ev: iskra.Event)
---@return integer id
function iskra.on(filter, fn) end

---Unregister a handler previously registered with `iskra.on`.
---@param id integer
---@return boolean removed
function iskra.off(id) end

---Set (or reset with `nil`) a terminal theme on the daemon, globally or for a named session.
---@param theme string|iskra.ThemeConfig|nil
---@param opts? { session?: string }
function iskra.set_theme(theme, opts) end

---Switch the GUI window to another session (optionally creating it with a root `cwd`).
---@param name string
---@param opts? { create?: boolean, cwd?: string }
function iskra.switch_session(name, opts) end

---Set or clear (`nil`) a session's root working directory on the daemon.
---@param cwd string?
---@param opts? { session?: string }
function iskra.set_session_cwd(cwd, opts) end

-- `iskra do` script-only primitives (synchronous over the CLI's socket connection).

---@class iskra.WaitMatch: iskra.AgentStatus
---@field pane integer
---@field stalled boolean
---@field quiet_since_ms? integer

---@class iskra.WaitResult
---@field timed_out boolean
---@field matched iskra.WaitMatch[]
---@field gone integer[]

---Block an `iskra do` script until one or more panes enter a target agent state (or `stalled`).
---@param opts { panes: iskra.Pane|integer|(iskra.Pane|integer)[], states?: string|string[], stalled?: boolean, any?: boolean, timeout?: number }
---@return iskra.WaitResult
function iskra.wait(opts) end

---Iterate live server events in an `iskra do` script: `for ev in iskra.events({ filter = "pane.exited", timeout = 10 }) do ... end`.
---Leaving the loop, by `break` too, closes the stream. It ends by itself when `timeout` is over;
---a stream the daemon closes is an error.
---@param opts? { filter?: iskra.EventFilter|iskra.EventFilter[], session?: string, timeout?: number }
---@return fun(): iskra.Event?
function iskra.events(opts) end

return iskra
