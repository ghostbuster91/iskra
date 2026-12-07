# Slice 7 — Agent Workflow Loop (plan)

- **Status:** Proposed
- **Date:** 2026-11-28
- **Builds on:** Agent Attention + Agent Notifications (`feat/agent-attention`, `PROTOCOL_VERSION = 18`)

## Goal

Agent Attention made iskra good at telling you *which* agent needs you. Slice 7 closes the rest of the
loop — **answer → feed context → queue the next step → review → merge** — without leaving iskra and
without relying on keystroke-injection heuristics where a real protocol is possible.

## Ground rules (apply to every sub-slice)

1. **The server loop never blocks.** No git, filesystem scans, D-Bus, or synchronous socket IO on the
   `calloop` thread. IO lives in `iskra-cli`, `iskra-gui`, or a helper process.
2. **Out-of-process first** ([ADR-0005](../adr/0005-event-stream-and-foundational-primitives.md)).
   Anything expressible as `iskra <verb>` + `iskra events` belongs in `iskra-cli` / `contrib/`, not the daemon.
3. **One `PROTOCOL_VERSION` bump per sub-slice** that changes the wire. New event names go into the
   shared event-type table in `iskra-proto`.
4. **Zero cost when unused.** New per-pane state is lazily allocated (`Option`), no new clock reads or
   allocations on the PTY read path, no global ticking timers (one-shot timers armed only while needed).
   Anything that touches `server.rs`'s read/snapshot path runs the bench gate (`nix run .#bench -- --check`).
5. **Fail safe.** Never auto-approve on timeout or disconnect. Never deliver text into a `waiting` pane.
6. **Keep `contrib/` in sync** with CLI changes (AGENTS.md convention), and update `docs/workflows.md`,
   `docs/architecture.md` (completed slices) and, for new primitives, `docs/primitives.md`.

## Sequencing

| Sub-slice | Theme | Wire bump | ADR | Depends on |
| :--- | :--- | :---: | :--- | :--- |
| **7A** | Context in: send block / last agent turn to agent, `iskra` agent skill | yes (small) | 0010 (7A.3) | 7A.3: 7B.0 |
| **7B** | Approvals as a protocol: `iskra ask`, remembered approvals, question answers | yes | 0007 | 7B.0 JSON parser |
| **7C** | Annotations, prompt queue, review popup, diffstat watcher | yes | — | — |
| **7D** | Babysitting signals: stalls, away digest, cost/context meter | yes | — | 7C.1, 7B.0 |
| **7E** | Neovim follow mode (`iskra mcp` deferred) | yes | — | 7B.0 |
| **7F** | Many agents per machine: env/ports, sandbox, CPU weight, parked agents | yes | 0008 | 7C.1 |
| **7G** | Headless TUI harness; exploratory turn recording/replay | yes | 0009 | — |

Recommended order: **7A → 7G.2 → 7B → 7C**. 7A, 7B and 7C together cover the whole
answer/queue/review/merge loop. 7G.2 is small (most of its primitives exist) and goes early because it
is the end-to-end harness for 7B and 7C: a scripted fake agent in a headless session can exercise approvals,
`refuse_if_waiting` and queue delivery. 7D, 7E, 7F and 7G.1 can be picked independently afterwards.

---

## 7A — Context in

### 7A.1 Send a command block to the agent

**Why.** The most common hand-off is "this test failed, fix it". Today that means select → copy → switch
pane → paste. iskra already knows OSC 133 output blocks (`ClientMsg::QueryCommandOutput { yank: true }`
→ `ServerMsg::CommandOutputRange { text }`) and exit codes (`pane.command_finished`).

**Status: done** (`PROTOCOL_VERSION = 20`, usage in [workflows.md](../workflows.md) §3.7).

**Design (GUI-driven, server unchanged except one flag).**
- Triggers:
  - Copy Mode `a` sends the OSC 133 block under the cursor.
  - Palette action `Agent: Send Last Command Output` (bindable as `send_last_output`) sends the last
    block of the focused pane.
  - Hint action `SEND`, in the `YANK → PASTE → OPEN → SEND → SELECT` cycle, sends the hinted
    path/URL/SHA as-is plus a space.
- Target resolution (`iskra-gui/src/agent_send.rs`, from a fresh `GetOverview`): agent panes (status
  with an `app=`) in the source pane's tab, excluding the source, most recently focused first. None
  there → every agent pane in non-hidden sessions: one is used directly, several open a picker.
- Payload: `Output of pane %12 (~/workspace/iskra):` then the text. Above `[agents]
  send_inline_max_bytes` (default 16 KiB; `0` = always) the text goes to a file and the paste is
  `Output of pane %12 (~/workspace/iskra), 812 lines: @<path> `. No trailing Enter.
- Context files: `[agents] context_dir`, default `$XDG_RUNTIME_DIR/iskra/context`. `~` and `$VAR`
  expand. A **relative** path resolves against the receiving agent's cwd (e.g. `.iskra/context`), so an
  agent sandboxed to its worktree (7F.2) can read it. Files are `0600` (dir created `0700`) and named
  `iskra-ctx-pane<N>-<ms>.txt`. Ones older than a day are pruned whenever a new one is written there.
  Shared by GUI and CLI in `iskra-config/src/agents.rs`.
- Delivery: `ClientMsg::SendText { bracketed: true, refuse_if_waiting: true }` encodes with
  `Terminal::encode_paste` (DEC 2004 markers when the app asked), so the waiting check is race-free on
  the server. **Wire bump.**
