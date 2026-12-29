# ADR-0031: One Router for Opening Files and Addresses (`[open]`, `iskra open`)

- **Status:** Accepted
- **Date:** 2026-12-22

## Context

A path or address shown in a pane could be opened four ways, and each way had its own fixed rules:

- `Shift`+click on a path started `[editor]` in a new pane.
- Hint `OPEN` on a path sent it to a Neovim of the tab (`ClientMsg::OpenInEditor`), then to a same-tab pane serving the `open` RPC method ([ADR-0030](0030-pane-structured-state-and-rpc.md)), and copied it when neither took it. A directory was entered with `cd` at the hint origin's prompt, or copied when that pane was busy.
- `Ctrl`+click and hint `OPEN` on a URL handed `http(s)`, `ftp(s)`, `mailto` and `file` to the desktop and copied any other address.
- Programs in a pane (a file manager such as `yazi`, `fzf`, an agent) had no way to ask for any of this. Each wired its own `$EDITOR` or `xdg-open`, so a CSV, an image or a log opened the same way everywhere.

None of it could be told "CSV files open in `visidata` to the right" or "images open in a popup". The special cases, such as "copy when Neovim is not there", could not be changed either.

## Decision

Opening goes through one router, configured by `[open]` and run by every caller: the GUI (click, hint, link, `iskra.open`) and the CLI (`iskra open`, `iskra.open` in `iskra do`).

1. **Config (`iskra-config/src/open.rs`).** `[[open.rules]]` is an ordered list (the TOML parser gained arrays of tables; `config.lua` returns the same list). A rule matches on `kind` (`file`/`dir`/`uri`, inferred when left out), `match` (globs over the path, or over the address for `uri`), `ext`, `scheme` and `when_cwd` *(amended 2026-12-29: `when_cwd` is `source.cwd`, beside the new `source.host`, [ADR-0039](0039-iskra-open-is-routed-by-the-window.md) point 13)*. Each rule has exactly one action:
   - `run`: an argv with placeholders (`{path}`, `{line}`, `{+line}`, `{uri}`, `{dir}`, `{name}`, `{stem}`, `{ext}`, …) started in a new pane placed by `in`/`ratio`/`width`/`height`/`focus`/`cwd`/`tab_name`/`env`. The new pane gets `ISKRA_SOURCE_PANE`.
   - `use`: a built-in. These are `editor` (a pane of the tab serving `open`, then a Neovim of the tab, then `[editor]` in a new pane), `editor_spawn` (a new `[editor]` pane straight away), `cd` (type `cd` at the prompt, or start a shell in the directory), `desktop` (`xdg-open`; only `http(s)`, `ftp(s)`, `mailto` and `file`) and `yank`.
   - `rpc`: call a named method of a pane in the tab or session, with `fallback` when no pane serves it.
   - `lua`: an opener registered with `iskra.opener` (below). *(Amended 2026-12-29: gone. In `config.lua` the `run` of a rule is a function, point 3.)*
   No rule matching means `default_file`, `default_dir` or `default_uri`. Their defaults are `editor`, `cd` and `desktop`. The old behaviours are now these defaults, and the special cases are gone: an address the desktop is not trusted with is refused (a rule can `use = "yank"` it), and a busy pane gets a new shell in the directory instead of a copied path.
2. **Matching is pure.** `parse_open_target` → `ResolvedTarget` → `OpenConfig::route(target, source, from)`. A path is first resolved where the pane showing it runs: the server's `LocatePath` (now with `is_dir`) for the GUI, the filesystem for the CLI. The GUI and the CLI call the same functions, so a rule means the same in a click as in `iskra open`. *(Amended 2026-12-29: `iskra open` asks the window that shows its pane's session to route, and routes itself only when there is none, [ADR-0039](0039-iskra-open-is-routed-by-the-window.md).)*
3. **Lua openers.** `iskra.opener(name, fn | {match keys…, run = fn})` registers a rule (its place is before the TOML/table rules) or a function a `lua = "<name>"` rule names. The opener gets the target and the context. It can decline (`false`), so routing goes on from the next rule. It can answer with an action table (`{ run = … }`, `{ use = … }`, …) that is then carried out, or open the target itself. `iskra.open(target, opts)` runs the router from any action or `iskra do` script and returns `{ rule, action, pane }`. Nesting is capped at 4. *(Amended 2026-12-29: there is no `iskra.opener` and no `lua = "<name>"`. A rule in `open.rules`, a default or an `rpc` fallback has the function as its `run`, so there is one ordered list and a rule is always match keys, as data, with an action. The config tree carries such a function as `Value::Function`, the name of where it stands (`open.rules[2]`), which the Lua state keeps it under. Placement keys beside a function are refused, and so is a function in the table a function returns. Conditions as Lua combinators were not chosen: `config.toml` could not say them, and the flat keys with the order of the rules already cover them.)*
4. **Wire.** `ClientMsg::OpenInEditor` / `ServerMsg::EditorOpenResult` become `WireRequest::OpenInEditor` / `WireReply::OpenResult`, so each answer belongs to the open that asked (protocol v58). The server still answers Neovim probes and `cd` on its worker thread. A probe from a floating pane now tries that pane's own Neovim first. The daemon runs no user code and learns nothing about rules.
5. **Popups.** iskra has one popup per session, and opening a popup replaces it. `[open] replace_popup = true` (the default) lets a rule with `in = "popup"` replace it, so a file manager in a popup can open an image in a popup. `false` refuses such a route instead. A split asked for from a popup splits the tab under it.

## Consequences

- Every way of opening a thing behaves the same and can be changed in one place. `iskra open --dry-run --json` says which rule matched and what would run.
- Clicks, hints and links changed behaviour on purpose: hint `OPEN` on a path no longer copies it when Neovim is missing (it opens `[editor]`), and an untrusted scheme is refused rather than copied. A user who wants the old copy writes a `use = "yank"` rule.
- `desktop` opens a file only on a window's own machine. For a file of another host (ADR-0029) it refuses; a `run` rule can open it there.
- The router is in `iskra-config`, with no new dependency. The GUI flow (`iskra-gui/src/app/open.rs`) is a request-by-request state machine on `AppCore`. The CLI's (`iskra-cli/src/open.rs`) is synchronous over `SocketScriptHost`.
- Guardrails: placeholders expand in one pass and never through a shell; an argument that a placeholder makes start with `-` gets a `--` before it; targets with control characters, and addresses with blanks, are refused before routing; `desktop` keeps its scheme allowlist even when a rule names it.
