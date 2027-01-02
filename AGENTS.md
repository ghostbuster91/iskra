# AGENTS.md

This file provides guidance to ai agents when working with code in this repository.

## What this is

`iskra` is a native GPU terminal emulator with a built-in persistent multiplexer, for Linux (Wayland only) and, experimentally, macOS (AppKit + Metal, ADR-0041), written in Rust (edition 2024) on top of the `libghostty-vt` C library. Deep-dive docs live in `docs/`: `architecture.md` (crate map, design goals), `performance.md` (optimizations + invariants not to regress), `workflows.md` (agent status, sidebar, `iskra wt`, Neovim), `install.md`, `configuration.md`, `keybindings.md` (the user reference the README links to), `primitives.md`, `comparison.md` (iskra against Rex, Muxy, tuios and similar projects), and `docs/adr/` (architecture decisions).

## Environment & commands

All native deps (`libghostty-vt`, and on Linux wayland, xkbcommon, vulkan, fontconfig/freetype/harfbuzz) come from the Nix flake; `.envrc` uses `use flake`. Run cargo inside the dev shell (`nix develop` / direnv) — `iskra-vt/build.rs` finds `libghostty-vt` via `pkg-config` and the GUI needs the dev shell's `LD_LIBRARY_PATH`. When `cargo` is not on your PATH, your shell has not loaded it: prefix commands with `direnv exec .` (cached, so much faster than `nix develop -c`). The dev shell also has Node.js 24 and `iskra-tui` (`contrib/tui`). It links with `lld`, and dev builds carry line tables only: set `CARGO_PROFILE_DEV_DEBUG=full` to see local variables in a debugger.

```bash
cargo build --workspace
cargo test --workspace
cargo test -p iskra-server layout::          # single crate / test-name filter
cargo clippy --workspace --all-targets -- -D warnings   # CI-equivalent (warnings are errors)
cargo fmt --all                                         # CI checks rustfmt --edition 2024
nix flake check                                         # package build + tests, fmt, clippy

cargo run -p iskra-gui                       # GUI (auto-spawns iskra-server)
cargo run -p iskra-cli -- <verb>             # `iskra` CLI binary
```

Tests are inline `#[cfg(test)]` modules inside source files; there are no separate `tests/` dirs.

CI (`.github/workflows/ci.yml`) runs `nix flake check` on x86_64- and aarch64-linux and on aarch64-darwin, and pushes what `main` and `v*` tags build to the `iskra` Cachix cache. It also builds the Arch package (below) on x86_64. It does not run `e2e-wayland`, `e2e-mutter` or the bench gate.

## Testing

