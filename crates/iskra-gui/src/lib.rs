//! Native Linux Wayland + GPU frontend (`iskra-gui`).
//!
//! Connects to `iskra-server` over `iskra-proto` with zero local PTY ownership and zero dual parsing.

pub mod agent_cli;
pub mod agent_send;
pub mod app;
pub mod block_elements;
pub mod box_drawing;
pub mod client;
pub mod copymode;
pub mod custom_shader;
pub mod flash;
pub mod focus_history;
pub mod history_search;
pub mod images;
pub mod inbox;
pub mod input;
pub mod keys;
pub mod links;
pub mod notes;
pub mod notify;
pub mod palette;
pub mod pane_geom;
pub mod pane_pick;
pub mod pasted;
pub mod platform;
pub mod projects;
pub mod renderer;
pub mod selection;
pub mod servers;
pub mod sidebar;
pub mod staging;
pub mod text;
pub mod theme_layers;
pub mod time_marks;
pub mod titlebar;
pub mod toasts;

use iskra_proto::PROTOCOL_VERSION;

pub fn banner() -> String {
    format!("iskra-gui (proto v{PROTOCOL_VERSION})")
}