- CLI parity: `iskra send <agent> --from-last-output <pane>`, same payload and file rules.
- Not done: the exit code in the header. OSC 133 blocks don't keep their exit code once later commands
  run (open question 2 covers the command line as well).

**Tests.** Target resolution (same tab, several candidates, none); header and file fallback threshold;
`SendText { bracketed }` encoding with and without DEC 2004; refusal while `waiting`.

**Done when.** A failing `cargo test` in a shell pane reaches the Claude Code pane in the same tab with one
key, as a single bracketed paste, and is refused while that agent shows a permission prompt.

### 7A.2 Ship an `iskra` agent skill

**Status: done** (no wire change, usage in [workflows.md](../workflows.md) §4.6). The plugin, its
hooks and the flake output landed with Slice 8; the skill is `contrib/claude-plugin/skills/iskra/SKILL.md`,
embedded for `iskra skill print`. The drift test is the interim one described below.

**Why.** Agents only use what they know about. Rex ships `rex skill setup`; we have richer CLI verbs
(`wt`, `wait`, `capture --last-output`, `send --until`, `input`/`pick`, `set-status`) and no agent-facing docs.

**Design.**
- `SKILL.md`: detection (`$ISKRA_PANE`), target syntax, observe (`status`, `attention`, `capture`,
  `events`), act (`send --until`, `send-keys`, `wait`, `wt add --headless`), ask the human
  (`input`/`pick`), report (`set-status`), exit codes (`0`/`3`/`7`/`124`). It also covers Claude Code's
  built-in Bash sandbox: on Linux it can block Unix sockets, so the agent's own `iskra` calls need
  `sandbox.excludedCommands: ["iskra"]` (or `allowAllUnixSockets`). Hooks run outside that sandbox and
  are unaffected.
- **Ship it as a Claude Code plugin**, `contrib/claude-plugin/`: `skills/iskra/SKILL.md` plus
  `hooks/hooks.json` registering `agent-status.sh` (and later the 7B approval hook and the 7E follow hook)
  via `${CLAUDE_PLUGIN_ROOT}`. One install replaces hand-editing `settings.json`, and the hooks stay in sync
  with the repo. Install with `claude plugin marketplace add` (`git-subdir` source) or `--plugin-dir`. The
  flake exposes the plugin dir as `$out/share/iskra/claude-plugin` so a home-manager setup gets the skill
  from the same commit as the binary. (A statusline isn't a plugin component; 7D.3 stays a manual step.)
- `iskra skill print` writes the embedded (`include_str!`) `SKILL.md` to stdout for other agents (Codex
  `AGENTS.md`, …). No `install` verb that writes into `~/.claude`, which is often managed by home-manager.
- **Doc-drift test.** The CLI has no separate parse step (each verb parses and runs its RPC in one
  `main.rs` match arm), so a full dry-parse needs that split first. For now a unit test checks that every
  `iskra <verb>` in `SKILL.md` is a known verb and every `--flag` appears on that verb's `usage()` line.
  Switch to a real dry-parse when the parser is split out.

**Done when.** Installing the plugin gives Claude Code the skill and the status hooks, and the drift
test is green.

### 7A.3 Agent Turn Protocol (`OSC 7502`) and sending the last agent turn

**Status: done** (`PROTOCOL_VERSION = 23`, usage in [workflows.md](../workflows.md) §3.8,
[ADR-0010](../adr/0010-agent-replies-in-band-as-content.md)). Changes from the design below: screen
marks from `begin` are in v1 (tracked grid refs; prompt jumps stop at turn starts, and copy mode
`y`/`o`/`a` resolve a row to a turn or an OSC 133 block, whichever anchor is nearer). Turn history
is kept (32 turns per pane). Instead of a separate `QueryLastTurn` and an overview field,
`QueryCommandOutput` gained `source` and `CommandOutputRange` a `turn` meta. The side channel is
`SetTurn { Begin | End | Abort }`, so a hook can mark the turn start too. No turn → exit `1` (like
`--last-output`; `3` means "send refused").

**Why.** 7A.1 moves a shell command's output to an agent, because OSC 133 marks where a command starts
and ends. An agent's reply has no such marks, and its screen is TUI output (spinners, tool boxes, the
input box, hard wraps), so even exact boundaries would select the wrong text. Common hand-offs need
the reply itself: "review what agent A just proposed" (A → B), "save this plan", or a 7G.2 script
checking what a fake agent said.

**Approach: a small open standard in the `OSC 7501` family.** At the end of each turn the agent
emits its reply as clean text in-band: `OSC 7502` with `begin` / chunked Base64 `data` / `end`,
plus a `?` probe. The full draft spec is in
[protocols/agent-turn-protocol.md](../protocols/agent-turn-protocol.md). It's written so other
terminals and agents can implement it without iskra.
Until agents emit it natively, a hook shim feeds the same per-pane record over IPC.

**Design.**
- **Parser:** `iskra-vt/src/osc7502.rs`, a streaming scanner and validator like `osc7501.rs`. It
  emits `TerminalEvent::AgentTurn { Begin | Chunk | End | Abort }`. It runs in the same pass over PTY
  bytes as the 7501 scanner, not in a second loop. The 7502 parser owns no buffer: the reassembly
  buffer belongs to the pane and exists only while a turn is open. The probe reply is written
  before `ghostty_terminal_vt_write`, as for 7501. **Bench gate** (PTY read path).
