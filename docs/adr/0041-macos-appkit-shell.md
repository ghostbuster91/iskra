# ADR-0041: macOS: an AppKit Shell Beside the Wayland One

- **Status:** Accepted
- **Date:** 2026-12-16

## Context

iskra ran on Linux/Wayland only. What the daemon and the CLI asked of Linux goes through `iskra-os` ([ADR-0040](0040-os-crate.md)), which has the answers of macOS too. What was left is the window.

`iskra-gui`'s `main.rs` was one Wayland program, over SCTK. Everything behind it was already portable: `AppCore` takes plain input and queues `PlatformEffect`s, `wgpu` has a Metal backend, `cosmic-text` reads the system fonts.

For the window there were two ways to go: `winit`, or AppKit directly through the `objc2` bindings. `winit` would have meant fewer lines and less risk. It is also a second event loop model and a large dependency for one platform, and ADR-0003 already chose raw primitives over a toolkit for the same reasons.

## Decision

1. **`iskra-gui`'s binary is a shared part and one shell per platform.** `shell.rs` reads the command line and the config, reaches the server, starts the `AppCore` and carries out the effects that need no window (`iskra` CLI children, `ssh` tunnels to other hosts, opening URLs). `wayland/` is the SCTK shell, unchanged in behaviour. `macos/` is the AppKit shell. Wayland, D-Bus and AppKit crates are target-specific dependencies; the architecture check reads `[target.'cfg(..)'.dependencies]` tables into the same allowlist.
2. **`AppCore` does not know which event loop it is on.** Its two worker channels are `platform::LoopSender<T>`, a closure that delivers a value and wakes the loop, not `calloop` senders. `GpuRenderer::new` takes `raw-window-handle` handles, not `wl_display`/`wl_surface` pointers, and asks for Metal on macOS.
3. **The AppKit shell runs on AppKit's run loop.** `NSApplication::run` owns the main thread. The connection to each server (ADR-0029), a wake-up pipe for worker threads and the config watcher's kqueue are `CFFileDescriptor` sources; one `CFRunLoopTimer` stands for `next_idle_timeout`; a `kCFRunLoopBeforeWaiting` observer is the end of a turn (tick, effects, flush, draw). All of it is in the common modes, so the window keeps drawing while AppKit tracks a resize. `calloop` cannot be the loop here: it does not expose its poller's descriptor, so nothing could wake AppKit's loop for it.
4. **State lives in one main-thread `RefCell`, and AppKit is never called while it is borrowed if the call can call back.** Zooming a window resizes it before `zoom:` returns; `interpretKeyEvents:` answers through `insertText:`. Window operations run with the cell released, and what the input system's callbacks need is in the view's own ivars.
5. **Keys.** Virtual key codes map to the same W3C physical keys as evdev codes do. Text comes from the input system (`NSTextInputClient`), so dead keys and input methods work; there is no preedit display yet. **The left Option key is Alt and the right one composes**, as Alt and AltGr do on a PC keyboard: macOS has no AltGr, and a terminal needs both `Alt+b` and `ą`. Command is the `super`/`cmd` modifier of key specs. Held keys repeat (`ApplePressAndHoldEnabled` is off for the process).
6. **The system draws the title bar.** `WindowInfo::client_decorations` is always `false`; move, resize and the window menu are AppKit's. ADR-0012's title bar stays a Linux matter.
7. **Paths stay XDG.** `~/.config/iskra`, `~/.local/state/iskra`. Sockets are in `/tmp/iskra-<uid>`, because `$TMPDIR` on macOS is longer than a socket address allows. Neovim sockets are looked for where Neovim puts them without `$XDG_RUNTIME_DIR`: `$TMPDIR/nvim.<user>/<instance>/`.

## Consequences

- The daemon, the CLI and `iskra-bench` build and run their tests on macOS; the GUI opens a Metal window. `nix flake check` runs on `aarch64-darwin` in CI.
- **Not there yet on macOS:** notifications go through `osascript` (title and text only; no buttons, no click to focus the pane, since anything better needs an app bundle); there is no `.app` bundle, so iskra starts from a terminal and shows a generic Dock icon; there is no preedit text for input methods; drag-and-drop and Finder file-URI paste (`NSPasteboardTypeFileURL`) are not wired up yet (paste reads plain text only); which Option key is Alt is not configurable; `Cmd+Q` and `Cmd+H` belong to the menu and cannot be bound. `nix run .#e2e-wayland` has no macOS counterpart: the AppKit shell is covered by the unit tests of its pure parts (`macos/keys.rs`, `macos/notifier.rs`, the kqueue watcher) and by hand.
- New window-system code goes into a shell; `shell.rs` and the library stay free of it.
- The Wayland shell's guardrails (ADR-0003) are untouched. On Metal the swapchain is `Fifo`: there is no `Mailbox`.
