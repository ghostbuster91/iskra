# Slice 9 — Headless E2E and proof artifacts (plan)

- **Status:** In progress — 9A, 9B and 9C done; 9G started (2026-12-03). The Wayland smoke is
  `nix run .#e2e-wayland`; the client-side title bar and notification actions passed a manual check
  on a real desktop the same day
- **Date:** 2026-12-03
- **Builds on:** 7G.2 (hidden, pinned sessions; `iskra wait --screen-contains`), `PROTOCOL_VERSION = 27`.
  No wire change expected.

## Goal

Make "it works" something an agent can prove without a human clicking through the GUI:

1. A feature that crosses PTY → server → IPC → GUI can be driven and asserted in a `cargo test` that
   needs no Wayland compositor.
2. Every scenario leaves an artifact a reviewer can read: a step-by-step transcript (screen text plus the
   desktop effects the GUI asked for) and, where pixels matter, PNGs.
3. Integrations outside the repo (agent CLIs, the desktop) have local stand-ins, so agent and editor
   workflows are testable without Claude, a browser or a notification daemon.

Boundary tests for parsers, codecs, layout, security checks and geometry stay. This slice adds the layer
that is missing; it does not replace the one that works.

**Secondary benefit: a platform seam.** The boundary that lets a test drive the GUI without Wayland is
the same one a second windowing backend (macOS) would sit behind. So 9B is held to a stricter rule than
testing alone needs: after it, the `iskra_gui` library imports nothing from SCTK, `zbus` or inotify.
Those live only in the Wayland shell. The headless harness is the first non-Wayland "platform" and
proves the seam is clean. A macOS backend itself is out of scope (see below).

## Where we are

| Area | State |
| :--- | :--- |
| `iskra-server` | 27 tests in `server.rs`, most of them real E2E (thread running `run_server`, real PTY, real socket). Each repeats ~10 lines of spawn/shutdown boilerplate; `iskra-bench` repeats it four more times. |
| `iskra-gui` modules | `flash`, `copymode`, `keys`, `palette`, `sidebar`, … have boundary tests. |
| `iskra-gui/src/main.rs` | 5,221 lines, **1 test**. `impl App` alone is 3,280 lines: every user flow (hints, copy, modals, sidebar, agent send, notifications, themes) is wired here and nothing exercises the wiring. |
| `iskra-cli` | Pure-logic tests only. Verbs call `fail()` → `process::exit`, so they can't be run in-process. |
| Rendering | `GpuRenderer::new` requires a Wayland surface. No offscreen path, no image output. |

What makes the GUI extraction cheaper than its size suggests:

- Inside `impl App`, Wayland objects are touched in about 30 places: `window` (10), clipboard
  `data_device`/`copy_source` (6), `notifier` (6), `conn` (4), cursor, activation. The other ~3,200 lines
  only use `client`, `text`, config and plain state.
- `renderer` is already `Option<GpuRenderer>`, and `draw_if_needed` sends `FrameAck` whether or not a
  renderer exists, so backpressure works without a GPU.
- Pane hit-testing (`pane_hit_at_physical`) uses the layout snapshot and font metrics, not renderer
  output. Only chrome hitboxes (tabs, sidebar rows, modal rows) come back from `render_scene`.
- SCTK types leak into the library in a small, countable way: `copymode.rs`, `sidebar.rs` and
  `palette.rs` import only `Modifiers`; `keys.rs` alone uses `KeyEvent`, `Keysym` and evdev `raw_code`;
  `notify.rs` uses SCTK's `calloop` channel re-export; `renderer.rs` builds Wayland raw handles in
  `GpuRenderer::new`. `PointerEvent` carries a `WlSurface`, so it can't be constructed in a test at all.
- The GUI event loop is `calloop`; it runs fine without the `WaylandSource`.

## Ground rules

- **No behaviour change and no hot-path cost.** Platform effects are cold paths (open URL, clipboard,
  title, notifications). Nothing in decode → shape → render gains a branch or an indirection. Run the
  bench gate before and after 9B and 9D.
