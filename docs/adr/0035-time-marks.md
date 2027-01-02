# ADR-0035: Time Marks Come From the Server and Are Switched in the Window

- **Status:** Accepted
- **Date:** 2026-12-23

## Context

A clock in the prompt is the usual way to see when a command ran. It shows when the prompt was drawn, which can be hours before the command, says nothing of how long it took, is copied along with the text, and can't be switched off without editing the prompt. [tuios](https://tuios.dev/docs/time-marks) draws the time beside the output instead.

Since [ADR-0034](0034-shell-integration-loaded-by-the-server.md) the shell marks its prompts and commands in every zsh pane, so the terminal knows all of it.

## Decision

1. **The server keeps when each command ran**, for the last 500 of a pane: start time, duration, exit code, and a tracked mark on the row its prompt starts on (`crates/iskra-server/src/commands.rs`). The mark is pinned at the exact point of the stream where the shell sent `OSC 133;A`, as agent turns are, so it follows scrollback, resizes and pruning. What a full-screen program marks on the alternate screen, such as a shell inside tmux, is ignored: the command that runs in the pane is that program.
2. **The visible ones are always sent**, in `WireFrameUpdate::command_times`, under the rules of `placements`: absent when unchanged, complete otherwise, one list for the clients that follow the pane and one for each scrolled view.
3. **Showing them is up to the window.** `toggle_time_marks` (`Ctrl+b t`) switches them, `[window] time_marks` (off by default) is how a window starts. The switch is instant, labels commands that ran before it, and does not change what other windows show.
4. **A label never covers text.** It is right-aligned on the first row of the prompt that shows anything: `19:59:16 · 2.3s · exit 3`. Beside a long row only the time is left, or nothing. The exit code is shown when it is not 0, the date when it was not today, and the time zone is the window's. Labels are chrome, not cells: copying, searching and `iskra capture` don't see them. zsh's integration sends the mark of the prompt after every other `precmd` hook, so that what `direnv` prints there is not taken for the prompt. Before them it sends `133;A;k=s`, which only ends the command's output.
5. **A wiped row loses its label.** Neither `clear` nor Ctrl+L tells the terminal which command a row belonged to. `libghostty-vt` flags the row where a prompt was announced, and wiping it drops the flag, so a command is forgotten once its prompt's row has none. A prompt the shell drew again after Ctrl+L was never announced; the command run from it is recognised by the text of its row. So is one whose row a resize has wrapped anew, since that drops the flag as well.
6. **A failed command has a bar beside it**, from the same data, in the padding left of its prompt and what was typed. It is on by default (`[window] failure_marks`) and apart from the time marks: it takes no room from the text, and most rows have none. Failed is an exit code other than 0, 130 or 148 (146 on macOS), which are the user pressing Ctrl+C and Ctrl+Z; the server and the windows share that rule (`WireCommandOutcome::failed`). `failed_command_prev` / `failed_command_next` jump between them on the server, as prompt jumps do.

Not chosen:

- **Sending times only to windows that show them:** a message and per-client state to save a few bytes per command, and a round-trip on every toggle.
- **Working it out in the GUI:** it sees rows, not the stream, and only since it attached.
- **Labels for full-screen programs and an empty Enter:** neither is a command at a prompt.
- **A failure mark on the first row only:** with a prompt of two lines that is the directory, not the command. The server sends how many rows the two cover, counted when the command started; after a resize that wraps them elsewhere the bar can be a row short or long. A second tracked mark per command would keep it exact. A prompt drawn again after Ctrl+L is not announced, so there the bar covers only the last row typed.

`PROTOCOL_VERSION` 59 → 60, for the new field; 62 → 63, for the row count and the jumps.

## Consequences

- A clock in the prompt is no longer needed (`right_format = "$time"` in starship).
- A frame at a shell prompt costs the server one more flag lookup and a row lookup for each labelled command on screen, and one above it. A pane without shell marks pays a branch.
- `MAX_TRACKED_MARKS` went from 128 to 640, so that a pane's commands do not take the marks of agent turns and scrolled views.
- Times are the server's clock. A remote host whose clock is off shows it.
- A shell without the integration has no labels.
- **Guardrail:** labels are drawn outside the pane's glyph cache, since they change without the pane's frame.
- Agent turns have the same data (`OSC 7502`) and could be labelled the same way.
