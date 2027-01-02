# iskra — Agent Sidebar, Worktrees (`iskra wt`), and Neovim Workflows

`iskra` treats **agent orchestration** and **multi-workspace navigation** as first-class primitives inside `iskra-server` and `iskra-gui`, while keeping git worktree automation lightweight and strictly inside `iskra-cli` (zero external `workmux`/`tmux` dependency, zero git I/O on the daemon's render/PTY loop).

---

## 1. Native Agent Status (`iskra set-status` & Program Status Protocol `OSC 7501`)

Every pane tracked by `iskra-server` maintains a hierarchical **Program Status Protocol (`OSC 7501`)** store supporting root and `/`-delimited child records (`working`, `blocked`/`waiting` with optional `kind=permission|question|auth`, `done`, `error`, `idle`, `clear`), optional `progress` (`0..100`), `app` inheritance from ancestors, `title`, and `msg`.

Two zero-polling ways to report status:

1. **CLI RPC (recommended for agent hooks):**
   ```bash
   iskra set-status working --app claude-code --progress 40 --message "running cargo test"
   iskra set-status blocked --kind permission --title "Bash" --message "approve edit?"
   iskra set-status done    --message "all tests pass"
   iskra set-status clear   [--id build/test]
   ```
   (`--pane` defaults to `$ISKRA_PANE` automatically inside any `iskra` pane.)

2. **Standard in-band `OSC 7501` escape sequence (compatible with Rex / Ghostty / OSC 7501 tools, works over SSH too):**
   ```bash
   # Wire format: ESC ] 7501 ; key=value[:key=value...] ST (title & msg are Base64-encoded UTF-8)
   MSG=$(printf '%s' 'building release' | base64 | tr -d '\n')
   printf '\033]7501;state=working:progress=50:app=cargo:msg=%s\033\\' "$MSG"

   # Hierarchical child record + blocked kind + recursive clear
   printf '\033]7501;state=blocked:kind=permission:id=build/step-1\033\\'
   printf '\033]7501;state=clear:id=build\033\\'
   ```
   `iskra-vt` also answers the standard `OSC 7501 ; ? ST` capability probe with `ESC ] 7501 ; ? ESC \` ahead of any trailing `CSI c` (DA1) query.
   The hook script below reports this way on a host without `iskra` reached over plain ssh. It writes to the terminal the agent runs in, which it finds with `ps`.

**Claude Code: install the plugin** ([§4.6](#46-claude-code-plugin--hooks)). It registers these hooks, the
session hook from §4.5 and the `/iskra:merge` skill. Without the plugin, the wrapper
[contrib/claude-plugin/hooks/agent-status.sh](../contrib/claude-plugin/hooks/agent-status.sh) can be wired by hand in
`~/.claude/settings.json`:

```json
{
  "hooks": {
    "UserPromptSubmit": [{ "hooks": [{ "type": "command", "command": "AGENT_APP=claude-code /path/to/iskra/contrib/claude-plugin/hooks/agent-status.sh working" }] }],
    "PostToolUse":      [{ "hooks": [{ "type": "command", "command": "AGENT_APP=claude-code /path/to/iskra/contrib/claude-plugin/hooks/agent-status.sh working" }] }],
    "PostToolUseFailure": [{ "hooks": [{ "type": "command", "command": "AGENT_APP=claude-code /path/to/iskra/contrib/claude-plugin/hooks/agent-status.sh working" }] }],
    "Notification": [
      { "matcher": "permission_prompt",  "hooks": [{ "type": "command", "command": "AGENT_APP=claude-code /path/to/iskra/contrib/claude-plugin/hooks/agent-status.sh waiting \"needs approval\" permission" }] },
      { "matcher": "elicitation_dialog", "hooks": [{ "type": "command", "command": "AGENT_APP=claude-code /path/to/iskra/contrib/claude-plugin/hooks/agent-status.sh waiting \"needs input\" question" }] }
    ],
    "StopFailure":      [{ "hooks": [{ "type": "command", "command": "AGENT_APP=claude-code /path/to/iskra/contrib/claude-plugin/hooks/agent-status.sh error" }] }],
    "Interrupt":        [{ "hooks": [{ "type": "command", "command": "AGENT_APP=claude-code /path/to/iskra/contrib/claude-plugin/hooks/agent-status.sh idle" }] }],
    "Stop":             [{ "hooks": [{ "type": "command", "command": "AGENT_APP=claude-code /path/to/iskra/contrib/claude-plugin/hooks/agent-status.sh done" }] }]
  }
}
```

- The `Notification` matchers matter. Claude Code also sends `idle_prompt` (idle, waiting for your next
  prompt) and auth notifications. An unfiltered hook would turn a `done` agent into `waiting`.
- An agent that is killed or crashes reports nothing. With OSC 133 shell integration, the end of its
  command drops what it left as `working` or `waiting`, and `done` and `error` stay. `reset` drops
  everything the pane reported.
- `PostToolUse` and `Stop` cover only what goes well. A tool that fails, a turn an API error ends and
  a turn you interrupt have events of their own; without them the pane stays `waiting` or `working`.
  A Claude Code too old to know one ignores it with a warning.
- Claude Code has no event for *approving* a prompt, so a pane shows `waiting` until the approved tool
  ends. For a long command that is as long as the command runs.
- `AGENT_APP` sets `app=`, which picks the **Approve** key (`[notifications.approve_keys]`). The
  `permission` kind is what shows the **Approve** button.

**Pi** (1.1 or later) reports its status by itself, to any terminal that answers the capability probe
above. `PI_PROGRAM_STATUS=0` turns that off. Pi asks for no permission of its own; the dialogs come from
its extensions and have no common key, so there is no built-in **Approve** key for it. If yours always
takes the same one, set `[agents.approvals] pi`. For the rest, see [the Pi extension](#48-pi-extension).

### 1.1. Stalled agents

A `working` agent that sends no status report for `[agents] stall_after` (default `10m`) is marked
**stalled**. The signal is time since the last report, not output silence: Claude Code redraws its
spinner all the time, but its hooks re-report `working` on every tool call, so no tool call for ten
minutes is the real stall. Pi reports `working` once for a whole run, so its
[extension](#48-pi-extension) says on tool calls that the run is still going.

```toml
[agents]
stall_after = "10m"   # "90s", "1h", "500ms", a number of seconds, or "off"
```

- The sidebar and tab pills show `◌ stalled 12m` (time since the last report), and `iskra status` /
  `iskra attention` show `stalled` in the STATUS column.
- `iskra attention` and `Ctrl+b a` order agents `waiting > error > stalled > done`.
- The effective status gains `quiet_since_ms` (the time of the last report) in `iskra status --json`,
  `iskra attention --json`, `iskra wait` results and events. `state` stays `working`.
- The `status.stalled` event fires once per stall: `{"type":"status.stalled",…,"tab":3,"pane":12,
  "status":{"state":"working",…,"quiet_since_ms":1764400000000}}`.
- `iskra wait <targets> --stalled` also wakes on a stall (on top of `done`, `waiting` and `error`);
  `--status stalled` waits for a stall only. `iskra send … --wait --until done,stalled` works the same.
- The next report of any kind clears the stall (`status.changed`), and a new stall can follow.
- A config reload applies a new `stall_after` to agents that are already working: turning it on (or
  shortening it) stalls agents that have been quiet long enough, and turning it off (or lengthening
  it) clears stalls the new value doesn't support. With `stall_after = "off"`, `--status stalled`
  alone is an error, since no stall could end the wait.

The server arms one one-shot timer per `working` pane. Re-reports only move the deadline, and the
timer re-arms itself when it fires early. The deadline is measured on the monotonic clock, so a
wall-clock step doesn't move it. There is no global tick and nothing on the PTY read path.

---

## 1.5. Shell Integration (zsh)

A pane that starts zsh loads iskra's integration by itself, after your own startup files and prompt
theme, and without changing them ([ADR-0034](adr/0034-shell-integration-loaded-by-the-server.md)).
`[terminal] shell_integration = false` turns that off for new panes.

[contrib/shell/iskra.plugin.zsh](../contrib/shell/iskra.plugin.zsh) emits OSC 133 prompt marks
(`A` prompt, `B` input, `C` output, `D;<exit>` finished) and OSC 7 (cwd). They drive prompt jumps,
"send last command output", `iskra capture --last-output`, `pane.command_finished` exit codes and
durations, the notification for a long command (below), and tab names. (Currently zsh is provided;
bash and fish scripts are not shipped yet.)

iskra only loads it into shells it starts itself. Load it from your `.zshrc` as well to have it over
ssh, in a container, after `exec zsh`, in a zsh you type or another program starts
(`nix develop -c zsh`), in other terminals, or when `/etc/zshenv` sets `ZDOTDIR`. Both together are
fine: it loads once. Sessions on another host opened with `iskra remote` have it without that: the
server there starts their shells.

### Time marks

`Ctrl+b t` shows when each command ran, how long it took and how it failed, at the right edge of its
pane ([ADR-0035](adr/0035-time-marks.md)):

```text
~/work/iskra                                         19:59:16 · 2.3s · exit 3
$ cargo test
```

It works for commands that already ran, since iskra keeps the times either way, and also in the
scrollback. The label is not part of the text: it never covers any, and it is not copied. A command
still running says `running`, and one from another day has its date. `[window] time_marks = true`
shows them from the start, `toggle_time_marks` binds another key. With them on, a clock in the
prompt (`right_format = "$time"` in starship) says nothing new.

### Failed commands

A command that failed has a red bar beside it, in the padding left of its prompt and what you typed.
It stays with the command, in the scrollback too, and is not copied. One that ended with exit code
130 or 148 (146 on macOS), as most do when you press Ctrl+C or Ctrl+Z, has none. `[window] failure_marks = false` turns the bars off.
They need a `padding` of 3 px, and of 4 px to be clear of the border of a split.

The palette's `Prompt: Jump to Previous / Next Failed Command` scrolls from one to the next, or moves
the cursor in copy mode. They have no default key:

```toml
[keys.direct]
"ctrl+shift+k" = "failed_command_prev"
"ctrl+shift+j" = "failed_command_next"
```

### History of commands

iskra records the commands you type in zsh: the text, the directory and its git repository (worktrees
count as the repository they belong to), the session, when it started, how long it took and its exit
code ([ADR-0038](adr/0038-command-history.md)). zsh keeps its own history as before.

- **Not recorded:** a command typed with a space in front, one over 16 KiB, and everything in a hidden
  session. More with patterns over the whole command, or nothing at all:

  ```toml
  [history]
  enabled = true
  ignore = ["*--password*", "export *_TOKEN=*"]   # `*` is any text, `?` one character
  ```
- What you have set up for zsh's own history does not apply here: a `zshaddhistory` hook of yours,
  `HISTORY_IGNORE`, or an alias that starts with a space. Put those patterns into `ignore`.
- It needs the integration of this version of iskra. In the panes of a daemon that was started
  before, and in shells that were already open, nothing is recorded.
- A command that did not come back to a prompt (`exit`, `exec`, a closed pane) has no exit code.
- Commands typed in an `ssh` or a container are not recorded. Those in a session of `iskra remote`
  are, on that host.

**Search with `Ctrl+R`.** The window opens a search with what is on your line, over the commands of this
project, or of this directory outside a repository. Every word has to match, in any order, and its
letters can have others between them: `gco main` finds `git checkout main`, `'main` only these letters
together. `Enter` puts the selected command on your prompt, where you can still change it; `Escape`
leaves the line as it was. Nothing runs before you press `Enter` in the shell.

When nothing matches there, the search goes on (`widen_scope`) to the next scope that has a match, up
to this host; the header shows which one is listed. Other hosts are searched only when you go to that
scope yourself. Each letter you type is searched for in the first scope again. A scope you go to with
a key becomes the first one, and is shown even when it has no match.

| Key | In the search |
| --- | --- |
| `Tab`, `Ctrl+R` | Next scope: project, directory, session, this host, all connected hosts |
| `Shift+Tab`, `Ctrl+Shift+R` | Previous scope |
| `Alt+F` | Only commands that failed |
| `Alt+E` | Every run instead of one row for the same text |
| `Alt+S` | Open a split in the directory it ran in, with the command on its prompt |
| `Alt+O` | Go to its output, while its pane is open and still has it |
| `Alt+C` | Copy it |
| `Alt+D`, twice | Delete every run of it |

An entry of another host can be put on the prompt and copied. When such a host does not answer,
`Enter` a second time takes what is listed. The search closes when the window goes to another
session. The keys, the first scope and whether it goes on to others can be set:

```toml
[history]
scope = "session"     # "project" (default), "directory", "session", "host" or "all_hosts"
widen_scope = false   # stay in it when nothing matches (default: true)

[history.keys]
failed = "ctrl+x"     # also: scope, prev_scope, every_run, split, output, copy, delete
copy = ["alt+c", "ctrl+y"]   # or several keys; `[]` is none
```

A key set to what another one has by default takes it from that one, which keeps only its other keys,
if it has any: `failed = "ctrl+shift+r"` leaves `prev_scope` with `Shift+Tab`. The config's warnings say so.

`Ctrl+R` is bound only where zsh has its own default, so fzf, atuin and others keep it. To bind the search
over them, or to another key, put this at the end of `.zshrc`. The widget is there only in iskra:

```zsh
[[ -z ${ISKRA_PANE-} ]] || bindkey '^R' iskra-history
```

`bindkey '^R' .history-incremental-search-backward` keeps zsh's own. zsh's own search also opens when
no window shows the pane's session, at a continuation prompt, and with `enabled = false`.

**`iskra history`** finds them in a shell, best match first, or the newest when you give no words:

```bash
iskra history gco main            # every word has to match; the letters of one can have others between them
iskra history "'main"             # a quote in front: these letters together
iskra history --project --failed  # what failed in this repository, in any of its worktrees
iskra history --dir --cwd ~/notes # in this directory and below it
iskra history --session           # in this session, or --session=NAME
iskra history --every-run -n 200  # every run by itself instead of the latest of each command
iskra history --json test | jq -r '.[] | select(.exit == 101) | .command'
iskra history --null | fzf --read0
```

On a terminal each line says how long ago the command ran, how long it took and, in red, the exit code
if it failed. Elsewhere only the commands are printed; one can have several lines, which `--null` and
`--json` keep apart. The exit code is 1 when nothing is found. One answer holds about 24 MB; when there
is more, a line on stderr says so.

**Bring in what you have:** `iskra history import ~/.zsh_history` (texts, and times with
`EXTENDED_HISTORY`), or the database of zsh-histdb, usually `~/.histdb/zsh-history.db`, which also has
directories, exit codes and durations; of that only the commands of this host. `[history] ignore`
applies, a command that is already there is not added again but gets the directory and exit code it
did not have, and the file is only read. So importing
both, or one twice, is fine.

**Delete one:** `iskra history delete 'the whole command'` deletes every run of exactly this text, from
the disk too. That line itself is not recorded, here. zsh's own `.zsh_history` may still have it, and importing that brings it back.

The history is in `~/.local/state/iskra/history.db`, an SQLite database that only you can read. Your
commands are in it with their arguments, as in `.zsh_history`. To delete all of it, remove the file and
the two beside it: `rm ~/.local/state/iskra/history.db*`. A new one is made with the next command.

### Long commands that finish while you look elsewhere

A command that ran for `[notifications] command_finished_after` (10 s by default, `"off"` to turn
it off) and finishes in a pane you are not looking at is reported: a toast and a mark on its tab
when it ran in another tab, and a desktop notification when the window is unfocused. It says
which command it was, whether it failed, with its exit code, where it ran and for how long. The time
is measured by the daemon between the shell's `C` and `D` marks, so a shell without the integration
reports nothing.

A command that the [history](#history-of-commands) does not record is not named: one with a space in
front, one that `[history] ignore` matches, or any with `enabled = false`. An `ssh` into a shell that
marks its own prompts is not reported when you leave it.

The same duration is the `duration_ms` of `pane.command_finished`, which has no name: for scripts,
`iskra history --failed --json` has the commands with where they ran and how they ended.

### Loading it yourself

**Home Manager:**

```nix
# Using the flake source needs no build, so this works on any host (Linux or macOS).
# Alternatively, use `src = "${iskra}/share/zsh/plugins/iskra";` from the built package.
programs.zsh.plugins = [{
  name = "iskra";
  src = "${inputs.iskra}/contrib/shell";
  file = "iskra.plugin.zsh";
}];
```

**NixOS (system-wide):**

```nix
programs.zsh.interactiveShellInit = ''
  source ${inputs.iskra}/contrib/shell/iskra.plugin.zsh
'';
```

**Non-Nix (`.zshrc` or plugin manager):**

```zsh
# Plain .zshrc (before or after your prompt theme — order doesn't matter):
source /path/to/iskra/contrib/shell/iskra.plugin.zsh

# Or with a plugin manager:
# zinit:    zinit light /path/to/iskra/contrib/shell
# antidote: /path/to/iskra/contrib/shell
# oh-my-zsh: symlink contrib/shell into $ZSH_CUSTOM/plugins/iskra and add `iskra` to plugins=(...)
```

Its `precmd` hook runs first, so it reads the real exit status even when a prompt theme (starship,
p10k, …) also hooks `precmd`. Set `ISKRA_SHELL_INTEGRATION=0` before loading to turn it off,
also for the shells iskra loads it into.

### Tab completion

[contrib/shell/site-functions/_iskra](../contrib/shell/site-functions/_iskra) completes `iskra`
commands, and for `iskra wt` also the options, worktree handles (with their branch) and branch
names. `iskra wt remove <Tab>` and `merge` leave out the main checkout, which they refuse.
`iskra daemons stop <Tab>` offers the running daemons it can stop, with their session count, and
`old` when one of them is older than this `iskra`. That list comes from
`iskra daemons stop --list-targets`, which prints one `target<TAB>description` per line.

The Nix package installs the completion in `share/zsh/site-functions`, so it works wherever the
package is in your profile. Without Nix, put it on `fpath` before `compinit`:

```zsh
fpath=(/path/to/iskra/contrib/shell/site-functions $fpath)
autoload -Uz compinit && compinit
```

`zsh -f contrib/shell/test-completion.zsh` checks it in a real zsh against daemons of its
own (also part of `nix flake check`).

---

## 2. Collapsible GPU Agent Sidebar & Live Session Switcher

- **Toggle Sidebar:** `Ctrl+b b` or `Ctrl+Shift+B` (cleanly resizes the tiled viewport so panes never overlap; configurable via `[sidebar]` in `~/.config/iskra/config.toml`).
- **Close Sidebar:** `close_sidebar` closes it and gives the keyboard back to the pane, and does nothing when it is already closed. It has no default key: bind it in `[keys.leader_bindings]`, or pick `Sidebar: Close Agent Sidebar` in the command palette.
- **Focus Sidebar (`Ctrl+b B` or `Alt+Left` from leftmost pane):** Navigate with `j`/`k`/`↑`/`↓`, press `Tab` to jump directly to the next active/waiting/done agent, `/` to filter, `Enter` to switch tabs or sessions live, `n` for new tab, `x` or `Ctrl+b x` to close the selected tab (on a session row, the whole session, after asking), `M` to ask the selected tab's agent to merge its worktree (`iskra wt finish`), `Ctrl+←` / `Ctrl+→` to resize the sidebar (kept until iskra restarts or `[sidebar] width_cols` changes), `b` to hide the sidebar, `Alt+Right`/`Esc`/`h` to return to the terminal. While the sidebar has the focus, the agent keys (`Ctrl+b F` fork, `W` / `A` worktree, `V` review, `X` hand off, `M` merge) and `Ctrl+b &` (close tab) act on the selected tab instead of the focused pane. So do `send_last_output`, which sends the last block of that tab's active pane, and `send_notes` / `review_notes` / `clear_notes`, which only see notes taken in that tab. Copy mode works on a pane's text, so its keys (`Ctrl+b [`, `Ctrl+b` + arrow, `Ctrl+Shift+X`) do nothing there. The command palette opened from the sidebar does the same with these; anything else picked there goes to the pane.
- **Modal Fuzzy Session/Workspace Switcher (`Ctrl+b w` or `Ctrl+Shift+S`):** Type to filter across all sessions, tabs, processes, and agent statuses; press `Enter` on a match to switch live. Any filter also ends the list with `+ new session `name` on <host>` rows, one per connected host (the one on screen first, then this machine and the others; a host that already has that session gets none): `Enter` on one creates the session there and shows it. `host:name` keeps the list to that host's rows and offers to create `name` on it alone.
- **Back to the last pane (`Ctrl+b ;`, action `last_pane`):** Focuses the pane this window focused before the current one, switching tab and session when it is elsewhere; press it again to come back. Panes that have closed are skipped. A popup keeps the focus until it is closed, so from a popup it does not reach the panes of the same session.
- **Closing the tab on screen** lands on the tab before it in the same session, or on the one after it when it was the first. Closing a tab that is not on screen leaves the window where it is.
- **Closing a session's last tab** (or `iskra kill-session` on the session a window shows) moves the window to the most recently attached session that is left, skipping `--hidden` ones. The window closes only when no session is left to go to.
- **Bottom tab pills:** Even with the sidebar collapsed, tabs display colored status glyphs (`●` working, `◌` stalled, `◆` waiting, `✓` done, `!` error), matching accent underlines, and how long the agent has been in that state (`◆ 3m`).
- **Time in state:** Sidebar rows and tab pills show `12s` / `4m` / `2h05m` / `3d` since the agent *entered* its current state. Re-reporting the same state with a new `msg=` keeps the timer; changing state resets it, and so does every `waiting` report, since each is a prompt of its own (`state_since_ms` on the wire, `AGE` in `iskra status`).
- **Jump to the next agent needing you (`Ctrl+b a` or `Ctrl+Shift+A`, action `next_attention`):** Cycles through agents across all sessions in urgency order — `waiting` first, then `error`, then `stalled`, then `done`, longest-waiting first within each — switching session, tab and pane in one step. Repeating the key moves on to the next one.
- **Unified Inbox Modal (`Ctrl+b i`, action `open_inbox`, CLI `iskra inbox`):** Opens one centered queue over every session showing `waiting` prompts, queued `iskra ask-human` questions, `error` agents, server-side agent `mail`, `stalled` agents, and `done` turns — oldest first within each group ([ADR-0026](adr/0026-inbox-modal-ask-human-and-agent-mailbox.md)).
  - **One-key approval (`[agents.approvals]`):** On a highlighted `waiting` agent, the Inbox shows a live preview of its screen (refreshed every second). Press **`a`** to approve or **`n`** to deny a request for permission with the app's configured key (not for a question the agent asks, where that key would pick an answer), **`1`–`9`/`y`** to send a specific key, **`r`** to forward keys until `Esc`, or **`Enter`** to jump to the pane. Replies are guarded by `state_since_ms` so a late keystroke never answers a newer prompt. Built-in defaults cover `claude-code` (`1`/`3`), `codex` (`y`/`n`), `opencode` (`a`/`d`), `kilo` (`y`/`n`), and `qwen-code` (`1`/`3`); override any app (or `"*"` fallback) in `config.toml` (shared with desktop notifications, with `[notifications.approve_keys]` kept as a fallback):
    ```toml
    [agents.approvals]
    claude-code = { approve = "1", deny = "3" }
    opencode    = { approve = "a", deny = "d" }
    kilo        = { approve = "y", deny = "n" }
    qwen-code   = { approve = "1", deny = "3" }
    # custom    = "enter"   # single char, "enter", "esc", or "none"
    ```
  - **Answer queued questions & reply to mail from the Inbox:** Press **`1`–`9`** (or **`←`/`→`** + **`Enter`**) to pick a fixed option on a queued `ask-human` question, **`r`** (or **`Enter`** on a free-text question) to type a reply inline, **`d`** to dismiss, or **`g`** to jump to the pane. A question or a mail longer than its box scrolls with **`PgUp`/`PgDn`**, also while you type the answer. Answers and mail replies sent from an attached GUI window are stamped **`verified: true`** (`from_human: true`) by the server. A compact `INBOX <N>` badge appears in the bottom tab bar whenever questions or unread/pending mail are waiting.
- **Desktop notifications you can act on (`[notifications]`):** When an agent enters `waiting`, `error` or `done` while the iskra window is unfocused, iskra sends a notification over the freedesktop `org.freedesktop.Notifications` D-Bus interface (GNOME, KDE Plasma, mako, dunst, swaync, xfce4-notifyd, …). Clicking it or pressing **Show** switches to that agent's session, tab and pane and raises the window: with the daemon's xdg-activation token where it sends one (GNOME, KDE), otherwise with a token iskra requests itself, which the compositor treats as focus or "demands attention". A `kind=permission` prompt also gets an **Approve** button using `[agents.approvals]` (falling back to `[notifications.approve_keys]`; `"*"` sets a fallback, `"none"` removes the button). The key is only delivered if the agent is still waiting. A notification is withdrawn as soon as the agent leaves that state. A question from `iskra ask-human` is announced the same way: clicking it opens the Inbox on that question, and it is withdrawn once the question is answered or dismissed. Daemons without action support get plain notifications; with no notification service, nothing is shown. OSC 9/777 notifications use the same D-Bus path (no `notify-send` needed).
- **Answer a waiting agent from the sidebar:** With the sidebar focused on a tab whose agent is `waiting`, the bottom of the sidebar shows the last lines of its screen (refreshed every second). Press `1`–`9` or `y` to send that key straight to the agent, or `r` to forward every key until `Esc`. Keys are only delivered while the agent is still `waiting`; otherwise the GUI shows "Reply not sent".

---

## 3. Event-Driven Coordinator CLI (`status`, `wait`, `send`, `capture`)

```bash
# Inspect all sessions/tabs/panes with live process, CWD, and agent status
iskra status
iskra status --json

# Agents needing you, most urgent first (same order as Ctrl+b a)
iskra attention
iskra attention --json

# Unified Inbox snapshot (attention agents + queued ask-human questions + active mail)
iskra inbox
iskra inbox --json

# Queue a non-interrupting question in the user's Inbox and wait for a verified human reply
iskra ask-human "Deploy to staging?" --option yes --option no --title "Release" --timeout 600
iskra ask-human "Which migration?" --option a=v1 --option b=v2 --allow-custom --json

# Server-side agent mailbox (never types into a `waiting` pane; queues until it leaves `waiting`)
iskra mail send api-tests "Rebuild after schema change" --subject "Schema"
iskra mail send human "Nightly suite finished with 2 warnings" --subject "CI"
iskra mail ask worker "Did integration tests pass?" --timeout 600 --json
iskra mail reply 4 "All 42 passed"                    # to whoever sent it, unless --to names another
iskra mail reply 4 "Needs a decision" --to human
iskra mail list --unread --json
iskra mail read 4
iskra mail dismiss 4

# Zero-polling event-driven wait (exits 0 on match, 124 on timeout, 7 if a pane exits; with
# several targets and no --any, the ones that did match are still printed)
iskra wait feat-auth api-tests --any --timeout 1800
iskra wait feat-auth --status working --timeout 60
iskra wait feat-auth --stalled --timeout 3600     # done / waiting / error, or stalled (§1.1)

# Safe send (refuses panes in `waiting` state with exit 3 unless --force)
iskra send feat-auth "run cargo test" --enter --wait --timeout 600
iskra send-keys feat-auth C-c

# Capture visible viewport or trailing N lines of full scrollback
iskra capture feat-auth -n 80

# Structured pane state and proxied RPC methods (ADR-0030)
iskra pane set-state --json '{"selected_file":"/src/main.rs","cursor":{"line":42}}'
iskra pane state 42 selected_file                    # unquoted string or JSON value
iskra pane state 42 --json                           # {"pane":42,"state":{...}}
iskra pane caps --all --json                         # discover panes exposing state or RPC methods
iskra pane serve --method open:"Open a file" --schema open='{"path":"string"}' --exec './handler.sh {path}'
iskra pane call 42 open '{"path":"/src/lib.rs"}' --json
```

Targets accept numeric pane IDs (`42` or `%42`), `@focused`, `tab_name`, or `session:tab_name`.

`@focused` is the pane that has the focus, an open popup included:

```bash
iskra capture @focused -n 80                        # the pane in front of you
iskra split -h --pane @focused -- cargo test        # next to it
iskra send work:@focused "run the tests" --enter    # the focused pane of session `work`
```

- In an iskra pane, a bare `@focused` means that pane's own session (`$ISKRA_SESSION`).
- Anywhere else (a desktop shortcut, cron) it means the session shown by the window you used last.
  With no window open it fails with exit code 5 instead of guessing.
- `--pane`, `focus`, `swap` and `close-pane` take it in place of a pane ID.
- It is looked up on every call, so a script that does several things to one pane should keep the
  ID: focus can move in between.

**What a command opens takes the focus only from its own pane.** `split`, `new-tab`, `open`, `fork`,
`review`, `handoff`, `layout-apply`, `wt add` and `wt open` focus what they open, and turn to its tab,
when the pane they run in has the focus. An agent that starts something in another tab, another
session or the pane beside yours leaves you where you are. `-b` never takes the focus, not even from
the command's own pane; `--focus` always does:

```bash
iskra split -h -b -- cargo test --workspace         # from an agent: keep typing to it
iskra new-tab --focus --name logs -- journalctl -f  # go there, wherever you are
```

- Run from outside iskra (a desktop shortcut) or by a key binding, they focus what they open.
- In a script that opens several, the first takes the focus and the script's pane no longer has it,
  so the rest do not. Give `--focus` to the one you want to end up in.
- A popup always takes the keyboard of its session; `-b` and `--focus` change nothing there.

**Serving methods with commands.** Each `--exec` belongs to the `--method` before it:

- The command is split into words like `[editor] run` and runs without a shell. `{path}` becomes the
  call's `path` param, as one argument whatever it holds; a call without it fails with
  `invalid_params`. An argument that such a text makes start with `-` gets a `--` before it. After
  an option, as in `git commit -m {message}`, it fails the call instead, since the program could take
  the `--` for the option's value: write `--message={message}`.
- All params are on the command's stdin as JSON, for optional ones, and `$ISKRA_RPC_METHOD` and
  `$ISKRA_RPC_PANE` say what was called. What it prints must be JSON and is the result.
- Calls of one method run one after the other, those of different methods side by side. The reply
  goes out when the command ends, even if it left a program running. A call whose caller has given up
  is dropped if it has not started; a command that runs is left to end.
- With no `--exec` at all, calls and replies are JSON lines on stdout and stdin.
- `--while-pid PID` serves until that process ends, then clears the state keys named with `--state`.
  A program's plugin starts the bridge in the background and has nothing to clean up:
  [contrib/yazi](../contrib/yazi/iskra.yazi/main.lua) does.

### After a reboot

The daemon opens your sessions again when it starts: tabs, splits, names and sizes as they were, and
a shell in each pane's directory ([ADR-0036](adr/0036-sessions-restored-at-start.md)). It saves them
every few seconds and when it stops, so a crash costs little, and a new version of iskra picks up what
the old one left once that one has ended.

**Claude Code comes back in its conversation**
([ADR-0037](adr/0037-conversations-resumed-after-a-restore.md)). Where it was running, zsh enters
`iskra resume` at its first prompt, and that runs `claude --resume <id>`. It needs the
[plugin](#46-claude-code-plugin--hooks), which reports the conversation. Good to know:

- Claude starts without the flags it had before. It brings back plan mode and the like by itself, but
  not `--dangerously-skip-permissions`. To have a flag every time, put it in the command:

  ```toml
  [agents.adapters.claude-code]
  resume = ["claude", "--model", "opus", "--resume", "{id}"]   # [] turns it off
  ```
- In bash and other shells, type `iskra resume` in the pane. The same goes for a pane where you typed
  something before zsh was ready.
- It is tried once. A conversation you had ended, or that had no message yet, does not come back.

**So does Pi**, with its [extension](#48-pi-extension): `pi --session <id>`. The same notes apply. If you
keep Pi's sessions in another directory with `--session-dir` or `--agent-dir`, set the matching
environment variable instead (`PI_CODING_AGENT_SESSION_DIR`, `PI_CODING_AGENT_DIR`), or add the flag to
`[agents.adapters.pi] resume` and `fork`: an id alone is looked up in the usual place.

Other programs are not started again.

`[terminal] restore_sessions = false` turns it off and forgets what was saved. The files are in
`~/.local/state/iskra/sessions/`; the one last restored from is kept as `.previous`, and renaming it
to `.json` while no daemon runs brings that arrangement back. A session whose name is taken gets a
number: after an upgrade `main` of the old daemon can come back as `main-2`.

### Sessions left on an older daemon (`iskra daemons`)

Each protocol version runs its own daemon on `server-v{N}.sock`. After an upgrade that bumps the
version, the old daemon keeps its sessions; `iskra status`, `iskra ls` and a GUI startup toast say
so (`note: 1 session on an older iskra-server (v30)`).

```bash
iskra daemons                 # every daemon: version, pid, sessions, and how to attach with its own iskra-gui
iskra daemons --json
iskra daemons stop v30        # lists what ends, asks, then SIGTERM (--yes in scripts); `old` = every older one
iskra daemons prune           # remove socket files of daemons that are gone
```

The attach line runs the old build's `iskra-gui` (found next to the daemon's `/proc/<pid>/exe`), which
still speaks its protocol. `iskra daemons` is about the machine it runs on, so a shell whose `iskra`
talks to another host (§6) refuses it. `iskra-gui` started in a pane of an older daemon opens this
version's own. See [ADR-0016](adr/0016-version-independent-daemon-discovery.md).

---

## 3.5. General Real-Time Event Stream (`iskra events`)

`iskra events` exposes the reactive half of `iskra`'s control plane ([ADR-0005](adr/0005-event-stream-and-foundational-primitives.md), [docs/primitives.md](primitives.md)), streaming discrete server lifecycle and terminal transitions as human-readable lines or newline-delimited JSON (`--json`) with zero polling:

```bash
# List all supported event type names
iskra events --list-types

# Stream every event across all sessions as NDJSON
iskra events --json

# Filter by session and event categories / exact names
iskra events --json --session main --filter status,pane.exited,pane.pwd_changed

# Wait for the next pane exit with a 60s timeout (exits 0 on match, 124 on timeout)
iskra events --json --filter pane.exited --count 1 --timeout 60

# Example: trigger a desktop alert or status-bar refresh whenever an agent blocks
iskra events --json --filter status.changed | while IFS= read -r ev; do
  printf '%s\n' "$ev" | jq -r 'select(.effective.state == "waiting") | "\(.session_name): \(.effective.message)"'
done
```

Supported event categories: `session` (`session.created`, `session.closed`), `client` (`client.attached`, `client.detached`), `tab` (`tab.created`, `tab.closed`, `tab.selected`, `tab.renamed`, `tab.moved`), `pane` (`pane.created`, `pane.exited`, `pane.focused`, `pane.title_changed`, `pane.pwd_changed`, `pane.bell`, `pane.notification`, `pane.progress`, `pane.command_finished`, `pane.state_changed`, `pane.capabilities_changed`), `layout` (`layout.changed`), `status` (`status.changed`, `status.stalled`), `agent` (`agent.session_changed`, `agent.turn_finished`), `inbox` (`inbox.question_added`, `inbox.question_resolved`), `mail` (`mail.sent`, `mail.delivered`, `mail.updated`), and `config` (`config.reloaded`).

---

## 3.6. Headless TUI Harness (`new-session`, `send-keys`, `wait --screen-contains`)

An expect-style loop for testing TUIs, using the same VT parser the GUI shows. No GUI or tmux is needed:

```bash
iskra new-session t --size 100x30 --hidden -- htop    # prints session=… tab=… pane=…  (--json too)
trap 'iskra kill-session t' EXIT
iskra wait t:1 --screen-contains "F10Quit" --timeout 5
iskra send-keys t:1 F6
iskra wait t:1 --screen-contains "Sort by" --stable 200 --timeout 5
iskra capture t:1                                     # assert on the visible screen
iskra resize-session t 60x20                          # then check how the TUI reflows
```

- **`new-session <name> [--size COLSxROWS] [--cwd D] [--hidden] [--json] [-- cmd...]`** creates a
  session with no client attached. With `--size` the size is pinned: a GUI attaching to watch doesn't
  resize it. Without a command it runs your shell. It starts in the current directory; `--cwd` starts
  it in another one and makes that the session's root, where its new tabs open. The session ends when
  its last pane exits, so capture before the program quits.
- **`resize-session <session> <COLSxROWS>`** gives a session a new size without a window. It works
  on pinned sessions too, and they stay pinned.
- **`--hidden`** keeps the session out of the GUI sidebar, session switcher, `iskra attention`, `Ctrl+b a`
  and desktop notifications, so test runs never page you. `iskra status` and target resolution still
  see it (`"hidden": true` in `--json`), and a question that `iskra ask-human` asks there waits in the
  Inbox.
- **`wait <target> --screen-contains TEXT [--stable MS] [--timeout SEC]`** polls the visible screen every
  50 ms until it contains `TEXT` (plain substring) and, with `--stable`, hasn't changed for `MS`.
  `--stable` alone waits for the screen to go quiet. Exit codes: `0` matched, `124` timeout, `7` pane gone.
- **`send-keys`** accepts tmux-style names (`Enter`, `Esc`, `Tab`, `C-c`, `M-x`, arrows, `Home`/`End`,
  `PageUp`/`PageDown`, `Insert`/`Delete`, `F1`–`F12`); anything else is sent as text. `C-`,
  `M-` and `S-` go in front of any of them (`C-Space`, `M-Enter`, `C-Up`). The program gets each key as
  if it was pressed in the pane: application cursor keys and the Kitty keyboard protocol are followed.
- Target the session's first tab as `t:1`, or use the pane id printed by `new-session` (`%7`).

---

## 3.6b. Copy an Earlier Command Output or Agent Reply

The palette's `Prompt: Command Output / Agent Reply History` (action `output_history`, no default
key) lists what the focused pane's past commands printed and its agent replied, newest first. `Enter`
copies the whole output or reply.

- **Commands** show how many rows they printed and their last line. They need OSC 133 shell
  integration; up to 200 that printed something and are still in scrollback are listed.
- **Agent replies** show the prompt they answer, the agent, how many lines they have and the first
  one. They need an agent that reports its turns (§3.8), are copied as the Markdown the agent
  reported, and stay listed after their rows left scrollback, up to the 32 turns kept per pane.

Type to filter by any of that: `reply` narrows the list to agent replies.

```toml
[keys.leader_bindings]
"y" = "output_history"
```

If a command's output left scrollback, or the pane was resized while the list was open, a toast says
so and nothing is copied. To find an output by its contents, search in copy mode (`/`) and press `Y` on a
match.

---

## 3.7. Send Command Output to an Agent

Hand a failing test or build to the agent in the same tab without copy-paste. It needs OSC 133 shell
integration in the source pane, and an agent that reports an `app=` status (see §1) or its session
(§4.5).

- **Copy Mode `a`:** sends the command output block under the cursor.
- **Palette → `Agent: Send Last Command Output / Agent Reply`:** sends the focused pane's last block. Bind it with `"<keys>" = "send_last_output"` under `[keys.direct]` or `[keys.leader_bindings]`.
- **Hint action `SEND`:** pick a hint and press `a` to paste a hinted path, URL or SHA into the
  agent.
- **CLI:** `iskra send <agent> --from-last-output <pane>`. `--require-agent` refuses a pane where no
  agent runs any more, where a shell would run the text as commands (exit code 3).

**Which agent:** an agent pane in the same tab, most recently focused first. With none there, the only
agent anywhere is used, or a picker opens when there are several. The source pane itself and hidden
sessions are never targets.

**What arrives:** one bracketed paste with `Output of pane %12 (~/workspace/iskra):` and the output,
without Enter, so you type the instruction yourself. It is refused while the agent is `waiting`, so it
never lands in a permission prompt. Output above `send_inline_max_bytes` is written to a file instead,
and the paste reads `Output of pane %12 (~/workspace/iskra), 812 lines: @/run/user/1000/iskra/context/…txt`:

```toml
[agents]
send_inline_max_bytes = 16384        # 0 = always use a file
# Default "$XDG_RUNTIME_DIR/iskra/context". `~` and `$VAR` expand. A relative path is resolved
# against the agent pane's cwd, so a sandboxed agent can read it (add it to .gitignore):
context_dir = ".iskra/context"
```

Files are private (`0600`, directory `0700`) and pruned after a day.

---

## 3.8. Agent Turns: Jump Between and Copy Agent Replies (`OSC 7502`)

Agent turns behave like shell commands with OSC 133: every turn start is a jump stop, and the block
under the cursor can be copied or sent. What gets copied is the reply the agent reported, as clean
Markdown, never the TUI's spinners, tool boxes or hard wraps.

- **Jump:** `Ctrl+Shift+Up` / `Ctrl+Shift+Down` and copy mode `{` / `}` stop at turn starts as well as
  shell prompts. The first pair scrolls the view; `{` / `}` move the cursor, so `{` then `Y` copies
  the block you landed on.
- **Copy:** in copy mode, `Y` copies the reply of the turn the cursor is in, `O` selects its rows on
  screen, and `a` sends it to another agent. Palette `Prompt: Yank Last Command Output / Agent Reply`
  (and `Select …`) act on the newest block, whichever kind it is. A row belongs to the nearest anchor
  above it, a shell prompt or a turn start. While a turn is still running, its block falls back to
  the previous finished turn. To pick an earlier reply from a list, use the history (§3.6b).
- **Send:** `Agent: Send Last Command Output / Agent Reply` (or copy mode `a`) pastes
  `Reply from pane %12 (claude-code, ~/wt/x):` and the reply into the target agent, with the same
  target rules, `waiting` refusal and context-file threshold as §3.7.
- **CLI:**

```bash
iskra capture 12 --last-turn            # the last reply, byte for byte
iskra capture 12 --last-turn --json     # {"pane":12,"turn":{"app":…,"prompt":…,"bytes":…,"lines":…},"text":…}
iskra turns 12                          # every reply pane 12 keeps, newest first: N, app, lines, prompt, first line
iskra turns 12 --json                   # {"pane":12,"turns":[{"n":1,"app":…,"prompt":…,"first_line":…,"lines":…,"text":…}]}
iskra send codex --from-last-turn 12    # pane 12's last reply into the Codex pane
iskra events --json --filter agent.turn_finished   # an orchestrator's trigger: on a turn, capture, send
```

**Where turns come from.** The Claude Code plugin (§4.6) reports them from its hooks:
`UserPromptSubmit` marks the turn start and `Stop` sends the reply (`last_assistant_message`, or the
transcript's last turn), both through `iskra set-turn --from-claude-hook`. The Pi extension (§4.8) does
it from Pi's events. Any other agent or script can do the same:

```bash
iskra set-turn --begin --app my-agent --prompt "fix the test"   # marks the pane's cursor row
iskra set-turn --end --stdin < reply.md                          # records the reply
iskra set-turn --abort
```

An agent can also emit the [Agent Turn Protocol](protocols/agent-turn-protocol.md) in-band (`OSC 7502`
`begin` / Base64 `data` / `end`, probe with `ESC ] 7502 ; ? ST`). iskra then marks the exact cursor row
of each `begin`. Any program that writes to the pane can report a turn this way, so a reply that is
sent to another pane is labelled with the pane it came from. iskra keeps the last 32 turns per pane
(up to 1 MiB each, 4 MiB in total).

---

## 3.9. Notes on Agent Replies

A long reply often asks several things at once. Answer each one where it's written, then send every
answer back in one paste.

- **Add a note:** in copy mode, select text (`v`, `V`, `Ctrl+V` or a mouse drag) and press `c`. With no
  selection, `c` quotes the line under the cursor. A prompt asks for the note; `Enter` saves it, `Esc`
  drops it. Shorthands for the usual verdicts: `y` → *yes*, `n` → *no*, `?` → *explain this to me*,
  `~` → *not sure*. Anything else is kept as written. Copy mode stays open for the next note, and its
  status bar shows the count (`· 2 notes (C sends)`).
- **Send:** copy mode `C`, or palette `Agent: Send Notes` (bind with `"<keys>" = "send_notes"` under
  `[keys.direct]` or `[keys.leader_bindings]`). Notes on an agent pane's own text go back to that agent. Notes on a plain pane go to an
  agent the way §3.7 picks one. They arrive as one bracketed paste without Enter, so you can add a line
  before submitting:

  ```text
  Notes on your reply:

  1. > Rename `foo` to `bar` everywhere?
     yes

  2. > I could also drop the legacy path.
     explain this to me
  ```

  A paste to another agent is headed `Notes on pane %12 (~/wt/x):`. The `waiting` refusal and the
  context-file threshold from §3.7 apply. Notes leave the pane only once the server takes the
  paste; refused or failed ones are kept, and notes added while a send is under way stay.
- **Review / clear:** palette `Agent: Review Notes` (`review_notes`) lists the notes. Mark some with
  `Tab` and press `Enter` to drop them; `Enter` alone drops the highlighted one, and `Esc` keeps them
  all. `Agent: Clear Notes` (`clear_notes`) drops every note on the pane.

Notes belong to the pane and live on the server: every window shows the same ones, they survive
closing the window, and they go away when the pane exits. A pane keeps up to 1 MiB of them. Palette actions use the focused
pane's notes, or the only pane that has any.

### In Neovim (`contrib/nvim/iskra-annotate.lua`)

Copy mode notes the rows the agent's TUI drew. To annotate the Markdown the agent reported instead,
with your own Neovim (render-markdown.nvim, motions, search), bind
[iskra-annotate.lua](../contrib/nvim/iskra-annotate.lua) to a key:

```toml
[commands.annotate]
run = ["nvim", "-c", "IskraAnnotate"]   # with .setup() in your Neovim config (§5)
# or, without it:
# run = ["nvim", "-c", "lua dofile('/path/to/iskra/contrib/nvim/iskra-annotate.lua').open()"]

[keys.leader_bindings]
r = "run:annotate"
```

Press it on the agent's pane. A popup opens Neovim on the newest reply (`iskra turns`); `Esc` picks
another one through `vim.ui.select`, keeping the notes taken so far.

- **Note:** `Enter` on a line, or on a `v` / `V` selection, opens a note editor; `Enter` saves and
  `Shift+Enter` adds a line. `y`, `n`, `?` and `~` alone expand as in copy mode. `Enter` on a noted
  line edits its note, `x` drops it, `]n` / `[n` jump between notes.
- **Send:** `p` previews the paste, `Shift+Enter` pastes the notes into the agent's prompt without
  submitting, `Ctrl+Enter` submits them too (`:IskraAnnotateInsert` / `:IskraAnnotateSend` where a
  terminal can't tell those keys from `Enter`). The paste has copy mode's format and goes through
  `iskra send --bracketed`, so it is refused while the agent waits on a permission prompt, and
  submitting also passes `--require-agent`, so it is refused once the agent has exited; the notes
  then stay. After a delivery, Neovim quits and the popup closes. `q` quits, asking first while
  notes are unsent.

These notes live in that Neovim, not on the server. `:IskraAnnotate 12` opens pane 12's replies
in a new tab page of a Neovim you already run.

---

## 3c. Command Palette & Scriptable GPU UI (`iskra input` / `iskra pick`)

`iskra-gui` includes a native fuzzy **Command Palette** (`Ctrl+Shift+P` or `Ctrl+b :`, configurable via `"command_palette"`) exposing all built-in pane/tab/copy/hint/sidebar actions, interactive sub-prompts (`Theme: Switch Theme…`, which previews the highlighted theme live as you move through the list and restores the previous one on `Esc`, `Session: New Session…`, `Tab: Rename Tab…`, `Popup: Run Command…`), and any `[layouts.*]` and `[commands.*]` defined in `config.toml`.

### Notification history

A toast (a program's `OSC 9` / `OSC 777` notification, a config or shader error, a failed agent
action, `Copied`, …) stays a few seconds, shows one line of its text, and gives way to the next
one. The palette's `Help: Notification History` (action `toast_history`, no default key) lists the
last 100 shown in this window, newest first with their age. Type to filter; `Enter` copies the
whole text of the picked one, including what the toast cut off. The same toast repeated in a row
is listed once. The history lives in the GUI and ends with the window.

```toml
[keys.leader_bindings]
"N" = "toast_history"
```

With several windows on one session, a program's notification, the report of a finished command
and its clipboard writes (`OSC 52`) go only to the window you used last. So do notifications about
agents and their questions, whichever session each window shows; while you work in one iskra window,
the others stay quiet. A command that finished in another tab still marks that tab in all of them.

### Files dropped on a pane or pasted

Files dragged from a file manager and dropped on a pane are typed into it as their paths, one
shell word each (`/tmp/My\ Shot.png`), and that pane takes the focus. Files copied in a file
manager and pasted (`Ctrl+Shift+V`) arrive the same way, so a program reading the line (a shell,
an agent) can open the files. Dropped text is pasted as it is, and links stay links.

When the pane is on another host, the files (and whole directories) are first copied there over
the ssh connection the window already has, and the paths of the copies are pasted once they
arrive. Until then you can keep working; a toast says when a copy starts and why one failed. A
paste copies at most 1 GiB; use `iskra upload` (§6.2) for more.

An image on the clipboard or dropped (a screenshot, "copy image" in a browser) is saved as a file
on the pane's machine and its path is pasted, so an agent can look at it. When the clipboard
offers text too, the text is pasted.

Copies and images are kept in `~/.cache/iskra/pasted/` on the pane's machine for 7 days. A prompt
of the window (the palette, `iskra input`) takes neither images nor files for another host.
([ADR-0032](adr/0032-file-transfer-over-the-ssh-master.md))

### Closing a pane or a tab with a program in it

`Ctrl+b x`, `Ctrl+b &` and the sidebar's close key close a shell that waits at its prompt at
once. When a program has the terminal (a build, an editor, an agent, a pane started with a
command), iskra asks first and names it; `Esc` keeps it. `[terminal] confirm_close` is
`"running"` by default, `"always"` asks every time and `"never"` does not ask. The daemon decides
what is running, from the pane's foreground process; a shell's background jobs do not count. The
`iskra` CLI (`close-pane`, `close-tab`) and Lua actions close without asking.

`iskra close-tab 3` closes the tab in slot 3, the number in the tab bar, as `select-tab 3` shows it;
`--tab ID` takes the id `new-tab` prints. Without either, `close-tab`, `rename-tab`, `move-tab` and
`equalize` act on the tab they run in, even when another one is on screen; outside a pane, on the
active tab.

### Flash jump and hints across panes

Flash jump (`Ctrl+Shift+Space`, `Ctrl+b s`) and hints (`Ctrl+Shift+H`, `Ctrl+b u`) label every pane
visible in the window, not only the focused one. The focused pane's targets are labeled first, so
they keep the keys they would have on their own; the other panes follow in layout order, each from
its cursor outwards.

A flash jump is done once its label is typed. A hint then asks what to do with the target: the other
labels go away, and a menu next to the text shows the keys. They are the ones Copy Mode uses.

| Key | Hint action |
| --- | --- |
| `y` | `YANK`: copy the text |
| `p` | `PASTE`: type it into the pane you started from |
| `o` | `OPEN`: open the path or address ([below](#opening-files-and-links-iskra-open-open)) |
| `a` | `SEND`: paste it into an agent pane (§3.7) |
| `v` | `SELECT`: select it in Copy Mode |

So `Ctrl+Shift+H` `s` `o` opens the target labeled `s`. `Backspace` goes back to the labels and `Esc`
leaves; any other key does nothing. Copy Mode's own `S` does not ask: it selects the target.

In Copy Mode `o` opens the path or link under the cursor, so a flash jump and then `o` opens what you
jumped to. It also takes a bare file name such as `README.md`, which hints do not label. A directory
is entered in the pane the cursor is in. With a selection `o` moves to its other end, as in vi.

Picking a target in another pane:

- **Flash jump** and hint **`SELECT`** focus that pane and put Copy Mode on the target. From
  there `p` pastes the selection (or, with none, the cursor's line) into the pane you came from
  and returns to it, so any text on screen reaches your prompt in one trip. `y` still copies.
- Hint **`YANK`** copies, and **`PASTE`** types the text into the pane you started from. Focus
  stays where it was, so a path or SHA in the pane next door lands on your prompt.
- Hint **`OPEN`** resolves a relative path against the directory of the pane showing it. A file
  goes to the tab's Neovim; a directory is entered with `cd` in the pane you started from (§5).
- Hint **`SEND`** names the pane showing the text as the source (§3.7).

`p` works in any Copy Mode: entered in the pane itself, it pastes into that pane's own prompt, which
brings a line of scrollback back to the command line.

A path or URL too long for the pane is one target: where the terminal wrapped the line, hints read
on into the next row, highlight every row the token is on, and act on all of its text. `SELECT`
selects it to its end, and a selection copied from a wrapped line is one line, with no line break
where the pane's edge was. Ctrl+click (`[mouse] link_modifier`) on either row of a wrapped URL
opens the whole URL. This
follows the terminal's own record of where it wrapped a line, so text that a program broke into
lines itself (an editor, a pager or an agent's TUI drawing its own layout) is still read row by
row.

A zoomed pane or an open popup is labeled alone: nothing else can be seen, or take focus, while it
is up. Flash and hints started inside Copy Mode (`s`, `S`) stay in that pane, because a selection
cannot leave it. To label only the focused pane everywhere:

```toml
[flash]
scope = "pane"   # default "window"
```

### Links, and links to a pane

Hold `Ctrl` (`[mouse] link_modifier`) over a link and it is underlined, with what a click opens in
the bottom bar; the click opens it. Hint `OPEN` does the same from the keyboard. Both go through
`[open]` (see *Opening files and links* below). By default the desktop's handler (`xdg-open`, or `open` on macOS) gets `http`, `https`, `ftp`, `ftps`,
`mailto` and `file` addresses, on the machine the window is on. An address with another scheme
(`s3://`, `vscode://`) is a link when a rule or `default_uri` takes it. When it fails, a toast says so and
the address goes on the clipboard. An address with any other scheme (`javascript:`, an
application's own) is refused unless a rule says what to do with it, for example
`scheme = ["vscode"]` with `use = "yank"` to copy it.

A plain URL ends at a `)` or `]` that it did not open itself, so both addresses of a markdown badge
`[![x](https://a.example/b.svg)](https://a.example/c)` are found, and
`https://en.wikipedia.org/wiki/Go_(language)` is whole.

**A program can print a link to a pane.** The address is `iskra://pane/<id>`, where `<id>` is the
pane's `$ISKRA_PANE` (`iskra status` lists them):

```bash
printf '\e]8;;iskra://pane/%s\e\\go to the build\e]8;;\e\\\n' "$build_pane"
```

- A click on `iskra://pane/<id>` focuses that pane, in whichever tab or session of the same server
  it is.
- The address works as plain text too, for a program that cannot print OSC 8 links.
- Ids belong to one server, so the link means a pane of the server showing it. A toast says so when
  the pane is gone.

### Opening files and links (`iskra open`, `[open]`)

Shift+click on a path, hint `OPEN`, Ctrl+click on a link, `iskra open <target>` in any pane and
`iskra.open(...)` in Lua all ask the same `[open]` rules where a file, a directory or an address
goes ([configuration](configuration.md#opening-files-and-links-open), [ADR-0031](adr/0031-file-and-uri-opener-routing.md)).
With no rules, a file goes to the editor (a pane of the tab serving `open`, then the tab's Neovim,
then `[editor]`), a directory to `cd`, and an address to the desktop. A program in a pane opens
things the way you configured instead of choosing for you:

```bash
iskra open src/server.rs:120          # :line[:col] is read from the target, or given with --line/--col
iskra open ./build --right            # override where a new pane goes: --right|--down|--tab|--popup
iskra open https://example.org -b     # -b leaves the focus where it is
iskra open data.csv --dry-run --json  # which rule matches, and the argv it would run
iskra open --list                     # the rules, in order
iskra open a.rs:3 b.rs c.csv          # several targets, each by its own rule
```

With several targets, files for a new `[editor]` all go to the one Neovim that the first starts, and
a target whose rule wants the popup that an earlier one is in fails instead of closing it. The rest
still open, and the exit code is 1. `--json` prints one object per line.

The rules are those of the window that shows the pane's session: `iskra open` finds what the
target names and hands it to that window, which opens it as it opens a clicked path
([ADR-0039](adr/0039-iskra-open-is-routed-by-the-window.md)). In a pane of another host
(§6) that is still your config, so `yazi` there opens a table in your viewer and a page in your
browser. When no window shows the session, or the window does not take the target within two
seconds, the config of the machine `iskra open` runs on decides; `--dry-run` says which rule
that is. `desktop` and `yank` fail when the window has gone to another session by the time a
rule gets to them.

A relative path resolves against the directory `iskra open` runs in (`--cwd`, or `--pane ID` for
that pane's directory). The source pane is `$ISKRA_PANE`: a split splits it, `source.cwd` and
`source.host` match its directory and host, and a pane a rule starts gets it as `ISKRA_SOURCE_PANE`. From a popup, a split splits
the tab under it.

**yazi.** Let yazi hand every file it opens to iskra, so images, tables and code open where your
rules say (`~/.config/yazi/yazi.toml`, for yazi 26.9; older versions differ):

```toml
[opener]
iskra = [{ run = "iskra open %s", desc = "iskra open" }]

[open]
prepend_rules = [{ url = "*", use = "iskra" }]
```

yazi in a popup opening an image in a popup replaces itself with the image (`[open]
replace_popup = true`, the default). Set it to `false` to have such opens refused, or give images
`in = "tab"`.

The other way round, the plugin in [contrib/yazi](../contrib/yazi/iskra.yazi/main.lua) lets agents
and scripts see where yazi is and move it. Link it to `~/.config/yazi/plugins/iskra.yazi` (the Nix
package has it in `$out/share/iskra/yazi/iskra.yazi`; in Home Manager,
`programs.yazi.plugins.iskra = "${inputs.iskra}/contrib/yazi/iskra.yazi"`) and add
`require("iskra"):setup()` to `~/.config/yazi/init.lua`:

```bash
iskra pane state 42 hovered                       # the file under yazi's cursor; `cwd` is its directory
iskra pane call 42 show '{"path":"/src/lib.rs"}'  # move the cursor to a file
iskra pane call 42 cd '{"path":"/src"}'
```

**fzf.** Pick a file and open it as the rules say:

```bash
fzf --bind 'enter:execute-silent(iskra open {})'
rg -n TODO | fzf --delimiter : --bind 'enter:execute-silent(iskra open {1} --line {2})'
```

**Tables and images.** `visidata` for tables beside you, the Kitty graphics protocol for images in
a popup (iskra shows Kitty images):

```toml
[[open.rules]]
ext = ["csv", "tsv", "parquet", "xlsx"]
run = ["vd", "{path}"]
in = "split_horizontal"
ratio = 0.55

[[open.rules]]
ext = ["png", "jpg", "jpeg", "webp", "gif"]
run = ["kitten", "icat", "--hold", "{path}"]
in = "popup"
```

**Neovim.** With `iskra-follow.lua` loaded, Neovim serves `open`, and `use = "editor"` (the default
for files) sends files there, at their line. Without it a stock Neovim of the tab is found through
its socket (§5). To prefer a Neovim in any tab of the session, add a rule:
`rpc = { method = "open", scope = "session", fallback = { use = "editor_spawn" } }`.

**Agents.** An agent shows the user a file with `iskra open path --line N -b` and does not have to
know which editor or viewer the user runs. The `iskra` skill documents it.

### Named commands on a key

A `[commands.<name>]` entry in `config.toml` names a command. Bind a key to `"run:<name>"`, or pick `Command: Run <name>` in the palette:

```toml
[commands.lazygit]
run = "lazygit"                 # in = "popup" is the default

[commands.log]
run = ["sh", "-c", "git log --oneline | less"]
in = "split_vertical"           # or "split_horizontal", "tab"

[keys.leader_bindings]
g = "run:lazygit"

[keys.direct]
"ctrl+shift+l" = "run:log"
```

- The command runs on the server in a new pane, like `Popup: Run Command…`, so it works the same over `iskra remote`. The pane starts in the focused pane's directory and closes when the command exits.
- `run` as a string is split into words (quotes group, nothing is expanded) and run with no shell. For a pipe, a redirect or `$VAR`, give the argv as an array that starts a shell.
- The pane has the usual `ISKRA_SOCKET` / `ISKRA_SESSION` / `ISKRA_PANE`, so the command can be a script that calls `iskra` back. `ISKRA_PANE` is the new pane; `ISKRA_SOURCE_PANE` is the one that had the focus when the command started, so a script can act on it (§3.9 uses it). `Popup: Run Command…` sets it as well.
- Opening a popup replaces one that is already open.
- A binding to a name with no `[commands.<name>]` is reported as a config warning and ignored.
- Commands and keys are read only from your own `config.toml`. A project `.iskra.toml` cannot define either.

External scripts, shell functions, and coding agents can invoke the exact same native GPU modals (`rex.ui.input` / `rex.ui.pick` equivalents) over IPC without blocking background panes:

```bash
# Text input modal (exit 0 with value on stdout, 1 if cancelled, 124 on --timeout)
branch=$(iskra input \
  --title "New git branch" \
  --placeholder "feature/..." \
  --value "feature/" \
  --confirm "Create branch") && git switch -c "$branch"

# Password / secret prompt (masked with •)
token=$(iskra input --title "API Token" --password)

# Fuzzy picker modal (reads newline-delimited stdin or positional args)
git branch --format='%(refname:short)' | iskra pick --title "Switch branch"

# Delimited label/detail or value/label/detail + multi-select + JSON output
printf 'prod\tProduction\tus-east-1\nstaging\tStaging\teu-west-1\n' \
  | iskra pick --title "Deploy targets" -d $'\t' --multi --json

# `iskra ui input` / `iskra ui pick` are accepted as aliases.
```

## 3d. Agent-made TUIs and Live Dashboards (`iskra-tui`)

Claude Code (or any other agent/script) can open a terminal UI it writes for the task in a pane beside its own: buttons to approve a merge, a list or table to pick from, a form, or a dashboard with meters, sparklines and charts that fills in while a benchmark or test run goes. You use it with the keys or the mouse, and the agent gets back what you chose when it closes. While it is open, the TUI publishes its live state and exposes `snapshot`, `act`, `patch`, and `exit` via `iskra pane` structured capabilities ([ADR-0030](adr/0030-pane-structured-state-and-rpc.md)), so any agent can inspect, patch, or drive it over `iskra pane call` (locally or across `iskra remote`) with no separate MCP server process. It works like [rex-stack's](https://github.com/tornikegomareli/rex-stack#agent-made-tuis) agent-made TUIs, on iskra's own `split` / `wait` / `pane`.

The UI is a [json-render](https://github.com/vercel-labs/json-render) spec, drawn by `@json-render/tui`. `contrib/tui/` is a separate Claude Code plugin, `iskra-tui`, because it needs Node.js 24 or later, which iskra itself never depends on. It brings the `tui` skill and the `iskra-tui` helper:

```bash
iskra-tui prompt                         # components, props, actions, layout and the spec format
iskra-tui check spec.json                # the spec's problems, exit 1 if any
iskra-tui preview spec.json --size 100x30 [--feed feed.jsonl]
                                         # the screen as text, drawn off-screen, after the feed's patches
iskra-tui open spec.json [--feed feed.jsonl] [--down|--popup] [--focus]
                                         # split right of $ISKRA_PANE, print pane=<id> on stderr,
                                         # wait for it to close, print {"exitCode","result","state"}
iskra-tui open - --feed feed.jsonl <<'EOF' … EOF
                                         # the same, with the spec on stdin: written and opened in one command
iskra pane caps --all --json             # find the running TUI's pane id and RPC methods
iskra pane call <pane> patch '{"op":"add","path":"/state/rows/-","value":{"value":"t1","cells":["cargo test","ok"]}}'
iskra pane call <pane> snapshot --json   # inspect rendered components, state, and screen
iskra pane call <pane> act '{"steps":[{"ref":"ok","action":"press","args":["enter"]}]}'
```

- **On screen first:** the `tui` skill is written so that an agent's first command after loading it opens the TUI, and the data follows. The skill holds the component and layout reference itself, `open` refuses a spec with problems and prints them, and the spec can come on stdin, so nothing has to be read, checked or previewed before the pane appears.
- **Your focus stays put:** the TUI opens beside the agent without taking the focus, also when you are in another tab or session. `--focus` goes to it; `--popup` always takes the keyboard.
- **A progress dashboard with no spec to write:** `examples/progress.json` in the plugin is a template for a test run, a build, a benchmark or any job with steps. It draws a header, a meter, a trend line, a table, a Problems box and a Log box from state alone (`title`, `phase`, `detail`, `elapsed`, `bad`, `progress`, `summary`, `trend`, `trend_label`, `columns`, `rows`, `problems`, `log`), so opening it with `--feed` and appending `replace` patches is all it takes. `examples/cargo-test.ts FEED [cargo test arguments]` is such a feed for `cargo test`: it counts the tests first, turns libtest's output into patches a few times a second, reports the same progress to the sidebar with `iskra set-status --id tests`, and exits with cargo's code.
- **Live data:** send JSON patches directly with `iskra pane call <pane> patch …` (works across `iskra remote` with zero polling), or pass `--feed feed.jsonl` so a separate shell script can append JSONL patch lines. Values you changed in the TUI are not overwritten.
- **Real data only:** json-render's own prompt asks for "realistic sample data" to fill a screen. `iskra-tui prompt` drops that and tells the agent to show only data it read, measured or was given, with an empty state until live updates fill it.
- **No secrets:** what is typed in a TUI is in the pane's state, in the outcome and on the screen, where any agent can read it. Ask for a password with `iskra input --password`.
- **No separate MCP daemon:** the TUI registers `snapshot`, `act`, `patch`, and `exit` on its own `$ISKRA_PANE` via `iskra pane serve` and publishes `tui`, `status`, `opened_by`, and `state` as structured pane state, so Claude Code, Codex, Gemini, and Lua/shell scripts all use the same `iskra pane` verbs.
- **Waiting:** the helper waits with `iskra wait <pane>`, which returns when the TUI's pane exits (code 7), so there is no polling. Claude runs `open` as a background command and is told when it ends.
- For one question or one pick, `iskra input` / `iskra pick` above are lighter: they need no Node.js and draw as GPU chrome.

Install: `nix build .#tui` gives `iskra-tui` and the plugin at `$out/share/iskra/tui-plugin` (`claude --plugin-dir …`), with Node.js and `iskra` pinned to the store. The repository's dev shell has `iskra-tui` too, built to run the `iskra` on PATH, and Node.js 24 for working on `contrib/tui`. The NixOS module adds it to its `claude` wrapper with `programs.iskra.claudeCode.tui.enable = true`. Without Nix, `claude plugin install iskra-tui@iskra` from the repository's marketplace, then run `npm ci --omit=dev` in the installed plugin's folder (the helper says where if you don't).

---

## 4. Declarative Layouts, Project Sessions & Native Git Worktrees (`iskra projects`, `iskra wt`)

### Project sessions (`Ctrl+b O`, `[projects]`, `[terminal] new_tab_cwd`)

Whether you organize work as **one tab per project** or **one session per project (with tabs for worktrees)**, `iskra` supports both:

```toml
[terminal]
# Where new tabs start when no explicit directory is given:
# "session" (default: Session.cwd when set, else the focused pane's directory, or the main
# checkout when that is in a linked git worktree), "pane" (always the focused pane's), or "home".
new_tab_cwd = "session"

[projects]
dirs = ["~/workspace"]   # parent directories scanned for projects
depth = 1                # subdirectory depth (1 to 4)
git_only = true          # true: only `.git/` repos (skips linked worktrees and empty dirs)
# default_dir = "~/workspace"  # where new projects created from the picker go (defaults to dirs[0])
```

- **Open Project picker (`Ctrl+b O`, palette `Session: Open Project…`, action `open_project`):** scans `[projects] dirs` in the background (locally or over `iskra remote`), badges repos that already have a live session, and switches to or creates a session rooted at the chosen project (`Session.cwd`). Typing a name that doesn't match an existing project (or an explicit `~/...` / `/...` path) offers **`+ Create <name>`** to `mkdir -p` the directory and open a new project session immediately. With nothing to list, the picker says why, e.g. that `[projects] dirs` is not set.
- **Tab vs. split directories:** in a session with a root directory, new tabs (`Ctrl+b c`, sidebar `n`) start at `Session.cwd` (the project root), while splits (`Ctrl+b %` / `"`) stay in the focused pane's directory (e.g. a worktree). A plain session, one without a root, starts in your home directory, and its new tabs open in the focused pane's directory; from a linked git worktree they open at the top of the repository's main checkout. `new_tab_cwd = "pane"` stays in the worktree. A repository that is bare has no main checkout, so there a new tab stays in the worktree too.
- **Pin or clear a session root anytime:** palette `Session: Set Root Directory (Current Pane)` (`set_session_cwd`) or:

```bash
iskra projects list [--json]
iskra projects open <name|path> [--create] [--json]
iskra set-session-cwd [dir] [--session S] [--clear]
```

### Layouts & worktrees (`iskra wt`)

Define reusable multi-pane layouts and worktree defaults in `~/.config/iskra/config.toml` or a project-local `.iskra.toml`:

```toml
[worktree]
dir = "../{project}__worktrees"
default_agent = "claude"
default_layout = "dev"
merge_strategy = "rebase"
copy_files = [".env"]
symlink_files = ["node_modules"]
post_create = ["npm install"]

[layouts.dev]
panes = [
  { command = "nvim", focus = true },
  { split = "horizontal", ratio = 0.55, command = "<agent>" },
  { split = "vertical", ratio = 0.65 },
]
```

A project's `.iskra.toml` can start commands, so iskra uses it only after you have read it and run
`iskra trust` in that directory. Every change to the file, a `git pull` included, needs that again; until
then `iskra wt add`, `iskra wt merge` and `iskra layout-apply` stop and say so. `iskra untrust` takes it back.

`<agent>` is the pane that runs the agent. `iskra fork --wt` and `iskra handoff --wt` need a layout that
has one: the forked session or the brief goes to it.

`dir` is the directory new worktrees go in; the default puts them next to the main checkout.
`{project}` is the main checkout's directory name, `~` and `$VAR` are expanded, and a relative path
starts at the main checkout. To keep them out of sight, for example:

```toml
[worktree]
dir = "~/workspace/.worktrees/{project}__worktrees"
```

A `symlink_files` entry that git ignores in the main checkout is also listed in the repository's
`.git/info/exclude`, so that `git add -A` in the worktree does not commit the link.

Worktrees that already exist stay where they are, and the other `iskra wt` verbs still find them,
because they ask git.

If you use direnv, a new worktree's `.envrc` is allowed for you when the checkout it was made from has
the same `.envrc` at its root and you have allowed it there. If the two differ, or you never allowed the
original, direnv asks as usual. This covers everything that makes a worktree: `wt add`, `fork --wt`,
`handoff --wt`.

Antigravity CLI (`agy`) trusts a directory by its exact path, so it would ask "Do you trust the contents of
this project?" in every new worktree. When you have trusted the checkout a worktree is made from, iskra adds
the worktree to `trustedWorkspaces` in `~/.gemini/antigravity-cli/settings.json`. As in that checkout, the
trust holds for whatever branch is there, so think twice before `wt add` of a branch from somebody else: agy
runs the hooks of a project it trusts.

Then manage isolated git worktrees paired with `iskra` tabs:

```bash
# Create worktree + copy/symlink files + run post_create + open iskra layout tab
iskra wt add feat/auth -b -p "Implement OAuth token refresh"
iskra wt add feat/auth --headless --json   # create worktree only, emit JSON receipt

# List worktrees enriched with live iskra tab & agent statuses
iskra wt list
iskra wt list --json

# Open/focus, close tab, merge (rebase/squash/merge + cleanup), or remove
iskra wt open feat-auth
iskra wt close feat-auth
iskra wt merge feat-auth --rebase
iskra wt merge feat-auth --dry-run   # say what would be merged, and how, without doing it
iskra wt remove feat-auth --force
iskra wt path feat-auth
```

A new branch starts at `--base`, else `[worktree] base_branch`, else the branch of the checkout the
command runs in; `HEAD` is that checkout's too. If a file operation or `post_create` fails, the
worktree stays, and running the same `iskra wt add` again finishes its setup.

**Bare repositories** (`project/.bare` or `project.git` with worktrees beside it) work too. The
worktree on `[worktree] base_branch`, else on the bare repository's `HEAD`, stands for the main
checkout: its `.iskra.toml` and files are the ones used. A relative `dir` starts at the bare
repository, or at the directory around a hidden one, and `{project}` is that directory's name.

`remove` and `merge` delete the branch if its commits are in the branch it merges into (or git finds
them merged); a branch they keep is named. A tab that also has panes outside the worktree stays open.

---

## 4.5. Agent Session Interop: fork, review, hand off (Slice 8)

iskra can act on the **conversation** running in an agent pane, not just its screen. It needs to know
which conversation that is. The Claude Code plugin ([§4.6](#46-claude-code-plugin--hooks)) reports it from
`SessionStart`/`SessionEnd`; by hand, the hook command is `iskra set-agent-session --from-claude-hook`
on both events.

The hook reads Claude Code's hook JSON from stdin, prints nothing and always exits 0, also outside
iskra. `iskra status --json` then shows `agent_session: {app, id, transcript, cwd}` on that pane; `/clear`
replaces it and quitting clears it. The [Pi extension](#48-pi-extension) reports Pi's. Other agents can
report themselves with `iskra set-agent-session --app A --id ID [--transcript P] [--cwd D] [--owner PID]`,
and end the conversation with `--clear --id ID`, which leaves a newer one alone. With the pid of the
agent the conversation also comes back [after a reboot](#after-a-reboot), and only that agent can
change the record while it runs. It has to run in the pane's terminal, so an agent started by another
agent doesn't count.

```bash
# Fork the conversation into a split next to it (or --down / --tab / --popup)
iskra fork                       # source = $ISKRA_PANE, or pass a pane: iskra fork %12

# Fork it into a NEW git worktree: branch fork/<repo>-N at the source HEAD, uncommitted
# changes (tracked + untracked) carried over, layout tab opened, the fork told where it now lives
iskra fork --wt                  # or: --wt my-branch, -p "try approach B", --no-carry
iskra wt add try-b --fork        # same thing, from the worktree side
iskra fork --wt --or-new         # on a pane with no agent: a fresh worktree on wt/<repo>-N at the
                                 # pane's HEAD (nothing carried) with [worktree] default_agent started
iskra fork --wt --new            # the same fresh worktree from any pane, even one with an agent
iskra wt list                    # forks show ⑂ <branch>@<sha>

# A different installed agent reviews the changes, read-only (Claude plan mode / Codex read-only /
# Pi without its tools that write files; it still has bash, and Pi has no sandbox)
iskra review                     # --agent codex, --scope worktree|staged|branch

# Merge a fork back (see "Merging a fork" below)
iskra wt finish fork-iskra-1     # ask its agent to /iskra:merge: commit, merge, clean up
iskra wt merge fork-iskra-1      # or do the mechanical merge yourself

# Hand the task to another agent with a brief (recent turns, git state, or screen tail)
iskra handoff --to-agent codex -p "finish the migration"
iskra handoff --to-pane %7 --submit         # bracketed paste; refused while %7 is waiting (exit 3)
iskra handoff --wt --to-agent codex          # into a new worktree
```

In the GUI: `Ctrl+b F` fork, `Ctrl+b W` fork into a worktree (asks for the branch), `Ctrl+b A` new
worktree (asks too, never forks), `Ctrl+b V` review, `Ctrl+b X` hand off (picker), `Ctrl+b M` merge the
focused worktree (`wt finish`), also in the command palette. They act on the focused pane; errors appear
as a toast. The branch prompt is filled in with a free name: `Enter` takes it, `Ctrl+U` clears it
(as in any text prompt) so you can type your own. With no name the
prompt says so and stays open; `Esc` cancels.

`Ctrl+b W` (`fork_agent_worktree`) runs `iskra fork --wt --ask --or-new`: on an
agent pane it forks the conversation into the worktree; on a pane with no agent (a shell, an editor)
it opens a fresh worktree and agent instead, and the prompt reads "New worktree" rather than "Fork pane N".
A pane whose agent reports status but no session record is still refused, since starting over there
would silently drop the conversation you meant to fork.

`Ctrl+b A` (`new_worktree`, palette `Agent: New Worktree`) runs `iskra fork --wt --ask --new`: always
a fresh worktree with `[worktree] default_agent`, also from an agent pane. It branches from the `HEAD` of
the checkout that pane works in and leaves the conversation and uncommitted changes behind. The source
branch is recorded like a fork's, so `Ctrl+b M` / `iskra wt merge` merge it back there.

### Merging a fork

As in workmux, the agent does the part that needs judgement and the CLI does the mechanics.
`iskra wt finish` (or `Ctrl+b M`) types `/iskra:merge` into the worktree's Claude Code or Pi pane. The skill
commits everything with a real message and asks `iskra wt merge --dry-run` how the branch is merged:
by `[worktree] merge_strategy` (`rebase`, `squash` or `merge`), as when you run `iskra wt merge`
without a flag. With `rebase` it rebases onto the base branch. With `squash` or `merge` it leaves the
commits as they are, and merges the base branch into the fork only when the two conflict. Either way
it resolves the conflicts, asking you if unsure. Then it runs `iskra wt merge`, which:

- merges into the branch the worktree was made from (`git config branch.<fork>.iskra-base`, written
  by `iskra fork --wt` and `iskra wt add`), else `[worktree] base_branch`, else the branch the main
  checkout is on; `--into` overrides;
- follows the branch the worktree was made from when that one is merged first. If `iskra wt merge`
  merged and deleted it, the forks made from it now merge where it went (fork `a2` of `a`, merge `a`
  into `main`, and `a2` merges into `main`). If it is still there but already merged (`--keep`,
  `git merge`, a pull request, also squashed or rebased), or was deleted some other way, the merge
  refuses and names the branches to pass with `--into`; `/iskra:merge` asks you which one. A branch
  without commits of its own yet does not count as merged;
- merges in whichever worktree has that branch checked out (the source checkout), not always the main one;
- refuses before touching anything if the fork has uncommitted changes or no new commits, or if it
  adds a path where the target checkout has files that git ignores (git would replace them silently);
- handles the copies the fork carried: an uncommitted change in the target checkout that is still
  exactly what was carried (`refs/iskra/carried/<fork>`) or exactly what the fork now has is
  **stashed** (`iskra: superseded by <fork>`, never discarded). Any other uncommitted change there
  belongs to whoever works in that checkout, so the merge refuses and lists the files;
- with `--squash` or `--merge`, refuses a merge that conflicts and names the files. When git refuses
  later on (a hook, say), the target checkout gets its branch and its uncommitted changes back;
- removes the worktree, branch, carried ref and tab (unless `--keep`), which ends the fork's session.

Agent command lines come from adapters. Override a built-in or add an agent in `config.toml`:

```toml
[agents]
reviewer = "codex"               # preferred reviewer
handoff_turns = 6                # turns in a handoff brief
handoff_max_bytes = 8192
# review_prompt = "... {diff_cmd} ... {source_app} ... {branch} ..."

[agents.adapters.claude-code]
review = ["claude", "--permission-mode", "plan", "--model", "opus", "{prompt}"]

[agents.adapters.my-agent]
fork = ["my-agent", "--fork", "{id}", "{prompt?}"]
prompt = ["my-agent", "{prompt}"]
```

Claude Code, Codex and Pi are built in. A brief takes its turns from the transcript of Claude Code or Pi
(of Pi's session tree, the branch you are on), else from the turns the agent reported (§3.8), else it
has the last screen.

`{id}` is the session id and `{prompt}` the first prompt. An element that is exactly `{prompt?}` is
dropped when there is no prompt. Placeholders are substituted per argument, never through a shell.
`resume` goes on with a conversation [after a reboot](#after-a-reboot).

### 4.6. Claude Code plugin & hooks

`contrib/claude-plugin/` is a Claude Code plugin bundling all iskra hooks and skills:
- **Status hooks** (§1, `agent-status.sh`): `UserPromptSubmit`, `PostToolUse`, `PostToolUseFailure`, `Notification` (`permission_prompt` / `elicitation_dialog`), `Stop`, `StopFailure`, `Interrupt`
- **Turn hook** (§3.8, `agent-turn.sh`): `UserPromptSubmit` + `Stop` (`iskra set-turn --from-claude-hook`)
- **Session hook** (§4.5, `agent-session.sh`): `SessionStart` + `SessionEnd` (`iskra set-agent-session --from-claude-hook`)
- **Neovim follow hook** (§5, `agent-follow.sh`): `PostToolUse` on `Edit|MultiEdit|Write` (`iskra editor reveal --from-claude-hook`)
- **Skills:** `/iskra:merge` (for forked worktrees), `/iskra:supervise` (§4.7) and the `iskra` skill (an agent-facing guide to driving iskra from inside a pane; for other agents, run `iskra skill print >> AGENTS.md`). A unit test in `iskra-cli/src/skill.rs` fails if the skill drifts from the CLI's usage text.

Install the plugin (or wire the hooks manually) in one of these ways:

**Home Manager / Nix:**

The flake exposes `packages.<system>.claude-plugin` (also at `$out/share/iskra/claude-plugin` in the
main `iskra` package). Every hook script in that derivation has `ISKRA_BIN` pinned to that build's
`iskra` binary, so plugin and CLI never drift:

```nix
let
  iskraPlugin = inputs.iskra.packages.${pkgs.stdenv.hostPlatform.system}.claude-plugin;
in {
  # Option A: pass the plugin directory to Claude Code (e.g. via wrapper or alias):
  #   claude --plugin-dir ${iskraPlugin}
  #
  # Option B: symlink into a fixed path and register via `claude plugin marketplace add`:
  xdg.dataFile."iskra/claude-plugin".source = iskraPlugin;

  # Option C: wire hooks directly into ~/.claude/settings.json via home.file / programs.claude-code:
  #   "${iskraPlugin}/hooks/agent-status.sh"
  #   "${iskraPlugin}/hooks/agent-turn.sh"
  #   "${iskraPlugin}/hooks/agent-session.sh"
  #   "${iskraPlugin}/hooks/agent-follow.sh"
}
```

**Non-Nix (Claude Code plugin marketplace — recommended):**

```sh
claude plugin marketplace add /path/to/iskra    # or git URL of this repo
claude plugin install iskra@iskra
```

Or load directly from a checkout while developing:

```sh
claude --plugin-dir /path/to/iskra/contrib/claude-plugin
```

**Non-Nix (manual hooks in `~/.claude/settings.json` without the plugin):**

```json
{
  "hooks": {
    "SessionStart": [{ "hooks": [{ "type": "command", "command": "/path/to/iskra/contrib/claude-plugin/hooks/agent-session.sh" }] }],
    "SessionEnd":   [{ "hooks": [{ "type": "command", "command": "/path/to/iskra/contrib/claude-plugin/hooks/agent-session.sh" }] }],
    "UserPromptSubmit": [{
      "hooks": [
        { "type": "command", "command": "AGENT_APP=claude-code /path/to/iskra/contrib/claude-plugin/hooks/agent-status.sh working" },
        { "type": "command", "command": "/path/to/iskra/contrib/claude-plugin/hooks/agent-turn.sh" }
      ]
    }],
    "PostToolUse": [
      { "hooks": [{ "type": "command", "command": "AGENT_APP=claude-code /path/to/iskra/contrib/claude-plugin/hooks/agent-status.sh working" }] },
      { "matcher": "Edit|MultiEdit|Write", "hooks": [{ "type": "command", "command": "/path/to/iskra/contrib/claude-plugin/hooks/agent-follow.sh" }] }
    ],
    "PostToolUseFailure": [{ "hooks": [{ "type": "command", "command": "AGENT_APP=claude-code /path/to/iskra/contrib/claude-plugin/hooks/agent-status.sh working" }] }],
    "Notification": [
      { "matcher": "permission_prompt",  "hooks": [{ "type": "command", "command": "AGENT_APP=claude-code /path/to/iskra/contrib/claude-plugin/hooks/agent-status.sh waiting \"needs approval\" permission" }] },
      { "matcher": "elicitation_dialog", "hooks": [{ "type": "command", "command": "AGENT_APP=claude-code /path/to/iskra/contrib/claude-plugin/hooks/agent-status.sh waiting \"needs input\" question" }] }
    ],
    "StopFailure": [{ "hooks": [{ "type": "command", "command": "AGENT_APP=claude-code /path/to/iskra/contrib/claude-plugin/hooks/agent-status.sh error" }] }],
    "Interrupt": [{ "hooks": [{ "type": "command", "command": "AGENT_APP=claude-code /path/to/iskra/contrib/claude-plugin/hooks/agent-status.sh idle" }] }],
    "Stop": [{
      "hooks": [
        { "type": "command", "command": "/path/to/iskra/contrib/claude-plugin/hooks/agent-turn.sh; AGENT_APP=claude-code /path/to/iskra/contrib/claude-plugin/hooks/agent-status.sh done" }
      ]
    }]
  }
}
```

Remove any hand-written iskra hooks from `~/.claude/settings.json` if you later install the plugin,
otherwise they will run twice.

### 4.7. Supervising another agent (`/iskra:supervise`)

A supervisor/worker loop, after [laiso/tj-loop](https://github.com/laiso/tj-loop): one Claude Code
session watches another agent's pane until its task is done. The worker keeps its context; the
supervisor only judges and, when needed, sends one short instruction.

```text
/iskra:supervise 42 make the parser tests in crates/parser pass
/iskra:supervise feat-auth                       # goal taken from the worker's first turn, confirmed with you
/iskra:supervise --wt feat/parser Implement the parser described in docs/parser.md
/iskra:supervise 42 --max-nudges 5 finish the migration
```

How it runs ([skill](../contrib/claude-plugin/skills/supervise/SKILL.md)):

- **Wakes on events, not a timer.** `iskra wait <pane> --stalled` returns when the worker is
  `done`, `waiting`, in `error`, or stalled (§1.1). No `/loop` heartbeat is needed.
- **Reads before it acts:** the status, the last turn (`capture --last-turn`) and the screen.
- **`done` but not finished:** one instruction that names the next step. A question about scope
  or design goes to you.
- **`waiting`:** never answered. iskra already alerts you; the supervisor waits until you've
  answered.
- **Stalled:** the screen is checked first. A long `cargo test` or `nix build` sends no status
  reports and looks like a stall, so new output or a running tool call counts as busy and gets
  more time. Only a worker idle at its prompt, or silent on the same call for a long time, is nudged.
- **One nudge per stop**, at most `--max-nudges` in total (default 3). A second stall at the same
  point, a declined instruction, or a used-up budget hands the task to you.
- **Stops** when the goal is met, checked against evidence (git state, test output) rather than the
  worker's word, or when the pane exits. It never merges, pushes, closes panes or answers
  prompts. Inside an iskra pane, its own sidebar row shows `supervising %42: 1/3 nudges`.

The supervisor can run anywhere the CLI reaches the worker's server: in a split next to it, or on
your laptop through `iskra remote <host> --detach` (§6).

### 4.8. Pi extension

[`contrib/pi/`](../contrib/pi/index.ts) is an extension for [Pi](https://pi.dev) 1.1 or later. Written
against Pi 1.12 and tried in 1.6. In an iskra pane it does what the Claude Code plugin does there, through the same CLI:

- **Conversation** (§4.5): which session the pane runs, also after `/new`, `/resume` and `/fork`. When you
  quit Pi it ends; when Pi is killed, or the machine goes down, it is there to
  [come back to](#after-a-reboot). A run with `--no-session` has none.
- **Turns** (§3.8): your prompt and Pi's last message, as Markdown. A message you send while Pi works
  belongs to the same turn. A run that you stop, or that fails, leaves no reply.
- **Neovim follow mode** (§5): `iskra editor reveal` for each file Pi edits or writes.
- **Skills:** the `iskra` skill, `supervise` (§4.7, as `/skill:supervise`), and the command
  `/iskra:merge`, which `iskra wt finish` types.
- **The pane's state and methods:** `iskra pane state <pane>` shows `model`, `thinking`, `busy` and
  `session_id`. `iskra pane call <pane> prompt '{"text":"run the tests"}'` sends a prompt, which waits for
  the current run to end, and `iskra pane call <pane> abort` stops the run.

Pi's status is not the extension's work: Pi reports it itself (§1). Outside iskra, or without the `iskra`
CLI, the extension registers nothing, and in `pi -p`, JSON and RPC runs it reports nothing. Set `ISKRA_BIN`
to use another `iskra` than the one on `PATH`.

Install it in one of these ways, and only one, or each turn is reported twice:

- **NixOS:** `programs.iskra.pi.enable = true` ([docs/install.md](install.md#pi-extension)).
- **Nix:** the directory `inputs.iskra.packages.<system>.pi-extension` (also at
  `$out/share/iskra/pi-extension` in the `iskra` package) calls the `iskra` of its own build. List it in
  Pi's `~/.pi/agent/settings.json`: `{ "extensions": ["<the directory>"] }`.
- **Without Nix:** `pi install /path/to/iskra/contrib/pi`.
- **For one run:** `pi --extension /path/to/iskra/contrib/pi`.

[Agent-made TUIs](#3d-agent-made-tuis-and-live-dashboards-iskra-tui) are a skill of their own, because they
need Node.js 24: `pi --skill /path/to/iskra/contrib/tui/skills/tui`, or
`programs.iskra.pi.tui.enable = true`.

After a change, run its tests with `node --test contrib/pi/test/extension.test.ts`. They send it Pi's
events, with a stand-in for `iskra`. The GUI scenarios with `pi` in their name run it against the real
server and CLI, with a stand-in for Pi (`contrib/pi/test/pi`).

### 4.9. Antigravity CLI plugin

[`contrib/agy/`](../contrib/agy/hooks/report.sh) is a plugin for Antigravity CLI (`agy`), written against
1.5.16. Its hook tells iskra, through the same CLI as the other integrations:

- **Conversation** (§4.5): which one the pane runs, from the first prompt on. agy says nothing when you open an
  old conversation, so that one is known from the next prompt. A few seconds after agy exits it ends.
- **Turns** (§3.8): your prompt and the model's last message, as Markdown. agy says nothing about a run that you
  cancel, which leaves no reply. While a subagent works agy may reply more than once to one prompt; each is a turn.

What subagents do is left out, and so is an `agy -p` that another agent runs. The status is not the plugin's
work: agy reports it itself (§1). The hook needs `jq`; outside iskra, or without `jq` or the `iskra` CLI, it does
nothing.

Install it in one of these ways:

- **Home Manager / Nix:** agy loads no plugin through a link, but it does load a `hooks.json`, and the one in the
  package names its script by its full path and brings `jq`:
  `home.file.".gemini/config/hooks.json".source = "${inputs.iskra.packages.<system>.agy-plugin}/hooks.json";`
- **Without Nix:** `agy plugin install /path/to/iskra/contrib/agy`, which copies it. Run it again after an update.

`agy` is not a built-in agent (§4.5), so tell iskra how to start it:

```toml
[agents.adapters.antigravity]
bin = "agy"
prompt = ["agy", "-i", "{prompt}"]
review = ["agy", "--mode", "plan", "-i", "{prompt}"]
resume = ["agy", "--conversation", "{id}"]
```

There is no `fork`: agy only forks from inside, with `/fork`.

The GUI scenario `agy_reports_its_conversation_and_turns` runs the hook against the real server and CLI, with a
stand-in for agy (`contrib/agy/test/agy`).

---

## 5. Neovim Integration (`smart-splits.nvim`, `claudecode.nvim`, & Follow Mode)

Hint `OPEN`, `Shift`+click on a path and `iskra open` follow `[open]` (§3c, *Opening files and links*). What follows is what the defaults (`use = "editor"` for a file, `use = "cd"` for a directory) do.

**Open paths in your running Neovim:** The regex-hint `OPEN` action (`Ctrl+Shift+H`, the label, `o`) or a `Shift`+click on a file path such as `src/server.rs:120:5` or a `/nix/store/…` path first tries a pane of the tab that serves the `open` RPC method (Neovim with `iskra-follow.lua`), then a Neovim already running in the same tab (only that tab; a popup counts as the active tab, and a path clicked in a popup goes to the Neovim in it first), and focuses that pane. Relative paths resolve against the directory of the pane showing the path; `:line[:col]` places the cursor; floating windows are left for a normal window first. iskra finds Neovim through `/proc` and its default server socket (`$XDG_RUNTIME_DIR/nvim.<pid>.0`, Neovim 0.9+) and sends one msgpack-rpc call, so no plugin or `--listen` flag is needed.

**A new editor (`[editor]`):** With no Neovim in the tab, the file opens in a new Neovim in a floating popup, on that line. The key, the editor and the place are yours to choose:

```toml
[mouse]
path_modifier = "shift"   # or "ctrl", "alt", "super"; "none" turns it off

[editor]
run = "nvim"              # a command line, or an argv array
in = "popup"              # or "split_horizontal" (to the side), "split_vertical" (below), "tab"
```

- iskra adds `+<line>` and the path after `run`. An editor that wants them another way names them: `run = "hx {path}:{line}:{col}"`. For the column in Neovim: `run = ["nvim", "+call cursor({line}, {col})", "{path}"]`.
- A path is what hints label as one, so it has a `/` in it; a bare `README.md` is not. A link to a file (OSC 8, as `ls --hyperlink` prints) opens as well.
- A relative path is looked up in the directory of the pane showing it, on the machine the pane runs on, so this works over `iskra remote`. A toast says so when there is no such file.
- The path opens when the button comes up. Dragging from it with `Shift` still selects text, also in a program that takes the mouse; such a program does not see a click that opens a path.
- A new popup replaces one that is open (`[open] replace_popup`, default `true`; `false` refuses instead).
- When `link_modifier` and `path_modifier` are the same key, a URL or an OSC 8 link opens as a link and the rest as paths.

**Open a hinted directory with `cd`:** `OPEN` on a directory types `cd <directory>` and Enter at the shell prompt of the pane you started the hints from. The path is resolved the same way, so `./build` printed in the pane next door takes this shell to that pane's `build`. Nothing is typed unless your pane is at a shell prompt: not while a program is in its foreground (an editor, an agent, a running command), and never into a pane that was started with a command instead of a shell (a `[commands.*]` entry, a layout pane, a forked agent). A new shell starts in the directory instead, placed by the rule (`default_dir = { use = "cd", in = "tab" }`; a split by default). With something typed on the prompt's line, which Enter would run together with the `cd`, a new shell starts too. Text you typed and deleted again counts until the next prompt.

**Editor follow mode (`iskra editor reveal`):** When an agent edits a file in the same tab, the Claude Code plugin's `PostToolUse` hook (`Edit|MultiEdit|Write`, [agent-follow.sh](../contrib/claude-plugin/hooks/agent-follow.sh)) runs `iskra editor reveal --from-claude-hook`. It first checks if any same-tab pane registered a `reveal` RPC method via `iskra pane serve` (such as Neovim with `iskra-follow.lua`, or any other cooperating editor, locally or over `iskra remote`), and falls back to zero-config `iskra-nvim` msgpack-rpc socket probing for stock Neovim without the shim so high-frequency edits never touch the daemon loop:

- If the edited file is already loaded and unmodified in Neovim, it runs `:checktime` immediately (even with follow mode off).
- If `vim.g.iskra_follow` is enabled (and you are in Normal mode), Neovim opens or reuses a normal non-floating window, jumps to the edited line range, centers it, and flashes the changed lines (`IskraFollowFlash`, default 1.5 s) without stealing `iskra` pane focus.
- Any script or other agent can call it directly: `iskra editor reveal src/main.rs --line 42 --end-line 50 --flash` (pass `--force` to jump even when `vim.g.iskra_follow` is off, or `--json` for structured output).

**Arrow keys shared with Neovim (`[keys] passthrough`):** iskra handles `Alt+Arrows` (move focus)
and `Ctrl+Arrows` (resize) itself, so by default Neovim never sees them. List Neovim and those keys
go to it whenever it runs in the focused pane's foreground, also below another program such as
`git commit`, as tmux's `is_vim` bindings do
([ADR-0020](adr/0020-pane-key-passthrough.md)):

```toml
[keys]
passthrough = ["nvim"]   # matched against the process name; Nix's `.nvim-wrapped` counts too
```

The leader bindings (`Ctrl+b h`, …) stay iskra's. Neovim then moves between its own splits and hands
over at its edge: `smart-splits-iskra.lua` with `keys = "arrows"` maps `Alt+Arrows` to move and
`Ctrl+Arrows` to resize, calling `iskra focus` / `iskra resize` when there is no split left that way. `iskra focus left` from
the leftmost pane focuses the sidebar when it is open, as `Alt+Left` there does.
If you already map those keys with `smart-splits.nvim`, call `.setup({ keymaps = false })` instead:
it only registers the `at_edge` hand-over. Without such a mapping, a listed Neovim keeps the keys and
focus can't leave it with them.

Drop-in Lua shims are included under `contrib/nvim/` (and installed to `$out/share/iskra/nvim/` in the `iskra` Nix package):
- **[contrib/nvim/iskra-follow.lua](../contrib/nvim/iskra-follow.lua):** `:IskraFollow` / `:IskraFollowOn` / `:IskraFollowOff` commands, `IskraFollowFlash` highlight group, `statusline()` helper, and a persistent `iskra pane serve` bridge publishing live editor state (`editor`, `file`, `cursor`, `follow`, `modified`, `filetype`, `diagnostics`) plus `open`, `reveal`, `selection`, `buffers`, and `diagnostics` RPC methods. (Follow mode still works standalone with `:let g:iskra_follow = 1` via zero-config `iskra-nvim`.)
- **[contrib/nvim/smart-splits-iskra.lua](../contrib/nvim/smart-splits-iskra.lua):** Seamless `Ctrl+h/j/k/l` navigation and `Alt+h/j/k/l` resizing across Neovim splits and `iskra` panes (using `iskra focus` edge detection and `iskra resize`); `setup({ keys = "arrows" })` uses iskra's `Alt+Arrows` / `Ctrl+Arrows` instead (with `[keys] passthrough`).
- **[contrib/nvim/claudecode-iskra.lua](../contrib/nvim/claudecode-iskra.lua):** `:IskraAgentSplit`, `:IskraAgentPopup`, `:IskraSendSelection`, and `:IskraStatus` commands wired directly to `iskra` CLI (`--json` layout lookup + `iskra send`). A selection for an agent that is only starting is sent once the agent takes pasted text.
- **[contrib/nvim/iskra-annotate.lua](../contrib/nvim/iskra-annotate.lua):** `:IskraAnnotate [pane]`, `:IskraAnnotateInsert` and `:IskraAnnotateSend`: notes on an agent's replies in Neovim, sent back in one paste (§3.9).

### Installing the Neovim shims

**Home Manager (`programs.neovim`):**

```nix
# Using the flake source needs no build; alternatively use `${iskra}/share/iskra/nvim`.
programs.neovim.extraLuaConfig = ''
  dofile("${inputs.iskra}/contrib/nvim/iskra-follow.lua").setup({
    enabled = false,     -- toggle live with :IskraFollow
    keymap = "<leader>if",
  })
  dofile("${inputs.iskra}/contrib/nvim/smart-splits-iskra.lua").setup()
  dofile("${inputs.iskra}/contrib/nvim/claudecode-iskra.lua").setup({ agent = "claude" })
  dofile("${inputs.iskra}/contrib/nvim/iskra-annotate.lua").setup()
'';
```

Or if you manage `~/.config/nvim` as separate Lua files in Home Manager (or nixvim / lazy.nvim):

```nix
xdg.configFile."nvim/lua/iskra-nvim".source = "${inputs.iskra}/contrib/nvim";
```

Then in your Neovim config (`init.lua` or plugin spec):

```lua
require("iskra-nvim.iskra-follow").setup({ enabled = false, keymap = "<leader>if" })
require("iskra-nvim.smart-splits-iskra").setup()
require("iskra-nvim.claudecode-iskra").setup({ agent = "claude" })
require("iskra-nvim.iskra-annotate").setup()
```

**NixOS (system-wide, `programs.neovim.configure.customRC`):**

```nix
programs.neovim.configure.customRC = ''
  lua << EOF
  dofile("${inputs.iskra}/contrib/nvim/iskra-follow.lua").setup({ enabled = false })
  dofile("${inputs.iskra}/contrib/nvim/smart-splits-iskra.lua").setup()
  dofile("${inputs.iskra}/contrib/nvim/claudecode-iskra.lua").setup({ agent = "claude" })
  dofile("${inputs.iskra}/contrib/nvim/iskra-annotate.lua").setup()
  EOF
'';
```

**Non-Nix (`~/.config/nvim/init.lua`):**

```lua
local iskra_nvim = "/path/to/iskra/contrib/nvim"
dofile(iskra_nvim .. "/iskra-follow.lua").setup({
  enabled = false,       -- start off; toggle with :IskraFollow (or set true for always-on)
  flash_ms = 1500,
  keymap = "<leader>if",
})
dofile(iskra_nvim .. "/smart-splits-iskra.lua").setup()
dofile(iskra_nvim .. "/claudecode-iskra.lua").setup({ agent = "claude" })
dofile(iskra_nvim .. "/iskra-annotate.lua").setup()
```

---

## 6. Remote Attach over SSH (`iskra remote`)

Run the server, and the agents in it, on another machine, and attach the GUI from yours
([ADR-0014](adr/0014-remote-attach-over-ssh.md)):

```bash
iskra remote build-box                         # GUI attached to session `main` on build-box
iskra remote build-box --session agents        # another session
iskra remote build-box -- iskra status         # one command against the remote server
eval "$(iskra remote build-box --detach)"      # keep the connection; this shell's iskra now talks to build-box
iskra attention
iskra remote build-box --close                 # end the connection, for everything that uses it
```

- **What it does:** opens one OpenSSH control master to the host (or reuses one), runs
  `iskra ensure-server` there to start the daemon if needed, and forwards a local socket in
  `$XDG_RUNTIME_DIR/iskra/remote/` to the remote daemon's socket. The GUI and every `iskra` call
  ride that single connection, each as its own SSH channel, with the same wire protocol as locally.
  Windows, `--detach` shells, uploads and downloads to one host share the master. It ends by itself
  a minute after the last of them is done, and at once with `--close`; a `--detach` shell counts
  until then. The remote sessions keep running, so `iskra remote` again reattaches.
- **Requirements:** ssh access with your normal `~/.ssh/config` (keys, ports, `ProxyJump`; ssh asks
  for passwords and host keys in the terminal), and the **same iskra version** on both machines.
  `iskra` must be on the remote's non-interactive `$PATH`, or pass `--remote-bin /path/to/iskra`.
  If the remote uses systemd-logind's `KillUserProcesses`, run `loginctl enable-linger` there so
  the daemon outlives your ssh session.
- **What runs where:** panes, agents, their hooks, git and worktrees all live on the remote. GUI
  actions that run the CLI (fork, review, handoff, `wt finish`, layouts) run it on the remote
  through the master, where it reads the remote's config: the palette lists the layouts of your
  config, and one the remote's config does not have fails with a toast that names the remote.
  [Whose config applies on a remote host](configuration.md#whose-config-applies-on-a-remote-host)
  lists every setting. Send-to-agent pastes stay inline instead of going to a local context file.
  The clipboard and desktop notifications are on your machine. A hinted file path or `file://` link
  is a file of the remote and opens in the editor there; `use = "desktop"` refuses it. Web links open
  on your machine. `iskra open` run by a program in a pane of the session on screen follows the
  same rules, yours; in a session no window shows it follows the host's.
  A new worktree (`iskra wt`, `fork --wt`, `handoff --wt`) is made on the machine the command runs
  on, so a shell whose `iskra` talks to another host refuses these: run them on the host.
- **Window title:** `iskra [build-box:main]`.
- **Network:** a dropped connection closes the window; the work continues on the remote. The
  master sends keepalives, so a link that died (a laptop suspend, a network change) ends within a
  minute instead of hanging. Each frame waits for the previous one's acknowledgement, so on a slow
  link the frame rate follows the round-trip time. Input is sent immediately. Images (Kitty
  graphics: `leaf`, `yazi` previews, `icat`) come compressed with zstd, which shrinks screenshots
  and documents tens of times and photos about 3×
  ([ADR-0028](adr/0028-compressed-image-chunks-for-remote-clients.md)); a local GUI gets them
  uncompressed.
- `ISKRA_SSH` overrides the `ssh` program (the e2e smoke uses it with a test config).
- **Which `iskra`:** `--remote-bin` is for the host it is given with. `ISKRA_REMOTE_BIN` is the
  default for every host.
- **`--batch`:** ssh may not prompt (`BatchMode`, a 10 s connect timeout), nor may the ssh to a
  jump host, which has no terminal and no askpass program to do it with. The GUI opens other hosts
  this way (§6.1). A host that needs a password or has an unknown key fails with what to run instead.
- **Direct stdio bridge (`iskra stdio`):** `iskra stdio [--socket PATH] [--no-spawn]` bridges raw `stdin`/`stdout` bytes directly to the local `iskra-server` Unix socket (auto-spawning a detached daemon unless `--no-spawn` is passed), for tools or custom transports speaking `iskra-proto` directly over `ssh -T <host> iskra stdio`.

### 6.1 Several hosts in one window

One window can show sessions of several machines: its own server, plus the servers of other hosts
([ADR-0029](adr/0029-one-window-several-servers.md)). One session is on screen at a time; the
sidebar, the session switcher, the attention queue (`Ctrl+b a`) and the Inbox (`Ctrl+b i`) cover
every host, so one window watches every agent.

```toml
[remote]
hosts = ["build-box", "gpu"]          # connected in the background when the window starts
```

- **Adding and dropping hosts:** `[remote] hosts`, or at run time `iskra connect-host <host>` and
  `iskra disconnect-host <host>` in a shell, or the palette's `Host: Connect…` (`connect_host`,
  asks for a host as `ssh` takes it) and `Host: Disconnect…` (`disconnect_host`). A config reload connects hosts added to the list and drops removed ones;
  hosts added with `connect_host` stay. A window started with `iskra remote <host>` has that host
  alone, unless you connect more.
- **From a shell:** `iskra connect-host <host>` logs in there first, so ssh can ask for a password
  or about a new host key, then has the most recently used window connect over the same master. It
  returns once the host is connected, or prints why it is not; the window stays on the session it
  shows. `iskra disconnect-host <host>` returns once the window dropped the host. Run them on the
  machine the window is on: a window started with `iskra remote <host>` does not take them, and
  neither does any window from a program on another host.
- **How:** the window runs `iskra remote <host> --detach --batch` for each host and talks to its
  forwarded socket, so ssh never prompts. A host that needs a password or a new host key is opened
  with `iskra connect-host <host>`; the window reuses that master. Windows that
  list the same host share one master. Each host needs the same iskra version as this machine; one
  on another version is listed with the reason and left alone.
- **In the sidebar and switcher:** this machine's sessions first, then each host's, named
  `host:session`. The switcher creates a new session on any connected host: pick that host's
  `+ new session` row, or type `host:name`. A host that shows nothing has one row saying why (`connecting…`, `lost`, ssh's
  error, `no sessions`); `Enter` on a host that is lost or unreachable tries again at once. Picking another host's session moves
  the window there: the window asks that host first and moves only once it answers, so keys keep
  going where they went until then; picking something else meanwhile gives that switch up. The
  title reads `iskra [host:session]`.
- **Which machine an action is on:** a sidebar row's actions (close, new tab, merge worktree,
  reply keys) and an Inbox item's (approve, answer, reply) go to that row's host, and a session
  made from the switcher or the palette's `Session: New Session…` goes to the host its row or
  `host:name` names. Everything else acts on the host on screen: other new sessions, `Open Project…`, fork, review, handoff and `wt finish`
  (run on that host), send-to-agent (only to an agent on the same host) and Lua actions (each run
  stays with the host it started on, but `iskra.action_run` acts on what is on screen, as a key would). Agent notifications name the host (`box:work`).
- **What a host that is not on screen cannot do:** its programs cannot open an `iskra input` /
  `iskra pick` prompt in the window, set the clipboard (OSC 52), or raise an OSC 9/777
  notification; they reach you through their agent status, the attention queue and
  `iskra ask-human`. Answers you give in the Inbox are verified as yours on every host.
- **When a host goes away:** a lost host is retried with a growing delay (1 s up to 30 s). If it
  is the one on screen, its last frames stay, dimmed, under a line saying it is gone, and nothing
  you type goes anywhere; once it is back the window asks for the session it showed. A host's last
  session ending leaves the window showing that the host has none. Only the window's own server
  (this machine's, or the host `iskra remote <host>` opened it on) going away, or its last session
  ending, closes the window. `disconnect_host` on the host on
  screen takes the window back to its own server first.

### 6.2 Copying files to and from a host (`iskra upload`, `iskra download`)

```bash
iskra upload build-box data.csv shots/            # into the home directory there; prints the paths
iskra upload build-box data.csv --to work/in      # a directory there, relative to home (or absolute)
iskra download build-box work/out/report.html     # into the current directory
iskra download build-box work/out --to ~/Desktop
```

They use the same ssh connection as the window and `iskra remote`, or open one (ssh can ask for a
password), and need an up-to-date `iskra` on the host. Run them on your own machine, not in a
remote pane. A name that already exists is refused; `--force` replaces files, never directories.
A transfer that is cut off leaves nothing behind. A link you name is copied as the file it points
to; links inside a directory stay links. `--json` prints `{"paths": [...]}`.

