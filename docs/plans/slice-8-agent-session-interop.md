# Slice 8 — Agent Session Interop: fork, review, hand off (plan)

- **Status:** Implemented 8A–8F (2026-11-30); Codex discovery (`--discover`) and the `/compact` question remain open
- **Date:** 2026-11-30
- **Builds on:** Slice 7 (`PROTOCOL_VERSION = 20`); uses 7A.1 context files, 7A.2 plugin, 7B.0 JSON parser,
  optionally 7A.3 last-turn and 7C.1 annotations.

## Goal

Make an agent conversation running in a pane something you can act on from another pane:

1. **Fork** the conversation into a new pane, either in the same checkout or, more usefully, **in a fresh
   git worktree**, so two continuations of one conversation can try different things without stepping
   on each other's files.
2. **Cross-review**: open a different agent in a new pane, read-only, to review what this one changed.
3. **Hand off**: give the current task, plus a compact brief of where it stands, to another agent in a
   new or existing pane.

## Prior art: hyla

Hyla (`../hyla`, Go) ships all three. How it does them (`internal/daemon/{fork,review,handoff}.go`):

- **Session identity.** A `SessionStart` hook reads `session_id` from the hook JSON and calls the daemon's
  `pane.agentSession {PID, Agent, Session, Dir}`. The daemon maps the PID to its pane and stores
  `AgentSession {Agent, ID}`. Everything below depends on this.
- **Fork** builds the agent's own fork command (`claude --resume <id> --fork-session`, `codex fork <id>`,
  `pi --fork <id>`, an `opencode api session.fork` call, or typing `/fork` into agy once a screen-scrape
  says its prompt is ready) and splits the pane with it, in the **same** directory.
- **Cross-review** takes the first agent on `$PATH` that isn't the current one, and splits with
  `<agent> "<fixed adversarial read-only review prompt using git diff HEAD | branch diff>"`. The reviewer
  sees only the diff, not the conversation.
- **Handoff** writes a markdown brief (source info, shared context board, git branch/changed files, the
  last 6 turns parsed from the agent's transcript, or the last 60 screen lines as a fallback, capped at 6000
  chars) to `<daemon>/handoffs/ho_*.md`. It then either splits with `<agent> "read the brief at <path>…"`
  or writes that prompt into an existing pane's PTY, sleeps 120 ms and sends `\r`.

What we keep: the agent CLIs already do the hard part (fork/resume), so iskra only needs to know
*which* conversation a pane runs and to build argv. What we don't copy: the hard-coded agent list in the
daemon, screen-scraped keystroke injection, fixed sleeps, review "read-only" enforced only by a prompt,
and fork that can't leave the current checkout.

## Ground rules

Slice 7's ground rules apply unchanged. In particular: **the server stays agent-agnostic and does no IO.**
It stores one small opaque per-pane record (8A). Everything agent-specific (argv, transcript formats,
git, worktrees) lives in `iskra-cli`, configurable, the same way `iskra wt` already works.

## Sequencing

| Sub-slice | Theme | Wire bump | ADR | Depends on |
| :--- | :--- | :---: | :--- | :--- |
| **8A** | Agent session identity per pane + agent adapters | yes | 0011 | 7B.0, 7A.2 (hooks) |
| **8B** | `iskra fork` in place | no | — | 8A |
| **8C** | `iskra fork --wt`: fork into a new worktree | no | — | 8B, `wt add` refactor |
| **8D** | `iskra review`: cross-agent review pane | no | — | 8A (adapters) |
| **8E** | `iskra handoff`: brief + delivery | no | — | 8A, 7A.1, 7B.0 |
| **8F** | GUI palette actions | no | — | 8B–8E |

Recommended order: **8A → 8B → 8C → 8D → 8E → 8F.** 8C is the headline feature; 8B is the
in-place special case of it and is nearly free once 8A exists. 8D needs only the adapter table, not session
identity, so it can go first if 8A slips.

---

## 8A — Agent session identity

### 8A.1 Server record

- Per pane, `agent_session: Option<Box<AgentSession>>` with `AgentSession { app: Box<str>, id: Box<str>,
  transcript: Option<Box<str>>, cwd: Option<Box<str>> }`. It's opaque to the server: no parsing, no IO,
  allocated only when set. Dropped when the pane closes.
- **Wire (bump):** `ClientMsg::SetAgentSession { pane, session: Option<WireAgentSession> }` (`None` clears).
  The pane overview gains `agent_session: Option<WireAgentSession>`, so `iskra status --json` /
  `layout --json` expose it and the CLI needs no new query. Event `agent.session_changed` goes into the
  shared event table (one branch when there are no subscribers).
