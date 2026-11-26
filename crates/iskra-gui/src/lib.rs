//! Native Linux Wayland + GPU frontend consuming `RenderState` diffs over `iskra-proto`.

use iskra_proto::PROTOCOL_VERSION;

pub fn banner() -> String {
    format!("iskra-gui (proto v{PROTOCOL_VERSION})")
}
