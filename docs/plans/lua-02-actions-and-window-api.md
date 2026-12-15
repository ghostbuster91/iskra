# Lua Plan (2/3) — Custom Workspace Actions, Coroutine RPC Bridge & Dynamic Window Colors

- **Status:** Draft plan
- **Date:** 2026-12-15
- **Depends on:** [Part 1 — Declarative `config.lua`](lua-01-static-config.md)
- **Wire changes:** Bumps `PROTOCOL_VERSION` (`41 → 42`) to extend `WireRequest` / `WireReply` (ADR-0018) with mux creation/query verbs and optional `env` on pane spawn.

---

## Goal

Enable the Rex-style workspace automation workflow inside `iskra-gui` without compromising `iskra-server` or `calloop` responsiveness:

1. Define reusable, multi-pane workspaces as named Lua actions (`iskra.action("agent-workspace", function(ctx) ... end)`), bind them to a single keystroke, and surface them automatically in the **Command Palette** (`Ctrl+Shift+P`).
2. Address every spawned pane individually (`pane.id`, `pane:split(...)`, `pane:send(...)`, `pane:capture(...)`, `pane:focus()`), pass environment variables between sibling panes, and compose native GPU prompts (`iskra.ui.input`, `iskra.ui.pick`) mid-action.
3. Change window and chrome colors dynamically from Lua (`iskra.window.set_theme`, `iskra.window.set_chrome`, `iskra.window.reset_chrome`) with instant next-frame updates.

---

## Target user experience

```lua
-- ~/.config/iskra/config.lua
local iskra = require("iskra")

-- Reusable 4-pane agent workspace (Claude + Codex + Docker logs + shell)
iskra.action("agent-workspace", {
  title = "Workspace: Agent + Review + Logs",
  run = function(ctx)
    local name = iskra.ui.input({ prompt = "Tab name", default = ctx.branch or "work", required = true })
    if not name then return end

    local tab    = iskra.new_tab({ name = name, cwd = ctx.cwd })
    local claude = tab.pane
    local codex  = claude:split("horizontal", { ratio = 0.50, cwd = ctx.cwd, cmd = { "codex" } })
    local logs   = codex:split("vertical",    { ratio = 0.60, cwd = ctx.cwd, cmd = { "docker", "compose", "logs", "-f" } })
    local shell  = claude:split("vertical",   { ratio = 0.70, cwd = ctx.cwd })

    -- Agents know each other's pane IDs without scraping
    claude:send("claude\n")
    claude:focus()
    iskra.window.toast("Workspace ready", string.format("claude=%d codex=%d logs=%d shell=%d", claude.id, codex.id, logs.id, shell.id))
  end,
})

return {
  theme = { name = "kanagawa" },
  keys = {
    leader = "ctrl+b",
    leader_bindings = {
      ["W"] = "lua:agent-workspace",
    },
  },
}
```

---

## Architecture & changes

### 1. Protocol additions (`iskra-proto` + `iskra-server`, `PROTOCOL_VERSION` bump)

Today `WireRequest` / `WireReply` ([ADR-0018](../adr/0018-request-ids-for-replies.md), `crates/iskra-proto/src/lib.rs`) pairs replies with requests for `SendText`, `ExtractRange`, `ListCommandOutputs`, `ExtractCommandOutput`, `FindPrompt`, `AddNote`, and `DropNotes`. Mux verbs (`NewSession`, `NewTab`, `SplitPane`, `CapturePane`, `GetOverview`) currently send uncorrelated top-level replies (`PaneCreated`, `CapturedText`, `Overview`).

For a GUI client running a Lua coroutine alongside normal frames, layout updates, and user input, every async Lua call must correlate its reply unambiguously via `RequestId`:

- **Extend `WireRequest`:**
  - `NewSession { name, cols, rows, cwd, command, env, pinned, hidden }`
  - `NewTab { session, name, cwd, command, env, focus }`
  - `RenameTab { tab, name }`
  - `CloseTab { session, tab }`
  - `SplitPane { session, pane, axis, ratio, cwd, command, env, focus }`
  - `ClosePane { session, pane }`
  - `FocusPane { pane }`
  - `OpenPopup { session, width_pct, height_pct, cwd, command, env }`
  - `ClosePopup { session }`
  - `CapturePane { pane, lines }`
  - `GetOverview`