- **Fake only what lives outside the repo.** Real PTY, real server, real git, real `nvim --headless`.
  Stand-ins only for agent CLIs and the desktop.
- **Wait on conditions, never sleep.** Every wait has a deadline and a message naming what never happened.
- **Parallel-safe.** No scenario may depend on process-global env (`HOME`, `XDG_RUNTIME_DIR`, `PATH`);
  those become explicit arguments.
- **No new heavy dependencies.** `png` is already in `Cargo.lock`. No snapshot-testing crate.

## Sequencing

| Sub-slice | Theme | Size | Depends on |
| :--- | :--- | :---: | :--- |
| **9A** | Server test kit (`iskra_server::testing`) | S | — |
| **9B** | Extract `AppCore` from `main.rs`; platform effects as data | L | — |
| **9C** | Headless GUI harness, transcripts, first scenarios | M | 9A, 9B |
| **9D** | Offscreen rendering, PNG artifacts, chrome pointer scenarios | M | 9C |
| **9E** | Stand-ins: fake agent CLI, real headless Neovim | M | 9A |
| **9F** | CLI E2E against the test server and stand-ins | M | 9A, 9E |
| **9G** | Smoke run under a real headless compositor (optional) | M | — |
| **9H** | `AGENTS.md` testing section, docs | S | 9C |

Recommended order: **9A → 9B → 9C → 9H**, then **9E/9F** and **9D** in either order, **9G** last and
only if 9C/9D leave bugs it would have caught. 9A–9C close the gap that motivated this plan.

## 9A — Server test kit (done)

`crates/iskra-server/src/testing.rs`, compiled under `#[cfg(any(test, feature = "testing"))]`.
`iskra-bench` enables the feature; `iskra-gui` and `iskra-cli` will as dev-dependencies.

```rust
pub struct TestServer { /* private dir, socket path, shutdown flag, join handle */ }

impl TestServer {
    pub fn start() -> TestServer;                      // /bin/sh panes, default config
    pub fn start_with_config(toml: &str) -> TestServer;
    pub fn dir(&self) -> &Path;                        // also the server's runtime dir and home
    pub fn socket(&self) -> &Path;
    pub fn config_path(&self) -> PathBuf;
    pub fn connect(&self) -> UnixStream;               // Hello/Welcome done, 3 s read timeout
    pub fn wait_capture_contains(&self, pane: PaneId, needle: &str) -> String;
}                                                      // Drop: stop, join, remove the dir

pub fn wait_until<T>(what: &str, probe: impl FnMut() -> Option<T>) -> T;
pub fn frame_text(update: &WireFrameUpdate) -> String;
```

- Drop wakes the loop with a connection, joins the thread and re-raises a panic from it, so a server
  crash still fails the test and a failing test no longer leaks a server thread.
- `server.rs` gained `ServerOptions { shell_override, config_path, runtime_dir, home }` and
  `run_server_with_options`. The daemon resolves `runtime_dir`/`home` from the environment once at
  startup (`ServerOptions::from_env`); `TestServer` points both at its private directory, so editor
  scenarios never see the developer's Neovim sockets and can run in parallel.
- The 22 socket tests in `server.rs` and the four spawn sites in `iskra-bench` use the fixture.
  Test bodies still speak raw `write_frame_blocking`/`read_frame_blocking`; an `rpc` wrapper is left
  for whichever later sub-slice first wants one.
- Not done here: overriding the environment of spawned panes (`PATH` for the fake agent CLI). That
  touches PTY spawn and belongs with its first user, 9E.

## 9B — Extract `AppCore` (done)

Target shape:

