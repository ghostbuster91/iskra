# ADR-0011: Agent Session Identity Is Opaque Pane Metadata; Agent Behavior Lives in CLI Adapters

- **Status:** Accepted
- **Date:** 2026-11-30

## Context

Slice 8 lets the user act on the agent conversation running in a pane: fork it (in place or into a
new git worktree), have a different agent review its changes, or hand its task to another agent.
Each of these needs to know *which* conversation a pane runs (the agent's own session id, and for
handoff its transcript), and each needs agent-specific command lines (`claude --resume <id>
--fork-session`, `codex fork <id>`, plan mode / read-only sandbox for review, …).

Hyla, a terminal with the same features, keeps a hard-coded agent table in its daemon and drives some
agents by typing commands into their TUI after scraping the screen. iskra's constraints rule that out:
the server is a single-threaded `calloop` loop that must never block or run git
([ADR-0001](0001-single-parse-client-server.md)), and agent integrations belong out of process
([ADR-0005](0005-event-stream-and-foundational-primitives.md)).

Facts checked by hand (Claude Code 2.1.331): `--resume <id>` finds a session from any directory,
`--fork-session` writes the fork's transcript under the *new* cwd's project dir, and a git worktree
inherits folder trust from its main checkout. So a fork into a worktree needs nothing beyond the
id and the right argv.

## Decision

1. **The server stores one opaque record per pane**: `WireAgentSession { app, id, transcript, cwd }`,
   set or cleared with `ClientMsg::SetAgentSession`. The server validates it (id is
   `[A-Za-z0-9._-]{1,128}` and never starts with `-`, because it ends up in argv; bounded paths) and
   rejects, never truncates. It never interprets it. The record shows on the pane overview
   (`iskra status --json`), emits `agent.session_changed`, and is dropped with the pane.
2. **Agents report it themselves through hooks.** `iskra set-agent-session --from-claude-hook` reads
   the `SessionStart` / `SessionEnd` hook JSON, prints nothing and always exits 0. iskra never infers
   the session from screen contents.
3. **All agent-specific behavior lives in CLI adapters** (`iskra-config/src/agent_adapters.rs`):
   per-app `fork` / `prompt` / `review` argv templates with `{id}`, `{prompt}` and `{prompt?}`
   substituted per element, never through a shell. Built-ins cover Claude Code and Codex;
   `[agents.adapters.<app>]` overrides a field or adds an agent. Unknown agents need config, not code.
4. **Git, worktrees, transcripts and briefs are handled in `iskra-cli`** (`fork`, `review`, `handoff`),
   reusing the `iskra wt` worktree code. The GUI only runs the CLI and shows its outcome.
5. **No keystroke injection into an agent TUI.** First prompts travel as argv. Delivery into an
   existing pane uses `SendText { bracketed: true, refuse_if_waiting: true }`.
   *(Amended 2026-12-28: with two exceptions, both only when the user asks for it. `iskra wt finish`
   types the slash command `/iskra:merge` and Enter.
   `iskra handoff --submit` presses Enter after the paste. Both refuse an agent that waits for an
   answer.)*

## Consequences

- The daemon stays agent-agnostic; supporting a new agent is a config block.
- Forks are real conversation forks made by the agent itself, so their history is exact.
- An agent without hooks has no session record until it gets one. Discovery from `/proc` or the
  agent's files can be added in the CLI later without touching the server.
- The record is not persisted across server restarts (added in [ADR-0037](0037-conversations-resumed-after-a-restore.md)).
- `PROTOCOL_VERSION` 21.
