# ADR-0031: macOS: an AppKit Shell Beside the Wayland One, and `iskra-os` Below Everything

- **Status:** Accepted
- **Date:** 2026-12-16

## Context

iskra ran on Linux/Wayland only. Two things tied it there:

- **The daemon and CLI asked Linux directly.** `/proc/<pid>/{cwd,comm,exe,task}` for a pane's working directory, foreground program and children; `SO_PEERCRED` for who is on a socket; `pipe2`, `SOCK_CLOEXEC`, `execvpe`. The same few calls were repeated in `iskra-proto`, `iskra-nvim`, `iskra-server`, `iskra-cli` and (through `/proc/self`, to avoid a `libc` dependency) `iskra-config`.
- **The window was SCTK.** `iskra-gui`'s `main.rs` was one Wayland program. Everything behind it was already portable: `AppCore` takes plain input and queues `PlatformEffect`s, `wgpu` has a Metal backend, `cosmic-text` reads the system fonts.

For the window there were two ways to go: `winit`, or AppKit directly through the `objc2` bindings. `winit` would have meant fewer lines and less risk. It is also a second event loop model and a large dependency for one platform, and ADR-0003 already chose raw primitives over a toolkit for the same reasons.

## Decision

1. **`iskra-os`, a crate with `libc` and nothing else, holds what differs below the GUI.** Peer credentials (`SO_PEERCRED`; `getpeereid` + `LOCAL_PEERPID`), process lookups (`/proc`; `libproc`), the current uid, the host name, and non-blocking close-on-exec pipes and sockets. Every other crate calls it. It links into the daemon, so it carries the panic lints of ADR-0017. `iskra-proto` now depends on it, which is why `iskra-proto`'s `forbidden-transitive` entry lists the other crates by name instead of `iskra-*`.
2. **`iskra-gui`'s binary is a shared part and one shell per platform.** `shell.rs` reads the command line and the config, reaches the server, starts the `AppCore` and carries out the effects that need no window (`iskra` CLI children, `ssh` tunnels to other hosts, opening URLs). `wayland/` is the SCTK shell, unchanged in behaviour. `macos/` is the AppKit shell. Wayland, D-Bus and AppKit crates are target-specific dependencies; the architecture check reads `[target.'cfg(..)'.dependencies]` tables into the same allowlist.
3. **`AppCore` does not know which event loop it is on.** Its two worker channels are `platform::LoopSender<T>`, a closure that delivers a value and wakes the loop, not `calloop` senders. `GpuRenderer::new` takes `raw-window-handle` handles, not `wl_display`/`wl_surface` pointers, and asks for Metal on macOS.
4. **The AppKit shell runs on AppKit's run loop.** `NSApplication::run` owns the main thread. The connection to each server (ADR-0029), a wake-up pipe for worker threads and the config watcher's kqueue are `CFFileDescriptor` sources; one `CFRunLoopTimer` stands for `next_idle_timeout`; a `kCFRunLoopBeforeWaiting` observer is the end of a turn (tick, effects, flush, draw). All of it is in the common modes, so the window keeps drawing while AppKit tracks a resize. `calloop` cannot be the loop here: it does not expose its poller's descriptor, so nothing could wake AppKit's loop for it.
5. **State lives in one main-thread `RefCell`, and AppKit is never called while it is borrowed if the call can call back.** Zooming a window resizes it before `zoom:` returns; `interpretKeyEvents:` answers through `insertText:`. Window operations run with the cell released, and what the input system's callbacks need is in the view's own ivars.
6. **Keys.** Virtual key codes map to the same W3C physical keys as evdev codes do. Text comes from the input system (`NSTextInputClient`), so dead keys and input methods work; there is no preedit display yet. **The left Option key is Alt and the right one composes**, as Alt and AltGr do on a PC keyboard: macOS has no AltGr, and a terminal needs both `Alt+b` and `ą`. Command is the `super`/`cmd` modifier of key specs. Held keys repeat (`ApplePressAndHoldEnabled` is off for the process).
7. **The system draws the title bar.** `WindowInfo::client_decorations` is always `false`; move, resize and the window menu are AppKit's. ADR-0012's title bar stays a Linux matter.
8. **Paths stay XDG.** `~/.config/iskra`, `~/.local/state/iskra`. Sockets are in `/tmp/iskra-<uid>`, because `$TMPDIR` on macOS is longer than a socket address allows. Neovim sockets are looked for where Neovim puts them without `$XDG_RUNTIME_DIR`: `$TMPDIR/nvim.<user>/<instance>/`.

## Consequences

- The daemon, the CLI and `iskra-bench` build and run their tests on macOS; the GUI opens a Metal window. `nix flake check` runs on `aarch64-darwin` in CI.
- **Not there yet on macOS:** notifications go through `osascript` (title and text only; no buttons, no click to focus the pane, since anything better needs an app bundle); there is no `.app` bundle, so iskra starts from a terminal and shows a generic Dock icon; there is no preedit text for input methods; which Option key is Alt is not configurable; `Cmd+Q` and `Cmd+H` belong to the menu and cannot be bound. `nix run .#e2e-wayland` has no macOS counterpart: the AppKit shell is covered by the unit tests of its pure parts (`macos/keys.rs`, the kqueue watcher) and by `.github/workflows/macos-smoke.yml`, which starts the window on a hosted macOS runner and uploads a screenshot for a person to look at.
- A replaced binary cannot be told from the original on macOS unless its file is gone, so `iskra daemons` may offer the companions of a newer build there.
- New code below the GUI that needs the OS goes into `iskra-os` with both implementations, not behind a `cfg` at the call site. New window-system code goes into a shell; `shell.rs` and the library stay free of both.
- The Wayland shell's guardrails (ADR-0003) are untouched. On Metal the swapchain is `Fifo`: there is no `Mailbox`.