```
crates/iskra-gui/src/            (library: no SCTK, zbus or inotify imports)
  input.rs      KeyInput, InputMods, PointerInput
  app/
    mod.rs      AppCore: all state and logic that is not a platform object
    effects.rs  PlatformEffect
    pointer.rs  the body of today's PointerHandler::pointer_frame
crates/iskra-gui/src/main.rs + wayland/   (binary: everything platform-specific)
  Shell { core: AppCore, window, conn, seats, clipboard, notifier, config watcher, … }
  SCTK handler impls that translate events → AppCore calls
  evdev → iskra_vt::Key mapping, notify.rs (zbus), watch.rs (inotify)
  an effect executor, and main()
```

**Own input types.** The library stops speaking SCTK:

```rust
pub struct InputMods { pub ctrl: bool, pub alt: bool, pub shift: bool, pub logo: bool,
                       pub caps_lock: bool, pub num_lock: bool }

pub struct KeyInput {
    pub key: iskra_vt::Key,              // physical key; the backend maps evdev / NSEvent → Key
    pub utf8: Option<String>,            // composed text, moved out of the platform event
    pub unshifted_codepoint: u32,        // from the layout's character, else a US fallback
}

pub struct PointerInput { pub x: f32, pub y: f32, pub kind: PointerKind }  // physical px
```

`evdev_to_ghostty_key` and the keysym handling move to the Wayland shell; `KeyDispatcher`'s
swallowed-release tracking keys on `Key` instead of `raw_code`. The conversion is one struct move per
key press, off the frame path. This also makes the 9C harness simpler: a chord parses straight to
`KeyInput`, with no evdev or keysym table.

**Effects as data, not a platform trait.** `AppCore` pushes onto an outbox that the shell drains after
every dispatch:

```rust
pub enum PlatformEffect {
    SetTitle(String),
    SetCursor(CursorIcon),
    SetClipboard(String),
    RequestPaste(PasteTarget),          // answered by AppCore::on_paste(target, text)
    OpenUrl(String),
    Notify { tag: u64, notification: Notification },
    CloseNotification(u32),
    Window(WindowOp),                   // Minimize, ToggleMaximize, Close, Move, Resize(edge), Menu, Raise(token)
    SpawnCli { kind: AgentCliKind, argv: Vec<String> },
}
```

Why this over `trait Platform`: no generics through 3,000 lines, no mock to write, and the outbox *is*
the test oracle and the artifact ("the GUI asked to open `https://…`"). The calls that return a value
today (`notifier.show() -> bool`, `set_cursor().is_ok()`) only feed bookkeeping that can move to the
shell or already arrives asynchronously (`NotifierEvent`).

Entry points the shell (and later the harness) calls:

```rust
impl AppCore {
    pub fn on_key(&mut self, event: KeyInput, action: WireKeyAction);
    pub fn on_modifiers(&mut self, mods: InputMods);
    pub fn on_pointer(&mut self, input: PointerInput);
    pub fn on_config_changed(&mut self);                         // the shell owns the file watcher
    pub fn on_focus(&mut self, focused: bool);
    pub fn on_configure(&mut self, logical: (u32, u32), scale: i32, state: WindowStateBits);
    pub fn on_server_msg(&mut self, msg: ServerMsg);
    pub fn on_paste(&mut self, target: PasteTarget, text: String);
    pub fn on_notifier_event(&mut self, ev: NotifierEvent);
    pub fn tick(&mut self, now: Instant) -> Option<Duration>;   // toasts, yank flash, agent clock
    pub fn drain_effects(&mut self) -> impl Iterator<Item = PlatformEffect>;
}
```

`tick` takes `now` so time-dependent chrome (toast expiry, yank highlight, "time in state" labels) is
testable without waiting.

As built, in four commits. The order changed from the first draft: effects and pointer input came
before the struct split, so that the split itself could be purely mechanical and checked by the
compiler.

1. **Input types.** `input.rs` (`KeyInput`, `InputMods`); `keys.rs`, `copymode.rs`, `sidebar.rs`,
   `palette.rs` and their tests ported. The SCTK handlers convert at the edge through
   `wayland/keys.rs`, a binary-only module that also holds the evdev table. `ISKRA_DEBUG_KEYS` prints
   two lines per key: the raw Wayland event, then the platform-neutral key and what was done with it.
