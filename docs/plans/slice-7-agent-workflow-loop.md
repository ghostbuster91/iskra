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
| **7A** | Context in: send block to agent, `iskra` agent skill | yes (small) | — | — |
| **7B** | Approvals as a protocol: `iskra ask`, grants, question labels | yes | 0007 | 7B.0 JSON parser |
| **7C** | Annotations, prompt queue, review popup, diffstat watcher | yes | — | — |
| **7D** | Babysitting signals: stalls, away digest, cost/context meter | yes | — | 7C.1, 7B.0 |
| **7E** | Neovim follow mode, `iskra mcp` | yes | — | 7B.0 |
| **7F** | Many agents per machine: env/ports, sandbox, CPU weight, parked agents | yes | 0008 | 7C.1 |
| **7G** | Exploratory: turn recording/replay, headless TUI harness | yes | 0009 | — |

Recommended order: **7A → 7B → 7C**, which together cover the whole answer/queue/review/merge loop.
7D–7G can be picked independently afterwards.

---

## 7A — Context in

### 7A.1 Send a command block to the agent

**Why.** The most common hand-off is "this test failed, fix it". Today that means select → copy → switch
pane → paste. iskra already knows OSC 133 output blocks (`ClientMsg::QueryCommandOutput { yank: true }`
→ `ServerMsg::CommandOutputRange { text }`) and exit codes (`pane.command_finished`).

**Design (GUI-driven, server unchanged except one flag).**
- Triggers:
  - Copy Mode key (proposed `a`; confirm no clash in `copymode.rs`) — sends the OSC 133 block under the cursor.
  - Palette action `Agent: Send Last Command Output` — the last block of the focused pane.
  - New hint action `SEND` in the `YANK → PASTE → OPEN → SELECT` cycle (`flash.rs` `HintAction`) —
    sends the hinted path/URL/SHA.
- Target resolution (same-tab rule, like `OpenInEditor`): the pane in the same tab whose status has an
  `app=` and isn't the source pane; several → most recently focused; none → native picker over all agent
  panes (`iskra pick` machinery).
- Payload: a header line (`Output of pane %12 (~/workspace/iskra), exit 101:`) followed by the text. Above
  `[agents] send_inline_max_bytes` (default 16 KiB) the **GUI** writes
  `$XDG_RUNTIME_DIR/iskra/context/<pane>-<unix_ms>.txt` (mode 0600) and sends `@<path>` plus the header.
  No trailing Enter, so you can type the instruction yourself.
- Delivery: extend `ClientMsg::SendText` with `bracketed: bool` (paste-encode using the target's
  bracketed-paste mode) and keep `refuse_if_waiting: true`. That makes the waiting check race-free on
  the server. **Wire bump.**
- CLI parity: `iskra send <agent> --from-last-output <pane>`; document the existing composition
  `iskra capture --last-output X | iskra send <agent> -f /dev/stdin`.

**Tests.** Target resolution (same tab, several candidates, none); header and file fallback threshold;
`SendText { bracketed }` encoding with and without DEC 2004; refusal while `waiting`.

**Done when.** A failing `cargo test` in a shell pane reaches the Claude Code pane in the same tab with one
key, as a single bracketed paste, and is refused while that agent shows a permission prompt.

### 7A.2 Ship an `iskra` agent skill

**Why.** Agents only use what they know about. Rex ships `rex skill setup`; we have richer CLI verbs
(`wt`, `wait`, `capture --last-output`, `send --until`, `input`/`pick`, `set-status`) and no agent-facing docs.

**Design.**
- `contrib/skills/iskra/SKILL.md`: detection (`$ISKRA_PANE`), target syntax, observe (`status`,
  `attention`, `capture`, `events`), act (`send --until`, `wait`, `wt add --headless`), ask the human
  (`input`/`pick`), report (`set-status`), exit codes (`0`/`3`/`7`/`124`).
- `iskra skill install [--dir DIR]` writes the file, which is embedded in the binary with `include_str!`
  so its version always matches the CLI. Default dir: `~/.claude/skills/iskra/`.
- **Doc-drift test:** a CLI unit test extracts every `iskra …` example from `SKILL.md` and runs it
  through the argument parser in dry-parse mode, so a renamed flag fails CI.

**Done when.** `iskra skill install` produces a skill that Claude Code loads, and the drift test is green.

---

## 7B — Approvals as a protocol

**Why.** Approve currently types `1` into the agent TUI (`ReplyToWaiting`) and trusts the menu layout.
The sidebar shows the last screen lines, not *what* is being approved. Agents with hooks already know
the exact tool call, so we can ask a structured question and return a structured answer.

### 7B.0 Prerequisite: minimal JSON parser in `iskra-cli`

`crates/iskra-cli/src/json.rs` only formats. Add a small RFC 8259 parser (same zero-dependency stance as
the hand-written TOML parser in `iskra-config`). 7B, 7D.3 and 7E all need to read hook / statusline /
MCP JSON from stdin without `jq`. Fuzz-ish tests: unicode escapes, deep nesting limit, big numbers.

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
                             Question { question: String, options: Vec<String> } }
