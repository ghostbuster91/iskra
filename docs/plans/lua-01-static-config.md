# Lua Plan (1/3) — Declarative `config.lua` & `iskra-lua` Crate

- **Status:** Implemented (protocol v42, [ADR-0022](../adr/0022-client-side-lua-config.md))
- **Date:** 2026-12-15
- **Builds on:** `PROTOCOL_VERSION = 41`, ADR-0001 (single-parse client–server), ADR-0005 (event stream), ADR-0017 (enforced crate boundaries & panic-free daemon), ADR-0018 (request IDs).

> **As built**, where it differs from the draft below:
> - Lua is `mlua` 0.12 with `lua54` + `vendored` (no new Nix input). `iskra-lua` depends on `iskra-config` and `mlua` only.
> - Budget: 10 M VM instructions and 16 MiB per evaluation; `pcall`/`xpcall` re-raise the budget error so a caught endless loop still ends.
> - Values that cannot be settings (functions, cycles, mixed tables) are dropped with a warning, like other wrong settings, rather than failing the load. A whole-number float becomes an integer; an empty table reads as an empty array or table.
> - `require("iskra")` also has `iskra.hostname`. `print` writes to `stderr`.
> - `ClientMsg::ApplyServerConfig { config: WireServerConfig, announce }`: `theme` is optional (a reload sends it only when it changed), and `announce` makes the daemon broadcast `ConfigReloaded` as `ReloadConfig` does (used by `iskra reload-config`). It is sent before `Attach`. Attached remotely, the GUI keeps sending only `SetTheme`. The daemon side is `iskra_config::ServerSettings`.
> - The GUI asks the platform to watch the config's files with `PlatformEffect::WatchConfigFiles`; on a failed load it also watches the modules it looked for in vain, so creating one reloads.
> - `iskra ensure-server` and `iskra stdio` send the settings to a daemon they start (the only CLI paths that start one).
- **Series:**
  1. **Part 1 (this file):** Declarative `config.lua`, `iskra-lua` crate, daemon config isolation, multi-file hot reload, CLI & LuaLS types.
  2. **[Part 2](lua-02-actions-and-window-api.md):** Custom workspace actions (`iskra.action`), coroutine RPC bridge (`WireRequest` + spawn `env`), and dynamic window/chrome colors (`iskra.window`).
  3. **[Part 3](lua-03-events-and-cli.md):** Reactive event handlers (`iskra.on`), per-session themes, and `iskra do`.

---

## Goal

Allow users to configure `iskra` in Lua (`~/.config/iskra/config.lua`) as a first-class, drop-in peer to `config.toml` — gaining variables, conditionals (host/env/theme), loops, and `require`d modules — while keeping `iskra-server` completely free of embedded scripting and preserving every latency and safety invariant.

## Ground rules (for all 3 parts)

1. **`iskra-server` never links Lua.** The daemon owns every PTY and runs on a single-threaded `calloop` loop (ADR-0017). A Lua infinite loop, OOM, or C-level error must never stall or crash `iskra-server`. Enforce this mechanically in `Cargo.toml`'s `[workspace.metadata.architecture.forbidden-transitive]` (`iskra-server = [..., "iskra-lua", "mlua*"]`).
2. **`iskra-config` stays zero-dependency TOML.** All schema types, defaults, validation, and clamping remain in `iskra-config`; `iskra-lua` sits above it and converts Lua tables into `iskra-config`'s intermediate `Table`/`Value` tree.
3. **`config.toml` keeps working unchanged.** Existing users see zero behavior change and zero startup cost.
4. **Project-local `.iskra.toml` stays TOML-only.** The content-addressed trust store (`crates/iskra-config/src/project_trust.rs`) hashes one regular file; allowing `.iskra.lua` would let `require()` load unhashed sibling files.
5. **Zero hot-path overhead.** Lua never runs on the PTY → VT → snapshot → encode or decode → shape → render paths (`docs/performance.md`). Run `nix run .#bench -- --check` before and after each part.
6. **Bounded execution.** Every Lua load or callback runs under an instruction-count budget (via `lua.set_hook`) and a memory cap (`lua.set_memory_limit`) so a buggy user script turns into an error toast, never a frozen window.

---

## Why `iskra` is already shaped for this

In `crates/iskra-config/src/lib.rs`, `Config::parse_toml` immediately parses TOML text into a generic tree (`toml::Table = BTreeMap<String, toml::Value>` with `String`, `Integer`, `Float`, `Bool`, `Array`, `Table`), and every `parse_*_section` function operates exclusively on that tree.

Separating `Config::from_table(&Table) -> (Self, Vec<String>)` from `toml::parse` means `config.lua` reuses **100% of existing schema validation, range clamping, theme resolution, keybinding parsing, and warning messages** with zero duplication.

