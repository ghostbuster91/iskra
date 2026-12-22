# ADR-0033: The Server Runs in Its Own Systemd Scope

- **Status:** Accepted
- **Date:** 2026-12-22

## Context

The daemon outlives the window that started it, but it stayed in that window's cgroup. `setsid` and a process group of its own keep terminal signals away from it; they do not move it to another systemd unit. Depending on timing, that unit was the desktop's scope for the GUI (`app-gnome-iskra-<pid>.scope`) or GNOME Shell's own service.

Services and desktop app scopes under the systemd user manager commonly carry `OOMPolicy=stop` (services by default, and desktop launchers such as GNOME's `app-gnome-*.scope` explicitly): when the kernel kills one process of the unit for memory, systemd stops the rest. On 2026-12-22 the machine ran out of memory while a proof checker ran in one pane. The window, the daemon and every session on it ended together, with nothing in the logs. Had the daemon been in GNOME Shell's service, the desktop session was at risk too.

## Decision

1. **The daemon is started through `systemd-run --user --scope`**, in `app.slice`, with `OOMPolicy=continue` and `--collect`. The kernel still kills the process it picks; systemd leaves the others alone. With `--scope`, `systemd-run` turns into the daemon with `exec`, so the pid, environment, working directory and `stderr` log ([ADR-0021](0021-log-files-and-crash-reports.md)) are those of a direct start.
2. **Only a launcher under the user manager (`user@<uid>.service` in `/proc/self/cgroup`) or a user with lingering enabled (`/var/lib/systemd/linger/<user>`) does this.** A server started over ssh ([ADR-0014](0014-remote-attach-over-ssh.md)) without lingering is spawned directly and stays in the login's `session-<n>.scope`: without lingering the user manager stops soon after the last logout and would end the daemon, while the login's scope outlives logout (unless `KillUserProcesses=yes`) and has `OOMPolicy=continue`. With `loginctl enable-linger`, moving the daemon into a user scope lets it survive `KillUserProcesses=yes` on ssh logout as documented in ADR-0014.
3. **A missing scope never prevents a start.** If `systemd-run` is missing or ends before the server listens, the server is spawned directly, once, and the reason goes to its log. If the start times out with the process still running, there is no second attempt, since that could leave two daemons. No systemd, a launcher outside the user manager and `ISKRA_NO_SYSTEMD=1` are not failures and are not logged.
4. **One implementation**, `iskra_proto::spawn::SpawnServer`, serves the GUI, `iskra ensure-server` and `iskra stdio`.

Not chosen:

- **A systemd user service** (`iskra-server.service`): needs an installed unit, and would not have the environment of the session that starts it.
- **`OOMPolicy=continue` on the unit iskra happens to be in:** that unit belongs to the desktop or the compositor.
- **A scope for each pane:** would allow a memory limit per pane and keep one pane's processes together. It is a separate change to how the daemon spawns panes, and is not needed to survive a kill.

No wire change.

## Consequences

- Running out of memory in a pane costs the process the kernel picks, not the window, the other sessions or the desktop.
- **Nothing limits memory.** All panes share the daemon's scope, a runaway command can still exhaust the machine, and the kernel can still pick the daemon itself.
- A killer that acts on whole cgroups, such as `systemd-oomd` when it is set to manage these units, still ends the daemon with all its panes.
- The scope is part of the user manager, so a daemon started from the desktop ends when that manager stops after logout, unless lingering is on.
- A daemon that is already running stays in the cgroup it was started in. The change takes effect when a new one starts.
- A server that itself fails at startup is tried twice, and the log then names `systemd-run` as well as the server's own error.
- `systemctl --user status 'app-iskra-*'` shows the daemon with its panes.
- **Guardrail:** new code that starts a daemon goes through `SpawnServer`.