enum   WireApprovalDecision { Allow { grant: Option<WireGrant> }, Deny { reason: Option<String> }, Defer }
struct WireGrant { pattern: String, ttl_secs: u32 }
```

**Server.**
- On request: check grants (7B.2) first and allow immediately if one matches. Otherwise store a
  `PendingApproval { pane, caller, request }`, and set a status child record `id=approval`
  (`blocked`, `kind=permission`, `title=tool`, `msg=summary`). The attention queue, tab pills and
  notifications then work unchanged. Forward `ApprovalRequest` to every attached GUI.
- First `RespondApproval` wins. Reply to the caller, broadcast `ApprovalResolved` so other GUIs
  dismiss, and clear the record.
- The caller disconnects (Ctrl-C, CLI `--timeout`, hook killed) → cancel, clear the record, broadcast
  `Defer`. **Timeouts live in the CLI**, so no server timer is needed.
- Events: `approval.requested`, `approval.resolved` (with `source = user|grant|disconnect`).

**CLI.** `iskra ask --pane P --tool T --summary S [--command C | --diff-file F] [--timeout SEC] [--json]`,
plus `iskra ask --from-claude-hook`, which reads the hook JSON from stdin. That maps Bash → `Command`,
Edit/MultiEdit/Write → `Diff` (unified diff built from `old_string`/`new_string` or the new content) and
anything else → `None` with truncated pretty-printed `tool_input`. Prints the agent-specific hook
output. `Defer`, a timeout or no attached GUI → empty output, so the agent shows its own prompt as today.

**GUI.**
- Sidebar approval card. It replaces the screen preview for a focused waiting row that has a pending
  approval: the tool, the command in monospace or the diff with `+`/`-` colouring (scrollable,
  truncated), and keys `y` allow, `n` deny (input for an optional reason), `g` allow + grant (input
  prefilled with the suggested pattern), `d` defer to the TUI.
- Notifications: **Approve** sends `RespondApproval` when an approval is pending (keystroke injection
  stays the fallback for hook-less agents), plus a new **Deny** action.

### 7B.2 Time-limited grants

- Server `GrantStore` per **tab** (a tab is effectively one worktree): `{ app, tool, pattern, expires_at_ms }`.
  Glob matcher with `*` only, so no regex dependency. Bash matches against the command, Diff against the
  path. Expiry is checked lazily on lookup; no timer.
- **Safety:** a grant never matches a command containing shell control syntax
  (`;` `&&` `||` `|` `` ` `` `$(` `>` `<` or a newline). Otherwise `cargo test *` would match
  `cargo test; rm -rf ~`. Compound commands always ask.
- Suggested pattern: Bash → first two words + ` *`; Diff → parent directory + `/*`.
  TTL default `[approvals] grant_ttl = "30m"`.
- `iskra grants [--tab T] [--json]`, `iskra grants revoke <id|--all>`. Grants are in memory and die with
  the server, deliberately.

### 7B.3 Real labels for questions

Hooks can allow or deny a tool call but can't answer an `AskUserQuestion`. So the hook calls
`iskra ask --from-claude-hook` with `wait: false`, which stores the `Question` detail on the pane and
returns `Defer` immediately. The TUI shows its menu as usual, and the sidebar and notification show the
option **labels** mapped to `1..N` (sent via the existing `ReplyToWaiting`). Cleared when the status
leaves `waiting`. Only the first question of a multi-question call is labelled; verify that the
numbering matches the TUI.

### 7B.4 Hook glue

`contrib/hooks/claude-approve.sh` → `exec iskra ask --from-claude-hook --timeout 600`, registered on the
hook that fires only when Claude Code would itself prompt (`PermissionRequest` if available, else
`PreToolUse` with a matcher). That way Claude Code's own allowlist never round-trips through iskra.
**Verify event names and output schema against the current Claude Code hooks docs before implementing.**
Codex: same once its hooks can return decisions; until then the keystroke fallback stays.

**ADR-0007** — *Approvals are a request/response protocol; keystroke injection is the fallback.*

**Tests.** Wire roundtrips; first responder wins; caller disconnect → `Defer` + record cleared; grant
match, expiry and the control-syntax rejection table; `--from-claude-hook` fixtures for Bash, Edit,
Write, AskUserQuestion and unknown tools.

**Done when.** A Claude Code Bash permission is approved from the sidebar card showing the exact command,
and the TUI never shows its own prompt. A denial reason reaches the agent. A grant auto-approves the next
matching simple command but not a compound one. With the GUI closed, the hook defers and the TUI prompt
appears exactly as today.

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
statusline (or execs `$ISKRA_STATUSLINE_NEXT`), and annotates `cost` / `ctx` **only when the values
change** (last values cached in `$XDG_RUNTIME_DIR/iskra/`). The `ctx` level is `warn` at
`[agents] context_warn_pct` (default 80). **Verify the statusline JSON field names first.**

---

## 7E — Editor follow & MCP

### 7E.1 Neovim follow mode

- Move the hand-rolled msgpack encoding and socket discovery out of `iskra-server/src/nvim.rs` into a
  tiny zero-dependency crate `iskra-nvim`, shared by the server (existing `OpenInEditor`) and the CLI.
