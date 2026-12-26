# ADR-0036: The Daemon Opens Its Sessions Again When It Starts

- **Status:** Accepted
- **Date:** 2026-12-23

## Context

Sessions live in the daemon's memory. Closing the window keeps them; a reboot, a logout or a crash ends them, and so does an upgrade in practice: the new version starts empty while the old one keeps its sessions until they are closed by hand ([ADR-0016](0016-version-independent-daemon-discovery.md)). tmux users answer this with the `tmux-resurrect` and `tmux-continuum` plugins. `[layouts.*]` rebuilds a workspace that was written down, not the one that grew during the week.

## Decision

1. **The daemon saves its sessions and opens them again when it starts**, before it answers the first client. `[terminal] restore_sessions`, on by default.
2. **What comes back is the arrangement:** sessions with their root directory, tabs with their numbers and names, splits with their sizes, zoom, what was active, and a shell in each pane's directory. No command is run, not even in panes that were opened with one. Programs come back separately, from a report that can be trusted.
3. **Hidden sessions and popups are not saved.** The first belong to whoever started them, the second end with their program.
4. **It is saved by comparing, not by remembering to.** Every 5 seconds the daemon describes its sessions and writes the file if that differs from the last one. A new feature that changes the layout can't forget to report it. It saves once more when it is told to stop. A thread writes the file, synced and renamed into place.
5. **A pane whose program was killed stays in the saved layout for 5 seconds.** At logout systemd signals the panes and the daemon at the same moment. Without that, the last thing saved would be a session with half of its panes, or none. Only that pane is kept: everything else that changes meanwhile is saved as usual, and once somebody opens or moves a pane in the session, its layout is saved as it is. A pane that somebody closed, or a shell they left with `exit` or Ctrl+D, is gone from the file at once. A shell was left for sure if it ended with code 0. With another code it is kept too: zsh ends with code 1 on a hangup, which is also what `exit` gives after a command that failed, and a key just before does not tell them apart, since it can be the Enter of `reboot`. So a shell left that way within 5 seconds of a shutdown comes back, once. A program in a pane of its own is always kept, since many end with code 0 when they are told to stop.
6. **One file per daemon**, `~/.local/state/iskra/sessions/<socket path>.json`. It has its own format number and no wire types, since it is read by later versions. At start a daemon takes its own file, and those of other versions in the same directory whose socket no longer answers. Of two sessions with one name the newer keeps it and the other becomes `<name>-2`: after an upgrade a window opens a `main` of its own on the new daemon, while the user's is still on the old one.
7. **What was restored from is kept once, as `.previous`.** With a shell that fails to start every restored pane is gone at once, and the next save would drop the layout for good. A save that fails is tried again every 5 seconds, and nothing is put aside before it worked. A file of its own that the daemon cannot read is renamed to `.unreadable`, or the next save would write over it.
8. **The file also has the shell and `shell_integration` of the config.** A daemon that can't read the config itself, a `config.lua` or one with an error, starts the restored panes with them: a client sends the settings only later. They come from the daemon's own settings, not from a report. A shell changed in a `config.lua` while no daemon ran is used from the next pane on.
9. **`iskra daemons stop` deletes the file of the daemon it stops**: it says the sessions end.

Not chosen:

- **Saving on a command**, as `tmux-resurrect` does: the layout that is missed is the one nobody saved.
- **Asking the window whether to restore:** the daemon also starts for the CLI and for `iskra remote`, with no window to ask.
- **Starting the shells when a tab is first shown:** would spare a start with many panes. It needs panes without a program in every part of the daemon and the GUI, so it waits until somebody has that many.
- **Scrollback:** large, and holds what was on screen, secrets included. It can be added to this file's directory later, as a setting.

`PROTOCOL_VERSION` 60 → 61, for the setting in `WireServerConfig`.

## Consequences

- After a reboot the first window finds its session as it was left, with shells instead of programs.
- An upgrade carries the sessions over once the old daemon has ended, by a reboot for instance. While it runs, its sessions stay its own.
- A crash or a power cut loses at most the last 5 seconds.
- An agent or another program in a pane of its own that is quit within 5 seconds of a shutdown leaves a shell in its place afterwards.
- Every saved pane starts its shell at once. With dozens of panes and a slow `.zshrc` that is noticeable.
- A pane whose directory is gone starts in the daemon's own.
- Directory names, session names and tab names are written to disk, readable by the user only.
- The setting is read when saving, so a `config.lua`, which the daemon does not read, works too: turned off, there is no file to restore from.
- A daemon on a socket with a name of its own (`--socket`) saves nothing.
- `iskra-server` depends on `serde` and `serde_json`, which it already linked through `iskra-proto`.
- **Guardrail:** a new field in the file has `#[serde(default)]`; a change that older builds would misread raises `FORMAT`.
