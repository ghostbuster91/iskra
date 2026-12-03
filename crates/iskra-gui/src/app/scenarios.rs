//! End-to-end scenarios: a user flow through PTY → server → IPC → GUI logic, asserted on what the
//! GUI decoded and on the platform effects it asked for.

use super::headless::Harness;
use crate::flash::{FlashMode, HintAction};
use crate::platform::PlatformEffect;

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
