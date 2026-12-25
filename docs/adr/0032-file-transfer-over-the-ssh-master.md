# ADR-0032: File Transfer over the SSH Master (`iskra upload`, `iskra download`, Remote Paste)

- **Status:** Accepted
- **Date:** 2026-12-22

## Context

Files dropped or pasted on a pane are typed as their paths. For a pane on another host ([ADR-0014](0014-remote-attach-over-ssh.md), [ADR-0029](0029-one-window-several-servers.md)) those paths lead nowhere, so the window refused them. An image on the clipboard (a screenshot, the thing most often shown to an agent) has no path on any machine and was ignored. There was no command to move a file between the two machines either.

Constraints: no blocking I/O on the GUI loop or in the daemon, no network code in the daemon, and one ssh login per host.

## Decision

1. **Files go over the host's ssh control master, between two `iskra` processes.** `iskra upload` runs `iskra transfer receive` on the host, `iskra download` runs `iskra transfer send`, and the files pass through ssh's pipes. A master is reused, or opened as `connect-host` does. No daemon takes part and the wire protocol does not change.
2. **The stream is our own, in the leaf crate `iskra-transfer`** (std only, never linked by the daemon). `iskra` is on both machines anyway. The receiver builds everything in a private directory beside the destination and renames it into place at the end, so a transfer that is cut off leaves nothing. It refuses names that leave the destination, and makes links last so nothing is written through one. (Amended 2026-12-25: a download also refuses every top-level name that was not asked for, so a hostile host cannot add a `.bashrc` to the current directory. For `.`, `..` and `~`, whose name only the host knows, it accepts one directory that is not hidden.)
3. **Nothing is overwritten unasked.** `--force` lets a file replace a file. Nothing replaces or merges into a directory.
4. **A paste is staged.** `on_paste` queues `PlatformEffect::StagePaste` for local files going to a remote pane and for an image going to any pane. A thread runs `staging::stage`, which runs `iskra upload --stage`, and the paths come back to `AppCore::paste_staged` with the `ServerId` and pane they were meant for. `--stage` keeps files in `$XDG_CACHE_HOME/iskra/pasted/<id>/` on the pane's machine. Each staging there removes those older than 7 days.
5. **Text wins over an image** when the clipboard offers both, as a spreadsheet does.

Not chosen:

- **`scp` / `sftp`:** need the sftp subsystem on the host, write in place, and quote remote paths differently between versions.
- **`tar` through ssh:** sends a symlink named on the command line as a link, or follows every link; two files of one name collide; needs a `tar` on both sides.
- **Kitty OSC 72 / OSC 5113:** need support in the program in the pane, and carry file data through the VT parser and the daemon's loop.

## Consequences

- Dropping a file on a remote pane works as on a local one, after the time the copy takes. The path is typed when the copy is done, into whatever then runs in the pane.
- A paste copies at most 1 GiB, since a drag is easily a whole tree by accident. `iskra upload` has no limit. An image is read up to 64 MiB.
- A pasted file is a copy: a program that edits it does not change the original.
- A prompt of the window (palette, `iskra input`) still refuses remote files and images.
- Both hosts need an `iskra` with `transfer`. An older one with the same protocol version is reported as too old.
- `iskra download` runs on the machine that gets the files. A program on the remote host cannot push to the window's machine.
- **Guardrails:** `AppCore` never reads or writes the files. Staged text goes only to the captured server and pane. The receiver treats names as hostile.
- **Testing:** `iskra-transfer` tests the stream (every truncation, hostile names); headless scenarios paste through the real CLI with a stand-in `ssh`; `nix run .#e2e-wayland` uses a real `sshd`.