- Prove user-visible behaviour end to end. A feature that crosses PTY → server → IPC → GUI gets a headless scenario in `crates/iskra-gui/src/app/scenarios.rs`, written with the feature. The harness (`app/headless.rs`) runs a real server and PTY against the real `AppCore` with no window: drive it with `key("ctrl+shift+h")` / `type_text(..)`, wait with `wait_until` / `wait_line`, and assert on GUI state and on the `PlatformEffect`s it asked for. Server-only behaviour uses `iskra_server::testing::TestServer`.
- Keep boundary tests for pure input → output code: parsers and codecs (`iskra-proto`, `iskra-vt`, `iskra-config`), layout, path/symlink security checks, geometry. Test through the public boundary.
- Don't test private helpers, restate the implementation, or mock internal modules. A test that breaks on a refactor that changed no behaviour gets rewritten at a boundary or deleted.
- Scenarios wait on conditions, never sleep. Fake only what lives outside the repo (agent CLIs, the desktop); use the real PTY, server, git and Neovim.
- A scenario that runs the `iskra` CLI (`workspace_cli()`, e.g. a `contrib/nvim` script in Neovim) uses the one in `target/<profile>/`: run `cargo build -p iskra-cli -p iskra-server` first. It refuses a CLI older than its sources.
- Finish a feature by running its scenario (`cargo test -p iskra-gui scenarios::<name>`) and pointing at the artifact, `target/e2e/<scenario>/transcript.txt`.
- Changes to the Wayland shell (`src/wayland/`: keyboard, clipboard, pointer, window, config watcher) or to `src/shell.rs`, which both shells share, get `nix run .#e2e-wayland`: the real `iskra-gui` under headless sway, driven by `iskra-wlinput`, with screenshots and logs in `target/e2e-wayland/`. Don't drive iskra with `wtype`/`wlrctl`; their synthetic keymaps break shortcuts.
- Changes to the keyboard there (`src/wayland/keys.rs`, `repeat.rs`, the `KeyboardHandler` in `app.rs`) also get `nix run .#e2e-mutter`: GNOME's compositor repeats held keys itself, which sway does not. Logs in `target/e2e-mutter/`.
- The AppKit shell (`src/macos/`) has no such smoke. A push to the `macos` branch runs `nix flake check` on a hosted macOS runner (`.github/workflows/macos-check.yml`), which builds it and runs the tests; nothing looks at the window. Keep what can be a plain function out of the Objective-C classes and test it there (`macos/keys.rs` is built for tests on Linux too), and say in the change what was only type-checked. Code that is `cfg(target_os = "macos")` is not compiled by a Linux `cargo build`: macOS CI is what builds and tests it.
- Changes to what the package installs (`postInstall` in `flake.nix`), to the native libraries it links, or to `packaging/arch/` get `packaging/arch/test.sh` (needs podman or docker): `makepkg` builds the checkout in an `archlinux:base-devel` container against the libraries Arch ships, runs the tests, checks the dependencies with `namcap`, installs the package and runs a session with it. The package and logs land in `target/arch/`.

Benchmarks / perf regression gate (headless, no GPU):

```bash
nix run .#bench -- --save /tmp/baseline.json      # or: cargo run --release -p iskra-bench -- ...
nix run .#bench -- --check /tmp/baseline.json     # fails on >15% p50 regression (--max-regression)
nix run .#bench -- --filter text_shape            # run a subset
nix run .#vtebench / nix run .#notcurses-bench    # external throughput suites
```

Debug telemetry env vars (zero overhead when unset): `ISKRA_DEBUG_RENDER`, `ISKRA_DEBUG_KEYS`, `ISKRA_DEBUG_MOUSE`, `ISKRA_DEBUG_OSC`, `ISKRA_DEBUG_IPC` (`=all` adds frames/input). They write to `stderr`; a daemon the GUI started has `~/.local/state/iskra/server-v<N>.log` as its `stderr`, and the GUI uses `gui.log` there when nobody watches its own (ADR-0021; `ISKRA_LOG=stderr` keeps both on the terminal). Panics in either leave a backtrace in those files. Config: `~/.config/iskra/config.toml`, overridable via `$ISKRA_CONFIG` / `--config`.

## Architecture

Core invariant (ADR-0001): **VT is parsed exactly once, on the server.** There is no VT-in-VT re-serialization like terminal+tmux.

Scope boundary (`docs/primitives.md`): **panes stay PTY-backed terminals.** Do not add non-terminal graphical blocks, a retained-DOM/surface UI protocol, a general GUI widget toolkit (ADR-0003), or an in-daemon plugin/block SDK (ADR-0022). Richer editor, TUI, and agent interoperability goes through the CLI/IPC control plane and client-side Lua.

