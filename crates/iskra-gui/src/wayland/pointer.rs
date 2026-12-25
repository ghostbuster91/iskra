//! Translation from SCTK pointer events to platform-neutral [`PointerInput`].

use iskra_gui::input::{AxisInput, PointerButton, PointerInput, PointerKind};
use smithay_client_toolkit::seat::pointer::{
    AxisScroll, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, PointerEvent, PointerEventKind,
};

pub fn pointer_input(ev: &PointerEvent) -> PointerInput {
    let kind = match ev.kind {
        PointerEventKind::Enter { .. } => PointerKind::Enter,
        PointerEventKind::Leave { .. } => PointerKind::Leave,
        PointerEventKind::Motion { .. } => PointerKind::Motion,
        PointerEventKind::Press { button, .. } => PointerKind::Press(pointer_button(button)),
        PointerEventKind::Release { button, .. } => PointerKind::Release(pointer_button(button)),
        PointerEventKind::Axis {
            horizontal,
            vertical,
            ..
        } => PointerKind::Axis {
            horizontal: axis_input(horizontal),
            vertical: axis_input(vertical),
        },
    };
    PointerInput {
        x: ev.position.0,
        y: ev.position.1,
        kind,
    }
}

fn pointer_button(code: u32) -> PointerButton {
    match code {
        BTN_LEFT => PointerButton::Left,
        BTN_MIDDLE => PointerButton::Middle,
        BTN_RIGHT => PointerButton::Right,
        _ => PointerButton::Other,
    }
}

fn axis_input(scroll: AxisScroll) -> AxisInput {
    AxisInput {
        absolute: scroll.absolute,
        discrete: scroll.discrete,
        value120: scroll.value120,
        stop: scroll.stop,
    }
}