- Validation on the server: `id` matches `[A-Za-z0-9._-]{1,128}` (it ends up in argv), `app` ≤ 32 chars,
  paths ≤ 4 KiB. Anything else is rejected with an error reply, not truncated.
- Why server-held and not a file under `$XDG_RUNTIME_DIR`: lifetime follows the pane for free, it shows up
  on the overview/event stream, and a session restart can't leave stale files behind.

### 8A.2 Reporting it

- `iskra set-agent-session [--pane P] (--app A --id ID [--transcript PATH] | --from-claude-hook | --clear)`.
  `--from-claude-hook` reads the `SessionStart` JSON (`session_id`, `transcript_path`, `cwd`, `source`)
  with the 7B.0 parser. It exits 0 and stays silent outside iskra, like the other hook verbs.
- Hooks in the 7A.2 plugin's `hooks.json`: `SessionStart` → `set-agent-session --from-claude-hook`
  (covers `startup`, `resume` and `clear`; `/clear` starts a new id, so the record is simply replaced),
  `SessionEnd` → `set-agent-session --clear`. Until the plugin ships, document the `settings.json` snippet
  in `workflows.md`.
- **Agents without hooks (Codex today):** `iskra set-agent-session --discover [--pane P]` (CLI-side) walks
  the pane's foreground process via `/proc/<pid>/fd` and matches an open rollout file
  (`~/.codex/sessions/**/rollout-*-<uuid>.jsonl`). This is the same trick hyla uses for agy. It runs on demand
  inside `iskra fork`/`handoff` when the record is missing, never on a timer.

### 8A.3 Agent adapters (CLI)

`crates/iskra-cli/src/agents.rs` holds a table keyed by the 7501 `app` name, overridable in config:

```toml
[agents.adapters.claude-code]
bin = "claude"
fork = ["claude", "--resume", "{id}", "--fork-session", "{prompt?}"]
prompt = ["claude", "{prompt}"]
review = ["claude", "--permission-mode", "plan", "{prompt}"]
transcript = "claude-jsonl"          # parser used by 8E

[agents.adapters.codex]
bin = "codex"
fork = ["codex", "fork", "{id}", "{prompt?}"]
prompt = ["codex", "{prompt}"]
review = ["codex", "--sandbox", "read-only", "{prompt}"]
transcript = "codex-jsonl"
```

`{prompt?}` is dropped when there's no prompt. Placeholders are substituted per argv element, never
through a shell. Unknown apps work as soon as the user adds an adapter. Exact flags for the built-in
defaults need checking (open questions 1–3).

**ADR-0011** — *Agent session identity is opaque, hook-reported pane metadata; agent-specific behavior
(fork/resume/review argv, transcript formats) lives in CLI adapters, never in the daemon.*

**Tests.** Wire roundtrip; validation rejects bad ids; record dropped on pane close and replaced on a new
`SessionStart`; hook fixtures for `startup`/`resume`/`clear`/`compact`; `--discover` against a fake
`/proc` tree; adapter substitution (`{prompt?}` present/absent, an id with `-`/`.`, no shell expansion).

**Done when.** Starting Claude Code in a pane makes `iskra status --json` show its session id and
transcript path; `/clear` changes the id; quitting Claude clears it.

---

## 8B — `iskra fork` in place

```
iskra fork [<pane>] [--split right|down | --tab | --popup] [-p PROMPT] [--no-focus]
```

- Source defaults to `$ISKRA_PANE`. Reads `agent_session` from the overview (8A), falling back to
  `--discover`, and fails with exit 3 if there's none.
- Runs the adapter's `fork` argv in the source pane's cwd via the existing split/new-tab/popup RPCs.
  The new pane gets the usual `ISKRA_*` env, so its own `SessionStart` hook reports the forked id.
- The source pane is not touched. Nothing is typed into any TUI.

**Done when.** `iskra fork` from a Claude pane opens a split whose conversation has the same history,
and the two continue independently (different session ids in `iskra status`).

---

## 8C — Fork into a worktree (`iskra fork --wt`)

**Why.** An in-place fork gives you two agents editing one checkout, which is usually what you *don't*
want. The useful version is "keep this conversation, branch it in git too": try approach B in a
worktree while A continues, then `iskra wt review` / `wt merge` the winner. Everything except the
session handling already exists in `iskra wt add`.