---

## Architecture & changes

### 1. Factor the config IR in `iskra-config`

- Expose a format-agnostic `Value` / `Table` (either re-exported from `crates/iskra-config/src/toml.rs` or moved to `crates/iskra-config/src/value.rs`) and add:
  ```rust
  impl Config {
      pub fn from_table(root: &Table) -> (Self, Vec<String>);
  }
  ```
- Handle two Lua-to-IR edge cases cleanly:
  - **Empty `{}` ambiguity:** Lua has one table type for maps and arrays. Add an `EmptyTable` awareness (or allow `Value::as_array` / `parse_string_array` to accept an empty `Table` as an empty array) so `keys = { passthrough = {} }` and `worktree = { copy_files = {} }` validate without spurious warnings.
  - **Numbers:** Lua 5.4 distinguishes integers and floats, but computed Lua arithmetic (e.g. `60 * 1.0`) produces floats. `Value::as_i64` already exists alongside `Value::as_f64`; during Lua→`Value` conversion, convert `mlua::Value::Integer(i)` to `Value::Integer(i)` and integral finite floats within `i64` bounds only when exact (or keep `Float` and let integer fields accept exact integral floats with a clear helper).
- Extend `try_default_config_path()` / config discovery in `crates/iskra-config/src/lib.rs`:
  - `$ISKRA_CONFIG` or `--config <path>`: use that exact path (dispatch on `.lua` vs `.toml`).
  - Otherwise check `$XDG_CONFIG_HOME/iskra/` (fallback `$HOME/.config/iskra/`) in order:
    1. `config.lua` if present
    2. `config.toml` if present
    3. Default to `config.toml` if neither exists (matching current behavior for `iskra config init`).
  - If **both** `config.lua` and `config.toml` exist and `$ISKRA_CONFIG` is unset, load `config.lua` and emit a non-fatal warning noting that `config.toml` is ignored.

### 2. New `crates/iskra-lua` crate

- **Runtime:** `mlua` targeting Lua 5.4 (`features = ["lua54"]`, dynamically linked against `pkgs.lua5_4` via `pkg-config` in `flake.nix`, or `vendored` — decide during implementation based on Nix build simplicity and binary size; `pkgs.lua5_4` matches how `libghostty-vt` is already handled in `flake.nix`).
- **Workspace & ADR-0017 policy (`Cargo.toml`):**
  - Add `"crates/iskra-lua"` to `[workspace] members` and `[workspace.dependencies]`.
  - Add `iskra-lua = ["iskra-config", "iskra-proto", "mlua"]` to `allowed-dependencies`.
  - Add `"iskra-lua"` to `allowed-dependencies` of `iskra-gui` and `iskra-cli`.
  - Add `"iskra-lua"` and `"mlua*"` to `forbidden-transitive` of `iskra-server` and `iskra-proto`.
- **Evaluator (`iskra_lua::load_config(path: &Path) -> Result<LoadedLuaConfig, String>`):**
  - Fresh sandboxed Lua state per load (or reset on reload in Part 2):
    - Memory limit (e.g. `16 MiB` default) and instruction hook (e.g. `1_000_000` VM instructions per load) that raises a clean Lua error instead of hanging.
    - Standard libraries: `base`, `table`, `string`, `math`, `utf8`, `package` (custom `require` searcher restricted to the config directory + `lua/` subdirectory, recording every loaded `.lua` file path), and safe `os` subset (`os.getenv`, `os.date`, `os.time`, `os.clock`; keep `os.execute` / `io.popen` out of the config-load phase or opt-in so loading config cannot block on subshells).
    - Preloaded `iskra` module (`local iskra = require("iskra")`) exposing read-only helpers for Part 1:
      - `iskra.config_dir` — directory containing `config.lua`
      - `iskra.themes.list()` — available built-in + Ghostty/iTerm2 theme names
      - `iskra.themes.resolve(name)` — returns `{ foreground, background, cursor, palette = { ... } }` so users can derive custom chrome colors from any theme in Lua
      - `iskra.env(name)` — convenience wrapper around `os.getenv`
  - Accepts either:
    - `return { font = { ... }, theme = { ... }, ... }`, or
    - `local cfg = iskra.config(); cfg.font.size = 13; return cfg` (ergonomic helper returning a fresh table).
  - Returns `LoadedLuaConfig { config: Config, warnings: Vec<String>, loaded_files: Vec<PathBuf> }`.
  - Rejects cyclic tables, non-string map keys (except 1..N sequence arrays), and unsupported types (userdata/threads) with clear path diagnostics (e.g. `` `theme.background`: expected string, got boolean ``).