- `iskra-server` — single-threaded `calloop` daemon owning every PTY, every `iskra_vt::Terminal`, and all session/tab/split/popup layout state. No locks, no threads, no Wayland/GPU deps. Terminal queries (DA, XTVERSION, OSC replies) are answered here with no client round-trip. Keep blocking I/O (git, filesystem scans, etc.) off this loop.
- `iskra-gui` — thin PTY-free client (wgpu + cosmic-text; SCTK + xkbcommon on Linux, AppKit through `objc2` on macOS). Receives dirty-row `WireFrameUpdate`s, `LayoutUpdate`s and events; sends `WireKeyEvent`s (raw key/mods/text — the **server** encodes keys with `KeyEncoder` using the pane's live Kitty keyboard flags). All chrome (tabs, sidebar, popups, palette, hints, flash labels, copy mode) is GPU-rendered by the GUI, not drawn as cells. GUI state and logic live in the library as `iskra_gui::app::AppCore`, which knows nothing about Wayland, AppKit or the event loop it is on: it takes plain input (`iskra_gui::input`) and asks for clipboard, window, notification and process work by queueing a `PlatformEffect` (`iskra_gui::platform`). Window-system code belongs only in the binary, which feeds `AppCore` and carries the effects out: SCTK, zbus and inotify in `src/wayland/`, AppKit and kqueue in `src/macos/`, and what the two shells do alike (startup, CLI children) in `src/shell.rs`. A window talks to several servers (ADR-0029: its own and other hosts' through `iskra remote`) but shows one session of one of them: a bare `PaneId`/`TabId`/session name in `AppCore` is the shown server's, state that spans servers is keyed by `(ServerId, id)`, work that finishes later carries the `ServerId` it was queued for, and every new `ServerMsg` variant is sorted in `app::hosts::delivery`. A `[shader]` file (ADR-0019) is a Ghostty-style GLSL pass over the focused pane: `custom_shader.rs` compiles it and tracks its uniforms without a GPU, the renderer runs it between the pane and the chrome (or over the whole window), and with no shader configured the frame must stay the single pass it is. A frame drawn only because the shader is animating (`shader_frame_pending`) replays the scene already on the GPU, so every change to what is on screen must still set `needs_redraw`.
- `iskra-proto` — the shared wire contract: length-prefixed `postcard` `ClientMsg`/`ServerMsg`, `Wire*` types, framing, socket path. **Any wire-format change must bump `PROTOCOL_VERSION`** (`crates/iskra-proto/src/lib.rs`); the socket filename embeds the version so new clients never talk to an old daemon. The first variants of both enums (`Hello`/`Welcome`, `Inventory`, `Error`) are a **frozen prefix** every version answers: never reorder or change them, and add new variants after them (ADR-0016). `iskra_proto::daemons` uses them to find sessions left on older daemons (`iskra daemons`).
- `iskra-os` — the one place below the GUI where Linux and macOS differ, on `libc` alone: socket peer credentials, another process's cwd/name/binary/children and its parent, session and terminal, non-blocking pipes and sockets, opening a file without blocking on it, the desktop's opener. Don't read `/proc` or call `SO_PEERCRED` anywhere else; add the question here with both answers (ADR-0040).
- `iskra-vt` — safe FFI wrapper over `libghostty-vt` (`ffi.rs` raw bindings, `lib.rs` safe API). `Terminal` is `!Send`/`!Sync`. Also custom OSC handling (`osc133.rs`, `osc7501.rs` Program Status Protocol).
- `iskra-config` — hand-written zero-dependency TOML parser, theme presets + chrome palette derivation, keybinding/leader spec parsing. Don't add a TOML crate.
- `iskra-fuzzy` — the fuzzy matcher of the palette and of the command history. No dependencies; linked by the daemon.
- `iskra-history` — the history of shell commands (ADR-0038): SQLite through `rusqlite`, blocking, used only by the daemon's history thread (`iskra-server/src/history.rs`). A change older builds would misread raises `FORMAT`.
- `iskra-transfer` — files as a byte stream for `iskra upload`/`download` and pastes into remote panes (ADR-0032). Std only, never linked by the daemon. `AppCore` never copies files itself: it queues `PlatformEffect::StagePaste`.
- `iskra-version` — what the three binaries print for `--version`: release, commit, protocol. No dependencies.
- `iskra-cli` — the `iskra` binary: mux verbs, `events --json`, `status`/`wait`/`send`/`capture`, `input`/`pick`, `set-status`, config/theme, and `iskra wt` (git worktree automation lives only here, never in the daemon). Defaults `--session`/`--pane` from injected `ISKRA_SOCKET`/`ISKRA_SESSION`/`ISKRA_PANE`/`ISKRA_TAB`.
- `iskra-bench` — headless benchmark + JSON regression gate that drives the real server/VT/IPC/shaping code.

