---
name: supervise
description: Supervise another coding agent running in an iskra pane until its task is done — wake on its status changes, judge its progress against the goal, nudge it once when it stops short or stalls, and hand anything that needs judgment to the user. A supervisor/worker loop (in the spirit of laiso/tj-loop) built on iskra's event-driven waits.
disable-model-invocation: true
allowed-tools: Read, Bash, Glob, Grep
---

**Arguments:** `$ARGUMENTS`

Forms:

- `<target> [goal…]`: supervise the agent in an existing pane (`42`, `%42`, a tab name, or
  `session:tab`). Without a goal, infer the task from its recent reply (`iskra capture <target> --last-turn`
  and its screen) and confirm it with the user in one line before you start.
- `--wt <branch> <task…>`: start a new agent on `<task>` in a new worktree, then supervise it.
- `--max-nudges N`: how many times you may send the worker an instruction in total (default 3).

You are the **supervisor**. The other agent, the **worker**, does the work and keeps its own
context. You don't do its work, edit its files, or answer prompts meant for the user. You decide,
each time it changes state, whether it is progressing, finished, stuck, or needs a human, and you
act on that with at most one short message.

## Setup

You need the `iskra` CLI and its socket: `$ISKRA_PANE` is set inside an iskra pane, or
`$ISKRA_SOCKET` points at a server (also through `iskra remote <host> --detach`). If `iskra` calls
fail with a socket or permission error, the Bash sandbox is blocking Unix sockets: ask the user to
add `"iskra"` to `sandbox.excludedCommands`.

Resolve the worker to one pane id before the loop and use that id from then on:

```bash
iskra status 42 --json                          # existing pane: check it has an agent object
iskra wt add feat/parser -b -p "Implement the parser in docs/parser.md" --json   # --wt: prints tab and pane
iskra status feat-parser --json                 # the worktree's tab; its agent pane once it reports
```

If the target resolves to several agent panes (exit code 4) or none, ask the user which one with
`iskra pick`. If `$ISKRA_PANE` is set, show what you're doing in iskra's sidebar, and update it
on every decision:

```bash
iskra set-status working --id supervise --message "supervising %42: 0/3 nudges"
```

## The loop

Every Bash call that waits needs the Bash tool's `timeout` set to 600000, and an `iskra` timeout
below that (540 s). A timeout (exit code 124) is not an event: check that the pane still exists
and wait again.

**1. Wait for the worker to change state.** The wait wakes when the worker is `done`, `waiting`
for the user, in `error`, or `stalled` (working, but no status report for `[agents] stall_after`,
10 minutes by default). It returns immediately if the worker is already in one of those states,
so after you have handled one, wait for a *different* state (step 3).

```bash
iskra wait 42 --stalled --timeout 540
```

It prints `pane=42<TAB>done` (or `waiting`, `error`, `stalled`). Exit code 7 means the pane
exited: tell the user and stop.

**2. Read the worker's state.** The status says what it reported; the last turn says what it
claims; the screen says what it is doing now.

```bash
iskra status 42 --json        # agent.state, agent.message, state_since_ms, quiet_since_ms
iskra capture 42 --last-turn  # its last reply, as clean text
iskra capture 42 -n 60        # the screen and recent scrollback
```

**3. Decide, act once, and go back to step 1** with the wait that fits:

| State | Decision | Then wait with |
| :--- | :--- | :--- |
| `done`, goal met | Check the claim against evidence: the reply, the screen, `git -C <its cwd> log`/`status`, test output it shows. If it holds, **stop** and report. | (stop) |
| `done`, goal not met | It stopped short (asked "should I continue?", listed remaining steps, or ended a sub-task). Send one instruction that names the next step. If it asked a real question about scope, design, or anything destructive, **hand off**. | `--status working --timeout 120`, then step 1 |
| `waiting` | A permission prompt or a question for the user. **Never answer it**: `iskra send` refuses anyway, and iskra already alerts the user. Note it and wait. | `--status working,done,error --timeout 540` |
| `error` | Read the screen. One retry instruction is allowed if the cause is clearly transient (a network blip, a flaky test it can rerun). Otherwise **hand off**. | `--status working --timeout 120`, then step 1 |
| `stalled` | Check the screen first (below). Busy: don't nudge. Stuck: one nudge. Note its `quiet_since_ms` either way. | `--status done,waiting,error --timeout 540` |

