# ADR-0002: Rust Workspace Linking `libghostty-vt` via `pkg-config`

- **Status:** Accepted
- **Date:** 2026-11-26

## Context

`libghostty-vt` (written in Zig) exposes a clean C ABI covering VT parsing, grid/scrollback management, `RenderState` dirty tracking, `KeyEncoder`, `Focus`/`Paste` encoding, and OSC/device-attribute effects. We evaluated writing `iskra` in **Rust** vs. **Zig**.

Although `libghostty-vt` itself is Zig, roughly 80% of `iskra` is outside the VT parser: binary RPC framing, daemon session/layout state machines, Wayland + GPU rendering, CLI automation, optional Lua scripting, and integration with Rust ecosystem tools (`workmux`, `nvim-mcp`). Additionally, `iskra` is built slowly on NixOS (`flake.nix`) where offline, reproducible builds and compiler stability matter.

## Decision

1. **Implementation language: Rust (edition 2024).**
   - Workspace layout: `iskra-proto`, `iskra-vt`, `iskra-server`, `iskra-gui`, `iskra-cli`.
2. **Direct thin FFI crate (`iskra-vt`) linked via `pkg-config`:**
   - `crates/iskra-vt/build.rs` probes `libghostty-vt` via `pkg-config` against `pkgs.libghostty-vt` (or an upstream `github:ghostty-org/ghostty` flake input when tracking newer ABI releases).
   - Avoid invoking Zig inside Cargo `build.rs`, keeping `nix flake check` and `buildRustPackage` 100% offline and decoupled from Ghostty's pinned Zig compiler version.
3. **Single-threaded daemon event loop (`calloop`):**
   - `libghostty-vt` `Terminal` and `RenderState` handles are `!Send` and `!Sync`.
   - `iskra-server` runs a single-threaded `calloop` loop owning `HashMap<PaneId, Pane>` directly (multiplexing the Unix listener, client sockets, and non-blocking PTY master fds via `Generic<BorrowedFd>`).

## Consequences

- **Pros:**
  - Strong algebraic data types for protocol messages, layout trees, and key/OSC routing, plus mature ecosystem crates (`serde`/`postcard`, `calloop`, `smithay-client-toolkit`, `wgpu`, `cosmic-text`, `mlua`).
  - Zero mutexes around `Terminal` or split-tree state in `iskra-server`.
  - Clean offline Nix packaging (`nix flake check` builds release package, tests, `rustfmt`, and `clippy -D warnings`).
- **Tradeoffs:**
  - `crates/iskra-vt/src/ffi.rs` must be kept in sync when upgrading `libghostty-vt` versions. It follows the 1.x ABI (`libghostty-vt.so.1`, 1.1 or later), and `build.rs` refuses any other version through `pkg-config` (mitigated by `libghostty-vt`'s sized-struct ABI pattern and unit tests covering `Terminal`, `RenderState`, `KeyEncoder`, `XTVERSION`, and focus encoding).
  - If a single flooding pane ever starves other panes on the server event loop, we can bound per-tick reads per PTY or promote panes to isolated worker threads later without changing `iskra-proto`.
