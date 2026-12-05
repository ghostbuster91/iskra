//! Headless multiplexer daemon owning PTYs, `libghostty-vt` terminals, and layout state.

pub mod convert;
pub mod kitty;
pub mod layout;
pub mod nvim;
pub mod pty;
pub mod rowcopy;
pub mod server;
pub mod status;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod turns;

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