```
iskra fork [<pane>] --wt [<branch>] [--layout L] [--no-carry] [-p PROMPT] [-b]
```

Steps (all in the CLI, all blocking IO in the CLI process):

1. **Resolve the source.** Session (8A), the source pane's cwd, and its repo via `git rev-parse
   --show-toplevel`. Not in a git repo → error, suggest plain `iskra fork`.
2. **Base = the source's `HEAD`**, not `[worktree] base_branch`: the conversation is about the state the
   source is at. Branch defaults to `fork/<source-handle>-<n>` (first free `n`).
3. **Create the worktree** by calling the refactored `wt add` core (below) with `--base <sha>`, so
   `copy_files`, `symlink_files` and `post_create` all apply.
4. **Carry uncommitted work** (default on, `--no-carry` to skip). The agent's memory includes edits that
   may not be committed yet; without them the fork's view of the files is wrong. Copy tracked changes
   with `git diff --binary HEAD` from the source, `git apply` in the worktree, and untracked non-ignored
   files with `git ls-files --others --exclude-standard -z` + copy. The source checkout is only read,
   never stashed or reset. If the apply fails, the worktree is kept and the error names the files.
5. **Folder trust: nothing to do.** Resuming by id works from any cwd (open question 1). Claude Code's
   "Do you trust this folder?" dialog (default answer **"No, exit"**) would block a fresh worktree, but a
   git worktree inherits trust from its main checkout (open question 7). Since the source agent was
   already running in that repo, the main checkout is trusted in practice. The only case where the dialog
   appears is a main checkout that was never opened interactively (e.g. only `claude -p`). Then the
   user answers it in the new pane and the fork proceeds. iskra never answers it with keystrokes and
   never writes `~/.claude.json`.
6. **Orient the forked agent.** Its history refers to the old absolute paths, and its first instinct will
   be to keep editing them. Prepend this to `-p` and pass it as the fork prompt:
   *"This conversation was forked from pane %12. You are now in a git worktree at `<wt path>` on branch
   `<branch>` (base `<sha>`, uncommitted changes carried over: yes). The original checkout at `<src path>`
   belongs to another agent: read and edit files only under `<wt path>`."*
   7F.2's sandbox, once it exists, can enforce this by allowing writes only under the worktree.
7. **Open the layout tab** exactly like `wt add`, except the `<agent>` pane runs the fork argv instead of
   `<default_agent> <prompt>`.
8. **Record lineage** for `wt list`: write `forked_from = { pane, session, branch, sha }` to
   `$(git rev-parse --git-dir)/iskra.toml` in the worktree's private git dir. It's invisible to the working
   tree and removed with the worktree. `wt list` shows `⑂ main@1a2b3c`. If 7C.1 exists, also annotate the
   tab with `fork`.

**Refactor needed in `wt.rs`.** `cmd_wt_add` currently parses args and does everything in one function.
Split it into `create_worktree(&WtAddOpts) -> Result<CreatedWorktree, String>` and `open_worktree_tab(…,
AgentLaunch)`. `resolve_pane_command` in `main.rs` today replaces `<agent>` with a name and appends the
prompt. Change it to take `enum AgentLaunch { Fresh { agent, prompt }, Argv(Vec<String>) }`, so
`<agent>` can expand to a complete fork argv. `wt add` behavior stays byte-identical (covered by the
existing tests plus new ones).

**Also: `iskra wt add --fork [<pane>]`** is the same operation, entered from the worktree side. It's one
code path with two spellings, because users will look for it in both places.

**Tests.** Branch-name generation; base is the source sha, not `base_branch`; carry: modified, deleted,
binary and untracked files, ignored files skipped, apply conflict leaves the worktree and reports; source
checkout unchanged afterwards (`git status --porcelain` identical); Claude project-dir encoding and copy;
orientation prompt text; lineage file written and shown by `wt list --json`; `wt add` without `--fork`
unchanged. Git operations run against temp repos in unit tests, as `wt.rs` tests already do.

**Done when.** From a Claude pane with uncommitted edits, one command gives a new tab in a new worktree
whose agent remembers the conversation, sees the same uncommitted edits, edits only inside the worktree,
and the original checkout and conversation are untouched.

---

## 8D — Cross-review (`iskra review`)

Distinct from 7C.3 (`iskra wt review`, a *human* diff review in a popup). This one starts a second agent.

```
iskra review [<pane>] [--agent APP] [--scope worktree|branch|staged] [--with-context] [--split …|--popup]
```

- Reviewer: `--agent`, else `[agents] reviewer`, else the first adapter whose `bin` is on `$PATH` and
  whose app differs from the source pane's 7501 `app`.
- Diff: `worktree` = `git diff HEAD` (default), `staged` = `git diff --cached`, `branch` =
  `git diff $(merge-base HEAD <[worktree] base_branch>)...HEAD`. The last is the natural default inside a
  `wt` / `fork --wt` worktree; auto-select it there.
- Prompt from `[agents] review_prompt` (default: strict, read-only, findings with `file:line`, bugs/
  edge cases/regressions/missing tests, no edits) with `{diff_cmd}`, `{source_app}`, `{branch}`.
- **Read-only is enforced by the agent where possible**, not just asked for: the adapter's `review` argv
  uses Claude's plan mode and Codex's read-only sandbox.
- `--with-context` attaches an 8E brief (without git, since the reviewer runs git itself), so the reviewer
  knows what the change was *for*.
- Later, with 7A.3: `--return` waits for the reviewer's `agent.turn_finished`, then
  `send <source> --from-last-turn <reviewer>` (bracketed, `refuse_if_waiting`). Findings land back in the
  author's input box, unsubmitted, for you to approve.

**Done when.** From a Claude pane, `iskra review` opens Codex in read-only mode beside it, reviewing the
right diff, and the Codex pane cannot write files.

---

## 8E — Hand off (`iskra handoff`)

```
iskra handoff [<pane>] (--to-agent APP | --to-pane P | --wt <branch>) [-p TASK] [--turns N] [--no-git]
```

- **Brief** (built in the CLI, markdown):
  - source pane, app and cwd;
  - the task (`-p`);
  - git branch, `--shortstat` and up to 12 changed files (skipped with `--no-git`);
  - the last N turns (default 6) from the transcript (8A path) via the adapter's `transcript` parser:
    the user prompt, the chain of tool names, and the last ≤3 assistant text blocks;
  - fallback: `capture -n 60` screen tail;
  - capped by `[agents] handoff_max_bytes` (default 8 KiB).

  The JSONL parsers share code with 7A.3's `--from-claude-hook` extraction.
- **File:** written via the 7A.1 context-file machinery into the **receiver's** `context_dir` (`0600`,
  pruned after a day). No separate handoffs dir.
- **Delivery:**
  - `--to-agent` splits with the adapter's `prompt` argv: *"Handoff from claude-code (pane %12, ~/wt/x):
    read @<brief path> first, then: <task>"*;
  - `--to-pane` uses `SendText { bracketed: true, refuse_if_waiting: true }` with the same text. It is
    not submitted unless `--submit` is given; then `\r` is sent as a second `SendText` once the first is
    acknowledged, with no fixed sleep;
  - `--wt` creates a worktree first (8C steps 2–4, base = source `HEAD`, carry on) and starts the target
    agent there. This is a fork-into-worktree for a *different* agent, which can't resume the
    conversation and so gets the brief instead.
- Out of scope: hyla's shared "context board". 7C.1 annotations and `iskra send` cover the useful part.

**Tests.** Turn extraction fixtures (plain turn, tool-heavy turn, multiple text blocks, truncated last
line, codex rollout); byte cap; screen fallback when there's no transcript; delivery refuses a waiting
pane (exit 3); `--submit` ordering.

**Done when.** `iskra handoff --to-agent codex -p "finish the migration"` from a Claude pane opens Codex,
which reads a brief that names the last turns and changed files and continues the task.

---

## 8F — GUI

Palette actions, also bindable, all acting on the focused agent pane or sidebar row:

- `Agent: Fork Session` (`fork_agent`, `Ctrl+b F`)
- `Agent: Fork Session into Worktree…` (`fork_agent_worktree`, `Ctrl+b W`): input modal with the branch
  name prefilled to `fork/<handle>-<n>`
- `Agent: Cross-Review` (`review_agent_cross`, `Ctrl+b V`)
- `Agent: Hand Off…` (`handoff_agent`, `Ctrl+b X`): picker for target agent / existing pane / new
  worktree

Default leader bindings live in `iskra-gui/src/keys.rs` `match_leader_action`. `F`, `W`, `V` and `X` are
unbound there and not claimed by Slice 7 (which uses `d`, `P`, `R`, `a`, `q`/`Q`). `V` and `X` match
hyla's `⌘⇧V`/`⌘⇧X`, so users coming from hyla find them. `X` sits next to `x` (close pane), but it only
opens a picker, so a slip is harmless.

The GUI does no git or transcript IO. It spawns the `iskra` CLI as a child with the source pane's
`ISKRA_*` env, reaped on the calloop loop. A non-zero exit shows its stderr in a toast. Actions are
hidden for panes without an `agent_session` (fork) or without a 7501 `app` (review/handoff).

---

## 8G — Merging forks back (added after 8A–8F)

Same split of work as workmux: the agent does what needs judgement, the CLI does the mechanics.

- `iskra fork --wt` records `git config branch.<fork>.iskra-base <source branch>` and, if it
  carried uncommitted work, a snapshot commit of the carried state at `refs/iskra/carried/<fork>`.
- `/iskra:merge` skill (Claude Code plugin): commit all, rebase onto the base (no fetch, careful
  conflict resolution), run `iskra wt merge --rebase`. It never touches another checkout.
- `iskra wt merge`: target = `--into` / recorded base / `[worktree] base_branch`; merges where the
  target is checked out; refuses up front on a dirty fork or no new commits; stashes the target's
  uncommitted changes only when superseded (identical to the carried snapshot or the fork tip),
  else refuses with the file list; removes worktree, branch, ref and tab.
- `iskra wt finish [handle] [--pane P] [--keep]` and GUI `Ctrl+b M` type `/iskra:merge` into the
  worktree's Claude Code pane (refused while it is waiting).
- `contrib/claude-plugin/` packages hooks + skill; flake output `claude-plugin`.

## Docs to update alongside

`workflows.md` (new §: fork/review/handoff, hook snippet), `architecture.md` (planned → completed),
`primitives.md` (agent session record + event), `contrib/` hooks/plugin, `docs/adr/0011-…`.

## Out of scope

- Merging two forked conversations back together (git merges code; conversations stay separate).
- Driving agents that have no CLI fork/resume (no keystroke injection like hyla's agy `/fork`).
- Persisting `agent_session` across server restarts (would come with a general resume feature).

## Open questions

1. **Settled (Claude Code 2.1.331, 2026-11-30).** `claude --resume <id> --fork-session` finds the session
   from any cwd: from a worktree of the same repo, and even from an unrelated directory. Lookup by id is
   global, so no transcript copying is needed. The fork's transcript is written under the **new** cwd's
   project dir (`~/.claude/projects/<encoded worktree path>/<new id>.jsonl`), and every entry in it,
   including the copied history, records the new cwd. The source transcript is untouched.
2. **Settled (same version).** In interactive mode, `claude --resume <id> --fork-session "<prompt>"`
   sends the positional prompt as the first message of the fork; the answer showed it had the source
   conversation. An interactive fork's transcript is persisted: a real interactive fork (`/fork`) wrote
   `~/.claude/projects/<encoded cwd>/<new id>.jsonl` with the full history up to the fork point, every
   entry rewritten to the new session id. (In an earlier `script` pty harness under a parent Claude Code
   session, no interactive session persisted, forked or plain; that was the harness.) The transcript has no
   structured parent field, only a free-text "began as a fork" note, so iskra's own lineage record (8C
   step 8) remains the source of truth for fork ancestry.
3. Codex: exact `fork` syntax and cwd behavior; whether its hooks/`notify` expose the session id (would
   replace `--discover`); read-only sandbox flag name.
4. `SessionStart` with `source=compact`: same id or new? Either is fine for 8A, but the tests should
   pin it.
5. **Decided.** Carrying uncommitted changes is on by default, with `--no-carry` to skip. No config key
   for now; add `[worktree] fork_carry` only if someone asks for it.
6. **Settled.** 8F uses `Ctrl+b F`/`W`/`V`/`X`, all free (see 8F). While checking, two Slice 7
   proposals turned out to clash with existing defaults: `Ctrl+b d` (7C.3 review) is **Detach**, and
   `Ctrl+b P` (7F.4) is **TogglePopup** (alias of `f`). Recorded in Slice 7's open question 6.
7. **Settled (Claude Code 2.1.331, 2026-11-30).** Folder trust and worktrees, tested with scratch repos:
   - a plain subdirectory of a trusted folder is trusted;
   - a *separate* git repo nested inside a trusted folder is **not**;
   - a git worktree in a sibling `<repo>__worktrees/<name>` directory **is** trusted once its main
     checkout is, with no entry of its own written to `~/.claude.json`. Trust follows the repository,
     not the directory tree.

   Before the main checkout was trusted, the worktree showed the dialog. So 8C needs no trust handling
   (step 5).