- **Server state:** per-pane `turn: Option<TurnState>`, created on first use. It holds the open turn's
  `id`, next `seq` and buffer (capped at 1 MiB), plus `last: Option<LastTurn { text: Box<str>, app, prompt_preview,
  bytes, lines, truncated, finished_at }>`. `end` commits the turn and frees the buffer. Following the
  spec's trust rule, turns are accepted only while the pane has a live 7501 record with `app`. The
  record is dropped when the pane closes.
- **Wire (bump):** the pane overview gains `last_turn: Option<WireTurnMeta>` (no text).
  `ClientMsg::QueryLastTurn { pane } → ServerMsg::LastTurn { meta, text }`. A new
  `ClientMsg::SetLastTurn { pane, app, prompt_preview, text }` is the side channel for shims. Event
  `agent.turn_finished` goes into the shared event table and stays one branch when there are no
  subscribers.
- **Shim for agents that don't emit 7502 yet:** `iskra set-turn [--pane P] (--stdin |
  --from-claude-hook)` sends `SetLastTurn` over the socket. It never writes to `/dev/tty`, because
  bytes from a hook can land inside the TUI's own escape sequences (see the spec). `--from-claude-hook`
  reads the `Stop` hook JSON: `last_assistant_message` if present, otherwise the text blocks of the
  `assistant` entries after the last real `user` entry of `transcript_path`. It needs the **7B.0 JSON
  parser**. The 7A.2 plugin's `Stop` entry runs it after `agent-status.sh done`. It always exits 0 and
  stays silent outside iskra.
- **Send:** `iskra send <agent> --from-last-turn <pane>` and the palette action
  `Agent: Send Last Agent Reply` (bindable as `send_last_turn`) on the focused agent pane. Targets
  are resolved as in 7A.1, excluding the source pane. Payload:
  `Reply from pane %12 (claude-code, ~/wt/feat-x):` then the text, or above
  `send_inline_max_bytes` a 7A.1 context file in the **receiver's** `context_dir` (`…, 140 lines: @<path> `).
  Delivery uses `SendText { bracketed: true, refuse_if_waiting: true }`. The header always names the
  source, because the spec gives no authenticity.
- **Read side:** `iskra capture <pane> --last-turn [--json]`. With `iskra events --filter
  agent.turn_finished`, that's all an orchestrator needs (on a turn → capture → send).
- **Upstream:** once the spec settles, propose native emission to Claude Code / Codex (issue + a
  reference emitter in `contrib/`). Agents that emit natively make the shim unnecessary.

**ADR-0010** — *Agent replies travel in-band as content (`OSC 7502`), not as screen regions.*

**Not in v1.** Screen marks from `begin` for Copy Mode "jump to previous turn" (spec open question 2).
Turn history. Tool calls or the prompt in the payload.

**Tests.** Scanner: split across reads, 8-bit and BEL terminators, oversize sequence, bad Base64,
`seq` gap, new `begin` discarding an open turn, `abort`, 1 MiB truncation, invalid UTF-8 at `end`,
the probe reply ordered before DA1. Server: rejected when the pane has no 7501 `app`, replace on a new
turn, drop on pane close. Hook extraction fixtures: plain reply, reply after tool calls, several text
blocks, `last_assistant_message` present, a truncated last JSONL line. Payload header and file
threshold. `--from-last-turn` with no turn → exit `3`.

**Done when.** A scripted fake agent in a 7G.2 headless session emits a 7502 turn, and
`iskra capture --last-turn` prints it byte-for-byte. Claude Code (via the hook shim) in pane A finishes
a turn, and one palette action pastes its reply, with no TUI output, into the Codex pane B as a single
bracketed paste.

---

## 7B — Approvals as a protocol

**Why.** Approve currently types `1` into the agent TUI (`ReplyToWaiting`) and trusts the menu layout.
The sidebar shows the last screen lines, not *what* is being approved. Agents with hooks already know
the exact tool call, so we can ask a structured question and return a structured answer.

### 7B.0 Prerequisite: minimal JSON parser in `iskra-cli`

`crates/iskra-cli/src/json.rs` only formats. Add a small RFC 8259 parser (same zero-dependency stance as
the hand-written TOML parser in `iskra-config`). 7B, 7D.3 and 7E.1 all need to read hook / statusline
JSON from stdin without `jq`. Fuzz-ish tests: unicode escapes, deep nesting limit, big numbers.

### 7B.1 `iskra ask` request/response

**Wire** (reuses the `UiPromptId` routing pattern: id allocation, cancel when the caller disconnects):

```rust
ClientMsg::RequestApproval { pane: PaneId, request: WireApprovalRequest, wait: bool }
ServerMsg::ApprovalRequest  { id: ApprovalId, pane: PaneId, request: WireApprovalRequest } // → GUIs
ClientMsg::RespondApproval  { id: ApprovalId, decision: WireApprovalDecision }              // GUI →
ServerMsg::ApprovalResolved { id: ApprovalId, decision: WireApprovalDecision }              // → caller + GUIs

struct WireApprovalRequest { app: Option<String>, tool: String, summary: String, detail: WireApprovalDetail }
enum   WireApprovalDetail  { None, Command { command: String, cwd: Option<String> },
                             Diff { path: String, unified: String },
                             Questions { questions: Vec<WireQuestion> } }
