//! Headless multiplexer daemon owning PTYs, `libghostty-vt` terminals, and layout state.

// A panic in the daemon ends every session at once, so code it links never unwraps or panics
// (ADR-0017). Tests may; `clippy.toml` allows it there.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable,
    clippy::print_stderr
)]

mod commands;
mod config_file;
mod conversation;
pub mod convert;
mod history;
pub mod inbox;
mod kept;
mod key_names;
pub mod kitty;
pub mod layout;
pub mod nvim;
pub mod outputs;
pub mod pane_caps;
pub mod pty;
mod restore;
pub mod rowcopy;
pub mod server;
mod shell;
pub mod status;
// A test fixture for other crates' tests; failing loudly is its job.
#[cfg(any(test, feature = "testing"))]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
pub mod testing;
pub mod turns;
mod view;

use iskra_proto::PROTOCOL_VERSION;

pub fn banner() -> String {
    format!("iskra-server (proto v{PROTOCOL_VERSION})")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn banner_contains_protocol_version() {
        assert!(banner().contains("proto v"));
    }
}
