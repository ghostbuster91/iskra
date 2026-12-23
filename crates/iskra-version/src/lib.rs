//! What `iskra`, `iskra-gui` and `iskra-server` answer to `--version`.

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable
)]

/// The release, from the workspace's `Cargo.toml`.
pub const RELEASE: &str = env!("CARGO_PKG_VERSION");

/// The commit this was built from, when the build knew it (see `build.rs`). A Nix build of a
/// changed checkout ends in `-dirty`; a cargo build does not notice uncommitted changes.
pub const COMMIT: Option<&str> = option_env!("ISKRA_BUILD_COMMIT");

/// Whether this process was started as `<binary> --version` (or `-V`).
pub fn requested() -> bool {
    std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--version" || arg == "-V")
}

/// `iskra 0.2.0 (ca1b77c, protocol v58)`. The protocol is what decides whether two builds can talk
/// to each other; the commit tells builds between releases apart.
pub fn line(binary: &str, protocol: u32) -> String {
    let commit = COMMIT.map(|c| format!("{c}, ")).unwrap_or_default();
    format!("{binary} {RELEASE} ({commit}protocol v{protocol})")
}
