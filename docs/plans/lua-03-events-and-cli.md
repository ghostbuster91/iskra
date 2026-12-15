# Lua Plan (3/3) — Reactive Events (`iskra.on`), Per-Session Themes & `iskra do`

- **Status:** Implemented (protocol v44, [ADR-0024](../adr/0024-lua-event-handlers-session-themes-and-do.md))
- **Date:** 2026-12-15
- **Depends on:** [Part 1](lua-01-static-config.md) and [Part 2](lua-02-actions-and-window-api.md)
- **Wire changes:** Bumped `PROTOCOL_VERSION` (`43 → 44`) for per-session theme overrides (`ClientMsg::SetTheme { session: Option<String>, theme: Option<WireTheme> }` and `WireRequest::SetTheme`).

> **As built:**
> - `iskra.on(filter, fn)` / `iskra.off(id)` register server event filters (validated against `iskra-proto`'s `WireEventKind::ALL_NAMES` / `CATEGORIES`) and client-local window events (`session.attached`, `window.focused`, `window.unfocused`). `AppCore` unions them with its baseline `["pane.exited", "status.changed"]` notification/cleanup filters and caps dispatch at 16 in-flight coroutines and 64 events/sec (`"Lua events busy"` toast on storms).
> - `Session::theme_override` isolates terminal palettes (and OSC 10/11/12/4 replies) per session via `iskra.window.set_theme(t, { scope = "session" })`, `iskra.set_theme(t, { session })`, and `iskra theme <name|reset> [--session S]`.
> - `iskra do (<script.lua> | -e <code>) [-- <args...>]` drives `iskra_lua::run_script` synchronously over `SocketScriptHost` in `iskra-cli`, exposing `arg`, `iskra.session`/`tab`/`pane_id`, `iskra.wait`, and `for ev in iskra.events(...) do`.

---

## Goal

Complete the Lua scripting loop so users can:
1. React to terminal and agent lifecycle events inside `config.lua` (`iskra.on("status.changed", ...)`, `iskra.on("session.switched", ...)`, `iskra.on("pane.exited", ...)`) with zero overhead when unused.
2. Give different sessions/worktrees genuinely distinct terminal palettes (not just chrome tinting) without one window overwriting another.
3. Run one-shot Lua automation scripts from the shell or CI via `iskra do <script.lua>` using the exact same `iskra` Lua API.

---

## Target user experience

```lua
-- Reactive chrome tinting & notifications
local iskra = require("iskra")

-- Highlight window border when an agent needs input; reset when it resumes
iskra.on("status.changed", function(ev)
  if ev.state == "waiting" then
    iskra.window.set_chrome({ active_border = "#e0af68" })
  elseif ev.state == "error" then
    iskra.window.set_chrome({ active_border = "#f7768e" })
  elseif ev.state == "working" or ev.state == "done" then
    iskra.window.reset_chrome()
  end
end)

-- Distinct visual cue per session (e.g. prod vs dev worktrees)
iskra.on("session.attached", function(ev)
  if ev.session_name:match("^prod") then
    iskra.window.set_chrome({ tab_bar_bg = "#3b1720", active_border = "#f7768e" })
  else
    iskra.window.reset_chrome()
  end
end)

-- Auto-toast when a long-running pane exits with non-zero status
iskra.on("pane.exited", function(ev)
  if ev.exit_code and ev.exit_code ~= 0 then
    iskra.window.toast("Pane exited", string.format("pane %d exited (%d)", ev.pane, ev.exit_code))
  end
end)
```

And from the command line:

```bash
# Run a reusable project script against the live daemon
iskra do ./scripts/dev-workspace.lua -- --branch feat/auth
iskra do -e 'local iskra = require("iskra"); print(iskra.overview().sessions[1].name)'
```

---

## Architecture & changes

### 1. Reactive events (`iskra.on(filter, fn)`) backed by `SubscribeEvents`

`iskra-server` already implements filtered, zero-overhead event streaming ([ADR-0005](../adr/0005-event-stream-and-foundational-primitives.md), `ClientMsg::SubscribeEvents { enabled, session, filters }`).

- **Registration (`iskra-lua`):**
  - `iskra.on(filter, fn)` validates `filter` against the single shared event-type table in `iskra-proto` (`status.changed`, `status.stalled`, `pane.*`, `tab.*`, `session.*`, `layout.changed`, `agent.*`, `config.reloaded`, etc.), plus client-local UI events that don't need server subscriptions (e.g. `window.focused`, `window.unfocused`, `session.attached` when the GUI attaches/switches sessions).
  - Returns an opaque handler ID (for `iskra.off(id)` if needed).
- **Subscription lifecycle (`iskra-gui::app::AppCore`):**
  - After loading or hot-reloading `config.lua`, `AppCore` computes the union of server-side event filters registered by Lua handlers:
    - If empty: sends `SubscribeEvents { enabled: false, ... }` (or sends nothing on initial attach). Server's `event_subscriber_count` stays `0` → single-branch zero-allocation fast path preserved.
    - If non-empty: sends `SubscribeEvents { enabled: true, session: None, filters }`.
  - When `ServerMsg::Event(ev)` arrives on the GUI's socket, `AppCore` dispatches it to matching `iskra.on` handlers using the **same coroutine scheduler** from Part 2 (so an event handler can call `set_chrome`, `toast`, `rename_tab`, `send`, etc. without blocking).
- **Guardrails against feedback loops:**
  - Each event handler invocation runs under the same instruction/memory budget as actions.
  - Prevent runaway event storms (e.g., a handler for `layout.changed` that calls `split()`): cap queued/active event-handler coroutines (e.g. max 16 in flight, drop excess with a rate-limited warning toast) and expose `ev.seq` / `ev.session` / `ev.session_name` clearly so handlers can filter to the attached session (`if ev.session ~= iskra.window.session_id() then return end`).

### 2. Per-session terminal themes on `iskra-server`

Right now `ServerState::theme` is global (`crates/iskra-server/src/server.rs`, lines 589 and 2940–2942), so calling `ClientMsg::SetTheme` changes the palette of every session and window simultaneously.

- Add `session: Option<String>` to `ClientMsg::SetTheme` (or `WireRequest::SetTheme`):
  - `session: None` updates the daemon default theme and sessions without an override (preserving existing `iskra` behavior).
  - `session: Some(s)` stores an override `session.theme_override: Option<VtTheme>` on that `Session` and applies it only to panes in that session (so OSC 10/11/12/4 queries and cell default colors match that session's theme).
- When `iskra.window.set_theme("rose-pine", { scope = "session" })` is called in Lua, only the attached session's panes and that window's chrome switch theme; another window attached to a different session keeps its own palette untouched.

### 3. `iskra do <script.lua>` in `iskra-cli`

Give users a single consistent Lua API whether code runs inside `config.lua` or as an invoked script (like Rex's `rex do`):

- Add `iskra do <file.lua> [-- <args...>]` and `iskra do -e <code_string> [-- <args...>]` in `crates/iskra-cli/src/main.rs`.
- Uses the **same `iskra` Lua module** from `iskra-lua`, plugged into a **synchronous socket transport** (since `iskra-cli` is a short-lived process, `new_tab` / `split` / `send` / `capture` / `wait` / `ui.input` / `ui.pick` / `events` can block directly on the Unix socket — no coroutine machinery required on the CLI side, while sharing the exact Lua userdata types and argument validation!).
- Populates `arg` with script arguments and inherits `ISKRA_SOCKET`, `ISKRA_SESSION`, `ISKRA_TAB`, and `ISKRA_PANE` from the environment just like every other `iskra` CLI verb.
- Supports `iskra.events({ filter = { "status.changed" } })` as a Lua iterator (`for ev in iskra.events(...) do ... end`) for standalone reactive scripts, plus `iskra.wait({ panes = ..., states = ... })`.
- Note: `iskra.window.*` chrome methods are GUI-local; calling them from `iskra do` returns a clear error (or optional future `ClientMsg` if remote window tinting is ever wanted).

### 4. Documentation, ADR & cleanup

- Add `docs/adr/0022-client-side-lua-scripting.md` recording:
  - Why Lua lives in `iskra-lua` / `iskra-gui` / `iskra-cli` and **never** in `iskra-server` (ADR-0017).
  - Why coroutines + `RequestId` (ADR-0018) were chosen over blocking RPC or background threads.
  - Why `.iskra.toml` remains TOML-only.
- Update:
  - `docs/primitives.md` (update the Extensibility Model comparison row with Rex and document the client-side Lua layer alongside CLI/`events --json`).
  - `docs/architecture.md` (add `iskra-lua` to the Crates table and record the completed slices in History).
  - `contrib/lua/iskra.meta.lua` (add full LuaLS annotations for `iskra.action`, `iskra.on`, `iskra.window`, `iskra.ui`, `Pane`, `Tab`, and event payload shapes).
  - `contrib/shell/site-functions/_iskra` (complete `iskra do` and `iskra config init --lua`).

---

## Verification & tests

- **Server tests (`iskra-server`):**
  - Per-session `SetTheme`: create two sessions `a` and `b`, set theme on `a` only, assert OSC 11 background reply differs between `a` and `b` and `b` stays on the default theme.
- **Headless GUI E2E scenarios (`crates/iskra-gui/src/app/scenarios.rs`):**
  - `lua_on_status_changed_tints_chrome`: register `iskra.on("status.changed", ...)` in `config.lua`; emit OSC 7501 `waiting` in the pane PTY; `wait_until` `AppCore::chrome_colors().active_border` turns amber; emit `working`; assert chrome resets.
  - `lua_no_handlers_zero_subscription`: load a `config.lua` with no `iskra.on(...)`; verify the GUI does not subscribe to server events.
  - `lua_event_storm_bounded`: register a pathological `iskra.on("layout.changed", ...)` handler that tries to trigger further layout changes; assert the task cap bounds execution and surfaces a warning toast without hanging.
- **CLI E2E tests (`iskra-cli`):**
  - `iskra_do_creates_workspace`: run `iskra do` against `TestServer` to create a tab, split two panes with `env`, send a command, and `capture()` the output; assert exit 0 and captured text.
  - `iskra_do_syntax_and_runtime_errors`: assert non-zero exit code with Lua stack trace on `stderr`.
- **Full gates:**
  - `cargo test --workspace`
  - `cargo clippy --workspace --all-targets -- -D warnings`
  - `nix flake check`
  - `nix run .#bench -- --check /tmp/baseline.json` (confirm zero hot-path regression).
