# ADR-0001: Single-Parse Client–Server Architecture over Structured Binary IPC

- **Status:** Accepted
- **Date:** 2026-11-26

## Context

`iskra` replaces a two-layer `alacritty + tmux` setup. Traditional terminal multiplexers (`tmux`, `screen`) parse PTY byte streams into an internal cell grid and then **re-serialize** cells back into ANSI/VT escape sequences for the outer terminal to parse a second time.

That VT-in-VT boundary breaks or degrades modern terminal capabilities:
- Kitty keyboard protocol negotiation becomes lossy or requires manual escape-sequence hacks (`S-Enter`, `C-Enter`).
- Modern OSC sequences (OSC 7/8/52/133/notifications) and Kitty graphics require fragile passthrough workarounds.
- UI chrome (splits, popups, sidebars) is forced into monospace text cells instead of pixel-accurate rendering.

At the same time, we require **persistent, detachable sessions** that survive GUI restarts, compositor crashes, and headless/remote usage.

## Decision

Split `iskra` into a headless daemon (`iskra-server`) and thin clients (`iskra-gui`, `iskra-cli`) communicating over a length-prefixed binary protocol (`iskra-proto`, encoded with `postcard` over Unix domain sockets):

1. **Single-parse output path:** `iskra-server` owns all PTYs and `libghostty-vt` `Terminal` instances. Raw PTY bytes are parsed **once** on the server. Clients never run a VT parser; they receive typed `WireFrameUpdate` messages containing only dirty rows (`libghostty-vt` per-row dirty tracking) on incremental updates, or all rows on attach/resize/full-dirty.
2. **Structured input path:** `iskra-gui` sends raw structured key events (`WireKeyEvent`: physical W3C key, modifiers, consumed modifiers, UTF-8 text, unshifted codepoint, press/repeat/release). `iskra-server` runs `libghostty-vt`'s `KeyEncoder` directly against the focused pane's live Kitty keyboard protocol stack and terminal modes.
3. **Crash & session isolation:** `iskra-gui` owns zero PTYs. Closing the GUI window or pressing `Ctrl+Shift+D` detaches cleanly while all shells, editors, and agents remain alive in `iskra-server`. Launching `iskra-gui` auto-spawns `iskra-server` if the socket is not listening.

## Consequences

- **Pros:**
  - Zero dual parsing and lossless Kitty keyboard / focus / bracketed-paste encoding.
  - Low wire overhead on normal typing (only dirty rows are serialized per update).
  - Headless `iskra-server` can be tested end-to-end without a Wayland compositor and later accessed remotely over SSH tunnels.
  - Multiple GUIs or `iskra` CLI clients can attach/inspect concurrently.
- **Tradeoffs:**
  - `iskra-proto` must evolve carefully as we add splits, floating layers, Kitty graphics blobs, and OSC forwarding.
  - Because `iskra-gui` holds a client-side `Frame` mirror, full resyncs (`full = true`) must always be sent on attach, resize, scrollback changes, and global dirty transitions.
