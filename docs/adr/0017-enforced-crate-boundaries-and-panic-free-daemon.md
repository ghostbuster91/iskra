# ADR-0017: Enforced Crate Boundaries and a Panic-Free Daemon

- **Status:** Accepted
- **Date:** 2026-12-06

## Context

Two architectural rules were enforced only by convention:

- **The daemon is headless.** `iskra-server` has no Wayland, GPU, text-shaping or D-Bus code (ADR-0001, ADR-0003). Git worktree automation lives only in `iskra-cli`.
- **The daemon must not die.** `iskra-server` owns every PTY. A panic there ends every session at once, so it is the one data-loss case in iskra. The iskra crates it links (`iskra-vt`, `iskra-proto`, `iskra-config` and others) run inside it and count the same.

Nothing stopped a new `Cargo.toml` line or an `.unwrap()` from breaking either rule. muxy checks both mechanically: it keeps a dependency allowlist in `[workspace.metadata.architecture]` and denies `unwrap_used` / `expect_used` / `panic`.

## Decision

**Dependency policy in the root `Cargo.toml`**, under `[workspace.metadata.architecture]`:

- `allowed-dependencies`: every direct normal and build dependency of each workspace crate, internal and external. A crate without an entry, a dependency not on its list, or a list entry the crate no longer uses all fail.
- `allowed-dev-dependencies`: extra test-only dependencies (`iskra-cli` / `iskra-gui` → `iskra-server`).
- `forbidden-transitive`: crates that may never appear anywhere in a crate's tree, resolved through `Cargo.lock` (a trailing `*` matches a prefix). `iskra-server` forbids the GUI, the CLI, Lua, file transfers and everything for Wayland, the GPU, text shaping and D-Bus. `iskra-cli` forbids the daemon, the GUI, VT and Wayland/GPU crates. `iskra-proto` depends on no `iskra-*` crate.

The check is `#[cfg(test)] mod architecture` in `iskra-config`, which already owns a zero-dependency TOML parser. It only reads files (no `cargo metadata`), so it runs inside the Nix build sandbox as part of `cargo test` and `nix flake check`. On failure it prints the offending edge or chain (`iskra-server -> iskra-vt -> …`).

**Panic lints.** The crate roots of `iskra-server` (lib and bin) and of every iskra crate it links carry `#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::todo, clippy::unimplemented, clippy::unreachable)]`. A per-crate `[lints]` table can't be combined with `lints.workspace = true`, which is why these are crate attributes. *(Amended 2026-12-28: a test in the same module finds these crates in the manifests and checks that each root has the attributes.)* `clippy.toml` sets `allow-{unwrap,expect,panic}-in-tests`. The `testing` fixture module (`iskra_server::testing`, built for other crates' tests) opts out explicitly.

The existing sites were rewritten instead of allowed. Session lookups in IPC handlers use `let … else { return true }`. Methods returning `io::Result` use `Server::session_mut(..)?`. The frame fan-out clones an `Option` instead of unwrapping one, and turn commit returns `Option<&DoneTurn>`.

## Consequences

- Adding a dependency means editing the allowlist, so review sees every new crate in one place. A transitive Wayland/GPU dependency reaching the daemon fails the tests and shows the chain that brought it in.
- The lints don't cover indexing (`map[&key]`, `slice[i]`), arithmetic overflow, or panics inside dependencies. `clippy::indexing_slicing` would flag hundreds of server sites that are safe by construction, so it is left off. New code should still prefer `get` where the key can be missing.
- The GUI, CLI, bench and Wayland test tool keep the default lints. A panic there ends one window or one command, not the sessions.