- **Extend `WireReply`:**
  - `PaneCreated { session, tab, pane }`
  - `CapturedText { pane, text }`
  - `Overview(WireOverview)`
  - (Reuse `WireReply::Ok` for `RenameTab`, `CloseTab`, `ClosePane`, `FocusPane`, `ClosePopup`.)
- **Optional spawn `env: Vec<(String, String)>`:**
  - Add `env` to `NewSession`, `NewTab`, `SplitPane`, and `OpenPopup` (and pass through `Pty::spawn` in `crates/iskra-server/src/pty.rs`, rejecting NUL bytes and protecting `ISKRA_SOCKET`/`ISKRA_SESSION`/`ISKRA_TAB`/`ISKRA_PANE` from accidental clobbering — or letting `ISKRA_*` always win last).
  - Lets Lua workspaces inject `REVIEW_PANE`, `LOGS_PANE`, `COMPOSE_PROJECT_NAME`, etc. directly into child processes before the shell/agent even starts.
- Keep the existing top-level `ClientMsg` variants unchanged (or route both through the same server helper functions) so CLI and existing tests don't churn unnecessarily.

### 2. Keeping `Config` pure data; hosting `LuaRuntime` in `AppCore`

- **`iskra-config`:**
  - Add `NamedLuaAction { pub name: String, pub title: Option<String> }` (pure metadata, `Clone + PartialEq + Eq`).
  - Add `ConfigAction::LuaAction(String)` (parsed from `"lua:<name>"` in `parse_binding_action`, validated against registered action names when loading via `iskra-lua`).
  - `Config` remains plain passive data (`Clone + PartialEq`) everywhere.
- **`iskra-lua`:**
  - Introduce `LuaRuntime` (owned by `iskra_gui::app::AppCore`, `Option<LuaRuntime>` — `None` when using `config.toml` so TOML users allocate zero Lua state).
  - On `LuaRuntime::load(path)`:
    1. Evaluates `config.lua` (capturing `iskra.action(...)` registrations into Lua registry keys, plus returning the static config table).
    2. Parses the config table via `Config::from_table`, validating `"lua:<name>"` bindings against registered actions (emitting a warning if a binding names an unregistered action).
    3. Returns `(Config, Vec<String> warnings, Vec<PathBuf> loaded_files, LuaRuntime)`.
- **Command Palette & Keybinding integration (`crates/iskra-gui/src/keys.rs`, `palette.rs`):**
  - `LocalAction::RunLuaAction(String)` maps directly from `ConfigAction::LuaAction(name)`.
  - `crates/iskra-gui/src/palette.rs` lists every registered Lua action alongside `[commands.*]` (using `title` if given, else `"Lua: <name>"`, with its bound shortcut shown in the right column).

### 3. Coroutine RPC scheduler in `AppCore`

Because `iskra-gui` is single-threaded (`calloop`), Lua actions must never block on socket I/O or UI modals.

