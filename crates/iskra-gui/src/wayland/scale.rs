//! Drawing at the device's own pixels on an output scaled by a fraction (ADR-0003).
//!
//! `wl_surface.set_buffer_scale` takes whole numbers only: at 150 % a window drew at 200 % and the
//! compositor shrank it, blurring the text. `wp_fractional_scale_v1` tells the real scale, and with
//! `wp_viewport` a buffer of any size covers the window.

use iskra_gui::platform::Scale;
use smithay_client_toolkit::reexports::client::globals::GlobalList;
use smithay_client_toolkit::reexports::client::protocol::wl_surface::WlSurface;
use smithay_client_toolkit::reexports::client::{Connection, Dispatch, QueueHandle};
use smithay_client_toolkit::reexports::protocols::wp::fractional_scale::v1::client::wp_fractional_scale_manager_v1::{
    self, WpFractionalScaleManagerV1,
};
use smithay_client_toolkit::reexports::protocols::wp::fractional_scale::v1::client::wp_fractional_scale_v1::{
    self, WpFractionalScaleV1,
};
use smithay_client_toolkit::reexports::protocols::wp::viewporter::client::wp_viewport::{
    self, WpViewport,
};
use smithay_client_toolkit::reexports::protocols::wp::viewporter::client::wp_viewporter::{
    self, WpViewporter,
};

use super::app::App;

/// The window's surface when its scale can be a fraction. Drop it before the surface.
pub struct FractionalScale {
    scale: WpFractionalScaleV1,
    viewport: WpViewport,
    /// The compositor has told the scale. Until then the whole number `wl_surface` gives is used.
    pub told: bool,
}

impl FractionalScale {
    /// `None` when the compositor lacks one of the two protocols: each is of no use alone.
    pub fn new(globals: &GlobalList, qh: &QueueHandle<App>, surface: &WlSurface) -> Option<Self> {
        let manager: WpFractionalScaleManagerV1 = globals.bind(qh, 1..=1, ()).ok()?;
        let viewporter: WpViewporter = globals.bind(qh, 1..=1, ()).ok()?;
        let made = Self {
            scale: manager.get_fractional_scale(surface, qh, ()),
            viewport: viewporter.get_viewport(surface, qh, ()),
            told: false,
        };
        // What they made outlives them.
        manager.destroy();
        viewporter.destroy();
        Some(made)
    }

    /// Have the next buffer cover a window of this size in logical pixels, whatever its own size.
    pub fn cover(&self, width: u32, height: u32) {
        let side = |logical: u32| i32::try_from(logical).unwrap_or(i32::MAX).max(1);
        self.viewport.set_destination(side(width), side(height));
    }
}

impl Drop for FractionalScale {
    fn drop(&mut self) {
        self.scale.destroy();
        self.viewport.destroy();
    }
}

impl Dispatch<WpFractionalScaleV1, ()> for App {
    fn event(
        app: &mut Self,
        _: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event
            && let Some(scale) = Scale::from_120ths(scale)
        {
            if let Some(fractional) = app.fractional_scale.as_mut() {
                fractional.told = true;
            }
            app.core.set_scale(scale);
        }
    }
}

// The other three send no events.
impl Dispatch<WpFractionalScaleManagerV1, ()> for App {
    fn event(
        _: &mut Self,
        _: &WpFractionalScaleManagerV1,
        _: wp_fractional_scale_manager_v1::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpViewporter, ()> for App {
    fn event(
        _: &mut Self,
        _: &WpViewporter,
        _: wp_viewporter::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpViewport, ()> for App {
    fn event(
        _: &mut Self,
        _: &WpViewport,
        _: wp_viewport::Event,
        (): &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
