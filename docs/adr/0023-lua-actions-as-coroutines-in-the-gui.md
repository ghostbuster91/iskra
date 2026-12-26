# ADR-0023: Lua Actions Run as Coroutines in the GUI, Paired with Replies by Request Id

- **Status:** Accepted
- **Date:** 2026-12-15

## Context

`config.lua` (ADR-0022) is evaluated once and thrown away. Users want more from it: a key that
builds a whole workspace (an agent, its reviewer, a log tail and a shell, each told the others'
pane ids), asks a question on the way, and recolors the window while an agent waits.

Such a script talks to the daemon many times and to the user at least once, and the GUI must not
stop drawing frames while it does:

- **The GUI is one thread.** Its `calloop` loop decodes frames, takes input and draws. A script
  that blocks on the daemon's socket, or on a prompt only that same loop can answer, would freeze
  the window, or deadlock it.
- **The daemon must not run it** (ADR-0017, ADR-0022).
- **Replies interleave.** The window's connection carries frames, layouts, events and the answers
  to its own requests at once; the mux verbs (`NewTab`, `SplitPane`, `CapturePane`, ...) answered
  with bare `PaneCreated`/`CapturedText`, which a client with several in flight cannot pair.

## Decision

1. **An action is a coroutine of the config's Lua state.** A `config.lua` that registers actions
   (`iskra.action(name, fn)` or `{ title, run }`) keeps its state alive as an
   `iskra_lua::LuaRuntime`, owned by `AppCore`; a `config.toml`, or a `config.lua` that registers
   none, keeps no state. Each run of an action is a new coroutine, given `ctx` (the window's
   session, active tab and focused pane, as a `Pane` handle).
2. **Waiting is yielding.** What needs the daemon or the user (`iskra.new_tab`, `pane:split`,
   `pane:send`, `pane:capture`, `pane:focus`, `iskra.overview`, `iskra.ui.input`/`pick`, ...)
   yields a request; the run reports `Step::Waiting(HostRequest)` to the GUI and is resumed with
   the answer. The yielding happens in a small Lua prelude (`api.lua`) over request builders in
   Rust, because mlua can only yield from Rust with its async feature. User code gets no
   `coroutine` library, so every yield of an action is one of these, and a call from outside an
   action (or from a callback Lua cannot suspend) is a clear error.
3. **Daemon requests use `ClientMsg::Request` (ADR-0018).** `WireRequest` gains the mux verbs
   (`NewSession`, `NewTab`, `RenameTab`, `CloseTab`, `SplitPane`, `ClosePane`, `FocusPane`,
   `OpenPopup`, `ClosePopup`, `CapturePane`, `GetOverview`), answered by `WireReply::PaneCreated`,
   `CapturedText`, `Overview` or `Ok` (protocol v43). The GUI keeps
   `PendingRequest::Lua(TaskId)` by request id and resumes the run with the reply. The daemon
   answers the bare `ClientMsg` verbs and the requests with one function, so they cannot drift.
4. **New panes take an environment.** The verbs that start a pane carry `env`, checked by
   `iskra_proto::check_pane_env`: names are not empty and hold no `=` or NUL, values hold no NUL,
   and `ISKRA_SOCKET`/`SESSION`/`TAB`/`PANE` cannot be given (they are set after the request's
   variables anyway). A workspace tells a reviewer `AGENT_PANE=7` before it starts.
5. **Prompts are the GUI's own modal.** `iskra.ui.*` opens the modal `iskra input`/`pick` use,
   with `ModalOrigin::Lua(task)`; submitting resumes the run with the answer, and closing it (or
   anything replacing it, found once per loop iteration) resumes it with `nil`. *Amended
   2026-12-26:* a prompt never replaces an open modal, it waits for that one to close. Two runs that
   ask until they get an answer would otherwise replace each other forever.
6. **The window changes without waiting.** `iskra.window.toast`, `set_theme`/`reset_theme`,
   `set_chrome`/`reset_chrome`, `set_shader`/`reset_shader` and `iskra.action_run` queue a
   `WindowCommand`, carried out after the step. Chrome is laid over the config's
   `[theme.chrome]` (`AppCore::window_override`), so the render loop still reads one plain
   `ChromeColors`. A theme goes to the daemon too: terminal colors are the daemon's, one theme for
   every session until per-session themes. A config reload undoes all of it.
7. **The sandbox and budget carry over, per step.** The instruction budget is a global hook, so
   coroutines are counted: one step of an action (from its start or an answer to its next wait)
   may run a million instructions, and `pcall` still cannot catch running out. The 16 MiB memory
   cap covers the config and its actions together. At most 16 runs may wait at once. A failure,
   with its file and line, is a "Lua error" toast (kept in the toast history) and a line on
   `stderr`.
8. **A reload starts over.** The new config's state replaces the old one; runs of the old one
   never resume (their requests are forgotten, their prompt closes).

## Consequences

- Lua never runs on the frame path: only on a key, a palette pick, a reply or a prompt answer, and
  bounded each time. A `config.toml` user still has no Lua state at all.
- Workspace scripts need no shell glue or `iskra` CLI round trips, and the CLI keeps its bare
  verbs unchanged.
- An action that waits forever on a daemon that never answers would hold one of the 16 slots;
  the daemon answers every `Request`, and a lost connection ends the GUI.
- Anything new an action may ask of the daemon is a `WireRequest` (a protocol bump) and a builder
  in `iskra-lua`; anything new it may do to the window is a `WindowCommand`.
- Event handlers (`iskra.on`, [ADR-0024](0024-lua-event-handlers-session-themes-and-do.md)) can reuse the same scheduler.
