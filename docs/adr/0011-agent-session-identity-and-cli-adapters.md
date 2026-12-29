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
   substituted per element, never through a shell. Built-ins cover Claude Code, Codex and Pi;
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

## Pi (added 2026-12-29)

Pi has no hooks to run a command; it loads TypeScript extensions. `contrib/pi` is one, and calls the same
CLI verbs as the Claude Code hooks. Nothing in the server or the protocol knows about Pi. Facts read
from the source and the docs of Pi 1.12.0. Fork, review, handoff, `wt finish`, turns, stopping a run and
resuming after a restart of the daemon were then tried in Pi 1.6.0, with a scripted model:

- `pi --session <id>` and `--fork <id>` take a bare id, a UUID unless the user chose one from
  `[A-Za-z0-9._-]`, which fits decision 1. `--fork` looks in every project and writes the copy into the
  current one, so a fork into a worktree works. `--session` asks before it takes a session of another
  project, so it has to be started in the session's directory, as `iskra resume` does.
- Pi has neither a sandbox nor a plan mode. A review runs with `--tools read,bash,grep,find,ls`: without
  `bash` the reviewer could not read the diff, and with it "read-only" is an instruction, not a guarantee.
- A session file is a tree of entries with `id` and `parentId`. The last entry in the file is the active
  one, and the way from it to the root is the conversation.
- Since 0.65 there are no events for a switch: Pi loads its extensions again and sends `session_start`
  with a `reason`. `session_shutdown` says `quit` for a signal and a lost terminal too, so the extension
  watches for those itself ([ADR-0037](0037-conversations-resumed-after-a-restore.md), decision 6).
- Pi reports `OSC 7501` itself since 1.1, once the terminal answers the probe, so the extension reports no
  status: two reporters would overwrite each other. Pi sends `working` once for a whole run. The extension
  therefore clears a record that does not exist now and then, a report that changes nothing but the time
  of the last one, or a long run would count as stalled.
- Pi asks for no permission of its own, and the dialogs of its extensions have no common key, so it has no
  built-in approval keys.

## Antigravity CLI (added 2026-12-29)

`contrib/agy` is a hook for `agy` that calls the generic verbs `set-agent-session` and `set-turn`; it is no
built-in agent, only an adapter in the user's config. Facts from its bundled docs and from runs of agy 1.5.16:

- `SessionStart` is not sent for a conversation that is opened again, and there is no event for its end. So
  `PreInvocation` reports the conversation at each prompt, with agy as the owner
  ([ADR-0037](0037-conversations-resumed-after-a-restore.md)), whose exit ends it.
- `PreInvocation` comes before every call of the model; `invocationNum` is 0 at the first of a turn. A cancelled
  run sends no `Stop`.
- Subagents run the same hooks in the same process, with a `conversationId` of their own and an empty
  `lastUserInput`. That is how the hook tells them apart.
- agy trusts exact paths, so `iskra-cli` (`agy.rs`) carries the trust of a checkout into its new worktrees, as it
  does direnv's.
