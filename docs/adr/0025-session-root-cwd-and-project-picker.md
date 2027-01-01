# ADR-0025: Session Root Directories (`Session.cwd`), `new_tab_cwd`, and the Project Picker

- **Status:** Accepted
- **Date:** 2026-12-16

## Context

Users tend to organize multi-project work in a multiplexer in one of two ways:

1. **Tab-per-project:** plain sessions where each tab is a different directory, and new tabs inherit the focused pane's directory (or `$HOME`).
2. **Session-per-project, tab-per-worktree:** each session represents one repository/project, and tabs inside it represent worktrees or tasks within that project.

Previously `Session` had no root directory (`cwd`), `ClientMsg::SwitchSession` accepted no `cwd`, and `NewTab` unconditionally inherited the focused pane's directory. That meant creating a session in the GUI always landed in the daemon's cwd (usually `$HOME`), and opening a new tab inside a project session from a worktree tab landed in that worktree instead of the project root.

At the same time, directory scanning must never block `iskra-server`'s single-threaded `calloop` loop or `iskra-gui`'s render loop, and project discovery/creation should work identically over `iskra remote` (ADR-0014).

## Decision

1. **Optional `Session.cwd` on `iskra-server` (protocol v45).**
   - `Session` stores `cwd: Option<String>`, populated from `NewSession { cwd }` and `SwitchSession { cwd, create_if_missing }` and modifiable live via `ClientMsg::SetSessionCwd` / `WireRequest::SetSessionCwd`.
   - Exposed on `SessionOverview`, `LayoutSnapshot::session_cwd`, `ServerMsg::Attached::session_cwd`, `WireEventKind::SessionCreated { cwd }`, `iskra status --json`, and Lua (`ctx.session.cwd`, `iskra.overview()`, `session.attached` / `session.created`, `iskra.switch_session`, `iskra.set_session_cwd`).
   - Plain sessions created without a directory keep `cwd: None`, leaving tab-per-project workflows unchanged. Their first pane starts in the home directory, or where `iskra new-session` was run without `--cwd` (`WireRequest::NewSession { start_cwd }`).

2. **Configurable `new_tab_cwd` policy (`[terminal] new_tab_cwd = "session" | "pane" | "home"`).**
   - Propagated to `iskra-server` through `ServerSettings` / `WireServerConfig` so both `config.toml` and `config.lua` apply it.
   - Default `"session"`: `NewTab` (when no explicit `cwd` is given) starts in `Session.cwd` when set, falling back to the focused pane's cwd.
     *Amended 2027-01-01: when that cwd is in a linked git worktree, the fallback is the top of the repository's main checkout, so a plain session's new tabs leave the worktree as a project session's do. `"pane"` is the way to stay in it. The daemon reads the worktree's `.git` and `commondir` files, runs no `git`, and does it on a thread it waits 100 ms for, so a dead mount cannot stop the event loop.*
   - `"pane"` always inherits the focused pane's cwd (falling back to `Session.cwd`); `"home"` always starts in `$HOME`.
   - Splits (`SplitPane`) and popups (`OpenPopup`) continue inheriting the target pane's cwd (falling back to `Session.cwd`), so splits inside a worktree tab stay in that worktree.

3. **Separate Project Picker backed by `iskra projects` (`[projects]`).**
   - `[projects]` configures `dirs`, `depth` (`1..=4`, default `1`), `git_only` (default `true`), and `default_dir` (defaults to `dirs[0]`).
   - With `git_only = true`, `iskra projects list` lists only directories containing a `.git/` directory — skipping linked git worktrees (whose `.git` is a regular file) and empty directories.
   - `iskra-gui` keeps `Ctrl+b w` (Session Switcher) instant and focused on live sessions/tabs, and adds a separate `Session: Open Project…` picker (`Ctrl+b O`, action `open_project`) plus `Session: Set Root Directory (Current Pane)` (`set_session_cwd`).
   - The GUI runs `iskra projects list --json` and `iskra projects mkdir --json` asynchronously via `CliRunner` (`PlatformEffect::ListProjects` / `CreateProjectDir`), keeping filesystem I/O off the daemon and GUI loops and working over `iskra remote`.
   - Typing a non-matching project name (or explicit `~/...` / `/...` path) in the picker presents a live `+ Create <name>` entry that runs `mkdir -p` and switches to a new project-rooted session without imposing scaffolding or `git init`.

## Consequences

- Both tab-per-project and session-per-project workflows are first-class with zero extra overhead when `[projects]` is unset.
- `iskra-server` runs no `git` and scans no directories (ADR-0017); for a new tab it only looks up which checkout the focused pane is in.
- `iskra fork --wt` / `iskra handoff --wt` / `iskra wt add --fork` can fall back to `Session.cwd` when invoked from a non-git tab inside a project session.