- New `ClientMsg::FindEditor { pane } → ServerMsg::EditorSocket { pane, socket }`: the server only does
  the same-tab `/proc` lookup. **The CLI does the socket IO**, so high-frequency follow events never
  touch the server loop.
- `iskra editor reveal <path> [--line N] [--flash]` and `--from-claude-hook`, which reads
  `tool_input.file_path` and locates the first line of `new_string` in the file. The Lua it sends
  `checktime`s the buffer if loaded. If `vim.g.iskra_follow` is set, it also opens the file in a
  non-floating window, jumps there and flashes the changed range for about 1.5 s. It never changes
  iskra pane focus.
- `contrib/hooks/claude-follow.sh` (PostToolUse, matcher `Edit|MultiEdit|Write`) and
  `contrib/nvim/iskra-follow.lua` (`:IskraFollow` toggle, `IskraFollowFlash` highlight).

### 7E.2 `iskra mcp`

- A stdio JSON-RPC 2.0 MCP server in `iskra-cli`. Each tool calls the **same functions** as the CLI
  verbs (no shelling out):
  `list_panes`, `capture {target, lines?, last_output?}`, `wait_status {target, states, timeout}`,
  `wait_command {target, timeout}` (`pane.command_finished --count 1`),
  `ask_user {title, options?, multi?}` (`RequestUiPrompt`),
  `send {target, text}`, which is registered only with `--allow-send`, refuses `waiting` panes and refuses
  the caller's own `$ISKRA_PANE`.
- Long waits are capped (`--max-wait`, default 300 s) and return a "timed out" result rather than an error.
- Pin the MCP protocol revision current at implementation time. Document a `.mcp.json` snippet next to
  the skill (7A.2): the skill teaches the CLI, MCP gives typed tools.

---

## 7F — Many agents on one machine

### 7F.1 Per-worktree env and ports

- Add `env: Vec<(String, String)>` to `NewTab`, `SplitPane` and layout pane specs (wire bump).
- `iskra wt add` allocates a port block (`[worktree] port_range_start = 20000`, `port_block = 10`).
  It's recorded in `<git-common-dir>/iskra-worktrees` and guarded by an `O_EXCL` lock file, so
  concurrent `wt add`s don't collide.
- It injects `ISKRA_WT`, `ISKRA_WT_PORT_BASE` and templated `[worktree.env]` entries
  (`PORT = "{port_base}"`, `DATABASE_URL = "postgres:///app_{name}"`). `wt remove` releases the block,
  and `wt list` shows the ports.

### 7F.2 Sandbox per layout pane

- `[sandbox] wrapper = ["nono", "run", "--profile", "{profile}", "--"]` (tool-agnostic), with
  `sandbox = "<profile>"` on layout panes and `[worktree] default_sandbox`.
- `spawn_pane` prepends the wrapper argv (pure argv manipulation, no IO). The pane overview gains
  `sandbox: Option<String>`, shown as a lock badge.
- Denials as attention items depend on the sandbox tool being able to report them. If it can run a
  command on denial, map it to `iskra set-status blocked --kind permission --id sandbox --message "denied: …"`.
  (Open question.)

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

## 7G — Exploratory

### 7G.1 Turn recording and replay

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

- `iskra new-session <name> --headless --size 100x30 -- <cmd>`: an explicit size for client-less
  sessions that attaching GUIs don't override.
- `iskra wait <target> --screen-contains TEXT [--stable MS] [--timeout SEC]`. Implemented in the CLI as
  a 50 ms `CapturePane` loop (polling is acceptable for a test harness and keeps the server untouched).
  Substring matching only; the CLI stays dependency-free.
- `iskra capture --ansi` (SGR-preserving) for style assertions, if the `libghostty-vt` formatter can
  emit VT (open question).
- Users: agents developing TUIs, and iskra's own integration tests for `contrib/` scripts.

---

## Out of scope

- Bundling an LLM or summarizer into iskra (summaries arrive from agents via OSC 7501 `msg`).
- OSC 7577 program resume (still deliberately skipped, see [primitives.md](../primitives.md)).
- Remote / SSH transport (its own roadmap item).
- Persisting queues, grants or annotations across server restarts.

## Open questions

1. Claude Code hooks: `PermissionRequest` vs `PreToolUse`, decision output schema, `AskUserQuestion`
   input shape, statusline JSON fields. Verify against current docs before 7B and 7D.3.
2. Can `libghostty-vt` expose the OSC 133 command-line (input zone) text for the 7A.1 header?
3. Queue delivery timing: is Claude Code's input box ready when `Stop` fires, or is the 250 ms delay needed?
4. Can nono (or the configured sandbox) report denials to a command (7F.2)?
5. Do annotations need an in-band OSC form before remote transport lands?
6. Key choices (`a` in Copy Mode; `q`/`Q`/`g`/`d` on sidebar rows; `Ctrl+b d`/`P`/`R`): check for clashes.
7. Peek: should auto-peek ever be the default?
8. Can the `libghostty-vt` formatter emit SGR-preserving VT for `capture --ansi` (7G.2)?