### A stalled worker: check the screen before nudging

`stalled` only means no status report arrived for a while. The worker reports once per tool call,
so one long tool call (a 20-minute `cargo test`, a `nix build`, a large download) looks exactly
like a stall. Before any nudge:

1. Capture the screen, wait about a minute without waking on the stall again, and capture once more:

   ```bash
   iskra capture 42 -n 40
   iskra wait 42 --status done,waiting,error --timeout 60
   iskra capture 42 -n 40
   ```

   (Exit code 124 from that wait is the normal case: nothing changed state within the minute.)
2. Compare the two captures, ignoring the spinner and the elapsed-time counter, which move all
   the time:
   - **Busy:** a tool call is still running (a command line under a running tool marker, build or
     test output, a progress bar) and new output appeared, or the command is one that is known to
     run long and quiet. Don't nudge. Go back to step 1 with
     `--status done,waiting,error --timeout 540`. After about three times `stall_after` with no
     new output at all, treat it as stuck.
   - **Stuck:** the worker sits at its own input prompt with no tool running, its last output is
     an error it didn't react to, or the same tool call has produced nothing for a long time.
     Nudge once.

### Sending an instruction

One message, plain and specific, submitted with Enter:

```bash
iskra send 42 "Continue with the remaining step: wire the parser into src/main.rs and run cargo test. If you are blocked, say what you need instead." --enter
```

- Name the next concrete step and the goal, and quote its own last progress if that helps. No pep
  talk, and no new requirements the user didn't give.
- Exit code 3 means it is `waiting` for the user after all: don't use `--force`. Go back to step 1.
- Count every instruction against `--max-nudges`. Never send a second nudge for the same stall: if
  the worker is stuck again at the same point after a nudge, **hand off**.
- After a nudge on `done` or `error`, wait until it picks the message up
  (`--status working --timeout 120`). If it doesn't start working, read the screen: the text may
  still be sitting in its input box.
- A stalled worker is still `working`, so `--status working` returns at once and proves nothing.
  After a stall nudge, wait as the table says. When that wait times out, read `iskra status --json`:
  `quiet_since_ms: null` means the worker resumed reporting and is actively working (keep waiting);
  the same `quiet_since_ms` as before the nudge means the worker hasn't reported since, so the
  nudge didn't land: **hand off**. A different `quiet_since_ms` is a new stall: check the screen
  again.

## Handing off and stopping

**Hand off** when the decision isn't yours: a question about scope or design, anything
destructive (force-push, deleting data, rewriting history), a permission it was denied, a second
stall at the same point, the nudge budget used up, or the worker declining your instruction. Tell
the user in two or three lines what the worker did, where it is stuck, and what it is asking, then
stop the loop. Don't make the decision for them.

**Stop** when the goal is met (with evidence, not on the worker's word alone), when the worker's
pane exits, when you hand off, or when the user tells you to. Then clear your sidebar status and
report: the goal, the outcome, every instruction you sent, and anything left for the user.

```bash
iskra set-status clear --id supervise
```

## Don'ts

- Don't answer the worker's permission prompts or questions, and never `send --force`.
- Don't type into any pane other than the worker's, or close panes, tabs or worktrees.
- Don't merge, push or remove the worker's branch or worktree; tell the user it is ready instead.
- Don't poll with `capture` in a loop; wake on `iskra wait` (or `iskra events`), and capture only
  after a wake-up.
- Don't do the worker's task yourself, even when it would be faster.