2. **Effects and pointer input.** `platform.rs` (`PlatformEffect`, `WindowOp`, `PasteTarget`,
   `WindowInfo`) and `PointerInput`. Every Wayland touch in the GUI logic became a queued effect; the
   `pointer_frame` body became `on_pointer`. The shell runs effects once per loop iteration and after
   each pointer event.
3. **Struct split.** `App` (Wayland objects, SCTK handlers, effect execution) owns an `AppCore`.
4. **Move.** `AppCore` and its helper types live in `iskra_gui::app`; the zbus notifier thread and the
   inotify watcher moved to the binary's `wayland/` module. `main.rs` went from 5,221 to about 1,400
   lines.

The done criterion holds: `rg 'smithay_client_toolkit|zbus|inotify' crates/iskra-gui/src` matches only
`main.rs` and `wayland/`. The one piece of window-system knowledge left in the library is
`GpuRenderer::new`'s Wayland raw handles, which 9D generalises.

Where the result differs from the sketch above:

- The cursor is requested on every pointer move (`SetCursor`) and the shell skips repeats, because
  only the shell knows when the compositor has forgotten the cursor (enter, leave, cursor-surface
  scale change). A harness should collapse consecutive identical `SetCursor`s in its log.
- A failed `Notify` comes back as `NotifierEvent::Failed`, replacing the old `bool` return.
- `AppCore` has no constructor or narrow entry points yet. `main()` builds it as a struct literal,
  its fields and methods are all `pub`, and the SCTK handlers still set a few fields directly
  (`focused`, `scale_factor`, `logical_width`, `renderer`, `configured`). Toast expiry, yank flash
  and the agent clock still read `Instant::now()` in the loop. `AppCore::new`, `on_focus`,
  `on_configure` and `tick(now)` are 9C's first job, since the harness is their second caller.

Verification: clippy, the existing tests, `nix flake check`, and a one-off smoke of the real
`iskra-gui` binary under headless sway with lavapipe (2026-12-03, driven by hand; see 9G for how).
Nothing here is on the frame path, so the bench gate was not rerun.

