---
name: iskra
description: Drive the iskra terminal from inside one of its panes — look at other panes and agents, run commands in a visible pane and wait for them, send text or keys to another agent, ask the user through a GUI prompt or picker, test a TUI in a hidden session, and create git worktrees. Use when $ISKRA_PANE is set and the task involves other panes, other agents, long-running commands the user should see, or a question for the user.
---

# Driving iskra from an agent

`iskra` is the terminal you are running in. It is a terminal and a multiplexer in one: sessions
hold tabs, tabs hold split panes, and a per-user daemon owns all of them. The `iskra` CLI talks to
that daemon, so you can see and act on every pane, not only your own.

## Are you inside iskra?

You are if `$ISKRA_PANE` is set. iskra also sets `$ISKRA_SESSION`, `$ISKRA_TAB` and `$ISKRA_SOCKET`,
and the CLI uses them as defaults, so most verbs act on your own session without extra flags. If
`$ISKRA_PANE` is not set, none of this applies.

If an `iskra` call fails with a socket or permission error, a sandbox around your shell is probably
blocking Unix sockets. Ask the user to allow it (in Claude Code: add `"iskra"` to
`sandbox.excludedCommands` in their settings, or allow Unix sockets), or to run the command
themselves.

## Targets

Verbs that act on another pane take a target:

- a pane id: `42` or `%42` (ids come from `iskra status`)
- `@focused`: the pane the user has focused in your session; `work:@focused` for session `work`.
  Focus moves while you work, so for more than one command look the pane id up once
  (`focused_pane` in `iskra status --json`) and use that
- a tab name: `api-tests`
- a tab name or 1-based slot in a specific session: `work:api-tests`, `work:3`

A tab target resolves to the tab's agent panes if it has any, otherwise to its active pane.
Verbs that need exactly one pane fail with exit code 4 when a target matches several; pass a pane
id instead.

## Look

```bash
iskra status --json          # every session, tab and pane: process, cwd, agent state
iskra status api-tests       # just one target
iskra attention --json       # agents waiting for the user, then errored, stalled, then done
iskra capture 42 -n 80       # the last 80 lines of a pane, scrollback included
iskra capture 42 --last-output   # output of the last finished shell command (needs OSC 133 prompts)
iskra capture 42 --last-turn     # the last reply of the agent in pane 42, as clean text (add --json for metadata)
iskra turns 42 --json            # every reply pane 42 still keeps (up to 32), newest first, with its text
```

In `iskra status --json`, each pane has `id`, `process`, `cwd`, `focused`, and an `agent` object
with `state` (`working`, `waiting`, `done`, `error`, `idle`) and `state_since_ms` when an agent
reports its status. A `working` agent that has sent no status report for `[agents] stall_after`
(default 10 minutes) is stalled, probably stuck: it gains `quiet_since_ms`, the time of its last
report.

## Act

Run something the user should be able to watch in a new pane next to you, without stealing focus:

```bash
iskra split -h -b --cwd "$PWD" -- cargo test --workspace     # pane to the right
iskra split -v -b -- npm run dev                             # pane below
iskra new-tab --name logs -b -- journalctl -f                # a new tab
```

Without `-b`, what you open takes the focus if your pane has it, and the user may be typing there.
`--focus` takes it from any pane or tab: only when the user asked to be taken there.

`split` prints the new pane's id and `new-tab` prints `tab=<id> pane=<id>` (`--json` before the `--`
gives both as an object, as it does for `focus`, `wait` and `capture`); use the pane id with
`capture` and `wait` below. Prefer your own Bash tool
for short commands whose output only you need; use a pane when the user benefits from seeing it,
or when it runs long or interactively.

To point the user at a pane without moving their focus, print its address, `iskra://pane/42`: a
Ctrl+click on it goes there.

Type into another pane:

```bash
iskra send 42 "cargo test" --enter             # text, then Enter
iskra send-keys 42 C-c                         # named keys: Enter, Tab, Esc, Up, C-c, F5, ...
iskra send api-tests -f /tmp/brief.md --enter  # a file's contents
iskra send 42 --from-last-output 17            # pane 17's last command output, as one paste
iskra send 42 --from-last-turn 17              # the last reply of the agent in pane 17, labelled with its source
```

`iskra send` refuses a pane whose agent is `waiting` for the user (exit code 3), so you never
answer a permission prompt meant for them. Only pass `--force` if the user asked you to. Pass
`--require-agent` with text meant for an agent: if the agent has exited, the shell left in its pane
would run the text as a command, and with the flag the send is refused (exit code 3) instead.

Show the user a file, a directory or an address the way their `[open]` rules say (their editor for
code, a viewer for a CSV or an image, the browser for a URL), without picking a program yourself.
The window that shows your session routes it, also when you run on another host:

```bash
iskra open src/server.rs --line 120 -b       # a file at a line; -b keeps the focus where it is
iskra open docs/ --right                     # a directory; --right|--down|--tab|--popup override where
iskra open https://example.org/report        # an address
iskra open report.csv --dry-run --json       # which rule matches, and what it would run
```

## Wait

Waiting on agent status is event-driven, not polling:

```bash
iskra wait 42 --status done --timeout 1800            # until pane 42's agent is done
iskra wait 42 43 --any --timeout 600                  # until either one changes state
iskra wait 42 --stalled --timeout 3600                # until done, waiting, error, or stalled
iskra send 42 "run the tests" --enter --wait --until done,error --timeout 1800
```

