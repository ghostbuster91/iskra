# ADR-0024: Reactive Lua Event Handlers, Per-Session Themes, and `iskra do`

- **Status:** Accepted
- **Date:** 2026-12-15

## Context

Parts 1 and 2 of the Lua layer ([ADR-0022](0022-client-side-lua-config.md),
[ADR-0023](0023-lua-actions-as-coroutines-in-the-gui.md)) gave users `config.lua` and
key/palette-triggered `iskra.action(...)` coroutines in `iskra-gui`. Three gaps remained:

1. **Reactions without polling:** Tinting the active border when an agent enters `waiting`,
   styling chrome differently for a `prod-*` session, or toasting when a long-running pane exits
   non-zero requires reacting to server and window events, not pressing a key.
2. **Session-scoped terminal palettes:** `ServerState::theme` was global across every session, so
   `iskra.window.set_theme(...)` in one window recolored panes in every other session too.
3. **Standalone scripts:** Reusing the same Lua workspace logic from shell scripts, git hooks, or
   CI (`iskra do script.lua` / `iskra do -e ...`) without duplicating it in shell + `iskra` CLI
   calls.

The invariants from earlier ADRs still hold: `iskra-server` runs no Lua (ADR-0017, ADR-0022),
unused event subscriptions cost nothing on the server (ADR-0005), and Lua never blocks the GUI's
event loop (ADR-0023).

## Decision

1. **Reactive handlers (`iskra.on` / `iskra.off`) reuse the GUI coroutine scheduler.**
   - `iskra.on(filter, fn)` validates each filter against `iskra-proto`'s single shared event-name
     and category-glob table (`WireEventKind::ALL_NAMES` / `CATEGORIES`) plus four client-local
     window events (`session.attached`, `window.focused`, `window.unfocused`, `window.reloaded`),
     and returns a handler id for `iskra.off(id)`.
   - `window.reloaded` goes to the new Lua state after a reload of the config, which takes back
     the themes, chrome and shader set from Lua. `session.attached` is not repeated instead: its
     handlers may also greet or open something, which must not happen on every save.
   - `AppCore` computes the union of its baseline subscriptions (`status.changed`, `pane.exited`
     for desktop notifications and pane cleanup) and whatever server-side filters `iskra.on`
     registered, and only sends `ClientMsg::SubscribeEvents` when that set changes. A config with
     no `iskra.on` (and no `iskra.action`) still drops its Lua state after loading (`lua = None`)
     and adds no server subscriptions.
   - Each matching event runs in a coroutine under the same instruction and memory budget as
     `iskra.action`, so handlers can call `iskra.window.*` and mux RPCs without blocking.
   - To bound feedback loops (e.g. a `tab.renamed` handler that renames tabs), event dispatch is
     capped at both the existing 16-in-flight coroutine limit and a 64 events/sec burst limit,
     dropping excess dispatches with a rate-limited `"Lua events busy"` toast so keyboard and
     rendering stay responsive.
   - `iskra.window.session_id()` and `iskra.window.session_name()` let handlers filter global
     daemon events to their own window's session.

2. **Per-session terminal themes live on `Session` (protocol v44).**
   - `ClientMsg::SetTheme` and `WireRequest::SetTheme` carry `{ session: Option<String>, theme:
     Option<WireTheme> }` (bumping `PROTOCOL_VERSION` 43 → 44).
   - `Session` holds `theme_override: Option<Theme>`. When `session` is `Some(name)`, `SetTheme`
     sets or clears that session's override and updates only its panes (and future panes spawned
     in that session). When `session` is `None`, `Some(theme)` updates the daemon default and
     sessions without an override; `None` clears all session overrides.
   - `iskra.window.set_theme(t, { scope = "session" | "global" })` exposes this in the GUI
     (default `"global"` for backwards compatibility; `"session"` overrides only the attached
     session and clears it on `reset_theme()` or config reload; `reset_theme()` also clears one
     that another window or the CLI gave the attached session). A window keeps one override per
     session it set one for, and shows a session's in its chrome only while it shows that session
     (`theme_layers.rs`; amended 2026-12-26). `iskra.set_theme(t, { session })`
     and `iskra theme <name|reset> [--session S]` expose it from actions, scripts, and the CLI.

3. **`iskra do` shares `iskra-lua`'s exact `iskra` module over a synchronous `ScriptHost`.**
   - `iskra-lua` provides `run_script(source, chunk_name, dir, args, env, host)` over a
     `ScriptHost` trait (`request`, `prompt`, `wait`, `open_events`, `next_event`).
   - `iskra-cli` implements `SocketScriptHost` synchronously on the daemon's Unix socket (one
     reused connection for `ClientMsg::Request`, dedicated connections for `WaitForStatus`,
     `RequestUiPrompt`, and each `SubscribeEvents` stream), keeping all Lua types, validation,
     and sandboxing identical between `config.lua` and `iskra do`.
   - `iskra do <script.lua> [-- args...]` and `iskra do -e <code> [-- args...]` populate Lua's
     global `arg` table, expose `ISKRA_SESSION` / `ISKRA_TAB` / `ISKRA_PANE` as `iskra.session` /
     `iskra.tab` / `iskra.pane_id`, and add two script-only blocking primitives:
     `iskra.wait(...)` and `for ev in iskra.events(...) do`. Calling `iskra.window.*` from a
     script (or `iskra.wait` / `iskra.events` from `config.lua`) fails with a clear error.

## Consequences

- Reactive workflows (waiting-agent border tints, per-session color cues, exit notifications) run
  in-process in the GUI with zero extra processes and zero overhead on the PTY/frame hot path.
- Two windows attached to different sessions can hold distinct terminal palettes (including OSC
  10/11/12/4 replies) without clobbering each other.
- `iskra-server` still has no dependency on `iskra-lua` or `mlua` (checked by
  `cargo test -p iskra-config architecture`).
- One Lua API serves `config.lua` settings, interactive actions, reactive handlers, and `iskra do`
  CLI scripts, with one LuaLS type file (`contrib/lua/iskra.meta.lua`).