- Each invocation of an action spawns a fresh Lua **coroutine** (`mlua::Thread`) with a unique `TaskId` and a snapshot `ctx` table:
  - `ctx.session` (`{ id, name }`)
  - `ctx.tab` (`{ id, name, slot }`)
  - `ctx.pane` (`Pane` handle for the focused pane, with `.id`, `.cwd`, `.title`, `.foreground`, `.agent`)
  - `ctx.cwd` (focused pane's cwd, if known)
- When Lua calls an async primitive:
  - `iskra.new_tab(opts)` / `pane:split(axis, opts)` / `pane:send(text, opts)` / `pane:capture(opts)` / `pane:focus()` / `pane:close()` / `iskra.overview()` / `iskra.popup(opts)`:
    - Lua constructs a tagged yield request (`LuaYield::ServerRequest(WireRequest)`) and calls `coroutine.yield(...)`.
    - `AppCore` allocates a `RequestId`, sends `ClientMsg::Request { id, request }`, and stores `(TaskId, PendingYield)` in `pending_lua_requests: HashMap<RequestId, TaskId>`.
    - When `ServerMsg::Reply { id, reply }` arrives, `AppCore` converts `reply` into Lua values (e.g. a `Pane` / `Tab` userdata handle) and resumes the coroutine.
  - `iskra.ui.input(opts)` / `iskra.ui.pick(opts)`:
    - Yields `LuaYield::UiPrompt(WireUiPromptKind)`.
    - `AppCore` opens its existing native GPU prompt overlay directly (the exact same modal used by `ServerMsg::UiPromptRequest`) and resumes the coroutine with the selected string/indices (or `nil` on cancel).
  - Synchronous local calls (never yield):
    - `iskra.window.toast(title, body, opts)`
    - `iskra.window.set_theme(name_or_table)`
    - `iskra.window.set_chrome(overrides)`
    - `iskra.window.reset_chrome()`
    - `iskra.window.set_shader(path_or_nil)`
    - `iskra.action_run(builtin_action_name)` (queues a `LocalAction`, e.g. `"toggle_sidebar"` or `"equalize"`)
- **Safety & lifecycle limits:**
  - Per-step instruction budget (e.g. `250_000` instructions per resume) so a loop inside an action errors out cleanly with a toast instead of wedging the GUI.
  - Cap concurrent in-flight Lua tasks (e.g. `16`) and cancel/drop pending tasks cleanly on config reload or disconnect.
  - Errors inside a coroutine log to `stderr` (`gui.log`) and surface as a `"Lua error"` toast (and land in Toast History).

### 4. Dynamic window & chrome colors (`iskra.window`)

`AppCore` already computes `self.chrome_colors` from `self.config.theme.derive_chrome(&self.chrome_overrides)` and updates `self.fallback_frame` live (`crates/iskra-gui/src/app/mod.rs`, lines 962–976).

- Add a runtime overlay layer on `AppCore`:
  ```rust
  struct WindowVisualOverride {
      theme: Option<ThemePalette>,
      chrome: ChromeOverrides,
  }
  ```
- Effective theme/chrome for rendering = `override` layered over `self.config.theme` / `self.config.chrome_overrides`.
- Exposing to Lua:
  - `iskra.window.set_chrome({ active_border = "#e46876", tab_bar_bg = "#2a1b1e", accent = "#f7768e", inactive_dim_alpha = 0.15 })` — merges fields into the window's live `ChromeOverrides`, recomputes `self.chrome_colors`, calls `self.request_redraw()`.
  - `iskra.window.set_theme("gruvbox-dark")` or `iskra.window.set_theme({ background = "#181825", foreground = "#cdd6f4", ... })` — sets the window's active theme (and optionally syncs to server when `sync = true`, or per-session once Part 3 lands).
  - `iskra.window.reset_chrome()` / `iskra.window.reset_theme()` — clears overrides back to `config.lua` defaults.
- **Hot reload behavior:** Reloading `config.lua` resets base config cleanly and clears stale overrides (or lets an `init` / `session.attached` handler in Part 3 re-establish them deterministically).
- **Zero render hot-path cost:** `self.chrome_colors` is still a plain struct read by `GpuRenderer`; Lua is never called during `draw_if_needed`.

---

## Verification & tests

- **Server & protocol tests (`iskra-proto`, `iskra-server`):**
  - Round-trip `WireRequest` / `WireReply` tests for `NewTab`, `SplitPane` (with `env`), `CapturePane`, `GetOverview`.
  - Verify `env` passed to `SplitPane` is visible in the child shell (`echo $REVIEW_PANE`) and cannot overwrite `ISKRA_PANE` or inject NUL bytes.
- **Headless GUI E2E scenarios (`crates/iskra-gui/src/app/scenarios.rs`):**
  - `lua_workspace_action_four_panes`: load `config.lua` defining a 4-pane workspace action bound to `Ctrl+b W` (creating a tab, splitting into 4 panes with custom `env` passing sibling pane IDs, sending text to one pane, focusing another). Press `Ctrl+b W`, `wait_until` 4 panes exist in layout, verify `capture` and `env` propagation, verify transcript artifact in `target/e2e/lua_workspace_action_four_panes/transcript.txt`.
  - `lua_action_with_ui_input_and_palette`: trigger a Lua action from Command Palette (`Ctrl+Shift+P`), type a tab name into the `iskra.ui.input` prompt, press `Enter`, assert the tab is created with that exact name.
  - `lua_window_chrome_color_override`: invoke a Lua action calling `iskra.window.set_chrome({ active_border = "#ff0055" })`, assert `AppCore::chrome_colors().active_border` updates immediately and `needs_redraw` is set, then call `reset_chrome()` and assert restoration.
  - `lua_action_error_and_budget`: invoke a failing action and an infinite-loop action; assert neither hangs `AppCore`, both produce `"Lua error"` toasts, and subsequent keyboard input works normally.
- **Benchmark gate:** `nix run .#bench -- --check` confirms zero regression on typing latency and bulk throughput.
