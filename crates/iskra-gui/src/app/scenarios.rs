//! End-to-end scenarios: a user flow through PTY → server → IPC → GUI logic, asserted on what the
//! GUI decoded and on the platform effects it asked for.

use super::headless::Harness;
use crate::flash::{FlashMode, HintAction};
use crate::input::InputMods;
use crate::notify::Urgency;
use crate::platform::{PlatformEffect, WindowOp};

/// The clipboard texts the GUI has set so far.
fn clipboard_sets(effects: &[PlatformEffect]) -> Vec<&str> {
    effects
        .iter()
        .filter_map(|e| match e {
            PlatformEffect::SetClipboard(text) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn hinting_an_osc8_link_opens_its_target() {
    let mut h = Harness::start("hinting_an_osc8_link_opens_its_target");
    // A hyperlink whose visible text is not its target, so only the server knows the URI.
    h.type_text(
        "printf '\\033]8;;https://example.com/docs\\033\\\\docs-link\\033]8;;\\033\\\\\\n'\n",
    );
    h.wait_line("docs-link");

    h.key("ctrl+shift+h");
    let label = h.wait_until("a hint label on the link", |core, _| {
        let hints = core.copy_mode.as_ref()?.flash.as_ref()?;
        hints
            .targets
            .iter()
            .find(|t| t.text == "docs-link")
            .map(|t| t.label.clone())
    });

    // Yank → Paste → Open.
    h.key("tab");
    h.key("tab");
    h.wait_until("the hint action to be Open", |core, _| {
        let hints = core.copy_mode.as_ref()?.flash.as_ref()?;
        matches!(
            hints.mode,
            FlashMode::Hints {
                action: HintAction::Open
            }
        )
        .then_some(())
    });
    h.type_text(&label);

    h.wait_until("the link to be opened", |_, effects| {
        effects
            .contains(&PlatformEffect::OpenUrl(
                "https://example.com/docs".to_string(),
            ))
            .then_some(())
    });
    assert!(h.core().copy_mode.is_none(), "hints close after opening");
}

#[test]
fn a_hint_yank_reaches_the_clipboard_and_pastes_back_into_the_pane() {
    let mut h = Harness::start("a_hint_yank_reaches_the_clipboard_and_pastes_back_into_the_pane");
    let url = "https://example.org/e2e/yank";
    h.type_text(&format!("echo {url}\n"));
    h.wait_line(url);

    // Hints default to Yank.
    h.key("ctrl+shift+h");
    let label = h.wait_until("a hint label on the URL", |core, _| {
        let hints = core.copy_mode.as_ref()?.flash.as_ref()?;
        hints
            .targets
            .iter()
            .find(|t| t.text == url)
            .map(|t| t.label.clone())
    });
    h.type_text(&label);
    h.wait_until("the URL on the clipboard", |_, effects| {
        effects
            .contains(&PlatformEffect::SetClipboard(url.to_string()))
            .then_some(())
    });

    // Paste goes out as a platform request and comes back as text for the pane.
    h.type_text("echo pasted=");
    h.key("ctrl+shift+v");
    h.type_text("\n");
    h.wait_line(&format!("pasted={url}"));
    let pastes = h
        .effects()
        .iter()
        .filter(|e| matches!(e, PlatformEffect::RequestPaste(_)))
        .count();
    assert_eq!(pastes, 1);
}

#[test]
fn the_leader_key_splits_the_pane_and_moves_focus_back() {
    let mut h = Harness::start("the_leader_key_splits_the_pane_and_moves_focus_back");
    let first = h.core().focused_pane.expect("attached");

    h.key("ctrl+b");
    assert!(h.core().keys.is_leader_active());
    h.key("%");
    let second = h.wait_until("a second pane with focus", |core, _| {
        let layout = core.layout.as_ref()?;
        (layout.panes.len() == 2).then_some(())?;
        core.focused_pane.filter(|p| *p != first)
    });

    // Keys go to the new pane.
    h.type_text("echo in-the-split\n");
    h.wait_line("in-the-split");

    h.key("ctrl+b");
    h.key("left");
    h.wait_until("focus back on the first pane", |core, _| {
        (core.focused_pane == Some(first)).then_some(())
    });
    assert_ne!(first, second);
}

#[test]
fn double_click_and_drag_copy_what_they_select() {
    let mut h = Harness::start("double_click_and_drag_copy_what_they_select");
    h.type_text("echo alphaword betaword\n");
    h.wait_line("alphaword betaword");
    let (row, col) = h.locate_line("alphaword betaword");

    // A double click takes the word under the pointer and copies it on release.
    h.click(row, col + 12, 2, InputMods::default());
    h.wait_until("the double-clicked word on the clipboard", |_, effects| {
        clipboard_sets(effects).contains(&"betaword").then_some(())
    });
    assert!(
        h.core().copy_mode.is_none(),
        "a double click leaves copy mode"
    );

    // A drag selects by character.
    h.drag(row, col, col + 8);
    h.wait_until("the dragged text on the clipboard", |_, effects| {
        clipboard_sets(effects).contains(&"alphaword").then_some(())
    });
}

#[test]
fn ctrl_click_opens_a_plain_url() {
    let mut h = Harness::start("ctrl_click_opens_a_plain_url");
    let url = "https://example.net/e2e/click";
    h.type_text(&format!("echo {url}\n"));
    h.wait_line(url);
    let (row, col) = h.locate_line(url);

    // Without Ctrl a click is just a click.
    h.click(row, col + 5, 1, InputMods::default());
    let ctrl = InputMods {
        ctrl: true,
        ..InputMods::default()
    };
    h.click(row, col + 5, 1, ctrl);
    h.wait_until("the URL to be opened", |_, effects| {
        effects
            .contains(&PlatformEffect::OpenUrl(url.to_string()))
            .then_some(())
    });
    let opened = h
        .effects()
        .iter()
        .filter(|e| matches!(e, PlatformEffect::OpenUrl(_)))
        .count();
    assert_eq!(opened, 1, "only the Ctrl+click opens");
}

#[test]
fn copy_mode_yanks_a_line_from_the_keyboard() {
    let mut h = Harness::start("copy_mode_yanks_a_line_from_the_keyboard");
    h.type_text("echo copy-me-line\n");
    h.wait_line("copy-me-line");

    h.key("ctrl+shift+x");
    h.wait_until("copy mode", |core, _| core.copy_mode.as_ref().map(|_| ()));
    // Up from the prompt to the output line, select it, yank.
    h.type_text("kVy");
    h.wait_until("the line on the clipboard", |_, effects| {
        clipboard_sets(effects)
            .iter()
            .any(|text| text.trim() == "copy-me-line")
            .then_some(())
    });
    h.wait_until("copy mode to close after the yank", |core, _| {
        core.copy_mode.is_none().then_some(())
    });
}

#[test]
fn an_agent_asking_for_permission_notifies_and_can_be_approved_from_the_notification() {
    let mut h = Harness::start(
        "an_agent_asking_for_permission_notifies_and_can_be_approved_from_the_notification",
    );
    // Notifications are for when nobody is looking at the window.
    h.set_focus(false);
    h.type_text("printf '\\033]7501;state=blocked:kind=permission:app=claude-code\\033\\\\'\n");

    let notification = h.wait_until("a notification for the waiting agent", |_, effects| {
        effects.iter().find_map(|e| match e {
            PlatformEffect::Notify(n) => Some(n.clone()),
            _ => None,
        })
    });
    assert_eq!(notification.urgency, Urgency::Critical);
    assert!(
        notification.actions.iter().any(|(key, _)| key == "approve"),
        "a permission prompt offers Approve: {notification:?}"
    );

    // The harness answered as the notification service would, with id 1. Approving sends the
    // agent's approve key ("1" for claude-code) to the pane, which here is still the shell.
    h.notification_action(1, "approve");
    h.wait_screen("the approve key typed into the pane", |screen| {
        screen.lines().any(|line| line.ends_with("$ 1"))
    });
    assert!(
        !h.effects()
            .iter()
            .any(|e| matches!(e, PlatformEffect::Window(WindowOp::Raise { .. }))),
        "approving does not raise the window"
    );
}

#[test]
fn the_wheel_scrolls_back_and_forward() {
    let mut h = Harness::start("the_wheel_scrolls_back_and_forward");
    h.type_text("seq 1 300\n");
    h.wait_line("300");
    let (row, col) = h.locate_line("300");

    // Five wheel clicks are fifteen lines, whatever the pane's height.
    let top = |screen: &str| {
        screen
            .lines()
            .next()
            .and_then(|l| l.trim().parse::<u32>().ok())
    };
    let top_before = top(&h.screen()).expect("a number on the first row");
    h.scroll(row, col, -5);
    h.wait_screen("the view fifteen lines further back", |screen| {
        top(screen) == Some(top_before - 15)
    });

    h.scroll(row, col, 5);
    h.wait_line("300");
}
