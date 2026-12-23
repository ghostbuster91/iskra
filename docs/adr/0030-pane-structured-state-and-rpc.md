# ADR-0030: Structured Pane State and Proxied Named RPC Methods (`iskra pane`)

- **Status:** Accepted
- **Date:** 2026-12-22

## Context

In `iskra`, every pane stays a PTY-backed terminal ([docs/primitives.md](../primitives.md#what-stays-out)) and `iskra-server` runs zero user or plugin code ([ADR-0017](0017-enforced-crate-boundaries-and-panic-free-daemon.md), [ADR-0022](0022-client-side-lua-config.md)). Previously, an agent running in pane A that wanted to inspect or control a TUI running in pane B (such as `yazi`, `lazygit`, `nvim`, or a custom tool) had only two general options:

1. Scrape terminal text with `iskra capture` and inject keystrokes with `iskra send` / `iskra send-keys`.
2. Rely on a hardcoded editor-specific bridge (`iskra-nvim`).

Every program running inside an `iskra` pane already inherits `$ISKRA_SOCKET` and `$ISKRA_PANE`. Adding non-terminal graphical blocks or an in-daemon plugin SDK is out of scope, yet agents and scripts still need a clean, structured, cross-host way to query a pane's semantic state (`selected_file`, `current_buffer`, `branch`) and invoke named actions (`open`, `reveal`, `refresh`) without scraping cells.

## Decision

Add two lightweight, bounded, daemon-agnostic primitives to the wire protocol (protocol v57) and `iskra-server` (`crates/iskra-server/src/pane_caps.rs`):

1. **Per-pane structured JSON state (`WireRequest::SetPaneState`, `WireRequest::GetPaneCaps`):**
   - Any program in a pane (or external client) can merge, delete, or atomically replace named keys (`[A-Za-z0-9._:/-]{1,64}`) mapped to validated RFC 8259 JSON values.
   - `iskra-proto::pane_caps` validates JSON syntax, UTF-16 surrogates, and nesting depth via `serde_json::from_str::<serde_json::Value>` (built-in 128-level recursion limit).
   - Memory is strictly bounded per pane (`MAX_PANE_STATE_KEYS = 64`, `MAX_PANE_STATE_VALUE_BYTES = 64 KiB`, `MAX_PANE_STATE_TOTAL_BYTES = 256 KiB`), and all state is dropped automatically when the pane exits.
   - State persists across short-lived CLI calls (`iskra pane set-state`) so one-shot hooks and TUI callbacks do not need to keep a socket open.

2. **Proxied named RPC methods (`WireRequest::RegisterPaneMethods`, `UnregisterPaneMethods`, `CallPaneMethod`, `ClientMsg::RespondPaneRpc`):**
   - A pane's process or a sidecar client connected to `$ISKRA_SOCKET` registers one or more named RPC methods (`WirePaneMethod { name, description, params_schema }`) on a pane (`MAX_PANE_METHODS = 64` per pane, `MAX_CLIENT_METHODS = 256` per client).
   - Another client calls a method via `ClientMsg::Request { id, request: WireRequest::CallPaneMethod { pane, method, params_json } }`. The daemon never executes user code: it validates the JSON payload (`<= 256 KiB`), assigns a `PaneRpcId`, and forwards `ServerMsg::PaneRpcRequest` to the owning provider connection.
   - The provider replies with `ClientMsg::RespondPaneRpc`, which the daemon validates and delivers to the caller under its `RequestId` (`WireReply::PaneRpcResult`).
   - Lifecycle and backpressure are enforced automatically:
     - In-flight calls are capped (`MAX_PENDING_RPCS = 256` global, `MAX_PENDING_RPCS_PER_PROVIDER = 64`).
     - If a caller disconnects mid-call, the daemon sends `ServerMsg::PaneRpcCancel` to the provider.
     - If a provider disconnects, its methods are unregistered and all callers waiting on it receive `WireReply::Error` immediately.
     - If the pane exits, its state and methods are cleared, waiting callers fail immediately, and providers receive `ServerMsg::PaneRpcEnded`.

3. **Discovery and reactive events:**
   - `PaneOverview` exposes sorted `state_keys` and `rpc_methods` (empty `Vec`s with zero allocation when unused) so `iskra status --json` and `iskra pane caps --all --json` let agents discover scriptable panes in one call.
   - `pane.state_changed` and `pane.capabilities_changed` travel on the existing event stream (ADR-0005), costing a single branch when nobody subscribes.

4. **CLI (`iskra pane`):**
   - `iskra pane state`, `iskra pane set-state`, `iskra pane clear-state`, `iskra pane caps`, `iskra pane call`, and `iskra pane serve` (supporting both a newline-delimited JSON stdio bridge for any language and `--exec <cmd>` after each method, a command with `{param}` placeholders that never goes through a shell). `--while-pid <pid>` ends the methods, and clears the `--state` keys, with a program that did not start the bridge as its child.
   - Because everything speaks the existing binary Unix-socket protocol, cross-host access works automatically over `iskra remote <host>` (ADR-0014) with zero extra transport code.

## Consequences

- Agents can inspect structured state and invoke named actions on any cooperating TUI or script across local and remote hosts without screen scraping or hardcoded daemon integrations.
- `iskra-server` stays single-threaded, panic-free, and free of plugin execution.
- Panes remain ordinary PTY-backed terminals; integrations live strictly in external processes and `iskra` CLI calls.
- Wire version bump: `PROTOCOL_VERSION` 56 → 57 (preserving the frozen `Hello`/`Inventory`/`Error` prefix and `ServerMsg::ImageData` index).
