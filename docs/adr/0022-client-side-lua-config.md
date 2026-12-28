# ADR-0022: Lua Config Runs in the Clients, Never in the Daemon

- **Status:** Accepted
- **Date:** 2026-12-15

## Context

`config.toml` has no variables, conditions or includes. Users who keep one config across machines,
or derive chrome colors from a theme, want a programmable config, and it leads on to Lua actions
([ADR-0023](0023-lua-actions-as-coroutines-in-the-gui.md)) and event handlers
([ADR-0024](0024-lua-event-handlers-session-themes-and-do.md)). Lua 5.4 through `mlua` is the obvious runtime: small,
embeddable, and what Neovim users already write.

Three things constrain where it may run:

- **The daemon owns every session.** `iskra-server` is one `calloop` thread with every PTY on it,
  and a panic there ends every session (ADR-0017). A config that loops forever, eats memory or
  trips a bug in a C library must not be able to stall or kill it.
- **One parse, one schema.** `config.toml` is validated in `iskra-config` (clamping, theme
  resolution, keybinding parsing, warnings). A second validator for Lua would drift from it.
- **The daemon reads part of the config.** It needs the theme (for color queries and cell
  colors), the scrollback limit, the shell for new panes, Kitty graphics settings and
  `[agents] stall_after` (later also `[terminal] new_tab_cwd` and `renumber_tabs`). Until now it read them from the file itself.

## Decision

1. **A new crate, `iskra-lua`, runs `config.lua`.** Only `iskra-gui` and `iskra` link it.
   `[workspace.metadata.architecture.forbidden-transitive]` forbids `iskra-lua` and `mlua*` in the
   daemon's (and `iskra-proto`'s) tree, so `cargo test -p iskra-config architecture` fails if the
   daemon ever reaches Lua.
2. **Lua is read into the TOML tree.** `iskra-config` owns a format-neutral `Value`/`Table`
   (`value.rs`); `Config::from_table` validates it, and `Config::parse_toml` is now `toml::parse`
   plus `from_table`. `iskra-lua` turns the table a config returns into that tree, so both formats
   share every default, clamp and warning. Lua's one table type is mapped by its keys (all strings:
   a table; exactly `1..n`: an array); `{}` reads as either, because `Value::as_array` accepts an
   empty table. A whole-number float (`2000 / 2`) reads as an integer. Values that cannot be
   settings (functions, cycles, mixed tables) are left out with a warning that names their place,
   like any other wrong setting.
3. **The daemon gets a Lua config's settings over the wire.** `iskra_config::ServerSettings` is
   the daemon's part of a config, and `ClientMsg::ApplyServerConfig { config: WireServerConfig,
   announce }` hands it over (protocol v42). The daemon applies it through the same function as
   `ReloadConfig`, held to the same limits. A daemon told to use a `.lua` file logs that clients
   evaluate it and starts with the defaults; `ReloadConfig` on one answers with an error.
   - The GUI sends it right after `Hello`, before `Attach`, when its config is a `config.lua` or
     was named explicitly, so a session's first pane already runs the configured shell. On every
     reload it sends it again, with the theme only when the theme changed (so a reload does not
     undo `iskra theme <name>`). This also fixes a gap: a GUI reload of a `config.toml` used to
     send only the theme. Attached through `iskra remote` (ADR-0014), the GUI sends only the
     theme: the remote daemon has its own config on its own host.
   - `iskra reload-config` evaluates a `config.lua` itself and sends it with `announce: true`: the
     daemon then tells the windows showing panes `ConfigReloaded` and emits `config.reloaded`, as
     for `ReloadConfig`. A `config.toml` is still reloaded by the daemon.
   - A window does not send a `config.toml`. When one opens (`IdentifyWindow`), the daemon reads its
     file again if the text is not the one it last took settings from, or a client last sent
     settings over: the file may have changed while no window was open. An unchanged file is left
     alone, so `iskra theme <name>` lasts. A daemon started with a `config.lua` that is gone uses
     the `config.toml` beside it.
   - `iskra ensure-server` and `iskra stdio` send it to a daemon they just started.
4. **The sandbox.** Each evaluation gets a fresh Lua state with `base`, `table`, `string`, `math`,
   `utf8` and an `os` cut down to `getenv`, `date`, `time`, `clock` and `difftime`: no `io`, no
   `os.execute`/`exit`/`remove`, no `debug`, no `package`, no `dofile`/`loadfile`, and `load` takes
   source text only (crafted bytecode can crash Lua). It has a 16 MiB memory cap and a budget of
   ten million VM instructions, checked by a count hook. `pcall`/`xpcall` re-raise the budget
   error, so `while true do pcall(f) end` still ends. Errors come back as one line with the file
   and line (`lua/theme.lua:3: …`).
5. **`require` is confined and tracked.** A module name is dot-separated plain names (letters,
   digits, `_`, `-`), looked for as `<name>.lua`, `<name>/init.lua`, `lua/<name>.lua` and
   `lua/<name>/init.lua` under the config's directory, so it can never name a file outside it.
   Symlinks are followed: a home-manager config links into the Nix store. Every file read, and on
   an error every file looked for in vain, is reported, and the GUI watches exactly those
   (`PlatformEffect::WatchConfigFiles`): editing a module, or creating one that was missing,
   reloads the config. A config that fails to load leaves the last one that loaded in place.
6. **Discovery.** Without `$ISKRA_CONFIG`, `config.lua` in the config directory wins over
   `config.toml`; with both present the TOML is ignored and a warning says so. `$ISKRA_CONFIG` and
   `--config` name a file of either kind, told by its extension. A window looks again on every
   reload, unless its file was named, so it follows a move from one format to the other (amended
   2026-12-28).
7. **Project configs stay TOML.** `.iskra.toml` is trusted by the hash of one file
   (`project_trust.rs`); a `.iskra.lua` could `require` files the hash never covered.
8. **Lua is built in.** `mlua` with `vendored` compiles Lua 5.4 into the binaries, so every build
   runs the same Lua and the Nix package needs no new input.

## Consequences

- A `config.toml` user sees no change, and no Lua state is ever created for them.
- The daemon stays free of Lua by construction, and a broken `config.lua` is a toast, never a
  frozen window or a lost session.
- The daemon's settings now arrive from two places (its own file, or a client). With several
  windows on different configs, the last one to send wins, as the theme already did with
  `SetTheme`.
- A new setting the daemon needs goes into `ServerSettings` and `WireServerConfig` (a protocol
  bump), not only into `Config`.
- Lua never runs on the hot path: it is evaluated at startup and on a reload, and the render loop
  reads plain `Config` data as before.
- Later parts (actions, event handlers) will keep a Lua state alive in `AppCore`; the same budget
  and sandbox rules apply to each callback.