struct WireQuestion { question: String, header: String, options: Vec<WireOption>, multi: bool }
struct WireOption   { label: String, description: Option<String> }
enum   WireApprovalDecision { Allow { remember: bool }, Deny { reason: Option<String> },
                              Answer { answers: Vec<(String, Vec<String>)> }, Defer }
```

`remember` asks the agent to keep the rule for its session (7B.2). `Answer` carries the chosen labels per
question text (7B.3).

**Server.**
- On request: store a `PendingApproval { pane, caller, request }`, and set a status child record `id=approval`
  (`blocked`, `kind=permission`, `title=tool`, `msg=summary`). The attention queue, tab pills and
  notifications then work unchanged. Forward `ApprovalRequest` to every attached GUI.
- First `RespondApproval` wins. Reply to the caller, broadcast `ApprovalResolved` so other GUIs
  dismiss, and clear the record.
- The caller disconnects (Ctrl-C, CLI `--timeout`, hook killed) → cancel, clear the record, broadcast
  `Defer`. **Timeouts live in the CLI**, so no server timer is needed.
- Events: `approval.requested`, `approval.resolved` (with `source = user|disconnect`).

**CLI.** `iskra ask --pane P --tool T --summary S [--command C | --diff-file F] [--timeout SEC] [--json]`,
plus `iskra ask --from-claude-hook`, which reads the hook JSON from stdin. That maps Bash → `Command`,
Edit/MultiEdit/Write → `Diff` (unified diff built from `old_string`/`new_string` or the new content),
AskUserQuestion → `Questions`, and anything else → `None` with truncated pretty-printed `tool_input`.
Prints the agent-specific hook output. `Defer`, a timeout or no attached GUI → empty output, so the agent
shows its own prompt as today.
- **Outside iskra, return at once.** The hook is global, so it also fires for agents running in other
  terminals. With `$ISKRA_PANE` unset or the socket unreachable, `iskra ask` exits 0 with no output
  before doing anything else.
- **Timeouts.** Claude Code's default hook timeout is 600 s. The CLI `--timeout` must stay below the
  hook's configured `timeout` so iskra defers before Claude Code kills the hook.

**GUI.**
- Sidebar approval card. It replaces the screen preview for a focused waiting row that has a pending
  approval: the tool, the command in monospace or the diff with `+`/`-` colouring (scrollable,
  truncated), and keys `y` allow, `a` allow and remember for the session, `n` deny (input for an optional
  reason), `d` defer to the TUI. For `Questions`: the option labels and descriptions, number keys pick,
  `Space` toggles for multi-select, and `Enter` steps to the next question.
- **Looking at the pane already → defer.** While the hook runs, the TUI shows no prompt. If the
  requesting pane is focused in a focused window, the GUI answers `Defer` at once (`[approvals]
  defer_when_focused = true`), so the native prompt appears where you're looking.
- Notifications: **Approve** sends `RespondApproval` when an approval is pending (keystroke injection
  stays the fallback for hook-less agents), plus a new **Deny** action.
- **Side benefit:** `PermissionRequest` fires when the decision is needed. The `Notification` hook's
  `permission_prompt` fires only after the prompt has waited about 6 s, so hooked agents reach `waiting`
  sooner.

### 7B.2 Remembered approvals use the agent's own rules

The `PermissionRequest` input carries `permission_suggestions`, Claude Code's own proposed rule (e.g.
`{type: "addRules", rules: [{toolName: "Bash", ruleContent: "cargo test:*"}], behavior: "allow"}`). The
sidebar's `a` key returns those suggestions as `updatedPermissions` with `destination: "session"`.
Claude Code's matcher then decides future calls, including how compound commands are split, and the rule
ends with the agent's session.

**No iskra `GrantStore` in v1.** A prefix glob over shell commands leaks through arguments that run code
(`git -c core.pager=…`, `find … -exec`, `cargo --config …`), which a control-syntax denylist can't catch.
Revisit only for an agent whose hooks can return decisions but that has no rule system of its own.

### 7B.3 Answering questions from the sidebar

A `PreToolUse` hook (matcher `AskUserQuestion`) can answer the question: it returns
`permissionDecision: "allow"` with `updatedInput` holding the original `questions` plus `answers` keyed by
question text. So questions use the same request/response as approvals. `iskra ask --from-claude-hook`
sends `Questions`, waits, and maps `Answer` to that output. `Defer` → no output → the TUI menu appears as
today. All questions of a multi-question call are answerable, and no keystroke numbering is involved.
**Verify the `answers` value format for multi-select before implementing.**

### 7B.4 Hook glue

`contrib/hooks/claude-approve.sh` → `exec iskra ask --from-claude-hook --timeout 590`, registered on
`PermissionRequest` (fires only when Claude Code needs a decision, so its own allowlist never round-trips
through iskra) and on `PreToolUse` with matcher `AskUserQuestion`. Both ship in the 7A.2 plugin's
`hooks.json`. Codex: same once its hooks can return decisions; until then the keystroke fallback stays.

The plugin's status hooks follow the corrected snippet in [workflows.md](../workflows.md):
`AGENT_APP=claude-code` on every hook, and `Notification` split by matcher into `permission_prompt` →
`waiting … permission` and `elicitation_dialog` → `waiting … question`, so `idle_prompt` no longer turns a
`done` agent into `waiting`.

**ADR-0007** — *Approvals are a request/response protocol; keystroke injection is the fallback.*

**Tests.** Wire roundtrips; first responder wins; caller disconnect → `Defer` + record cleared; instant
empty exit outside iskra; defer when the pane is focused; `--from-claude-hook` fixtures for Bash, Edit,
Write, AskUserQuestion (single, multi-question, multi-select) and unknown tools, including the
`updatedPermissions` echo of `permission_suggestions`.

**Done when.** A Claude Code Bash permission is approved from the sidebar card showing the exact command,
and the TUI never shows its own prompt. A denial reason reaches the agent. `a` stops the next matching
command from asking. An `AskUserQuestion` is answered from the sidebar. With the GUI closed, the hook
defers and the TUI prompt appears exactly as today.

---

## 7C — Annotations, queue, review

### 7C.1 Annotations primitive

A tiny generic key/value channel for external tools to decorate the sidebar (diffstat, CI, cost, CPU).
It's kept **separate from status** so it never affects attention ordering.

- `ClientMsg::SetAnnotation { target: Tab(TabId) | Pane(PaneId), key: String, value: Option<String>, level: Info|Warn|Error }`.
- Carried on the overview for its tab or pane. At most 8 keys per target and 64 chars per value
  (the server truncates). Event `annotation.changed`.
- CLI `iskra annotate <target> <key> <value> [--level warn] | --clear <key>`.
- GUI: right-aligned chips on the sidebar row's second line, coloured by level.
- In-band (OSC) variant deferred until remote transport needs it.

### 7C.2 Prompt queue

**Why.** You think of the next instruction while the agent is still working.

- Server-held `VecDeque<QueuedPrompt>` per pane, lazily allocated. `QueuePrompt { pane, text, submit }`,
  `ClearQueue { pane }`, `ListQueue { pane } → Queue { items }`; the pane overview gains `queued: u16`.
- Delivery happens on the status-change path (no polling). When the effective state enters
  `[agents] queue_deliver_on` (default `["done"]`), pop **one** item and send it via
  `SendText { bracketed: true }`, adding `\r` if `submit`. The next item waits for the next `done`.
  Never deliver into `waiting`.
- Delay `[agents] queue_deliver_delay_ms` (default 250) via a one-shot timer armed only while a delivery
  is pending, in case the TUI's input box isn't ready the instant the `Stop` hook fires (measure; see
  open questions).
- Pane exit drops the queue. Events `prompt.queued`, `prompt.delivered`, `prompt.dropped`.
- CLI `iskra send --queue <target> TEXT`, `iskra queue <target> [--json]`, `iskra queue clear <target>`.
- GUI: `q` on a sidebar agent row → input modal ("Queue prompt for feat-auth"); the row shows `⏵2`;
  `Q` opens a picker to view or remove queued items.

### 7C.3 Review popup + `iskra wt review`

- `iskra wt review [<name>]` (`wt.rs`): resolve the worktree from the name or `git rev-parse --show-toplevel`
  of the cwd, take `base = merge-base(HEAD, [worktree] base_branch)`, and run
  `[worktree] review_command` with `{base}`, `{branch}` and `{path}` substituted. The default is
  `["git", "diff", "{base}"]`; Neovim users set e.g. `["nvim", "-c", "DiffviewOpen {base}"]`. On exit,
  `iskra pick`: **Merge** (configured strategy) / **Open tab** / **Keep** / **Remove**, then the
  matching `wt` verb.
- GUI action `review_agent` (`Ctrl+b d`, palette `Agent: Review Changes`): on the focused sidebar row or
  the current tab, sends the existing `OpenPopup { cwd: <agent pane cwd>, command: ["iskra","wt","review"] }`
  at 90×90 %. All git IO happens inside the popup's process. No wire change.

### 7C.4 Live diffstat (and CI) watcher

`iskra wt watch`, a long-running CLI (optional `contrib/systemd/iskra-wt-watch.service`):
- Subscribes to `status.changed`, `pane.command_finished`, `tab.created`/`tab.closed`; maps tab →
  worktree via the pane's cwd.
- Recomputes `git diff --shortstat {base}` plus the untracked-file count, debounced to at most once per
  5 s per worktree and always on `done`. Pushes `annotate --tab <t> diff "+120 −30 · 5f"`.
- Optional `ci` annotation from `gh pr checks` on `done` / every 60 s while a PR exists, with the level
  set from the result.
- No inotify: the event stream plus a slow interval while `working` is enough.

**Done when (7C).** Queue two prompts while an agent works; they're delivered one per `done`.
`Ctrl+b d` on a done agent opens its diff; picking **Merge** runs `wt merge` and closes the tab. The
sidebar shows a live diffstat chip per worktree.

---

## 7D — Babysitting signals

### 7D.1 Stall (and loop) detection

**Status:** done (v29) without the hook-less `heuristic_apps` path and the loop hint. As built, the
stall flag lives on the effective `WireAgentStatus` rather than the pane overview, so status,
attention, waits and events all carry it; `state` stays `working`. It is named `quiet_since_ms` and
holds the time of the last report, not the moment the timer fired, so `stalled 12m` and the AGE
column count from it. `iskra wait --stalled` / `--status stalled` were added.

- Signal = **time since the last status report**, not output silence. Claude Code redraws its spinner
  and elapsed time continuously, so output silence would never fire for it. Hooks re-report `working`
  on every tool call, so "no tool call for 10 minutes" is the real stall.
- `status.rs` `apply` already reads the clock and keeps `state_since_ms`. Add `last_report_ms`.
- On entering `working`, arm a one-shot timer for `last_report + [agents] stall_after` (default `10m`).
  On firing, if the deadline has moved, re-arm; otherwise set `stalled_since_ms` on the pane overview and
  emit `status.stalled`. The next report clears it. No global tick.
- Hook-less panes whose foreground process is in `[agents] heuristic_apps`: same mechanism using
  last-output time (reuse the read path's existing timestamp; add no new clock read).
- Attention order becomes `waiting > error > stalled > done`. GUI badge `◌ stalled 12m`.
- *Experimental* loop hint: the same status `msg` (tool + args) N times in a row → `status.looping`.
  This needs only a hash and a counter per pane.

### 7D.2 "While you were away" digest (GUI only)

- The GUI already subscribes to `status.changed`/`pane.exited` (`notify.rs`) and knows window focus.
  Buffer transitions while unfocused. On refocus after `[digest] min_away` (default `5m`) with at least
  one transition, show a non-modal card, e.g. `A finished 14m ago · B waiting 6m · pane 7 exited 101`.
  Number keys or `Ctrl+b a` jump; it auto-dismisses after 15 s.
- No server ring buffer for now: making the server retain events without subscribers would amend the
  ADR-0005 zero-cost rule. Revisit if a digest across GUI restarts is wanted.

### 7D.3 Cost / context meter

`iskra annotate --from-claude-statusline` (uses the 7B.0 parser) is wired through
`contrib/statusline/iskra-statusline.sh`. It reads Claude Code's statusline JSON, prints the normal
statusline (or execs `$ISKRA_STATUSLINE_NEXT`), and annotates `cost` (`cost.total_cost_usd`) /
`ctx` (`context_window.used_percentage`, which is `null` early in a session and counts input tokens only)
**only when the values change** (last values cached in `$XDG_RUNTIME_DIR/iskra/`). The `ctx` level is
`warn` at `[agents] context_warn_pct` (default 80).

---

## 7E — Editor follow

### 7E.1 Neovim follow mode

**Status: done** (`PROTOCOL_VERSION = 27`, usage in [workflows.md](../workflows.md) §5).

- Shared zero-dependency crate `iskra-nvim` holds msgpack-rpc encoding, `/proc` socket discovery,
  `SO_PEERCRED` verification, path resolution, `open_file`, and `reveal_file`, shared by
  `iskra-server` (existing `OpenInEditor`) and `iskra-cli`.
- `ClientMsg::FindEditor { pane } → ServerMsg::EditorCandidates { ... }`: the server only returns
  in-memory same-tab pane PIDs and source cwd metadata. **The CLI does all `/proc`, socket discovery,
  and socket IO**, so high-frequency follow events never touch the server loop.
- `iskra editor reveal <path>[:line] [--line N] [--end-line M] [--flash] [--no-flash] [--force]` and
  `--from-claude-hook`, which reads `tool_input.file_path` and locates the changed line range of
  `new_string` (for `Edit`/`MultiEdit`), leading lines (for `Write`), or `offset` (for `Read`). The
  Lua it sends `:checktime`s the buffer if loaded and unmodified. If `vim.g.iskra_follow` is enabled
  (and Neovim is in Normal mode), it updates a non-floating normal window via `nvim_win_call`, jumps
  to the changed range, and flashes it (`IskraFollowFlash`, default 1.5 s). It never changes iskra
  pane focus.
- `contrib/claude-plugin/hooks/agent-follow.sh` (`PostToolUse`, matcher `Edit|MultiEdit|Write`) and
  `contrib/nvim/iskra-follow.lua` (`:IskraFollow` toggle, `IskraFollowFlash` highlight).

### 7E.2 `iskra mcp` — deferred

Not planned for now. Every agent that runs in an iskra pane has a shell, and the skill (7A.2) plus
`--json` covers what the proposed MCP tools (`list_panes`, `capture`, `wait_status`, `wait_command`,
`ask_user`, opt-in `send`) would do:

- **Read-only by default protects nothing while the agent has a shell.** It can run `iskra send`
  directly. Read-only agents need agent-side permission rules (e.g. denying `Bash(iskra send:*)`) or
  server-side enforcement, and both apply whether the agent uses the CLI or MCP.
- **A second surface costs upkeep.** MCP protocol revisions, tool schemas, and keeping CLI, skill and MCP
  in sync on every renamed flag.
- Long waits don't decide it either way: Claude Code doesn't cap MCP tool calls by default, and `iskra
  wait` can run as a background Bash command.

**Revisit when** an agent can't use the CLI, i.e. one without a shell (desktop or IDE chat clients).
Claude Code's built-in Bash sandbox isn't such a case: it can block the socket, but
`sandbox.excludedCommands` fixes that (7A.2). Keeping CLI verbs as functions that return structs (which
`--json` needs anyway) keeps a later adapter thin.

---

## 7F — Many agents on one machine

### 7F.1 Per-worktree env and ports

Low priority: build it when parallel dev servers or databases actually collide. CLI-only first, no
wire change.

- `iskra wt add` allocates a port block (`[worktree] port_range_start = 20000`, `port_block = 10`).
  It's recorded in `<git-common-dir>/iskra-worktrees` and guarded by an `O_EXCL` lock file, so
  concurrent `wt add`s don't collide. Reserved isn't free: `wt add` probe-binds the block's first port
  and skips blocks in use.
- `iskra wt env [<name>]` prints `export` lines for `ISKRA_WT`, `ISKRA_WT_PORT_BASE` and the templated
  `[worktree.env]` entries (`PORT = "{port_base}"`, `DATABASE_URL = "postgres:///app_{name}"`). With
  direnv (`.envrc`: `eval "$(iskra wt env)"`), every process in the worktree gets the values (shells,
  editors, terminals outside iskra), not just iskra panes.
- `post_create` hooks run with the same variables set, so a hook can `createdb "app_$ISKRA_WT"`.
  `wt remove` releases the block, and `wt list` shows the ports.
- Step 2, only if needed: layout panes that run a command directly don't load direnv. Either wrap the
  command (`["direnv", "exec", ".", "claude"]`) or add `env: Vec<(String, String)>` to `NewTab`,
  `SplitPane` and layout pane specs (wire bump).

### 7F.2 Sandbox per layout pane

**Why.** Wrapping a pane yourself already works (`command = ["nono", "run", "--profile", "dev", "--",
"claude"]`). iskra adds only what it can do because it owns the pane's argv: keep its own integration
working inside the sandbox and show which panes are sandboxed.

- `[sandbox] wrapper = ["nono", "run", "--profile", "{profile}", "--"]` (tool-agnostic), with
  `sandbox = "<profile>"` on layout panes and `[worktree] default_sandbox`. Placeholders: `{profile}`,
  `{socket}` (the server socket, as in `$ISKRA_SOCKET`), `{worktree}` (the pane's cwd). If hooks can't
  reach the socket under a typical profile (open question 4), the default wrapper gains `--allow {socket}`.
  Without that, `set-status` and `ask` fail inside the sandbox and attention breaks with no error.
- `spawn_pane` substitutes the placeholders and prepends the wrapper argv (pure argv manipulation, no IO).
  The pane overview gains `sandbox: Option<String>` (the profile), shown as a lock badge. It is set only
  when iskra applied the wrapper; self-wrapped commands aren't detected.
- **No iskra-side auto-allow.** Looser approvals in sandboxed panes belong in the agent's own permission
  settings, passed in the layout command (e.g. a `--settings` file with allow rules). That works without
  iskra in the approval path.
- **Denials are not attention items.** nono enforces Landlock before the process starts. A denied call
  fails with `EACCES`, there is nothing to approve in place, and the fix is a restart with more access
  (`--read`/`--write`/`--allow PATH`, as suggested by `nono why`). The agent reports the denial and stops,
  so the Stop hook already puts the pane in the attention queue. A `blocked` record would be unresolvable
  from the sidebar and overwritten by the next `working` report. Landlock doesn't notify userspace
  (audit logs need audit privileges), so iskra doesn't try to observe denials.
- *Later, not in 7F:* **restart with access**, a sidebar action that respawns the pane with the extra
  flag appended to the wrapper and the agent's resume command (`claude --continue`). It needs a respawn
  primitive and a way for the agent to hand over the suggested flag.

**Tests.** Placeholder substitution and argv prepend; `sandbox` set only for iskra-applied wrappers;
`iskra set-status` and `iskra ask` from inside a nono-wrapped pane reach the server (integration, skipped
when nono is absent).

**Done when.** A layout pane with `sandbox = "dev"` starts under nono and shows the lock badge, and its
hooks still report status and approvals.

### 7F.3 Focus-aware CPU weight

- With `[resources] cgroups = true`, `spawn_pane` wraps the argv as
  `systemd-run --user --scope --quiet --slice=iskra-t<tab>.slice --unit=iskra-p<pane> -- <cmd>`.
  `systemd-run` runs in the forked child, so the server never waits on D-Bus. If `systemd-run` is
  missing, iskra spawns unwrapped and logs a single warning.
- `iskra resources` is a long-running helper. It subscribes to `tab.selected`/`client.attached`/`tab.created`
  and writes `cpu.weight` directly in the delegated user cgroup tree. The focused tab gets
  `focused_weight` (1000) and the others `background_weight` (100). `memory.high` per tab is optional.
- Every 5 s it reads `cpu.stat`/`memory.current` and sets `cpu`/`mem` annotations (level from thresholds).
- Edge case: `SwapPane` across tabs leaves the slice stale. The helper moves the pane's pids by writing
  `cgroup.procs` inside the delegated subtree.

### 7F.4 Parked agents + peek

- `Tab.parked: bool`. A parked tab is hidden from tab pills, listed under "Parked" in the sidebar,
  keeps its last PTY size and costs no frames. `iskra wt add --parked`, `iskra park|unpark <tab>`,
  `Ctrl+b P`.
- **Peek** shows a parked tab's active pane in the current session's floating layer without moving it
  out of its tree. The PTY is resized to the popup rect and restored on unpeek. Unpeek happens on `Esc`,
  or 1 s after the state leaves `waiting`. `Ctrl+b a` and notification **Show** peek instead of
  switching tabs when the target is parked. Auto-peek is opt-in (`[parked] auto_peek`) and suppressed
  within 2 s of your last keystroke.
- **ADR-0008** amends ADR-0004: a pane stays in exactly one split tree, and the floating layer may
  additionally hold a *peek reference* to a foreign pane.

---

## 7G — Headless harness, recording

### 7G.1 Turn recording and replay (exploratory)

- Opt-in per pane: `iskra record start|stop <pane>` or `[recording] apps = ["claude-code"]`.
- Server: if the pane has a recorder, append `(t_ms, bytes)` (bytes already in hand, read-path
  timestamp reused) to a bounded buffer. A non-blocking pipe, registered for writability in `calloop`,
  feeds a child `iskra record-sink <path>`. Above `[recording] buffer_max` (4 MiB) the server drops
  data and writes a gap marker, so it never blocks on disk and adds no threads. Recording off = one
  `Option` branch.
- The sink writes asciicast v2: `o` output, `r` resize, and `m` markers for status changes and prompts.
  Files are 0600 under `$XDG_STATE_HOME/iskra/recordings`, `[recording] keep = "7d"`. Recordings contain
  everything the agent printed; this is documented.
- Replay: any asciicast player works. `iskra replay <file> [--from-marker N]` plays in a popup
  (`Ctrl+b R` on a pane) with pause/seek and marker jumps.
- **ADR-0009** — the out-of-process recording sink. Bench gate with recording off (within noise) and
  on (reported).

### 7G.2 Headless TUI test harness

**Status: done** (`PROTOCOL_VERSION = 19`, usage in [workflows.md](../workflows.md) §3.6). `capture --ansi`
is still open (question 8).

**Why.** An expect-style loop with the same VT parser the user sees (kitty keyboard protocol, graphics),
without tmux. Users: agents developing TUIs, and iskra's own end-to-end tests (`contrib/` scripts, CLI
flows, and a scripted fake agent for 7B/7C). It doesn't cover the GUI.

Already there: `send-keys` (named keys), `send`, `capture`, `kill-session`. Missing: a sized client-less
session running a command, and waiting on screen content.

- `ClientMsg::NewSession { name, cols, rows, cwd, command, hidden }` → `iskra new-session <name>
  [--size 100x30] [--cwd D] [--hidden] -- <cmd>`. The server's `Attach { create_if_missing }` path can
  already create a session at a given size, but the CLI never uses it and it only spawns the default
  shell. **Wire bump.**
- An explicit `--size` is pinned: an attaching GUI doesn't resize the session.
- `hidden` sessions are left out of the GUI sidebar, the attention queue and notifications, so test runs
  don't page you. CLI target resolution still sees them. Scripts clean up with
  `trap 'iskra kill-session t' EXIT`.
- `iskra wait <target> --screen-contains TEXT [--stable MS] [--timeout SEC]`. Implemented in the CLI as
  a 50 ms `CapturePane` loop (polling is acceptable for a test harness and keeps the server untouched).
  Substring matching only; the CLI stays dependency-free. Add a regex flag only if substring plus
  `--stable` proves too weak.
- `iskra capture --ansi` (SGR-preserving) for style assertions, if the `libghostty-vt` formatter can
  emit VT (open question).

**Done when.** A script starts `--hidden` session `t` with `--size 100x30 -- htop`, waits for a header
string, sends `F6` and `Esc`, captures the screen and kills the session. Nothing appears in the sidebar
while this happens.

---

## Out of scope

- Bundling an LLM or summarizer into iskra (summaries arrive from agents via OSC 7501 `msg`).
- OSC 7577 program resume (still deliberately skipped, see [primitives.md](../primitives.md)).
- Remote / SSH transport (its own roadmap item).
- Persisting queues or annotations across server restarts.

## Open questions

1. Claude Code hooks, settled from the docs: `PermissionRequest` exists (input `tool_name`, `tool_input`,
   `permission_suggestions`; output `hookSpecificOutput.decision` with `behavior`, `updatedPermissions`,
   `message`, `interrupt`), `PreToolUse` can answer `AskUserQuestion` via `updatedInput.answers`, and the
   statusline fields are as in 7D.3. **Still to test by hand before 7B:** (a) does empty output with
   exit 0 from `PermissionRequest` fall through to the TUI prompt (the `Defer` path depends on it);
   (b) what happens when the hook times out; (c) does `PermissionRequest` also fire for
   `AskUserQuestion`; (d) the `answers` format for multi-select.
2. Can `libghostty-vt` expose the OSC 133 command-line (input zone) text for the 7A.1 header?
3. Queue delivery timing: is Claude Code's input box ready when `Stop` fires, or is the 250 ms delay needed?
4. Can hooks inside a nono-wrapped pane reach the iskra socket on the default profiles, or must the
   wrapper grant `{socket}` (7F.2)?
5. Do annotations need an in-band OSC form before remote transport lands?
6. Key choices (`a` in Copy Mode; `y`/`a`/`n`/`d` on the approval card; `q`/`Q` on sidebar rows;
   `Ctrl+b d`/`P`/`R`): check for clashes. **Found (2026-11-30):** `Ctrl+b d` is already Detach and
   `Ctrl+b P` is already TogglePopup (`iskra-gui/src/keys.rs` `match_leader_action`); `R` is free. Pick
   new keys for 7C.3 and 7F.4. Slice 8 reserves `F`/`W`/`V`/`X`.
7. Peek: should auto-peek ever be the default?
8. Can the `libghostty-vt` formatter emit SGR-preserving VT for `capture --ansi` (7G.2)?
9. Settled: Claude Code's built-in Bash sandbox can block Unix sockets on Linux; hooks and MCP servers
   run outside it. The skill documents `sandbox.excludedCommands: ["iskra"]` (7A.2). Confirm on this
   machine that it lets an agent's `iskra capture` through.
10. 7A.3: does the installed Claude Code put `last_assistant_message` in the `Stop` hook input? Check
    with a hook that dumps its stdin. Also confirm the transcript is fully flushed when `Stop` fires.
    If it isn't, retry the read once after a short delay.