Pane views (ADR-0015): a pane's frames go to its viewers, the clients whose attached session shows the pane plus the clients watching it (`ClientMsg::WatchPane`). A pane's dirty flags and `RowShadow` are shared, so a frame is never sent to only some of the viewers that follow the pane. Route frames and pacing by viewers (`ClientConn::views`), not by `attached_session`.

Scroll position (ADR-0027) is per client. The terminal's viewport stays on the live screen; a client that scrolled has a `ScrolledView` (`crates/iskra-server/src/view.rs`) with its own tracked row, `RowShadow` and Kitty placements, and is sent frames built for it alone. Read rows away from the live screen only through `Terminal::with_viewport_at`, and snapshot the live screen in full afterwards (`Pane::live_stale`).

Layout model (ADR-0004, `crates/iskra-server/src/layout.rs`): `Session → Tab (sparse numbered slots; closing one renumbers the rest to `1..N` unless `[terminal] renumber_tabs = false`) → SplitNode` binary tree, plus one floating popup layer. `SplitAxis::Horizontal` = left/right, `Vertical` = top/bottom (tmux convention). The server computes all pane rects and resizes PTYs; the GUI never decides geometry.

Event stream (ADR-0005): `WireEvent`s are emitted from the server; when there are no subscribers, emission must stay a single branch with no allocation/clock read. Event-type filter names are validated against one shared table in `iskra-proto`.

Performance is a primary feature: 0 ms flush on interactive input, 1-in-flight `FrameAck` backpressure, display-rate burst pacing, content-addressed row/run shaping caches, RLE/style-span wire compression. Read `docs/performance.md` before touching the hot path (server PTY→VT→snapshot→encode, GUI decode→shape→render) and run the bench gate.

## Conventions

- Dependencies are allowlisted per crate in `[workspace.metadata.architecture]` (root `Cargo.toml`), and the daemon's tree must never reach Wayland/GPU/D-Bus crates. A new dependency goes on the list first; `cargo test -p iskra-config architecture` checks it (ADR-0017).
- `iskra-server` and the crates it links (`iskra-vt`, `iskra-proto`, `iskra-config`, `iskra-fuzzy`, `iskra-history`, `iskra-nvim`, `iskra-os`, `iskra-version`) deny `unwrap`/`expect`/`panic!`/`unreachable!` outside tests: a daemon panic ends every session. Handle the `None`/`Err` instead.

- Significant architectural choices get a new ADR in `docs/adr/` (`NNNN-short-kebab-title.md`: Status & Date, Context, Decision, Consequences) — see `docs/adr/README.md`.
- Work is organized in "slices". Update the docs a feature touches (`architecture.md`, `workflows.md`, `performance.md`) alongside it; the history of what each slice added lives in git, not in the docs.
- A release bumps `version` in the root `Cargo.toml` (and `Cargo.lock`) and `pkgver` in `packaging/arch/PKGBUILD` in the commit that gets the `vX.Y.Z` tag: `--version`, `$TERM_PROGRAM_VERSION`, XTVERSION and the Nix package all take it from there.
- `contrib/` holds user-facing integrations (Claude Code status hook, the Pi extension in `contrib/pi`, tested with `node --test contrib/pi/test/extension.test.ts`, the Antigravity CLI plugin in `contrib/agy`, Neovim `smart-splits`/`claudecode` glue, the `iskra-tui` plugin in `contrib/tui`, packaged by `nix/tui.nix`) that depend on CLI behavior — keep them in sync with CLI changes.
