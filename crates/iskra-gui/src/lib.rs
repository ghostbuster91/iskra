//! Native Linux Wayland + GPU frontend (`iskra-gui`).
//!
//! Slice 0 spike: single-pane local PTY + `libghostty-vt` + SCTK/XKB + `wgpu` + `cosmic-text`.

pub mod keys;
pub mod pty;
pub mod renderer;
pub mod text;

use iskra_proto::PROTOCOL_VERSION;

pub fn banner() -> String {
    format!("iskra-gui (proto v{PROTOCOL_VERSION})")
}