For a pane without an agent (a plain command or a TUI), wait on its screen instead:

```bash
iskra wait 42 --screen-contains "test result:" --timeout 900
iskra wait 42 --stable 2000 --timeout 60              # until the screen is quiet for 2 s
```

To react to anything else (tabs and panes opening or exiting, status changes), stream events:

```bash
iskra events --json --filter pane.exited --count 1 --timeout 600
iskra events --list-types
```

## Ask the user

When you need a decision without interrupting what the user is typing, queue a question in their
Inbox (`Ctrl+b i`). Replies from the user's GUI window are marked `verified: true` in `--json`:

```bash
iskra ask-human "Deploy to staging?" --option yes --option no --title "Release" --timeout 600
iskra ask-human "Target branch?" --allow-custom --json --timeout 600
iskra inbox --json
```

When you are already in the user's focus and want an immediate GUI modal instead, use `input` or
`pick` (both print the answer on stdout and exit 1 if the user cancels):

```bash
iskra input --title "Branch name" --placeholder "feat/..." --timeout 300
iskra pick --title "Which test suite?" --timeout 300 unit integration e2e
git branch --format='%(refname:short)' | iskra pick --title "Base branch" --timeout 300
```

## Mail other agents

The server-side mailbox stores messages and safely pastes them into the target pane when it is not
`waiting` (queueing delivery automatically while the target waits on a user prompt). A message is
only typed where an agent reads it: a shell, or a program without bracketed paste, gets
`delivery=failed (no_agent)` or `failed (bracketed_paste_disabled)` and the message stays in the
mailbox. A reply that `mail ask` is waiting for is returned there and not typed as well:

```bash
iskra mail send 42 "Schema changed; re-run cargo test" --subject "Schema"
iskra mail send human "Nightly run finished with 2 warnings" --subject "CI"
iskra mail send 42 --subject "Done" -- "- schema changed"    # -- before a text that starts with a dash
iskra mail ask 42 "Did the migration tests pass?" --timeout 600 --json
iskra mail reply 4 "Yes, all 42 passed"
iskra mail list --unread --json
iskra mail read 4
```

## Structured pane state and RPC

Programs running in a pane (file browsers, editors, custom TUIs or scripts) can publish structured
JSON state and register named RPC methods on `$ISKRA_PANE`. Prefer these over scraping text with
`capture` or injecting keys with `send` whenever a pane exposes them (`state_keys` and `rpc_methods`
in `iskra status --json`, or `iskra pane caps --all --json`):

```bash
iskra pane caps --all --json                              # list panes exposing state or RPC methods
iskra pane caps 42 --json                                 # inspect pane 42's methods, schemas and state
iskra pane state 42 --json                                # read all structured state on pane 42
iskra pane state 42 selected_file                         # read one key
iskra pane call 42 open '{"path":"/src/lib.rs"}' --json   # invoke a registered RPC method
iskra pane set-state --json '{"selected_file":"/src/main.rs"}'  # publish state on $ISKRA_PANE
iskra pane clear-state selected_file                      # remove one key (or omit keys to clear all)
iskra pane serve --method show --exec './show.sh {path}'  # serve a method; {path} is the call's param
```

## Test a TUI

A hidden session runs a program at a fixed size without showing up in the user's GUI. Drive it
with `send-keys` and read it with `capture`:

```bash
iskra new-session tui-test --size 100x30 --hidden -- ./target/debug/my-tui
iskra wait tui-test:1 --screen-contains "Ready" --timeout 30
iskra send-keys tui-test:1 Down Down Enter
iskra capture tui-test:1
iskra resize-session tui-test 60x20      # check how it reflows, then capture again
iskra kill-session tui-test
```

## Worktrees

```bash
iskra wt add feat/parser -b -p "Implement the parser described in docs/parser.md"
iskra wt add feat/parser --headless --json     # create the worktree only, no tab
iskra wt list --json
iskra wt path feat-parser
```

`iskra wt add` creates the worktree, runs the project's setup, and opens a tab with its layout and
an agent started on the prompt. Do not merge or remove worktrees you did not create unless the
user asks.

## Report status

Your `working` / `waiting` / `done` state is already reported: by iskra's plugin in Claude Code, and
by Pi itself. To show progress on a long task in the sidebar, report a sub-record under your pane
instead of overwriting that state, and clear it when you finish:

```bash
iskra set-status working --id migrate --progress 40 --message "migrating 4/10 crates"
iskra set-status clear --id migrate
```

## Exit codes

| Code | Meaning |
| :--- | :--- |
| 0 | Success, or the awaited state was reached |
| 1 | Error, or the user cancelled an `input` / `pick` |
| 2 | `input` / `pick` could not show the prompt |
| 3 | `send` refused: the target agent is waiting for the user |
| 4 | Ambiguous target: pass a pane id |
| 5 | Target not found |
| 7 | The awaited pane exited |
| 124 | Timeout |

## Don'ts

- Don't send to or press keys in a pane you didn't create, unless the user asked you to.
- Don't close panes, tabs or sessions you didn't create.
- Don't use `--force` on `send`, `wt remove` or `wt merge` on your own initiative.
- Don't poll `capture` in a loop; use `iskra wait` or `iskra events`.