### 3. Keeping `iskra-server` Lua-free: server-side config sync

Look at `crates/iskra-server/src/server.rs` (lines 578–582 and 2954–2966): `iskra-server` only reads **5 settings** from `Config`:
1. `wire_theme()` (for OSC 10/11/12/4 color queries)
2. `terminal.scrollback_lines`
3. `terminal.shell`
4. `graphics` (`GraphicsConfig`)
5. `agents.stall_after`

To keep `iskra-server` completely free of Lua:
- Add `WireServerConfig` and `ClientMsg::ApplyServerConfig(WireServerConfig)` in `iskra-proto` (bundled into the single `PROTOCOL_VERSION` bump alongside Part 2 if shipped together, or its own bump if Part 1 lands first).
- When `iskra-gui` attaches or hot-reloads a `.lua` config, it sends `ApplyServerConfig` (replacing the current partial `SetTheme`-only sync in `crates/iskra-gui/src/app/mod.rs` line 993 — which also fixes a pre-existing gap where editing `scrollback_lines` or `stall_after` in `config.toml` didn't propagate on GUI reload).
- `iskra reload-config` in `iskra-cli` evaluates `config.lua` (when the active config is `.lua`) and sends `ApplyServerConfig` + triggers `ServerMsg::ConfigReloaded` broadcast to attached GUIs; for `.toml`, `ClientMsg::ReloadConfig` continues to work directly on the server.
- **Headless server startup** (no GUI yet, e.g. `iskra new-session` or `iskra ensure-server` with a `config.lua`): `iskra-cli` already knows the config path when invoking `ensure-server` and can push `ApplyServerConfig` right after connecting, before creating the first session. If someone launches `iskra-server --config foo.lua` directly, log a clear stderr notice that `.lua` configs are evaluated by `iskra-gui`/`iskra` and fall back to defaults until synced.

### 4. Multi-file hot reload (`ConfigWatcher`)

`crates/iskra-gui/src/wayland/watch.rs` currently watches only `config_path`'s filename (and its symlink target).
- Extend `ConfigWatcher` to support `set_extra_paths(&mut self, paths: &[PathBuf])` (watching the parent directory of each `require`d `.lua` file returned in `LoadedLuaConfig::loaded_files`, deduplicating watch descriptors and preserving symlink-following behavior for Nix/dotfiles).
- On every successful reload, update the watched file set so newly added `require("...")` modules are picked up automatically.
- On a Lua syntax or runtime error during reload: keep the previous valid `Config` active, keep watching the previous file set (plus `config.lua`), and show the Lua error message (file + line) in a GUI toast.

### 5. CLI & LuaLS developer experience

- `crates/iskra-cli/src/main.rs`:
  - `iskra config path`: prints whichever config file is active (`config.lua` or `config.toml`).
  - `iskra config init [--lua] [--force]`: writes a well-commented starter `config.lua` when `--lua` is passed (default stays `config.toml`).
  - `iskra config validate [path]`: validates `.lua` or `.toml`, printing warnings and Lua line errors cleanly.
- Ship a LuaLS type-definition stub (`contrib/lua/iskra.meta.lua`, installed to `$out/share/iskra/lua/iskra.meta.lua` in `flake.nix`) documenting the full config table schema so Neovim/`lua_ls` users get field completion and type checking.

---

## Verification & tests

- **Unit/boundary tests (`iskra-config`, `iskra-lua`):**
  - `Config::from_table` parity tests: TOML and equivalent Lua produce identical `Config` structs (including empty tables/arrays, color overrides, keybindings, `[commands.*]`, `[layouts.*]`, `[agents.adapters.*]`).
  - Budget tests: infinite loop (`while true do end`) and memory bomb (`local t = {}; while true do t[#t+1] = string.rep("a", 1024*1024) end`) terminate cleanly with `Err(...)`, never hang or panic.
  - `require()` tracking returns all loaded module paths and refuses path traversal outside the config dir.
  - Architecture policy test (`cargo test -p iskra-config architecture`) proves `iskra-server` has no transitive edge to `iskra-lua` or `mlua`.
- **Headless E2E scenarios (`crates/iskra-gui/src/app/scenarios.rs`):**
  - `lua_config_load_and_hot_reload`: start GUI with `config.lua` that `require("theme_local")`, verify theme & keybindings apply, edit `theme_local.lua`, trigger reload, assert updated theme + toast, then introduce a syntax error and assert old config stays live + error toast appears.
  - `lua_server_config_sync`: start with `config.lua` setting `terminal.scrollback_lines` and `theme.name`, assert server receives `WireServerConfig` and OSC 11 queries reflect the Lua-selected theme.
- **Benchmark gate:** `nix run .#bench -- --check` shows no regression.
