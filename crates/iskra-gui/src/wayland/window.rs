//! Translation between SCTK window state and the platform-neutral window types.

use iskra_gui::platform::WindowInfo;
use iskra_gui::titlebar::ResizeEdge;
use smithay_client_toolkit::reexports::csd_frame::{WindowManagerCapabilities, WindowState};
use smithay_client_toolkit::reexports::protocols::xdg::shell::client::xdg_toplevel;
use smithay_client_toolkit::shell::xdg::window::{DecorationMode, WindowConfigure};

pub fn window_info(configure: &WindowConfigure) -> WindowInfo {
    let state = configure.state;
    let caps = configure.capabilities;
    WindowInfo {
        client_decorations: configure.decoration_mode == DecorationMode::Client,
        fullscreen: state.contains(WindowState::FULLSCREEN),
        maximized: state.contains(WindowState::MAXIMIZED),
        tiled_top: state.contains(WindowState::TILED_TOP),
        tiled_bottom: state.contains(WindowState::TILED_BOTTOM),
        tiled_left: state.contains(WindowState::TILED_LEFT),
        tiled_right: state.contains(WindowState::TILED_RIGHT),
        can_minimize: caps.contains(WindowManagerCapabilities::MINIMIZE),
        can_maximize: caps.contains(WindowManagerCapabilities::MAXIMIZE),
        can_window_menu: caps.contains(WindowManagerCapabilities::WINDOW_MENU),
    }
}

pub fn xdg_resize_edge(edge: ResizeEdge) -> xdg_toplevel::ResizeEdge {
    match edge {
        ResizeEdge::Top => xdg_toplevel::ResizeEdge::Top,
        ResizeEdge::Bottom => xdg_toplevel::ResizeEdge::Bottom,
        ResizeEdge::Left => xdg_toplevel::ResizeEdge::Left,
        ResizeEdge::Right => xdg_toplevel::ResizeEdge::Right,
        ResizeEdge::TopLeft => xdg_toplevel::ResizeEdge::TopLeft,
        ResizeEdge::TopRight => xdg_toplevel::ResizeEdge::TopRight,
        ResizeEdge::BottomLeft => xdg_toplevel::ResizeEdge::BottomLeft,
        ResizeEdge::BottomRight => xdg_toplevel::ResizeEdge::BottomRight,
    }
}