| Shell path | Smoke result |
| :--- | :--- |
| Start, configure, render (prompt, tab bar, hints overlay, split, toast) | pass |
| Keyboard through SCTK → `KeyInput` → server | pass |
| `SetTitle` (OSC 2 seen in the compositor's window tree) | pass |
| `SetClipboard` (hint yank, double-click word, drag selection; read back with `wl-paste`) | pass |
| `RequestPaste` of our own selection and of another client's | pass |
| `OpenUrl` from a hint and from Ctrl+click (a stub `xdg-open` recorded the URL) | pass |
| Pointer: wheel scrollback, click to focus a pane | pass |
| Config file change picked up live; decoration-mode request | pass |
| Closing the window exits 0 and leaves the session running | pass |
| Client-side title bar: move, resize, menu, double-click, buttons | manual pass on a real desktop (sway decorates server-side) |
| Notification actions and `Raise` | manual pass on a real desktop (no D-Bus in the smoke session) |
| Cursor shape | **not observable** |

## 9C — Headless harness and first scenarios (done)

**In place:** `AppCore::start(AppInit)` plus `on_focus`, `on_modifiers`, `on_configure` /
`after_configure`, `tick(now)` and `read_server`, used by the Wayland shell and by the harness;
`ServerClient::connect`; and the harness in `crates/iskra-gui/src/app/headless.rs`:

- keyboard: `key("ctrl+shift+h")`, `type_text(..)`;
- pointer, in cells of the focused pane: `click(row, col, times, mods)`, `drag(row, from, to)`,
  `scroll(row, col, steps)`, with `locate_line(..)` to find where text landed;
- window and desktop: `set_focus(bool)`, `notification_action(id, key)`, `edit_config(toml)`
  (writes the file and reloads, as the shell's inotify watcher does);
- a second window: `attach_another(name)` attaches another GUI to the same server and session;
- waiting and reading: `wait_until`, `wait_screen`, `wait_line`, `wait_pane` (any pane, focused or
  not), `screen`, `effects`;
- a transcript written on drop to `target/e2e/<scenario>/transcript.txt`, including each new toast.

Thirteen scenarios in `app/scenarios.rs`, about 0.3 s together, also run by `nix flake check`:

| Scenario | Proves |
| :--- | :--- |
| Hinting an OSC 8 link opens its target | PTY → frame → hints → `QueryHyperlink` → `OpenUrl` |
| A hint yank reaches the clipboard and pastes back | `SetClipboard`, `RequestPaste` → `Paste` → PTY |
| The leader key splits the pane and moves focus back | leader dispatch → layout updates → focus |
| Double click and drag copy what they select | pointer selection → `ExtractRange` → `SetClipboard` |
| Ctrl+click opens a plain URL, a bare click does not | pointer + modifiers → `OpenUrl` |
| Copy mode yanks a line from the keyboard | copy-mode keys → yank → exit |
| An agent asking for permission notifies, and Approve replies | OSC 7501 → event stream → `Notify` → `ReplyToWaiting` |
| The wheel scrolls back and forward | axis input → `Scroll` → viewport frames |
| The palette sends the last command output to the agent next to it | palette → OSC 133 block → overview → bracketed `SendText` |
| The theme picker previews locally and commits to the server | preview without `SetTheme`, Esc restores, Enter → server frames |
| A config file change applies theme and font size live | reload → `SetTheme` + resize → PTY size |
| A second GUI shares the session and detaches without closing it | attach resync, shared pane, detach |
| The attention key jumps to a waiting agent in another tab | OSC 7501 → `QueryAttention` → focus + tab switch |

The harness plays the platform's part for effects that expect an answer: it keeps a clipboard for
`SetClipboard` / `RequestPaste` and replies `NotifierEvent::Shown` to tagged notifications.

**Fonts:** the sandbox has none, and `TextEngine` cannot start without one (the older text tests
skip there). The package's `preCheck` now sets `FONTCONFIG_FILE` to a config with only DejaVu, so
scenarios and text tests run in the sandbox with fixed cell metrics. That settles open question 2.

**Left for later:** checked-in transcripts for flows where the sequence is the contract (none needs
it yet), and time injection for when a scenario needs toasts or the agent clock to advance. `tick`
takes `now`, but the agent clock and several timestamps inside `AppCore` still read the wall clock.
The zoom and swap-picker leader keys from the sketch below are not covered.

The original sketch follows.

`iskra_gui::app::headless` (test/feature gated), using `TestServer` from 9A:

```rust
let mut h = Harness::start(HarnessOpts::default());      // 120x40 cells, scale 1, default config
h.shell("printf '\\e]8;;https://example.com/a\\e\\\\link\\e]8;;\\e\\\\\\n'");
h.wait_screen("link");                                    // reads the GUI's decoded frames, not CapturePane
h.key("ctrl+shift+h");
h.wait_until("hint labels", |core| core.copy_mode_labels().is_some());
h.key("a");
h.expect_effect(|e| matches!(e, PlatformEffect::OpenUrl(u) if u == "https://example.com/a"));
```

- Runs the real `calloop` loop with the server socket source and the worker channels, without
  `WaylandSource`. `pump()` dispatches until idle; `wait_until` pumps to a deadline.
- `key("ctrl+b")`, `type_text("ls\n")`: a chord parses straight to `KeyInput` + `InputMods`. xkb and
  the evdev mapping stay out of this tier (see 9G).
- First, give `AppCore` a constructor and the entry points 9B left out (`on_focus`, `on_configure`,
  `tick(now)`), and use them from the Wayland shell too.
- `click(pane, col, row)`, `drag(...)`, `scroll(...)`: pane-cell coordinates converted with the same
  metrics the core uses.
- `ServerClient::connect(path)` (no auto-spawn) is added for the harness.
- Fonts: the harness sets an explicit font so metrics don't depend on the host. Check what the sandbox
  resolves today for the existing `text.rs` tests and pin that.

**Transcript artifact.** Every harness call appends to `target/e2e/<scenario>/transcript.txt`: the step,
then what changed (focused pane's screen text, layout summary, modal/sidebar state, effects emitted).
Timings and ids that vary between runs are left out, so two runs of the same scenario produce the same
bytes. A scenario may assert its transcript against a checked-in copy (`ISKRA_E2E_BLESS=1` rewrites it);
that is opt-in per scenario, for flows where the whole sequence is the contract.

First scenarios, chosen because nothing covers them today:

| Scenario | Proves |
| :--- | :--- |
| OSC 8 hint → open | PTY → frame → hints overlay → `QueryHyperlink` → `OpenUrl` |
| Ctrl+click plain URL and OSC 8 link | hover query, cursor effect, `OpenUrl` |
| Copy mode: search, select, yank | `ExtractRange` → `SetClipboard`, yank highlight, exit rules |
| Mouse drag select, auto-copy on release | selection geometry, `SetClipboard` |
| Leader keys: split, new tab, focus move, zoom, swap picker | key dispatch → layout updates |
| Agent status via OSC 7501 → sidebar, attention jump, `Notify` | event stream → chrome state → effects |
| Send last output to agent (7A.1) across two panes | `agent_send` wiring end to end |
| Palette → theme preview → commit | modal flow, `SetTheme`, preview rollback on cancel |
| Config file change → live reload | watcher → reload → server sync |
| Second harness attaches to the same session | resync, detach without killing panes |

Done when these pass in `nix flake check` and each leaves a transcript.

## 9D — Offscreen rendering and PNGs

- `GpuRenderer` gets a render target enum: `Surface` (today) or `Offscreen { texture }`, plus
  `GpuRenderer::new_offscreen(w, h)` that requests an adapter with no surface. `render_scene` keeps one
  code path; only acquire/present differ.
- The surface constructor takes `RawDisplayHandle` / `RawWindowHandle` from the caller instead of
  building Wayland handles itself, and the backend mask stops being hard-coded to Vulkan | GL. That
  removes the last windowing-system knowledge from `renderer.rs`.
- `Harness::screenshot("name")` reads the texture back and writes `target/e2e/<scenario>/<name>.png`.
- With a renderer present, `render_scene` returns real hitboxes, so chrome pointer scenarios live here:
  tab click and middle-click close, sidebar row click, modal row click and click-outside, title bar
  buttons.
- Nix: the check derivation gets Mesa's lavapipe ICD (`VK_ICD_FILENAMES`) and the pinned font. Locally
  the dev shell's real GPU is used. If no adapter is found the GPU scenarios fail when
  `ISKRA_E2E_REQUIRE_GPU=1` (set in the flake check) and are reported as skipped otherwise.
- PNGs are artifacts for review, not goldens. Pixel comparison across Mesa/font updates is a maintenance
  cost we take on only if regressions show it is needed; the cheap first step would be comparing against
  a second render in the same run (for example "theme preview cancelled == before preview").

Spike first: confirm lavapipe initialises inside the Nix sandbox with `wgpu` 25 and that offscreen
adapter selection works there. If it doesn't, 9D runs only in the dev shell and CI, and chrome hitbox
layout is split out of `render_scene` as a CPU-only function so those pointer scenarios can move to 9C.

## 9E — Stand-ins

- **Fake agent CLI.** A script the test kit writes into a temp `bin/` and exposes as `claude` and
  `codex` on the pane's `PATH`. Driven by a small scenario file: emit OSC 7501 states, OSC 7502 turns,
  write a Claude-format JSONL transcript, wait for input, exit. It records its own argv so fork/review/
  handoff can assert what they launched (`--resume <id> --fork-session`, `--permission-mode plan`, …).
- **Hooks.** Scenarios feed hook JSON to the real `contrib/claude-plugin/hooks/*.sh`. That is what keeps
  `contrib/` honest against CLI changes, as `AGENTS.md` already requires.
- **Neovim.** Real `nvim --headless --listen <sock>` in a pane (add `neovim` to the check inputs).
  Covers `OpenInEditor`, `FindEditor`, `iskra editor reveal` and `iskra-follow.lua`. Skipped with a
  message when `nvim` is absent locally; required in the flake check.
- **Git.** Real git in temp repos, as the `wt.rs` tests already do.
- **Desktop.** The effect outbox from 9B. The D-Bus notifier thread and Wayland clipboard themselves are
  9G's job.

## 9F — CLI E2E

`crates/iskra-cli/tests/e2e.rs`, running the real `iskra` binary (`CARGO_BIN_EXE_iskra`) against
`TestServer` with `ISKRA_SOCKET` set per command. This is the one exception to "tests are inline":
Cargo only exposes the built binary path to integration tests, and the verbs exit the process.

Scenarios: `new-session --hidden` + `wait --screen-contains` + `send-keys` + `capture`; `events --json`
filters; `set-status` / `status` / `wait`; `fork` (split, tab, `--wt`), `review`, `handoff` against the
fake agent; `wt add` / `wt finish` in a temp repo; `editor reveal` against headless Neovim;
`capture --last-turn` / `send --from-last-turn`.

## 9G — Smoke under a real compositor (started)

**In place:** `nix run .#e2e-wayland` runs `crates/iskra-wlinput/e2e-wayland.sh` against the packaged
binaries: 16 checks, about 20 s, artifacts (transcript, PNGs, sway/server/GUI logs) in
`target/e2e-wayland/`. From the dev shell, with `sway`, `grim` and `wl-clipboard` on `PATH`:
`ISKRA_BIN_DIR=target/debug crates/iskra-wlinput/e2e-wayland.sh`. Pointer checks fill the screen
with one line, so they hit text whatever the font's cell size. `iskra-wlinput` is the injector
(below); the package keeps it in `libexec/iskra`, off users' `PATH`. Not in `nix flake check`: it
needs a Vulkan device and is timing-sensitive.

Still open: a compositor without `xdg-decoration` for the client-side title bar, and a private
session bus with a stub notification service for notification actions.

The original plan: headless sway (`WLR_BACKENDS=headless`, `WLR_RENDERER=pixman`,
`WLR_LIBINPUT_NO_DEVICES=1`, `xwayland disable`), lavapipe for the client (`VK_ICD_FILENAMES`), the
real `iskra-gui` binary, `grim` for screenshots, `wl-paste` / `wl-copy` for the clipboard, and
`swaymsg` for the window tree and for closing the window. A handful of scenarios covering only what
9C fakes. Slow and timing-sensitive, so it stays out of `nix flake check` until it has proven stable.

What the manual run on 2026-12-03 established:

- **`wtype` and `wlrctl` cannot drive iskra.** Both upload a throwaway keymap that gives each
  character an arbitrary key code. iskra reads the physical key, so shortcuts never match and
  whichever characters land on the codes of Escape, Backspace, Tab or Enter act as those keys.
  Input has to come from a virtual keyboard with a real US keymap (`xkbcli compile-keymap`) and
  real evdev codes. That needs our own small injector: `zwp_virtual_keyboard_v1` plus
  `zwlr_virtual_pointer_v1`, both in crates already in `Cargo.lock`.
- **Keep one injector process per step sequence and warm it up.** A seat switches to a new
  keyboard on its first key and that key can be lost, so the injector spends a bare Shift first.
  A virtual pointer must exist long enough for the client to bind `wl_pointer` (about 250 ms)
  before its first event; a tool that creates a pointer per command loses every event.
- **Isolate the session.** A private `XDG_RUNTIME_DIR` (short path: Unix socket names are capped
  at 108 bytes), `--socket` and `--config` of its own, `SHELL=/bin/sh`, no
  `DBUS_SESSION_BUS_ADDRESS`, and a stub `xdg-open` first on `PATH`. Otherwise the smoke opens
  the developer's browser and posts to their notification daemon.
- **Out of reach under sway:** client-side decorations (sway always decorates server-side) and
  notification actions (they need a session bus with a notification service). Covering the title
  bar means a second compositor without `xdg-decoration`, and one that still accepts a virtual
  keyboard and pointer.

The same run showed lavapipe working with `wgpu` 25 on a Wayland surface outside the Nix sandbox,
which is half of the 9D spike.

## 9H — `AGENTS.md` and docs

Proposed section, replacing the one-line note about inline tests:

```markdown
## Testing

- Prove user-visible behaviour end to end. A feature that crosses PTY → server → IPC → GUI, or
  CLI → server, gets a headless scenario (`iskra_gui::app::headless`, `crates/iskra-cli/tests/e2e.rs`)
  written with the feature, not after it.
- Keep boundary tests for pure input → output code: parsers and codecs (`iskra-proto`, `iskra-vt`,
  `iskra-config`), layout, path/symlink security checks, geometry. Test through the public boundary.
- Don't test private helpers, don't restate the implementation, don't mock internal modules. A test
  that breaks on a refactor that changed no behaviour gets rewritten at a boundary or deleted.
- Scenarios wait on conditions (`wait_until`, `wait_screen`), never sleep. Fake only what lives outside
  the repo (agent CLIs, the desktop); use the real PTY, server, git and Neovim.
- Finish a feature by running its scenario and pointing at the artifact:
  `target/e2e/<scenario>/transcript.txt` and any PNGs.
- Boundary tests are inline `#[cfg(test)]` modules. The only `tests/` directory is
  `crates/iskra-cli/tests/`, because it needs the built `iskra` binary.
```

Also: a short "Testing" section in `docs/architecture.md` (tiers, where artifacts land), the slice in
the History table, and an ADR for the `AppCore`/effects split, since it changes how GUI features are
written from then on.

## Out of scope

- **A macOS backend.** This slice only leaves the seam clean. For whoever picks it up, the Linux-only
  code outside the GUI shell is, as of this plan:
  - `/proc/<pid>/cwd` and `/proc/<pid>/comm` in `crates/iskra-server/src/pty.rs` (~350–380);
  - `/proc/<pid>/task`, `/proc/<pid>/cwd`, `/proc/<pid>/comm` and `SOCK_NONBLOCK | SOCK_CLOEXEC` in
    `crates/iskra-nvim/src/lib.rs`;
  - `/proc/self` probes in `iskra-proto` (socket path) and `iskra-config` (`project_trust.rs`,
    `agents.rs`);
  - the `XDG_RUNTIME_DIR` socket location and Neovim socket scan;
  - PTY setup in `pty.rs`, which has not been audited for macOS.

  Not verified: that `libghostty-vt` and the flake build on Darwin. macOS would also want `Cmd`-based
  default bindings, which `InputMods::logo` already carries.
- Pixel-golden regression testing.
- A debug control socket in the production GUI. Scenarios drive `AppCore` in-process; a live automation
  channel is extra attack surface for no additional coverage.
- A fake D-Bus notification service.
- Rewriting existing boundary tests.

## Open questions

1. Does lavapipe work inside the Nix sandbox with `wgpu` 25 (9D spike)?
2. ~~Which font do sandboxed tests resolve today?~~ None; the check phase now pins DejaVu (see 9C).
3. Should `Harness` also be reachable as a binary (`iskra-gui --headless --script`) so scenarios can be
   run ad hoc without writing a Rust test? Not needed for the goal; revisit after 9C.
