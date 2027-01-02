//! End-to-end scenarios: a user flow through PTY → server → IPC → GUI logic, asserted on what the
//! GUI decoded and on the platform effects it asked for.

use std::rc::Rc;
use std::time::{Duration, Instant};

use iskra_proto::{
    ClientMsg, Direction, PaneId, ServerMsg, SessionOverview, TabId, WireAgentState, WireHostOp,
    WireKeyAction, WireTurnOp, WireUiPromptKind, WireUiPromptResult,
};
use iskra_server::testing::write_script;

use iskra_proto::framing::{read_frame_blocking, write_frame_blocking};
use iskra_server::testing::{TestHome, TestServer};

use super::headless::Harness;
use crate::agent_cli::AgentCliKind;
use crate::flash::HintAction;
use crate::history_search::HistorySearch;
use crate::inbox::InboxItem;
use crate::input::{InputMods, PointerButton, PointerKind};
use crate::keys::LocalAction;
use crate::notify::Urgency;
use crate::palette::{ModalKind, ModalOrigin};
use crate::pasted::{Pasted, PastedImage};
use crate::platform::{CursorIcon, PlatformEffect, Scale, WindowInfo, WindowOp};
use crate::servers::ServerId;
use crate::sidebar::{SidebarRow, SidebarTarget};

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

    let pane = h.core().focused_pane.expect("attached");
    pick_hint(&mut h, pane, "docs-link");
    h.type_text("o");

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

    let pane = h.core().focused_pane.expect("attached");
    pick_hint(&mut h, pane, url);
    h.type_text("y");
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
fn a_hint_on_a_url_that_wraps_takes_all_of_it() {
    let mut h = Harness::start("a_hint_on_a_url_that_wraps_takes_all_of_it");
    let pane = h.core().focused_pane.expect("attached");
    // Longer than the pane is wide, and printed by `seq`, so the only place it shows whole is
    // the output.
    let numbers: Vec<String> = (100..=180).map(|n| n.to_string()).collect();
    let url = format!("https://example.org/wrap/{}", numbers.join("/"));
    h.type_text("echo https://example.org/wrap/$(seq -s/ 100 180)\n");
    h.wait_screen("the URL over more than one row", |screen| {
        screen.replace('\n', "").contains(&url) && !screen.contains(&url)
    });
    h.wait_prompt();

    // One target for the whole URL, and none for the part of it on the next row, which would
    // read as a path.
    h.key("ctrl+shift+h");
    let (label, last_row) = h.wait_until("a hint on the whole URL", |core, _| {
        let hints = core.copy_mode.as_ref()?.flash.as_ref()?;
        let whole = hints.targets.iter().find(|t| t.text == url)?;
        Some((whole.label.clone(), whole.end_row))
    });
    let hints = h.core().copy_mode.as_ref().and_then(|cm| cm.flash.as_ref());
    let parts: Vec<&str> = hints
        .expect("hints are open")
        .targets
        .iter()
        .filter(|t| url.contains(t.text.as_str()))
        .map(|t| t.text.as_str())
        .collect();
    assert_eq!(parts, [url.as_str()]);
    h.type_text(&label);
    h.type_text("y");
    h.wait_until("the whole URL on the clipboard", |_, effects| {
        (clipboard_sets(effects) == [url.as_str()]).then_some(())
    });

    // Selecting it selects to its end on the last row, and the server yanks one line.
    use_hint(&mut h, HintAction::Select, pane, &url);
    h.type_text("y");
    h.wait_until("the selection yanked as the whole URL", |_, effects| {
        (clipboard_sets(effects) == [url.as_str(), url.as_str()]).then_some(())
    });

    // A Ctrl+click on the row it wrapped onto opens all of it too.
    let ctrl = InputMods {
        ctrl: true,
        ..InputMods::default()
    };
    h.click(last_row, 1, 1, ctrl);
    h.wait_until("the whole URL to be opened", |_, effects| {
        effects
            .contains(&PlatformEffect::OpenUrl(url.clone()))
            .then_some(())
    });
}

/// Split the window left/right and return `(left, right)`; the new right pane has focus and
/// its first prompt, so it can be hinted and searched: a prompt that came later would move the
/// labels already read off the screen.
fn split_in_two(h: &mut Harness) -> (PaneId, PaneId) {
    let left = h.core().focused_pane.expect("attached");
    h.key("ctrl+b");
    h.key("%");
    let right = h.wait_until("a second pane with focus and a frame", |core, _| {
        let layout = core.layout.as_ref()?;
        (layout.panes.len() == 2).then_some(())?;
        core.focused_pane
            .filter(|p| *p != left && core.frames.contains_key(p))
    });
    h.wait_prompt();
    (left, right)
}

/// Start hints from the focused pane and return the label on the target in `pane` that reads
/// `text`.
fn start_hints(h: &mut Harness, pane: PaneId, text: &str) -> String {
    h.key("ctrl+shift+h");
    h.wait_until(&format!("a hint on {text:?}"), |core, _| {
        let hints = core.copy_mode.as_ref()?.flash.as_ref()?;
        hints
            .targets
            .iter()
            .find(|t| t.pane == pane && t.text == text)
            .map(|t| t.label.clone())
    })
}

/// Start hints and type the label of `text` in `pane`, which then waits for an action.
fn pick_hint(h: &mut Harness, pane: PaneId, text: &str) {
    let label = start_hints(h, pane, text);
    h.type_text(&label);
    let hints = h.core().copy_mode.as_ref().and_then(|cm| cm.flash.as_ref());
    let picked = hints.and_then(|hints| hints.picked.as_ref());
    assert_eq!(picked.map(|t| t.text.as_str()), Some(text));
}

/// Pick `text` in `pane` with its hint and carry out `action` on it.
fn use_hint(h: &mut Harness, action: HintAction, pane: PaneId, text: &str) {
    pick_hint(h, pane, text);
    h.type_text(&action.key().to_string());
}

#[test]
fn a_held_label_key_picks_a_hint_but_no_action() {
    let mut h = Harness::start("a_held_label_key_picks_a_hint_but_no_action");
    let pane = h.core().focused_pane.expect("attached");
    // The keys of the actions are labels too: with this many targets, each of them is on one.
    h.type_text("clear; for i in $(seq 10 35); do echo /e2e/$i.rs; done\n");
    h.wait_line("/e2e/35.rs");
    h.wait_prompt();
    h.key("ctrl+shift+h");
    let yank = HintAction::Yank.key().to_string();
    let text = h.wait_until("a hint labeled with the yank key", |core, _| {
        let hints = core.copy_mode.as_ref()?.flash.as_ref()?;
        let target = hints.targets.iter().find(|t| t.label == yank)?;
        Some(target.text.clone())
    });

    h.hold_key(&yank);
    let hints = h.core().copy_mode.as_ref().and_then(|cm| cm.flash.as_ref());
    let picked = hints.and_then(|hints| hints.picked.as_ref());
    assert_eq!(picked.map(|t| (t.pane, &t.text)), Some((pane, &text)));
    assert!(clipboard_sets(h.effects()).is_empty(), "nothing yanked yet");

    h.key(&yank);
    h.wait_until("the picked text on the clipboard", |_, effects| {
        (clipboard_sets(effects) == [text.as_str()]).then_some(())
    });
}

fn wait_toast(h: &mut Harness, title: &str) {
    h.wait_until(&format!("the toast {title:?}"), |core, _| {
        core.toast
            .as_ref()
            .is_some_and(|t| t.title == title)
            .then_some(())
    });
}

/// Move focus to the pane on that side (`"left"` or `"right"`) and wait for it.
fn focus_pane(h: &mut Harness, side: &str, pane: PaneId) {
    h.key(&format!("alt+{side}"));
    h.wait_until(&format!("focus on the {side} pane"), |core, _| {
        (core.focused_pane == Some(pane)).then_some(())
    });
}

/// A fresh directory holding `nested/`, which holds one file named `marker`. Returns the
/// directory, by the path a shell that `cd`s there reports.
fn dir_with_nested(name: &str, marker: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("iskra-{name}-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("nested")).expect("temp dir");
    std::fs::write(dir.join("nested").join(marker), "").expect("marker file");
    dir.canonicalize().expect("temp dir path")
}

#[test]
fn opening_a_directory_hinted_in_another_pane_changes_into_it_here() {
    let mut h = Harness::start("opening_a_directory_hinted_in_another_pane_changes_into_it_here");
    let dir = dir_with_nested("open-dir", "marker-of-nested");
    let (left, right) = split_in_two(&mut h);

    // Only the left shell is in `dir`, so `./nested` means something there and nothing here.
    focus_pane(&mut h, "left", left);
    h.type_text(&format!("cd {} && echo ./nested\n", dir.display()));
    h.wait_line("./nested");
    // A prompt that shows its directory is a hint target too, and one that comes after the
    // hints have opened moves their labels.
    h.wait_prompt();
    focus_pane(&mut h, "right", right);

    use_hint(&mut h, HintAction::Open, left, "./nested");
    wait_toast(&mut h, "Changed directory");

    // The toast can come before the shell has run the `cd`.
    h.wait_screen("the `cd` typed into the shell", |screen| {
        screen.contains("cd ")
    });
    h.wait_prompt();

    // The shell with focus went there: it lists what only that directory holds.
    h.type_text("ls\n");
    h.wait_line("marker-of-nested");
    assert_eq!(h.core().focused_pane, Some(right), "focus stays put");
    assert!(h.core().copy_mode.is_none(), "hints close after opening");
}

#[test]
fn opening_a_hinted_directory_types_nothing_into_a_running_program() {
    let mut h = Harness::start("opening_a_hinted_directory_types_nothing_into_a_running_program");
    h.edit_config("[open]\ndefault_dir = { use = \"cd\", in = \"split_vertical\" }\n");
    let dir = dir_with_nested("open-dir-busy", "marker-of-nested");
    let pane = h.core().focused_pane.expect("attached");
    // `cat` has the terminal: a `cd` typed now would be its input. The path is printed by the
    // same foreground job, so once it shows the shell has given the terminal away.
    h.type_text(&format!(
        "cd {} && sh -c 'echo ./nested; cat'\n",
        dir.display()
    ));
    h.wait_line("./nested");

    use_hint(&mut h, HintAction::Open, pane, "./nested");

    // No prompt to type `cd` at: a shell starts in the directory, where `in` says.
    let shell = h.wait_until("a new pane below", |core, _| {
        let layout = core.layout.as_ref()?;
        layout.panes.iter().find(|p| p.pane != pane).map(|p| p.pane)
    });
    let nested = dir.join("nested");
    h.type_text("pwd\n");
    h.wait_pane(shell, "the shell in the hinted directory", |screen| {
        screen.contains(&nested.display().to_string())
    });

    // `cat` has echoed nothing, and nothing was copied.
    assert!(clipboard_sets(h.effects()).is_empty());
    let screen = h.pane_screen(pane);
    let last = screen.lines().rfind(|row| !row.trim().is_empty());
    assert_eq!(last.map(str::trim), Some("./nested"), "screen:\n{screen}");
}

#[test]
fn a_hint_in_another_pane_is_sent_to_the_agent_with_focus() {
    let mut h = Harness::start("a_hint_in_another_pane_is_sent_to_the_agent_with_focus");
    let url = "https://example.org/e2e/send";
    h.type_text(&format!("echo {url}\n"));
    h.wait_line(url);
    let (left, agent) = split_in_two(&mut h);
    become_agent(&mut h, "idle");

    // The pane showing the URL is the source, so the agent the hints were started in gets it.
    use_hint(&mut h, HintAction::Send, left, url);

    h.wait_pane(agent, "the URL in the agent's pane", |screen| {
        screen.contains(url)
    });
    wait_toast(&mut h, "Sent to agent");
    assert_eq!(h.core().focused_pane, Some(agent), "focus stays put");
}

#[test]
fn selecting_a_hint_in_another_pane_takes_focus_and_copy_mode_there() {
    let mut h = Harness::start("selecting_a_hint_in_another_pane_takes_focus_and_copy_mode_there");
    let url = "https://example.org/e2e/select";
    h.type_text(&format!("echo {url}\n"));
    h.wait_line(url);
    let (left, _) = split_in_two(&mut h);

    use_hint(&mut h, HintAction::Select, left, url);
    h.wait_until("focus on the pane selected in", |core, _| {
        (core.focused_pane == Some(left)).then_some(())
    });
    let cm = h.core().copy_mode.as_ref().expect("copy mode on the pick");
    assert_eq!(cm.pane, left);
    assert!(cm.visual.is_some(), "the hinted text is selected");

    // The selection is the hinted text: yanking it copies the URL.
    h.type_text("y");
    h.wait_until("the URL on the clipboard", |_, effects| {
        effects
            .contains(&PlatformEffect::SetClipboard(url.to_string()))
            .then_some(())
    });
}

#[test]
fn a_link_hinted_in_another_pane_pastes_its_target_into_the_focused_one() {
    let mut h =
        Harness::start("a_link_hinted_in_another_pane_pastes_its_target_into_the_focused_one");
    // A hyperlink whose visible text is not its target, so only the server knows the URI.
    h.type_text(
        "printf '\\033]8;;https://example.com/docs\\033\\\\docs-link\\033]8;;\\033\\\\\\n'\n",
    );
    h.wait_line("docs-link");
    let (left, right) = split_in_two(&mut h);
    h.type_text("echo pasted=");

    // The server resolves the link in the pane showing it; the paste lands in this one.
    use_hint(&mut h, HintAction::Paste, left, "docs-link");
    wait_toast(&mut h, "Pasted hint");

    h.type_text("\n");
    h.wait_line("pasted=https://example.com/docs");
    assert_eq!(h.core().focused_pane, Some(right), "focus stays put");
}

#[test]
fn a_hint_in_another_pane_pastes_into_the_focused_one() {
    let mut h = Harness::start("a_hint_in_another_pane_pastes_into_the_focused_one");
    let url = "https://example.org/e2e/left";
    h.type_text(&format!("echo {url}\n"));
    h.wait_line(url);
    let (left, right) = split_in_two(&mut h);
    h.type_text("echo pasted=");

    // Hints cover the window by default, so the URL in the unfocused pane gets a label.
    use_hint(&mut h, HintAction::Paste, left, url);
    h.wait_until("hints to close", |core, _| {
        core.copy_mode.is_none().then_some(())
    });

    h.type_text("\n");
    h.wait_line(&format!("pasted={url}"));
    assert_eq!(h.core().focused_pane, Some(right), "focus stays put");
}

#[test]
fn a_flash_jump_into_another_pane_takes_focus_and_copy_mode_there() {
    let mut h = Harness::start("a_flash_jump_into_another_pane_takes_focus_and_copy_mode_there");
    h.type_text("echo jump-zq-here\n");
    h.wait_line("jump-zq-here");
    let (left, right) = split_in_two(&mut h);

    h.key("ctrl+shift+space");
    h.type_text("zq");
    let (label, col) = h.wait_until("a jump label in the other pane", |core, _| {
        let cm = core.copy_mode.as_ref().filter(|cm| cm.pane == right)?;
        let target = cm.flash.as_ref()?.targets.iter().find(|t| t.pane == left)?;
        Some((target.label.clone(), target.start_col))
    });
    h.type_text(&label);

    h.wait_until("focus on the pane jumped into", |core, _| {
        (core.focused_pane == Some(left)).then_some(())
    });
    let cm = h
        .core()
        .copy_mode
        .as_ref()
        .expect("copy mode after the jump");
    assert_eq!((cm.pane, cm.cursor.1), (left, col));
    assert!(cm.flash.is_none(), "the jump ends the flash prompt");
}

#[test]
fn copy_mode_o_opens_what_a_flash_jump_landed_on() {
    let mut h = Harness::start("copy_mode_o_opens_what_a_flash_jump_landed_on");
    h.edit_config("[open]\ndefault_file = { use = \"yank\" }\n");
    let dir = dir_with_nested("open-under-cursor", "marker");
    std::fs::write(dir.join("zqfile.md"), "").expect("a file");
    // Not `clear`, which the Nix sandbox does not have.
    h.type_text(&format!(
        "cd {} && printf '\\033[H\\033[2J' && ls -1\n",
        dir.display()
    ));
    h.wait_line("zqfile.md");
    h.wait_prompt();

    let jump = |h: &mut Harness, query: &str| {
        h.key("ctrl+shift+space");
        h.type_text(query);
        let label = h.wait_until("a jump label", |core, _| {
            let targets = &core.copy_mode.as_ref()?.flash.as_ref()?.targets;
            targets.last().map(|t| t.label.clone())
        });
        h.type_text(&label);
        let cm = h.core().copy_mode.as_ref().expect("copy mode");
        assert!(cm.flash.is_none(), "the jump is done");
    };

    // The jump lands inside a bare file name, which no hint is on.
    jump(&mut h, "file.md");
    h.type_text("o");
    let path = dir.join("zqfile.md").display().to_string();
    h.wait_until("the file opened by its rule", |_, effects| {
        clipboard_sets(effects)
            .iter()
            .any(|text| text.starts_with(&path))
            .then_some(())
    });
    assert!(h.core().copy_mode.is_none(), "opening ends copy mode");

    // With a selection `o` still goes to its other end, as in vi.
    jump(&mut h, "zqf");
    h.type_text("vllo");
    let cm = h.core().copy_mode.as_ref().expect("copy mode");
    let anchor = cm.visual.expect("a selection").anchor;
    assert_eq!(anchor, (cm.cursor.0, cm.cursor.1 + 2));

    // Nothing there: it says so and stays.
    h.key("escape");
    h.type_text("$l");
    h.type_text("o");
    wait_toast(&mut h, "Nothing to open");
    assert!(h.core().copy_mode.is_some());
    std::fs::remove_dir_all(&dir).expect("remove the temp dir");
}

#[test]
fn labels_in_another_pane_stay_where_they_are_while_it_prints() {
    let mut h = Harness::start("labels_in_another_pane_stay_where_they_are_while_it_prints");
    let server = Rc::clone(h.home_server());
    h.type_text("echo jump-zq-here\n");
    h.wait_line("jump-zq-here");
    let (left, right) = split_in_two(&mut h);

    h.key("ctrl+shift+space");
    h.type_text("zq");
    let target = h.wait_until("a jump label in the other pane", |core, _| {
        let flash = core.copy_mode.as_ref()?.flash.as_ref()?;
        let on_left = flash.targets.iter().filter(|t| t.pane == left);
        on_left.max_by_key(|t| t.row).cloned()
    });
    let mut held = h.core().held_views.clone();
    held.sort_by_key(|pane| pane.0);
    assert_eq!(held, [left, right]);

    // The other pane prints more than a screen before the label is typed.
    let pane = left.0.to_string();
    let text = "seq 200 && echo printed-$((40+2))";
    let (code, out) = run_cli(&server, None, &["send", &pane, text, "--enter"]);
    assert_eq!(code, Some(0), "{out}");
    h.wait_until("the output on the server", |_, _| {
        let (_, out) = run_cli(&server, None, &["capture", &pane]);
        out.contains("printed-42").then_some(())
    });
    h.type_text(&target.label);
    h.wait_until("focus on the pane jumped into", |core, _| {
        (core.focused_pane == Some(left)).then_some(())
    });
    let core = h.core();
    let cm = core.copy_mode.as_ref().expect("copy mode after the jump");
    let line = h.pane_screen(left);
    let line = line.lines().nth(usize::from(target.row));
    assert_eq!(line.map(str::trim_end), Some("jump-zq-here"));
    assert_eq!(cm.cursor.1, target.start_col);
}

#[test]
fn copy_mode_p_pastes_a_line_from_another_pane_back_where_the_jump_started() {
    let mut h =
        Harness::start("copy_mode_p_pastes_a_line_from_another_pane_back_where_the_jump_started");
    h.type_text("echo take-zq-this\n");
    h.wait_line("take-zq-this");
    let (left, right) = split_in_two(&mut h);
    h.type_text("echo got=");

    // Flash to the output line in the other pane (the lower of the two matches there).
    h.key("ctrl+shift+space");
    h.type_text("zq");
    let label = h.wait_until("a jump label on the other pane's output", |core, _| {
        let flash = core.copy_mode.as_ref()?.flash.as_ref()?;
        let on_left = flash.targets.iter().filter(|t| t.pane == left);
        on_left.max_by_key(|t| t.row).map(|t| t.label.clone())
    });
    h.type_text(&label);
    h.wait_until("copy mode in the other pane", |core, _| {
        (core.focused_pane == Some(left) && core.copy_mode.as_ref()?.pane == left).then_some(())
    });

    // `p` takes the line under the cursor back to the pane the jump came from.
    h.type_text("p");
    h.wait_until("focus back where the jump started", |core, _| {
        (core.focused_pane == Some(right) && core.copy_mode.is_none()).then_some(())
    });
    h.type_text("\n");
    h.wait_line("got=take-zq-this");
}

#[test]
fn copy_mode_p_pastes_a_scrollback_line_into_its_own_prompt() {
    let mut h = Harness::start("copy_mode_p_pastes_a_scrollback_line_into_its_own_prompt");
    h.type_text("echo reuse-this-line\n");
    h.wait_line("reuse-this-line");
    h.type_text("echo again=");

    // Entered here, copy mode has no pane to go back to: `p` pastes into this one.
    h.key("ctrl+shift+x");
    h.wait_until("copy mode", |core, _| core.copy_mode.as_ref().map(|_| ()));
    h.type_text("kp");
    h.wait_until("copy mode to close", |core, _| {
        core.copy_mode.is_none().then_some(())
    });
    h.type_text("\n");
    h.wait_line("again=reuse-this-line");
}

#[test]
fn copy_mode_p_pastes_a_selection_that_reaches_into_scrollback() {
    let mut h = Harness::start("copy_mode_p_pastes_a_selection_that_reaches_into_scrollback");
    let pane = h.core().focused_pane.expect("attached");
    let dir = std::env::temp_dir().join(format!("iskra-paste-range-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let pasted = dir.join("pasted.txt");
    // Enough lines to push `scroll-start` far above the viewport, so the text has to come from
    // the server. `cat` then stores what the pane is sent, for the whole of it to be checked.
    h.type_text(&format!(
        "printf 'scroll-start\\n'; seq 1 120; printf 'scroll-end\\n'; cat > {}\n",
        pasted.display()
    ));
    h.wait_line("scroll-end");

    h.key("ctrl+shift+x");
    h.wait_until("copy mode", |core, _| core.copy_mode.as_ref().map(|_| ()));
    // Select from `scroll-end` up to the top of scrollback.
    h.type_text("kVgg");
    h.wait_until("scrolled to top of scrollback", |core, _| {
        let sb = core.pane_scrollbars.get(&pane)?;
        (sb.offset == 0 && core.frames.contains_key(&pane)).then_some(())
    });
    h.type_text("p");
    h.wait_until("copy mode to close on the server's text", |core, _| {
        (core.copy_mode.is_none() && core.pending_requests.is_empty()).then_some(())
    });

    // The paste ends without a line break; Enter hands `cat` its last line.
    h.type_text("\n");
    let numbers: Vec<String> = (1..=120).map(|n| n.to_string()).collect();
    let expected = format!("scroll-start\n{}\nscroll-end\n", numbers.join("\n"));
    h.wait_until("every selected line in the pane's input", |_, _| {
        let got = std::fs::read_to_string(&pasted).ok()?;
        got.ends_with(&expected).then_some(())
    });
}

#[test]
fn pane_scoped_hints_leave_the_other_panes_alone() {
    let mut h = Harness::start("pane_scoped_hints_leave_the_other_panes_alone");
    h.edit_config("[flash]\nscope = \"pane\"\n");
    h.type_text("echo https://example.org/e2e/left\n");
    h.wait_line("https://example.org/e2e/left");
    let (_, right) = split_in_two(&mut h);
    h.type_text("echo https://example.org/e2e/right\n");
    h.wait_line("https://example.org/e2e/right");

    h.key("ctrl+shift+h");
    let panes = h.wait_until("hint labels", |core, _| {
        let hints = core.copy_mode.as_ref()?.flash.as_ref()?;
        hints
            .targets
            .iter()
            .any(|t| t.text == "https://example.org/e2e/right")
            .then(|| hints.targets.iter().map(|t| t.pane).collect::<Vec<_>>())
    });
    assert!(panes.iter().all(|p| *p == right), "got {panes:?}");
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
    h.key("h");
    h.wait_until("focus back on the first pane", |core, _| {
        (core.focused_pane == Some(first)).then_some(())
    });
    assert_ne!(first, second);
}

#[test]
fn pane_keys_reach_a_passthrough_program_instead_of_moving_focus() {
    let mut h = Harness::start("pane_keys_reach_a_passthrough_program_instead_of_moving_focus");
    // `fakevim` stands in for Neovim: a shell under that name (so its process is named
    // `fakevim` before it prints anything) running `cat -v`, which shows the keys it gets.
    let dir = std::env::temp_dir().join(format!("iskra-fakevim-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let fakevim = iskra_server::testing::program_named(&dir, "fakevim");
    h.edit_config("[keys]\npassthrough = [\"fakevim\"]\n");
    let left = h.core().focused_pane.expect("attached");
    h.key("ctrl+b");
    h.key("%");
    let right = h.wait_until("a second pane with focus", |core, _| {
        let layout = core.layout.as_ref()?;
        (layout.panes.len() == 2).then_some(())?;
        core.focused_pane.filter(|p| *p != left)
    });
    let widths = |h: &Harness| {
        let layout = h.core().layout.as_ref().expect("layout");
        layout.panes.iter().map(|p| p.cols).collect::<Vec<_>>()
    };
    let before = widths(&h);

    // As `git commit` runs an editor: in its own process group, under its own name.
    let commit = dir.join("commit");
    write_script(
        &commit,
        &format!(
            "#!/bin/sh\n{} -c 'echo ready; cat -v; :'\necho done\n",
            fakevim.display()
        ),
    );
    h.type_text(&format!("{}\n", commit.display()));
    h.wait_line("ready");
    h.key("alt+left");
    h.wait_screen(
        "the editor below another program showing Alt+Left",
        |screen| screen.contains("^[[1;3D"),
    );
    assert_eq!(h.core().focused_pane, Some(right));
    h.key("ctrl+c");
    h.wait_prompt();
    h.type_text("printf '\\033[H\\033[2J'\n");
    h.wait_screen("a cleared screen", |screen| !screen.contains("ready"));

    h.type_text(&format!(
        "{} -c 'echo ready; cat -v; :'\n",
        fakevim.display()
    ));
    h.wait_line("ready");

    // Alt+Left and Ctrl+Left go to it instead of moving focus or resizing.
    h.key("alt+left");
    h.wait_screen("fakevim showing Alt+Left", |screen| {
        screen.contains("^[[1;3D")
    });
    h.key("ctrl+left");
    h.wait_screen("fakevim showing Ctrl+Left", |screen| {
        screen.contains("^[[1;5D")
    });
    assert_eq!(h.core().focused_pane, Some(right));
    assert_eq!(widths(&h), before);

    // The leader binding stays iskra's own.
    h.key("ctrl+b");
    h.key("h");
    h.wait_until("focus on the shell pane", |core, _| {
        (core.focused_pane == Some(left)).then_some(())
    });

    // From a pane not running a listed program, Alt+Right moves focus as before.
    h.key("alt+right");
    h.wait_until("focus back on the fakevim pane", |core, _| {
        (core.focused_pane == Some(right)).then_some(())
    });

    // While Copy Mode is open in a passthrough pane, Alt+Left moves focus instead of leaking
    // into the program.
    h.key("ctrl+shift+x");
    h.wait_until("copy mode in fakevim pane", |core, _| {
        (core.copy_mode.as_ref()?.pane == right).then_some(())
    });
    h.key("alt+left");
    h.wait_until("focus back on shell pane from copy mode", |core, _| {
        (core.focused_pane == Some(left) && core.copy_mode.is_none()).then_some(())
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn keys_typed_before_the_window_knows_of_a_focus_move_go_where_the_focus_went() {
    let mut h = Harness::start(
        "keys_typed_before_the_window_knows_of_a_focus_move_go_where_the_focus_went",
    );
    let server = Rc::clone(h.home_server());
    h.wait_prompt();
    let left = h.core().focused_pane.expect("attached");
    // Nothing the server answers is read before the last of these keys is sent, as over a slow
    // link.
    h.keys_in_one_turn(&["ctrl+b", "%", "s", "p", "l", "i", "t"]);
    let right = h.wait_until("the new pane with what was typed", |core, _| {
        let pane = core.focused_pane.filter(|p| *p != left)?;
        capture_on(&server, pane).contains("split").then_some(pane)
    });
    h.keys_in_one_turn(&["alt+left", "m", "o", "v", "e", "d"]);
    h.wait_until("the pane moved to with what was typed", |core, _| {
        (core.focused_pane == Some(left) && capture_on(&server, left).contains("moved"))
            .then_some(())
    });
    assert!(!capture_on(&server, left).contains("split"));
    assert!(!capture_on(&server, right).contains("moved"));

    // There and back at once, and then on from there.
    h.keys_in_one_turn(&["alt+right", "alt+left", "b", "a", "c", "k"]);
    h.wait_until("both moves", |_, _| {
        capture_on(&server, left)
            .contains("movedback")
            .then_some(())
    });
    // Somebody else moves the focus: the window hears of it before it types there.
    h.cli_send(&ClientMsg::FocusPane { pane: right });
    h.wait_until("focus on the right pane", |core, _| {
        (core.focused_pane == Some(right)).then_some(())
    });
    h.keys_in_one_turn(&["l", "a", "t", "e", "r"]);
    h.wait_until("the text in the right pane", |_, _| {
        capture_on(&server, right).contains("later").then_some(())
    });
}

#[test]
fn the_wheel_presses_arrows_in_a_full_screen_program() {
    let mut h = Harness::start("the_wheel_presses_arrows_in_a_full_screen_program");
    h.wait_prompt();
    // `less` and `man` take the arrow keys and track no mouse.
    h.type_text("printf '\\033[?1049h'; echo full; cat -v\n");
    h.wait_line("full");
    // The terminal echoes keys without `cat`. Once it repeats a line it is there to interrupt.
    h.type_text("there\n");
    h.wait_screen("cat to repeat the line", |screen| {
        screen.lines().filter(|l| l.trim_end() == "there").count() == 2
    });
    h.scroll(3, 3, 1);
    h.wait_screen("three times Down", |screen| screen.contains("^[[B^[[B^[[B"));
    h.scroll(3, 3, -1);
    h.wait_screen("three times Up", |screen| screen.contains("^[[A^[[A^[[A"));

    // A program can turn that off.
    h.key("ctrl+c");
    h.wait_prompt();
    h.type_text("printf '\\033[H\\033[2J\\033[?1007l'; echo off; cat -v\n");
    h.wait_line("off");
    h.scroll(3, 3, 1);
    h.type_text("end");
    h.wait_screen("the text alone", |screen| screen.contains("end"));
    assert!(!h.screen().contains("^[["), "{}", h.screen());
}

#[test]
fn focus_moves_left_into_the_sidebar_from_the_window_and_from_neovims_edge() {
    let mut h =
        Harness::start("focus_moves_left_into_the_sidebar_from_the_window_and_from_neovims_edge");
    let pane = h.core().focused_pane.expect("attached");
    // What `iskra focus left` sends; Neovim runs it at its leftmost split.
    let focus_left = ClientMsg::FocusDirection {
        session: Some("main".to_string()),
        dir: Direction::Left,
        passthrough: None,
    };
    let at_edge = ServerMsg::FocusMoved {
        moved: false,
        pane,
        forwarded: false,
    };

    h.key("ctrl+b");
    h.key("b");
    h.wait_until("the sidebar to list the session", |core, _| {
        (core.sidebar.open && !core.sidebar.overview.is_empty()).then_some(())
    });
    assert!(!h.core().sidebar.dock_focused());

    h.key("alt+left");
    h.wait_until("Alt+Left to focus the sidebar", |core, _| {
        core.sidebar.dock_focused().then_some(())
    });
    h.key("alt+right");
    h.wait_until("Alt+Right to go back to the pane", |core, _| {
        (!core.sidebar.dock_focused()).then_some(())
    });

    assert_eq!(h.cli_request(&focus_left), at_edge);
    h.wait_until("the CLI's focus to reach the sidebar", |core, _| {
        core.sidebar.dock_focused().then_some(())
    });
}

#[test]
fn resize_keys_change_the_focused_sidebars_width_and_a_config_edit_keeps_it() {
    let mut h =
        Harness::start("resize_keys_change_the_focused_sidebars_width_and_a_config_edit_keeps_it");
    let pane_cols = |core: &crate::app::AppCore| Some(core.layout.as_ref()?.panes.first()?.cols);
    h.key("ctrl+b");
    h.key("B");
    h.wait_until("the sidebar to take focus", |core, _| {
        (core.sidebar.dock_focused() && !core.sidebar.overview.is_empty()).then_some(())
    });
    let width = h.core().sidebar.width_cols;
    // The pane has made room for the sidebar once its edge is where the sidebar ends.
    let room = |core: &crate::app::AppCore| {
        let viewport = core.layout.as_ref()?.viewport;
        (viewport == core.viewport())
            .then(|| pane_cols(core))
            .flatten()
    };
    let before = h.wait_until("the pane to make room", |core, _| room(core));

    h.key("ctrl+left");
    h.key("ctrl+left");
    assert_eq!(h.core().sidebar.width_cols, width - 4);
    h.wait_until("the pane to get the freed columns", |core, _| {
        (room(core)? == before + 4).then_some(())
    });
    h.key("ctrl+right");
    assert_eq!(h.core().sidebar.width_cols, width - 2);
    h.wait_until("the pane to give two back", |core, _| {
        (room(core)? == before + 2).then_some(())
    });
    assert!(h.core().sidebar.dock_focused(), "resizing keeps the focus");

    // Only a change of the configured width replaces the one set by hand.
    h.edit_config("[notifications]\nagents = false\n");
    assert_eq!(h.core().sidebar.width_cols, width - 2);
    h.edit_config("[sidebar]\nwidth_cols = 20\n");
    assert_eq!(h.core().sidebar.width_cols, 20);
}

#[test]
fn agent_keys_in_the_sidebar_act_on_the_selected_tab() {
    let mut h = Harness::start("agent_keys_in_the_sidebar_act_on_the_selected_tab");
    // The fork's tab: an agent on the left, and a shell that has the focus on the right.
    let agent = h.core().focused_pane.expect("attached");
    become_agent(&mut h, "idle");
    h.key("ctrl+b");
    h.key("%");
    h.wait_until("a shell beside the agent", |core, _| {
        core.focused_pane.filter(|p| *p != agent)
    });
    // Another tab is the one on screen.
    h.key("ctrl+b");
    h.key("c");
    h.wait_until("a second tab", |core, _| {
        let layout = core.layout.as_ref()?;
        (layout.tabs.len() == 2 && layout.panes.len() == 1).then_some(())
    });

    h.key("ctrl+b");
    h.key("B");
    h.wait_until("the sidebar to list both tabs", |core, _| {
        let rows = core.sidebar.visible_rows(&core.session_name);
        (core.sidebar.dock_focused() && rows.len() == 3).then_some(())
    });
    // Opening the dock picked a row before there were any: go to the fork's, below the session's.
    while h.core().sidebar.selected_idx != 1 {
        h.key("k");
    }
    let runs = |effects: &[PlatformEffect]| {
        effects
            .iter()
            .filter_map(|e| match e {
                PlatformEffect::RunAgentCli { kind, pane, .. } => Some((*kind, *pane)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let ask = (AgentCliKind::FinishWorktree, agent);
    h.key("M");
    h.wait_until("M to ask the fork's agent to merge", |_, effects| {
        (runs(effects) == [ask]).then_some(())
    });
    // The leader binding follows the selection too, not the pane the focus came from.
    h.key("ctrl+b");
    h.key("M");
    h.wait_until("Ctrl+b M to ask the same agent", |_, effects| {
        (runs(effects) == [ask, ask]).then_some(())
    });
    // So do the other agent actions.
    h.key("ctrl+b");
    h.key("V");
    let asked = [ask, ask, (AgentCliKind::Review, agent)];
    h.wait_until("Ctrl+b V to ask for a review of it", |_, effects| {
        (runs(effects) == asked).then_some(())
    });
    // And the palette opened from the sidebar, which has the focus again after `Esc`.
    h.key("ctrl+shift+p");
    h.key("escape");
    assert!(h.core().modal.is_none() && h.core().sidebar.dock_focused());
    run_from_palette(&mut h, "merge worktree", "Agent: Merge Worktree");
    let asked = [ask, ask, (AgentCliKind::Review, agent), ask];
    h.wait_until(
        "the palette to ask the same agent to merge",
        |_, effects| (runs(effects) == asked).then_some(()),
    );

    // A session row names no worktree: neither key falls back to another pane.
    h.key("k");
    h.key("M");
    h.key("ctrl+b");
    h.key("M");
    wait_toast(&mut h, "Sidebar");
    assert_eq!(runs(h.effects()), asked);
    assert!(
        h.core().sidebar.dock_focused(),
        "the sidebar keeps the focus"
    );

    // What a key does nothing for here still runs on the pane when picked by name.
    run_from_palette(&mut h, "swap with", "Pane: Swap With");
    wait_toast(&mut h, "Swap pane");
    assert!(!h.core().sidebar.dock_focused());
}

#[test]
fn close_sidebar_closes_it_and_never_opens_it() {
    let mut h = Harness::start("close_sidebar_closes_it_and_never_opens_it");
    h.edit_config("[keys.leader_bindings]\nq = \"close_sidebar\"\n");

    // From the sidebar: it closes and the pane has the keyboard again.
    h.key("ctrl+b");
    h.key("B");
    assert!(h.core().sidebar.open && h.core().sidebar.dock_focused());
    h.key("ctrl+b");
    h.key("q");
    assert!(!h.core().sidebar.open && !h.core().sidebar.captures_keys());

    // Already closed: it stays closed.
    h.key("ctrl+b");
    h.key("q");
    assert!(!h.core().sidebar.open);

    // From a pane, by name.
    h.key("ctrl+b");
    h.key("b");
    assert!(h.core().sidebar.open && !h.core().sidebar.dock_focused());
    run_from_palette(&mut h, "close agent sidebar", "Sidebar: Close");
    h.wait_until("the sidebar to close", |core, _| {
        (!core.sidebar.open).then_some(())
    });
    h.type_text("echo back-in-$((40+2))\n");
    h.wait_line("back-in-42");
}

#[test]
fn close_keys_in_the_sidebar_close_the_selected_tab_or_session() {
    let mut h = Harness::start("close_keys_in_the_sidebar_close_the_selected_tab_or_session");
    let rows = |core: &super::AppCore| {
        core.sidebar
            .visible_rows(&core.session_name)
            .into_iter()
            .map(|r| r.target())
            .collect::<Vec<_>>()
    };
    // Session `work` with three tabs, the last of them on screen, besides `main`.
    h.key("ctrl+b");
    h.key("w");
    h.type_text("work\n");
    h.wait_until("the window on session work", |core, _| {
        (core.session_name == "work").then_some(())
    });
    for tabs in 2..=3 {
        h.key("ctrl+b");
        h.key("c");
        h.wait_until("another tab", |core, _| {
            (core.layout.as_ref()?.tabs.len() == tabs).then_some(())
        });
    }
    let shown = h.core().layout.as_ref().expect("layout").active_tab;
    h.key("ctrl+b");
    h.key("B");
    let mut listed = h.wait_until("both sessions in the sidebar", |core, _| {
        let rows = rows(core);
        (core.sidebar.dock_focused() && rows.len() == 6).then_some(rows)
    });
    let select = |h: &mut Harness, what: &str, is: &dyn Fn(&SidebarTarget) -> bool| {
        for _ in 0..6 {
            let core = h.core();
            if is(&rows(core)[core.sidebar.selected_idx]) {
                return;
            }
            h.key("j");
        }
        panic!("no row for {what}");
    };

    // `Ctrl+b x`, then plain `x`: the selected tab closes, not the one on screen.
    for keys in [&["ctrl+b", "x"][..], &["x"][..]] {
        let other = listed
            .iter()
            .find(|t| {
                matches!(t, SidebarTarget::Tab { session_name, tab_id, .. }
                    if session_name == "work" && *tab_id != shown)
            })
            .expect("a tab off screen")
            .clone();
        select(&mut h, "the tab off screen", &|t| *t == other);
        for key in keys {
            h.key(key);
        }
        listed = h.wait_until("the selected tab to close", |core, _| {
            let rows = rows(core);
            (!rows.contains(&other)).then_some(rows)
        });
        assert!(h.core().sidebar.open && h.core().sidebar.dock_focused());
        assert_eq!(h.core().layout.as_ref().expect("layout").active_tab, shown);
    }

    // A session is asked about first, and `Esc` keeps it.
    let main = SidebarTarget::Session {
        server: ServerId::HOME,
        name: "main".to_string(),
    };
    select(&mut h, "session main", &|t| *t == main);
    h.key("x");
    assert!(h.core().modal.is_some(), "asks before closing a session");
    h.key("escape");
    assert!(h.core().modal.is_none() && rows(h.core()).contains(&main));
    h.key("x");
    h.key("enter");
    h.wait_until("session main to close", |core, _| {
        (!rows(core).contains(&main)).then_some(())
    });
    assert_eq!(h.core().session_name, "work");
}

#[test]
fn output_and_notes_sent_from_the_sidebar_are_those_of_the_selected_tab() {
    let mut h =
        Harness::start("output_and_notes_sent_from_the_sidebar_are_those_of_the_selected_tab");
    h.edit_config(concat!(
        "[keys.leader_bindings]\n",
        "y = \"send_last_output\"\ne = \"send_notes\"\ng = \"clear_notes\"\n",
    ));
    // First tab: an agent, and beside it the active pane with a command's output and a note.
    let agent = h.core().focused_pane.expect("attached");
    become_agent(&mut h, "idle");
    h.key("ctrl+b");
    h.key("%");
    let source = h.wait_until("a shell beside the agent", |core, _| {
        core.focused_pane.filter(|p| *p != agent)
    });
    h.type_text(concat!(
        "printf '\\033]133;A\\007$ \\033]133;B\\007make\\r\\n",
        "\\033]133;C\\007first-tab-output\\r\\n\\033]133;D;0\\007'\n",
    ));
    h.wait_line("first-tab-output");
    h.key("ctrl+shift+x");
    h.wait_until("copy mode", |core, _| core.copy_mode.as_ref().map(|_| ()));
    h.type_text("kVc");
    h.wait_until("the note prompt", |core, _| {
        (core.modal.as_ref()?.origin == ModalOrigin::ReplyNote).then_some(())
    });
    h.type_text("look-here\n");
    h.wait_until("the note", |core, _| {
        core.reply_notes.get(&source).map(|_| ())
    });
    h.key("escape");
    h.wait_until("copy mode to close", |core, _| {
        core.copy_mode.is_none().then_some(())
    });

    // The second tab is on screen, with nothing to send, and its row is selected.
    h.key("ctrl+b");
    h.key("c");
    h.wait_until("a second tab", |core, _| {
        let layout = core.layout.as_ref()?;
        (layout.tabs.len() == 2 && layout.panes.len() == 1).then_some(())
    });
    h.key("ctrl+b");
    h.key("B");
    h.wait_until("the sidebar to list both tabs", |core, _| {
        let rows = core.sidebar.visible_rows(&core.session_name);
        (core.sidebar.dock_focused() && rows.len() == 3).then_some(())
    });
    while h.core().sidebar.selected_idx != 2 {
        h.key("j");
    }
    h.key("ctrl+b");
    h.key("g");
    assert!(
        h.core().reply_notes.contains_key(&source),
        "clearing one tab's notes leaves another's"
    );

    h.key("k");
    h.key("ctrl+b");
    h.key("y");
    wait_toast(&mut h, "Sent to agent");
    h.key("ctrl+b");
    h.key("e");
    h.wait_until("the notes to be taken", |core, _| {
        core.reply_notes.is_empty().then_some(())
    });
    assert!(
        h.core().sidebar.dock_focused(),
        "the sidebar keeps the focus"
    );

    h.key("enter");
    h.wait_pane(agent, "the output and the note in the agent", |screen| {
        screen.contains("first-tab-output") && screen.contains("look-here")
    });
}

#[test]
fn side_by_side_panes_keep_their_padding_between_them() {
    let mut h = Harness::start("side_by_side_panes_keep_their_padding_between_them");
    let left = h.core().focused_pane.expect("attached");
    h.key("ctrl+b");
    h.key("%");
    let right = h.wait_until("a second pane beside the first", |core, _| {
        let layout = core.layout.as_ref()?;
        (layout.panes.len() == 2).then_some(())?;
        core.focused_pane.filter(|p| *p != left)
    });

    // The new pane's shell sees the grid the server fit inside the padding.
    let grid = |core: &crate::app::AppCore, pane| {
        let (_, _, cols, rows) = core.pane_origin_and_size(pane).expect("pane geometry");
        (cols, rows)
    };
    let (cols, rows) = grid(h.core(), right);
    h.type_text("stty size\n");
    // Typed ahead of the first prompt, some shells print the answer after it on one line.
    let size = format!("{rows} {cols}");
    h.wait_screen(&format!("`stty size` printing {size}"), |screen| {
        screen.lines().any(|l| l.trim_end().ends_with(&size))
    });

    // The panes share an edge, and a padding on each side of it keeps their text apart.
    let core = h.core();
    let pad = core.padding_px();
    assert!(pad > 0.0, "the default config pads panes");
    let m = core.text.metrics();
    let geom = core.pane_geom().expect("a layout");
    let layout = core.layout.as_ref().expect("a layout");
    let area = |pane| geom.area(layout.panes.iter().find(|p| p.pane == pane).unwrap());
    let (left_area, right_area) = (area(left), area(right));
    assert_eq!(
        left_area.x + left_area.w,
        right_area.x,
        "the panes share an edge"
    );
    let (left_x, left_y, left_cols, _) = core.pane_origin_and_size(left).unwrap();
    let (right_x, _, _, _) = core.pane_origin_and_size(right).unwrap();
    assert_eq!(left_x, left_area.x + pad);
    assert_eq!(right_x, right_area.x + pad);
    let left_text_end = left_x + f32::from(left_cols) * m.width;
    assert!(
        left_text_end <= right_area.x - pad,
        "the left pane's last column ({left_text_end} px) runs into its padding (edge at {} px)",
        right_area.x
    );

    // The padding is part of its pane: clicking there focuses it.
    h.click_scene_px(left_area.x + 1.0, left_y + m.height);
    h.wait_until("focus on the left pane", |core, _| {
        (core.focused_pane == Some(left)).then_some(())
    });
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
    h.drag(row, col, col + 8, InputMods::default());
    h.wait_until("the dragged text on the clipboard", |_, effects| {
        clipboard_sets(effects).contains(&"alphaword").then_some(())
    });
}

#[test]
fn an_output_scaled_by_a_fraction_gets_its_own_pixels_and_the_pointer_finds_the_text() {
    let mut h = Harness::start("an_output_scaled_by_a_fraction_gets_its_own_pixels");
    h.wait_prompt();
    // The title bar is ours, so it is scaled too. Odd sizes, for the rounding.
    h.core_mut()
        .on_configure(Some(1101), Some(701), WindowInfo::INITIAL);
    h.core_mut().after_configure();
    let cell_at_one = h.core().text.metrics().width;
    let padding = h.core().config.window.padding;
    for (in_120ths, size, word) in [
        (150, (1376, 876), "quarter"),
        (180, (1652, 1052), "half"),
        (210, (1927, 1227), "threequarters"),
        (240, (2202, 1402), "double"),
    ] {
        let factor = in_120ths as f32 / 120.0;
        let scale = Scale::from_120ths(in_120ths).expect("a scale");
        h.core_mut().set_scale(scale);
        assert_eq!(h.core().physical_size(), size, "{word}");
        assert_eq!(h.core().padding_px(), (padding * factor).round(), "{word}");
        let titlebar = h.core().decorations().titlebar_h;
        assert!(titlebar >= (30.0 * factor).round(), "{word}: {titlebar}");
        assert_eq!(titlebar.fract(), 0.0, "{word}: on a pixel's edge");
        // Fonts and cells have whole sizes, so not the exact factor.
        let grown = h.core().text.metrics().width / cell_at_one;
        assert!((grown - factor).abs() < 0.12, "{word}: {grown}");
        // The server lays the panes out in those pixels.
        h.wait_until("the panes to be laid out again", |core, _| {
            (core.layout.as_ref()?.viewport == core.viewport()).then_some(())
        });

        h.type_text(&format!("clear; echo before {word} after\n"));
        let line = format!("before {word} after");
        h.wait_line(&line);
        let (row, col) = h.locate_line(&line);
        // Not the third click of the round before.
        h.core_mut().last_click = None;
        h.click(row, col + 8, 2, InputMods::default());
        h.wait_until("the double-clicked word on the clipboard", |_, effects| {
            clipboard_sets(effects).contains(&word).then_some(())
        });
    }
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
fn a_click_opens_a_link_with_the_modifier_the_config_names() {
    let mut h = Harness::start("a_click_opens_a_link_with_the_modifier_the_config_names");
    let url = "https://example.net/e2e/alt-click";
    h.type_text(&format!("echo {url}\n"));
    h.wait_line(url);
    let (row, col) = h.locate_line(url);
    let ctrl = InputMods {
        ctrl: true,
        ..InputMods::default()
    };
    let alt = InputMods {
        alt: true,
        ..InputMods::default()
    };
    let opened = |effects: &[PlatformEffect]| {
        effects
            .iter()
            .filter(|e| matches!(e, PlatformEffect::OpenUrl(_)))
            .count()
    };

    // Ctrl is only the default: with Alt named, a Ctrl+click is just a click.
    h.edit_config("[mouse]\nlink_modifier = \"alt\"\n");
    h.click(row, col + 5, 1, ctrl);
    assert_eq!(opened(h.effects()), 0, "Ctrl no longer opens");
    h.click(row, col + 5, 1, alt);
    h.wait_until("the URL to be opened by Alt+click", |_, effects| {
        effects
            .contains(&PlatformEffect::OpenUrl(url.to_string()))
            .then_some(())
    });

    // Without the setting it is Ctrl again.
    h.edit_config("");
    h.click(row, col + 5, 1, alt);
    assert_eq!(opened(h.effects()), 1, "Alt no longer opens");
    h.click(row, col + 5, 1, ctrl);
    h.wait_until("the URL to be opened by Ctrl+click", |_, effects| {
        (opened(effects) == 2).then_some(())
    });
}

/// Print `uri` as an OSC 8 link reading `text` and Ctrl+click it. Returns what the hover label
/// said it opens.
fn click_osc8_link(h: &mut Harness, uri: &str, text: &str) -> String {
    h.type_text(&format!(
        "printf '\\033]8;;{uri}\\033\\\\%s\\033]8;;\\033\\\\\\n' {text}\n"
    ));
    h.wait_line(text);
    let (row, col) = h.locate_line(text);
    let ctrl = InputMods {
        ctrl: true,
        ..InputMods::default()
    };
    h.hover(row, col + 1, ctrl);
    let label = h.wait_until("the hover label", |core, _| {
        core.hovered_link.as_ref().map(|l| l.label.clone())
    });
    h.click(row, col + 1, 1, ctrl);
    label
}

#[test]
fn a_link_to_a_pane_goes_to_it_in_another_tab_or_session() {
    let mut h = Harness::start("a_link_to_a_pane_goes_to_it_in_another_tab_or_session");
    let first = h.core().focused_pane.expect("attached");
    h.key("ctrl+b");
    h.key("c");
    let second = h.wait_until("a second tab", |core, _| {
        core.focused_pane.filter(|p| *p != first)
    });
    let ServerMsg::PaneCreated { pane: other, .. } = h.cli_request(&ClientMsg::NewSession {
        name: "build".to_string(),
        cols: 80,
        rows: 24,
        cwd: None,
        command: Vec::new(),
        pinned: false,
        hidden: false,
    }) else {
        panic!("no session made");
    };

    // Under the pointer the link says where it goes, whatever its text says.
    let label = click_osc8_link(&mut h, &format!("iskra://pane/{}", first.0), "to-the-first");
    assert_eq!(label, format!("go to pane {}", first.0));
    h.wait_until("the first tab's pane", |core, _| {
        (core.focused_pane == Some(first)).then_some(())
    });

    // As plain text it is a link too, and so is it for hints.
    let link = format!("iskra://pane/{}", second.0);
    h.type_text(&format!("echo {link}\n"));
    h.wait_line(&link);
    use_hint(&mut h, HintAction::Open, first, &link);
    h.wait_until("the second tab's pane", |core, _| {
        (core.focused_pane == Some(second)).then_some(())
    });

    click_osc8_link(&mut h, &format!("iskra://pane/{}", other.0), "to-the-build");
    h.wait_until("the pane in the other session", |core, _| {
        (core.session_name == "build" && core.focused_pane == Some(other)).then_some(())
    });

    click_osc8_link(&mut h, "iskra://pane/9999", "to-nowhere");
    let why = wait_toast_body(&mut h, "Link not opened");
    assert_eq!(why, "pane 9999 is gone");
    assert_eq!(h.core().focused_pane, Some(other));
    assert!(
        !h.effects()
            .iter()
            .any(|e| matches!(e, PlatformEffect::OpenUrl(_))),
        "the desktop is never handed a pane's address"
    );
}

#[test]
fn a_link_the_desktop_cannot_have_or_does_not_open_ends_on_the_clipboard() {
    let mut h =
        Harness::start("a_link_the_desktop_cannot_have_or_does_not_open_ends_on_the_clipboard");
    let pane = h.core().focused_pane.expect("attached");
    // The desktop is not trusted with an application's own scheme: no rule, no open.
    let app_link = "vscode://file/tmp/x";
    click_osc8_link(&mut h, app_link, "an-app-link");
    wait_toast_saying(&mut h, "Not opened", "not trusted with `vscode:`");

    // An address with blanks or control characters is refused.
    let bad_link = "https://example.org/a b";
    click_osc8_link(&mut h, bad_link, "a-bad-link");
    wait_toast_saying(&mut h, "Not opened", "no blanks");

    // A rule says what such links do: here, go on the clipboard. Hint OPEN routes the same way
    // as a click, OSC 8 link or plain URL.
    h.edit_config(
        "[[open.rules]]\nname = \"app-links\"\nscheme = [\"vscode\", \"ssh\"]\nuse = \"yank\"\n",
    );
    let app_link_2 = "vscode://file/tmp/y";
    h.type_text(&format!(
        "printf '\\033]8;;{app_link_2}\\033\\\\%s\\033]8;;\\033\\\\\\n' another-app-link\n"
    ));
    h.wait_line("another-app-link");
    use_hint(&mut h, HintAction::Open, pane, "another-app-link");
    h.wait_until("the hinted app link on the clipboard", |_, effects| {
        clipboard_sets(effects).contains(&app_link_2).then_some(())
    });

    pick_hint(&mut h, pane, "a-bad-link");
    h.core_mut().toast = None;
    h.type_text("o");
    wait_toast_saying(&mut h, "Not opened", "no blanks");
    assert!(
        !clipboard_sets(h.effects()).contains(&bad_link),
        "refused links never reach the clipboard"
    );

    let ssh_link = "ssh://host/repo";
    h.type_text(&format!("echo {ssh_link}\n"));
    h.wait_line(ssh_link);
    use_hint(&mut h, HintAction::Open, pane, ssh_link);
    h.wait_until("the hinted ssh link on the clipboard", |_, effects| {
        clipboard_sets(effects).contains(&ssh_link).then_some(())
    });
    assert!(
        !h.effects()
            .iter()
            .any(|e| matches!(e, PlatformEffect::OpenUrl(_)))
    );

    // What the shell reports when `xdg-open` fails.
    let url = "https://example.org/e2e/no-browser";
    click_osc8_link(&mut h, url, "a-web-link");
    h.wait_until("the link handed to the desktop", |_, effects| {
        effects
            .contains(&PlatformEffect::OpenUrl(url.to_string()))
            .then_some(())
    });
    h.core_mut()
        .link_open_failed(url.to_string(), "xdg-open failed (exit status: 3)");
    h.wait_until("its address on the clipboard", |_, effects| {
        clipboard_sets(effects).contains(&url).then_some(())
    });
    let why = wait_toast_body(&mut h, "Link not opened");
    assert!(why.contains("exit status: 3"), "{why}");
}

/// Neovim with no user config that keeps its files in the test's directory, as an argv. Its
/// socket is in the directory the test's server looks for Neovim sockets in.
fn clean_nvim(h: &Harness) -> Vec<String> {
    let mut argv = vec![
        "env".to_string(),
        format!("XDG_RUNTIME_DIR={}", h.server_dir().display()),
    ];
    for var in [
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "XDG_CACHE_HOME",
    ] {
        argv.push(format!("{var}={}", h.server_dir().join("nvim").display()));
    }
    argv.extend(["nvim", "--clean"].map(str::to_string));
    argv
}

#[test]
fn shift_click_opens_a_path_at_its_line_in_a_neovim_popup() {
    let mut h = Harness::start("shift_click_opens_a_path_at_its_line_in_a_neovim_popup");
    let shell = h.core().focused_pane.expect("attached");
    let dir = dir_with_nested("click-path", "notes.txt");
    std::fs::write(
        dir.join("nested/notes.txt"),
        "first line\n./nested/notes.txt\nthird line\n",
    )
    .expect("write notes");
    // The popup is the default place.
    let run: Vec<String> = clean_nvim(&h).iter().map(|a| toml_str(a)).collect();
    h.edit_config(&format!("[editor]\nrun = [{}]\n", run.join(", ")));
    let shift = InputMods {
        shift: true,
        ..InputMods::default()
    };

    // A program that takes the mouse shows the path: Shift is what gets past it.
    let path = "./nested/notes.txt:3";
    h.type_text(&format!(
        "cd {} && printf '\\033[?1000h' && echo {path}\n",
        dir.display()
    ));
    h.wait_line(path);
    let (row, col) = h.locate_line(path);

    // Dragging with Shift from a path still selects text.
    h.drag(row, col, col + 7, shift);
    h.wait_until("the dragged text on the clipboard", |_, effects| {
        clipboard_sets(effects).contains(&"./nested").then_some(())
    });
    h.key("escape");
    h.wait_until("copy mode to close", |core, _| {
        core.copy_mode.is_none().then_some(())
    });
    assert!(!h.core().has_floating_popup(), "a drag opens nothing");

    h.click(row, col + 3, 1, shift);
    let popup = h.wait_until("a focused popup", |core, _| {
        let layout = core.layout.as_ref()?;
        let placed = layout.panes.iter().find(|p| p.floating && p.focused)?;
        Some(placed.pane)
    });
    h.wait_screen("the file in Neovim, on its third line", |screen| {
        screen.contains("first line") && screen.contains("3,1")
    });

    // A path in the popup itself goes to the Neovim running there, which stays.
    let (row, col) = h.locate_line("./nested/notes.txt");
    h.click(row, col + 3, 1, shift);
    wait_toast(&mut h, "Opened in Neovim");
    let still = h
        .core()
        .layout
        .as_ref()
        .and_then(|l| l.panes.iter().find(|p| p.floating).map(|p| p.pane));
    assert_eq!(still, Some(popup), "the editor stays");
    assert_eq!(h.core().focused_pane, Some(popup));

    h.type_in_program(":q");
    h.key("enter");
    h.wait_until("the popup to close with Neovim", |core, _| {
        (!core.has_floating_popup() && core.focused_pane == Some(shell)).then_some(())
    });
}

#[test]
fn a_clicked_path_opens_with_the_key_the_editor_and_the_place_the_config_names() {
    let mut h = Harness::start(
        "a_clicked_path_opens_with_the_key_the_editor_and_the_place_the_config_names",
    );
    let shell = h.core().focused_pane.expect("attached");
    let dir = dir_with_nested("click-path-config", "notes.txt");
    h.edit_config(
        r#"
[mouse]
path_modifier = "alt"

[editor]
run = ["sh", "-c", 'echo "editing ${1##*/} at $2"; read _', "sh", "{path}", "{line}"]
in = "split_horizontal"
"#,
    );
    let alt = InputMods {
        alt: true,
        ..InputMods::default()
    };
    let shift = InputMods {
        shift: true,
        ..InputMods::default()
    };
    // The program takes the mouse, and a click with Alt on a path is still iskra's.
    h.type_text(&format!(
        "cd {} && printf '\\033[?1000h' && echo ./nested/gone.txt && echo ./nested/notes.txt:42\n",
        dir.display()
    ));
    h.wait_line("./nested/notes.txt:42");

    let (row, col) = h.locate_line("./nested/gone.txt");
    h.click(row, col + 3, 1, alt);
    wait_toast(&mut h, "Not opened");

    let editor_opens_and_closes = |h: &mut Harness, line: &str| {
        h.wait_until("a focused split", |core, _| {
            let layout = core.layout.as_ref()?;
            let tiled = layout.panes.iter().filter(|p| !p.floating).count();
            (tiled == 2 && core.focused_pane != Some(shell)).then_some(())
        });
        h.wait_line(line);
        h.key("enter");
        h.wait_until("the split to close", |core, _| {
            let layout = core.layout.as_ref()?;
            (layout.panes.len() == 1 && core.focused_pane == Some(shell)).then_some(())
        });
    };
    let (row, col) = h.locate_line("./nested/notes.txt:42");
    // Shift is the default no more: were it still, there would be two panes with an editor. The
    // clicks are on two cells, so they are not a double-click.
    h.click(row, col + 3, 1, shift);
    h.click(row, col + 8, 1, alt);
    editor_opens_and_closes(&mut h, "editing notes.txt at 42");

    // A link to a file opens too, whatever its text says and whatever host it names.
    h.type_text(&format!(
        "clear; printf '\\033]8;;file://some-host{}/nested/notes.txt\\033\\\\the-notes\\033]8;;\\033\\\\\\n'\n",
        dir.display()
    ));
    h.wait_line("the-notes");
    let (row, col) = h.locate_line("the-notes");
    h.click(row, col + 3, 1, alt);
    editor_opens_and_closes(&mut h, "editing notes.txt at 1");

    // One to a page is for the links' modifier only.
    let url = |page: &str| format!("https://example.com/{page}");
    let link = |page: &str| format!("\\033]8;;{}\\033\\\\{page}\\033]8;;\\033\\\\\\n", url(page));
    h.type_text(&format!(
        "clear; printf '{}{}'\n",
        link("page-one"),
        link("page-two")
    ));
    h.wait_line("page-two");
    let ctrl = InputMods {
        ctrl: true,
        ..InputMods::default()
    };
    for (page, mods) in [("page-one", alt), ("page-two", ctrl)] {
        let (row, col) = h.locate_line(page);
        h.click(row, col + 1, 1, mods);
    }
    let opened =
        |effects: &[PlatformEffect], page| effects.contains(&PlatformEffect::OpenUrl(url(page)));
    h.wait_until("the second page to open", |_, effects| {
        opened(effects, "page-two").then_some(())
    });
    assert!(!opened(h.effects(), "page-one"));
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
fn an_underline_keeps_the_color_and_the_shape_the_program_gave_it() {
    use iskra_vt::{Rgb, UnderlineStyle};

    let mut h = Harness::start("an_underline_keeps_the_color_and_the_shape_the_program_gave_it");
    // Two colors side by side in one style, one from the palette, and none.
    h.type_text(concat!(
        r"printf '\033[4:3m\033[58:2::255:0:0mre\033[58:2::0:255:0mgr\033[4:5m\033[58:5:1mpa",
        r"\033[59mno\033[0m \033[58:5:1mx\033[0m\n'",
        "\n"
    ));
    h.wait_line("regrpano x");
    let core = h.core();
    let frame = &core.frames[&core.focused_pane.expect("a pane")];
    let row = frame
        .cells
        .chunks(usize::from(frame.cols))
        .find(|row| {
            row.iter()
                .map(|c| c.text.as_str())
                .collect::<String>()
                .starts_with("regrpano")
        })
        .expect("the row");
    let palette_1 = core.theme().ansi_16[1];
    let palette_1 = Rgb::new(palette_1.r, palette_1.g, palette_1.b);
    let (red, green) = (Rgb::new(255, 0, 0), Rgb::new(0, 255, 0));
    for (cells, style, color) in [
        (0..2, UnderlineStyle::Curly, red),
        (2..4, UnderlineStyle::Curly, green),
        (4..6, UnderlineStyle::Dashed, palette_1),
        (6..8, UnderlineStyle::Dashed, row[6].fg),
        // Without an underline its color says nothing.
        (9..10, UnderlineStyle::None, row[9].fg),
    ] {
        for cell in &row[cells] {
            assert_eq!(
                (cell.underline(), cell.line_color()),
                (style, color),
                "{cell:?}"
            );
        }
    }
}

#[test]
fn a_pane_shown_again_is_not_taken_for_what_was_drawn_before() {
    let mut h = Harness::start("a_pane_shown_again_is_not_taken_for_what_was_drawn_before");
    h.wait_prompt();
    let pane = h.core().focused_pane.expect("a pane");
    let drawn = |core: &super::AppCore| core.frames.get(&pane).map(|f| f.generation);
    let mut seen = Vec::new();
    for _ in 0..2 {
        seen.push(drawn(h.core()).expect("its frame"));
        h.key("ctrl+b");
        h.key("c");
        h.wait_until("another tab", |core, _| drawn(core).is_none().then_some(()));
        h.key("ctrl+b");
        h.key("1");
        let shown = h.wait_until("the first tab", |core, _| drawn(core));
        assert!(!seen.contains(&shown), "{shown} of {seen:?}");
    }
}

#[test]
fn a_reload_watches_the_config_files_anew() {
    let mut h = Harness::start("a_reload_watches_the_config_files_anew");
    // The files are the same, but the directory they are in can be a new one.
    let asked = |effects: &[PlatformEffect]| {
        let watches = |e: &&PlatformEffect| matches!(e, PlatformEffect::WatchConfigFiles(_));
        effects.iter().filter(watches).count()
    };
    let before = h.wait_until("the start", |_, effects| Some(asked(effects)));
    h.edit_config("[font]\nsize = 15\n");
    h.wait_until("another watch", |_, effects| {
        (asked(effects) > before).then_some(())
    });
}

/// The notifications about agents and their questions `h` raised so far.
fn agent_notifications(h: &Harness) -> Vec<crate::notify::Notification> {
    let notified = h.effects().iter().filter_map(|e| match e {
        PlatformEffect::Notify(n) if n.tag.is_some() => Some(n.clone()),
        _ => None,
    });
    notified.collect()
}

#[test]
fn one_window_tells_about_an_agent_and_none_while_another_is_used() {
    let mut first =
        Harness::start("one_window_tells_about_an_agent_and_none_while_another_is_used");
    let agent = first.core().focused_pane.expect("a pane");
    let mut second = first.attach_another("one_window_tells_about_an_agent__second_window");
    let mut server = first.home_server().connect();
    let mut report = |state: WireAgentState| {
        let status = ClientMsg::SetAgentStatus {
            pane: agent,
            id: None,
            state: Some(state),
            kind: None,
            progress: None,
            app: Some("claude-code".to_string()),
            title: None,
            message: String::new(),
        };
        write_frame_blocking(&mut server, &status).expect("report the agent");
    };
    let heard = |h: &mut Harness, state: WireAgentState| {
        h.wait_until("the agent's state", |core, _| {
            let seen = core.agent_seen.get(&(ServerId::HOME, agent))?;
            (seen.0 == state).then_some(())
        });
    };

    // Someone works in the second window.
    first.set_focus(false);
    second.set_focus(true);
    first.wait_until("another window to be the one", |core, _| {
        (!core.servers.get(ServerId::HOME)?.agent_notices).then_some(())
    });
    report(WireAgentState::Waiting);
    heard(&mut first, WireAgentState::Waiting);
    heard(&mut second, WireAgentState::Waiting);
    assert!(agent_notifications(&first).is_empty());
    assert!(agent_notifications(&second).is_empty());

    // Nobody does: the window used last tells.
    second.set_focus(false);
    report(WireAgentState::Error);
    heard(&mut first, WireAgentState::Error);
    heard(&mut second, WireAgentState::Error);
    assert!(agent_notifications(&first).is_empty());
    assert_eq!(agent_notifications(&second).len(), 1);

    // It is closed: the other one takes over.
    drop(second);
    first.wait_until("this window to be the one", |core, _| {
        core.servers
            .get(ServerId::HOME)?
            .agent_notices
            .then_some(())
    });
    report(WireAgentState::Waiting);
    heard(&mut first, WireAgentState::Waiting);
    assert_eq!(agent_notifications(&first).len(), 1);
}

#[test]
fn an_agent_that_finished_behind_a_child_record_is_notified_about_once() {
    let mut h =
        Harness::start("an_agent_that_finished_behind_a_child_record_is_notified_about_once");
    h.set_focus(false);
    h.wait_until("this window to be the one", |core, _| {
        core.servers
            .get(ServerId::HOME)?
            .agent_notices
            .then_some(())
    });
    let mut see = |pane: u64, state: WireAgentState, since_ms: u64, event_ms: u64| {
        let status = iskra_proto::WireAgentStatus {
            state,
            kind: None,
            progress: None,
            app: Some("claude-code".to_string()),
            title: None,
            message: String::new(),
            id: None,
            updated_at_ms: since_ms,
            state_since_ms: since_ms,
            quiet_since_ms: None,
        };
        let (pane, session) = (PaneId(pane), "main".to_string());
        h.core_mut()
            .on_agent_status(ServerId::HOME, pane, session, Some(status), event_ms);
        h.pump();
        agent_notifications(&h).len()
    };
    let (working, done) = (WireAgentState::Working, WireAgentState::Done);
    // Old news to a window that has just connected.
    assert_eq!(see(901, done, 5_000, 60_000), 0);
    // Done at 5 s, while a child record worked on for a minute.
    assert_eq!(see(902, working, 1_000, 1_000), 0);
    assert_eq!(see(902, done, 5_000, 60_000), 1);
    // Another child record comes and goes: the agent has been done since before it.
    assert_eq!(see(902, working, 70_000, 70_000), 1);
    assert_eq!(see(902, done, 5_000, 130_000), 1);
}

#[test]
fn a_question_from_a_hidden_session_waits_in_the_inbox_without_a_notification() {
    let mut h = Harness::start(
        "a_question_from_a_hidden_session_waits_in_the_inbox_without_a_notification",
    );
    let shown = h.core().focused_pane.expect("a pane");
    h.set_focus(false);
    let hidden = match h.cli_request(&ClientMsg::NewSession {
        name: "test-run".to_string(),
        cols: 80,
        rows: 24,
        cwd: None,
        command: vec!["cat".to_string()],
        pinned: true,
        hidden: true,
    }) {
        ServerMsg::PaneCreated { pane, .. } => pane,
        other => panic!("expected PaneCreated, got {other:?}"),
    };
    let _asked = [(hidden, "Hidden?"), (shown, "Shown?")].map(|(pane, question)| {
        let conn = h.cli_send(&ClientMsg::AskHuman {
            pane: Some(pane),
            app: None,
            title: None,
            question: question.to_string(),
            options: Vec::new(),
            allow_custom: true,
        });
        h.wait_until("the question in the badge", |core, _| {
            (core.inbox_badge_count == if pane == hidden { 1 } else { 2 }).then_some(())
        });
        conn
    });
    let notified = agent_notifications(&h);
    let asked: Vec<_> = notified.iter().map(|n| n.body.as_str()).collect();
    assert_eq!(asked, ["Shown?"]);
}

#[test]
fn a_question_is_opened_from_its_notification_and_the_notification_goes_with_it() {
    let mut h = Harness::start(
        "a_question_is_opened_from_its_notification_and_the_notification_goes_with_it",
    );
    h.set_focus(false);
    let ask = |h: &Harness, question: &str| {
        h.cli_send(&ClientMsg::AskHuman {
            pane: None,
            app: None,
            title: None,
            question: question.to_string(),
            options: Vec::new(),
            allow_custom: true,
        })
    };
    let notified = |h: &mut Harness, count: usize| {
        h.wait_until("notifications for the questions", |core, effects| {
            let tagged =
                |e: &&PlatformEffect| matches!(e, PlatformEffect::Notify(n) if n.tag.is_some());
            (effects.iter().filter(tagged).count() == count && core.inbox_badge_count == count)
                .then_some(())
        });
    };
    let first = ask(&h, "First?");
    notified(&mut h, 1);
    let _second = ask(&h, "Second?");
    notified(&mut h, 2);

    // The program that asked is gone, and its question.
    drop(first);
    h.wait_until("the first notification to be withdrawn", |_, effects| {
        effects
            .contains(&PlatformEffect::CloseNotification(1))
            .then_some(())
    });
    assert!(!h.effects().contains(&PlatformEffect::CloseNotification(2)));

    let _third = ask(&h, "Third?");
    h.wait_until("the third question", |core, _| {
        (core.inbox_badge_count == 2 && core.agent_notices.len() == 2).then_some(())
    });
    h.notification_action(3, "default");
    assert!(
        h.effects()
            .iter()
            .any(|e| matches!(e, PlatformEffect::Window(WindowOp::Raise { .. })))
    );
    let selected = h.core().inbox.as_ref().and_then(|i| i.selected_item());
    assert!(
        matches!(selected, Some(InboxItem::Question(q)) if q.question == "Third?"),
        "{selected:?}"
    );
}

#[test]
fn the_inbox_shows_the_screen_of_a_waiting_agent_as_it_changes() {
    let mut h = Harness::start("the_inbox_shows_the_screen_of_a_waiting_agent_as_it_changes");
    let agent = h.core().focused_pane.expect("a pane");
    become_agent(&mut h, "blocked");
    assert!(!h.core().sidebar.open);
    h.key("ctrl+b");
    h.key("i");
    let shows = |core: &super::AppCore, text: &str| {
        let preview = core.inbox.as_ref()?.preview.as_ref()?;
        preview.1.iter().any(|l| l.contains(text)).then_some(())
    };
    h.wait_until("the agent's screen", |core, _| shows(core, "cat"));
    let idle = h.core().next_idle_timeout().expect("the next look at it");
    assert!(idle > Duration::from_millis(20), "{idle:?}");

    let typed = ClientMsg::Paste {
        pane: agent,
        text: "something new\n".to_string(),
    };
    h.cli_send(&typed);
    h.wait_until("what it says now", |core, _| shows(core, "something new"));
}

#[test]
fn closing_a_tab_of_another_session_stays_asked_while_this_one_changes() {
    let mut h =
        Harness::start("closing_a_tab_of_another_session_stays_asked_while_this_one_changes");
    let server = Rc::clone(h.home_server());
    new_session_on(&server, "other");
    let program = "echo started; cat";
    let opened = h.cli_request(&ClientMsg::NewTab {
        session: Some("other".to_string()),
        cwd: None,
        command: Some(["sh", "-c", program].map(String::from).to_vec()),
        focus: false,
        name: None,
    });
    let ServerMsg::PaneCreated { pane, .. } = opened else {
        panic!("expected PaneCreated, got {opened:?}");
    };
    h.wait_until("its program", |_, _| {
        capture_on(&server, pane).contains("started").then_some(())
    });
    select_sidebar_row(
        &mut h,
        "the other session's second tab",
        |r| matches!(r, SidebarRow::Tab { session_name, tab_index: 2, .. } if session_name == "other"),
    );
    let asked = |core: &super::AppCore| {
        let origin = core.modal.as_ref().map(|m| &m.origin);
        matches!(origin, Some(ModalOrigin::ConfirmClose { .. }))
    };
    h.key("x");
    h.wait_until("to be asked", |core, _| asked(core).then_some(()));
    // Another tab here: a new layout of the session on screen.
    let tabs = |core: &super::AppCore| core.layout.as_ref().map_or(0, |l| l.tabs.len());
    let session = h.core().session_name.clone();
    h.cli_send(&ClientMsg::NewTab {
        session: Some(session),
        cwd: None,
        command: None,
        focus: false,
        name: None,
    });
    h.wait_until("the new layout", |core, _| (tabs(core) == 2).then_some(()));
    assert!(asked(h.core()));
}

#[test]
fn a_selection_stays_on_its_text_when_old_scrollback_is_dropped() {
    let mut h = Harness::start_with_server_config(
        "a_selection_stays_on_its_text_when_old_scrollback_is_dropped",
        "[terminal]\nscrollback_lines = 1500\n",
    );
    // The scrollback is full, so more output drops some of it, but not the marked lines.
    h.type_text(&format!(
        "clear; seq 1 3000; echo first-line; echo second-line; \
         until [ -e '{}/go' ]; do sleep 0.05; done; seq 5001 6000\n",
        h.server_dir().display()
    ));
    h.wait_line("second-line");
    let total = |core: &super::AppCore| {
        let pane = core.focused_pane?;
        Some(core.pane_scrollbars.get(&pane)?.total)
    };
    h.key("ctrl+shift+x");
    h.wait_until("copy mode", |core, _| core.copy_mode.as_ref().map(|_| ()));
    h.type_text("kVk");
    let selected = |core: &super::AppCore| {
        let cm = core.copy_mode.as_ref()?;
        Some((cm.visual.as_ref()?.anchor.0, cm.cursor.0))
    };
    let (anchor, cursor) = selected(h.core()).expect("a selection");
    assert_eq!(anchor, cursor + 1);
    let before = total(h.core()).expect("a scrollbar");

    std::fs::write(h.server_dir().join("go"), "").expect("write");
    h.wait_until("rows to be dropped", |core, _| {
        let (anchor_now, cursor_now) = selected(core)?;
        (anchor_now < anchor && cursor_now + 1 == anchor_now).then_some(())
    });
    h.wait_until("all of the output", |core, _| {
        // 1000 lines came, and the total did not grow by as many.
        let grown = total(core)?.checked_add(anchor)? - before - selected(core)?.0;
        (grown >= 1000).then_some(())
    });
    h.type_text("y");
    h.wait_until("the selected lines on the clipboard", |_, effects| {
        let copied = clipboard_sets(effects);
        let copied = copied.last()?;
        assert_eq!(copied.trim(), "first-line\nsecond-line");
        Some(())
    });
}

#[test]
fn the_leader_key_then_an_arrow_enters_copy_mode_moving_that_way() {
    let mut h = Harness::start("the_leader_key_then_an_arrow_enters_copy_mode_moving_that_way");
    // Split, so that a focus move would show, and put the cursor away from every edge.
    h.key("ctrl+b");
    h.key("%");
    let pane = h.wait_until("a second pane with focus", |core, _| {
        (core.layout.as_ref()?.panes.len() == 2).then_some(())?;
        core.focused_pane
    });
    h.type_text("printf 'one\\ntwo\\nthree\\033[A'; read x\n");
    h.wait_line("three");

    for (key, rows, cols) in [
        ("left", 0, -1),
        ("right", 0, 1),
        ("up", -1, 0),
        ("down", 1, 0),
    ] {
        let at = h.wait_until("the cursor after the second line", |core, _| {
            let frame = core.frames.get(&pane)?;
            let cursor = frame.cursor?;
            let offset = core.pane_scrollbar(pane, frame).offset;
            (cursor.x == 5).then_some((offset + u64::from(cursor.y), cursor.x))
        });
        h.key("ctrl+b");
        h.key(key);
        let cm = h.core().copy_mode.as_ref().expect("copy mode");
        assert_eq!(cm.pane, pane, "{key}");
        let want = (
            at.0.saturating_add_signed(rows),
            at.1.saturating_add_signed(cols),
        );
        assert_eq!(cm.cursor, want, "{key}");
        h.key("escape");
        assert!(h.core().copy_mode.is_none(), "{key}: Escape leaves");
    }
    assert_eq!(h.core().focused_pane, Some(pane), "focus stays");
}

#[test]
fn copy_mode_keys_do_nothing_while_the_sidebar_has_the_focus() {
    let mut h = Harness::start("copy_mode_keys_do_nothing_while_the_sidebar_has_the_focus");
    h.key("ctrl+b");
    h.key("B");
    h.wait_until("the sidebar to take the focus", |core, _| {
        core.sidebar.dock_focused().then_some(())
    });
    for keys in [
        &["ctrl+b", "["][..],
        &["ctrl+b", "left"],
        &["ctrl+b", "right"],
        &["ctrl+b", "up"],
        &["ctrl+b", "down"],
        &["ctrl+shift+x"],
    ] {
        for key in keys {
            h.key(key);
        }
        assert!(h.core().copy_mode.is_none(), "{keys:?}");
        assert!(h.core().sidebar.dock_focused(), "{keys:?}");
    }

    // Picked from the palette it is meant for the pane.
    run_from_palette(&mut h, "vi copy mode", "Copy: Enter Vi Copy Mode");
    h.wait_until("copy mode in the pane", |core, _| {
        (core.copy_mode.is_some() && !core.sidebar.dock_focused()).then_some(())
    });
}

#[test]
fn an_agent_asking_for_permission_notifies_and_can_be_approved_from_the_notification() {
    let mut h = Harness::start(
        "an_agent_asking_for_permission_notifies_and_can_be_approved_from_the_notification",
    );
    // Pin the prompt so the test does not depend on the developer's ambient PS1.
    h.type_text("PS1='ISKRA_P> '\n");
    h.wait_screen("pinned shell prompt", |screen| {
        screen.lines().any(|line| line.trim_end() == "ISKRA_P>")
    });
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
    h.wait_screen("the shell back at its prompt", |screen| {
        screen.trim_end().ends_with("\nISKRA_P>")
    });

    // The harness answered as the notification service would, with id 1. Approving sends the
    // agent's approve key ("1" for claude-code) to the pane, which here is still the shell.
    h.notification_action(1, "approve");
    h.wait_screen("the approve key typed into the pane", |screen| {
        screen.lines().any(|line| line.ends_with("ISKRA_P> 1"))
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

#[test]
fn the_wheel_focuses_the_pane_it_scrolls() {
    let mut h = Harness::start("the_wheel_focuses_the_pane_it_scrolls");
    let server = Rc::clone(h.home_server());
    let left = h.core().focused_pane.expect("attached");
    h.type_text("seq 1 300\n");
    h.wait_line("300");
    h.key("ctrl+b");
    h.key("%");
    let right = h.wait_until("a second pane with focus", |core, _| {
        (core.layout.as_ref()?.panes.len() == 2).then_some(())?;
        core.focused_pane.filter(|p| *p != left)
    });
    let lines_back = |core: &super::AppCore, pane| {
        let sb = core.pane_scrollbars.get(&pane)?;
        Some(sb.total - sb.len - sb.offset)
    };

    // The first step scrolls the pane as well as focusing it, and typing goes there.
    h.scroll_in(left, 3, 3, -5);
    h.wait_until("the left pane focused and scrolled back", |core, _| {
        (core.focused_pane == Some(left) && lines_back(core, left)? == 15).then_some(())
    });
    h.type_text("echo in-$((40+2))\n");
    h.wait_until("the command run in the left pane", |_, _| {
        capture_on(&server, left).contains("in-42").then_some(())
    });
    assert!(!capture_on(&server, right).contains("in-"));

    // A selection being dragged is not dropped by the wheel over the other pane.
    h.pointer(3, 1, PointerKind::Press(PointerButton::Left));
    h.pointer(3, 4, PointerKind::Motion);
    assert!(h.core().mouse_drag.is_some());
    h.scroll_in(right, 3, 3, -1);
    assert!(h.core().mouse_drag.is_some());
    assert!(h.core().pending_focus_moves.is_empty());
    h.pointer(3, 4, PointerKind::Release(PointerButton::Left));

    // Copy Mode ends where the focus leaves it, as with a click.
    h.key("ctrl+shift+x");
    h.wait_until("copy mode on the left pane", |core, _| {
        (core.copy_mode.as_ref()?.pane == left).then_some(())
    });
    h.scroll_in(right, 3, 3, -1);
    h.wait_until("the right pane focused, out of copy mode", |core, _| {
        (core.focused_pane == Some(right) && core.copy_mode.is_none()).then_some(())
    });

    // The docked sidebar gives the keyboard up too, also to the pane that had the focus.
    h.key("ctrl+b");
    h.key("B");
    h.wait_until("the sidebar focused", |core, _| {
        core.sidebar.dock_focused().then_some(())
    });
    h.scroll_in(right, 3, 3, -1);
    assert!(!h.core().sidebar.dock_focused());

    // Turned off, the wheel scrolls the pane and leaves the focus alone.
    h.edit_config("[mouse]\nfocus_on_scroll = false\n");
    let before = lines_back(h.core(), left).expect("the left pane's scrollbar");
    h.scroll_in(left, 3, 3, -5);
    h.wait_until("the left pane scrolled back", |core, _| {
        (lines_back(core, left)? == before + 15).then_some(())
    });
    assert!(h.core().pending_focus_moves.is_empty());
    assert_eq!(h.core().focused_pane, Some(right));
}

#[test]
fn enter_only_takes_a_scrolled_back_pane_to_the_bottom() {
    let mut h = Harness::start("enter_only_takes_a_scrolled_back_pane_to_the_bottom");
    h.type_text("seq 1 300\n");
    h.wait_line("300");
    let pane = h.core().focused_pane.expect("a pane");
    let (row, col) = h.locate_line("300");
    let scrolled_back = move |core: &super::AppCore| {
        let sb = core.pane_scrollbars.get(&pane)?;
        Some(sb.offset + sb.len < sb.total)
    };

    // A command waits on the prompt while its pane is read further up. Enter, held long
    // enough to repeat once the view is back, does not run it.
    h.type_text("echo sent-$((40+2))");
    h.wait_screen("the command on the prompt", |screen| {
        screen.contains("echo sent-$((40+2))")
    });
    h.scroll(row, col, -5);
    h.wait_until("the view back in the scrollback", |core, _| {
        scrolled_back(core)?.then_some(())
    });
    h.hold_key("enter");
    h.wait_until("the bottom of the pane", |core, _| {
        (!scrolled_back(core)?).then_some(())
    });
    // So what is typed next is still part of that command, and Enter runs it now.
    h.type_text("-more\n");
    h.wait_line("sent-42-more");

    // Every other key is typing: it takes the view back, and the Enter after it is sent, also
    // before the window has heard that it is at the bottom.
    h.type_text("echo ahead-4");
    h.wait_screen("the next command on the prompt", |screen| {
        screen.contains("echo ahead-4")
    });
    h.scroll(row, col, -5);
    h.wait_until("the view back in the scrollback again", |core, _| {
        scrolled_back(core)?.then_some(())
    });
    h.keys_in_one_turn(&["3", "enter"]);
    h.wait_line("ahead-43");
}

#[test]
fn a_slow_touchpad_scrolls_too() {
    let mut h = Harness::start("a_slow_touchpad_scrolls_too");
    h.type_text("seq 1 300\n");
    h.wait_line("300");
    let (row, col) = h.locate_line("300");
    let top = |screen: &str| {
        screen
            .lines()
            .next()
            .and_then(|l| l.trim().parse::<u32>().ok())
    };
    let top_before = top(&h.screen()).expect("a number on the first row");
    // Each event is far less than a line, and used to be dropped.
    for _ in 0..30 {
        h.scroll_px(row, col, -2.0);
    }
    h.wait_screen("the view twelve lines further back", |screen| {
        top(screen) == Some(top_before - 12)
    });
}

#[test]
fn each_window_keeps_its_own_place_in_a_panes_scrollback() {
    let mut first = Harness::start("each_window_keeps_its_own_place_in_a_panes_scrollback");
    first.type_text("seq 1 300\n");
    first.wait_line("300");
    let mut second = first.attach_another("each_window_keeps_its_own_place__second_window");
    second.wait_line("300");
    let (row, col) = first.locate_line("300");
    let top = |screen: &str| {
        screen
            .lines()
            .next()
            .and_then(|l| l.trim().parse::<u32>().ok())
    };

    // The first window scrolls back. Output the second window asks for shows there, at the
    // bottom, and leaves the first where it was reading.
    let first_top = top(&first.screen()).expect("a number on the first row") - 15;
    first.scroll(row, col, -5);
    first.wait_screen("the first window fifteen lines further back", |screen| {
        top(screen) == Some(first_top)
    });
    second.type_text("echo typed-in-second\n");
    second.wait_line("typed-in-second");
    first.pump();
    assert_eq!(top(&first.screen()), Some(first_top));
    assert!(!first.screen().contains("typed-in-second"));

    // Typing takes a window back to the bottom, and only the window typed in.
    let second_top = top(&second.screen()).expect("a number on the first row") - 15;
    second.scroll(row, col, -5);
    second.wait_screen("the second window fifteen lines further back", |screen| {
        top(screen) == Some(second_top)
    });
    first.type_text("echo typed-in-first\n");
    first.wait_line("typed-in-first");
    assert!(first.screen().contains("typed-in-second"));
    second.pump();
    assert_eq!(top(&second.screen()), Some(second_top));
    assert!(!second.screen().contains("typed-in-first"));

    // Its view stayed on the rows it showed, so the new output put the bottom further away
    // than the fifteen lines it scrolled back.
    second.scroll(row, col, 5);
    second.wait_screen("the second window short of the bottom", |screen| {
        top(screen) == Some(second_top + 15)
    });
    let output = |screen: &str| screen.lines().any(|l| l.trim() == "typed-in-first");
    assert!(!output(&second.screen()));
    second.scroll(row, col, 1);
    second.wait_line("typed-in-first");
}

#[test]
fn keys_and_the_palette_jump_to_the_ends_of_scrollback_and_scroll_by_a_set_amount() {
    let mut h = Harness::start(
        "keys_and_the_palette_jump_to_the_ends_of_scrollback_and_scroll_by_a_set_amount",
    );
    let pane = h.core().focused_pane.expect("attached");
    h.type_text("seq 1 300\n");
    h.wait_line("300");
    // What the status bar says about the pane while it is scrolled back.
    let position = |core: &super::AppCore| {
        crate::renderer::scroll_position_label(*core.pane_scrollbars.get(&pane)?)
    };
    let history = {
        let sb = h.core().pane_scrollbars[&pane];
        sb.total - sb.len
    };
    assert_eq!(position(h.core()), None, "nothing to show at the bottom");

    run_from_palette(&mut h, "scroll top", "Scroll: Jump to Top");
    h.wait_until("the top of scrollback", |core, _| {
        (core.pane_scrollbars.get(&pane)?.offset == 0).then_some(())
    });
    assert_eq!(
        position(h.core()),
        Some(format!("-{history} / {history} L · 100%"))
    );

    h.key("shift+end");
    h.wait_until("the bottom again", |core, _| {
        position(core).is_none().then_some(())
    });
    h.key("shift+home");
    h.wait_until("the top of scrollback, by key", |core, _| {
        (core.pane_scrollbars.get(&pane)?.offset == 0).then_some(())
    });
    h.key("shift+end");
    h.wait_until("the bottom, by key", |core, _| {
        position(core).is_none().then_some(())
    });

    // A binding can say how many lines it scrolls.
    h.edit_config("[keys.direct]\n\"shift+page_up\" = \"scroll_up:3\"\n");
    h.key("shift+page_up");
    h.wait_until("three lines back", |core, _| {
        (position(core)? == format!("-3 / {history} L · 1%")).then_some(())
    });
}

/// Make the focused pane a stand-in agent: it reports `state` over OSC 7501 as Claude Code
/// would, turns on bracketed paste, and echoes what it is sent. Returns once the server has
/// the status, with the agent's tab.
fn become_agent(h: &mut Harness, state: &str) -> TabId {
    let agent = h.core().focused_pane.expect("a focused pane");
    h.type_text(&format!(
        "(printf '\\033]7501;state={state}:app=claude-code\\033\\\\\\033[?2004h'; cat)\n"
    ));
    h.wait_until("the server to report the agent", |core, _| {
        let layout = core.layout.as_ref()?;
        let placed = layout.panes.iter().find(|p| p.pane == agent)?;
        placed.agent.as_ref().map(|_| layout.active_tab)
    })
}

/// Open the command palette and pick the action whose label starts with `label`.
fn run_from_palette(h: &mut Harness, filter: &str, label: &str) {
    h.key("ctrl+shift+p");
    h.type_text(filter);
    h.wait_until(&format!("the palette on {label:?}"), |core, _| {
        let highlighted = core.modal.as_ref()?.highlighted_label()?;
        highlighted.starts_with(label).then_some(())
    });
    h.key("enter");
}

#[test]
fn the_palette_sends_the_last_command_output_to_the_agent_next_to_it() {
    let mut h = Harness::start("the_palette_sends_the_last_command_output_to_the_agent_next_to_it");
    let agent = h.core().focused_pane.expect("attached");
    become_agent(&mut h, "idle");

    h.key("ctrl+b");
    h.key("%");
    let source = h.wait_until("a second pane with focus", |core, _| {
        core.focused_pane.filter(|p| *p != agent)
    });
    // One finished command, marked with OSC 133 as shell integration would.
    h.type_text(concat!(
        "printf '\\033]133;A\\007$ \\033]133;B\\007make\\r\\n",
        "\\033]133;C\\007build-output-line\\r\\n\\033]133;D;0\\007'\n",
    ));
    h.wait_line("build-output-line");

    run_from_palette(&mut h, "send last", "Agent: Send Last");

    // The only agent in the tab gets the output as one bracketed paste, without a picker.
    h.wait_pane(agent, "the output in the agent's pane", |screen| {
        screen.contains("build-output-line")
    });
    assert!(h.core().modal.is_none(), "one candidate needs no picker");
    assert_eq!(h.core().focused_pane, Some(source), "focus stays put");
    let toast = h.core().toast.as_ref().map(|t| t.title.as_str());
    assert_eq!(toast, Some("Sent to agent"));
}

#[test]
fn notes_on_an_agent_reply_go_back_to_it_in_one_paste() {
    let mut h = Harness::start("notes_on_an_agent_reply_go_back_to_it_in_one_paste");
    let agent = h.core().focused_pane.expect("attached");
    let agent_state = |core: &super::AppCore| {
        let layout = core.layout.as_ref()?;
        let placed = layout.panes.iter().find(|p| p.pane == agent)?;
        placed.agent.as_ref().map(|a| a.state)
    };
    // A stand-in agent that replies with two claims and asks a question. Once answered (any
    // line), it reports `done` and echoes what it is sent.
    // It is one program: between two commands the pane would be back at its shell.
    h.type_text(concat!(
        "(printf '\\033]7501;state=blocked:kind=question:app=claude-code\\033\\\\\\033[?2004h'; ",
        "printf 'claim-alpha\\nclaim-beta\\n'; read x; ",
        "printf '\\033]7501;state=done:app=claude-code\\033\\\\'; cat)\n",
    ));
    h.wait_line("claim-beta");
    h.wait_until("the agent waiting on its question", |core, _| {
        (agent_state(core) == Some(WireAgentState::Waiting)).then_some(())
    });

    // Copy mode: a note on the selected line, then a verdict shorthand on the line above.
    h.key("ctrl+shift+x");
    h.wait_until("copy mode", |core, _| core.copy_mode.as_ref().map(|_| ()));
    h.type_text("kVc");
    h.wait_until("the note prompt", |core, _| {
        let modal = core.modal.as_ref()?;
        (modal.origin == ModalOrigin::ReplyNote).then_some(())
    });
    h.type_text("rename it\n");
    h.type_text("kc");
    h.wait_until("the second note prompt", |core, _| {
        let modal = core.modal.as_ref()?;
        (modal.origin == ModalOrigin::ReplyNote).then_some(())
    });
    h.type_text("y\n");
    let noted = |core: &super::AppCore| {
        core.reply_notes
            .get(&agent)
            .map(|list| {
                list.iter()
                    .map(|n| (n.quote.clone(), n.note.clone()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };
    let expected = vec![
        ("claim-beta".to_string(), "rename it".to_string()),
        ("claim-alpha".to_string(), "yes".to_string()),
    ];
    h.wait_until("the server to have both notes", |core, _| {
        (noted(core) == expected).then_some(())
    });
    assert!(
        h.core().copy_mode.is_some(),
        "copy mode stays open for more notes"
    );

    // The agent is waiting for an answer: the server refuses the paste and the notes stay.
    h.type_text("C");
    h.wait_until("the paste refused", |core, _| {
        let toast = core.toast.as_ref()?;
        (toast.title == "Not sent to agent").then_some(())
    });
    assert_eq!(noted(h.core()), expected, "refused notes are kept");

    // Answer the question; the agent is done and the notes go to it in one paste.
    h.type_text("\n");
    h.wait_until("the agent done", |core, _| {
        (agent_state(core) == Some(WireAgentState::Done)).then_some(())
    });
    h.key("ctrl+shift+x");
    h.wait_until("copy mode", |core, _| core.copy_mode.as_ref().map(|_| ()));
    h.type_text("C");
    h.wait_pane(agent, "the notes pasted into the agent", |screen| {
        screen.contains("Notes on your reply:")
            && screen.lines().any(|l| l.trim_end() == "1. > claim-beta")
            && screen.lines().any(|l| l.trim_end() == "   rename it")
            && screen.lines().any(|l| l.trim_end() == "2. > claim-alpha")
            && screen.lines().any(|l| l.trim_end() == "   yes")
    });
    assert!(h.core().reply_notes.is_empty(), "sent notes leave the pane");
    assert!(h.core().copy_mode.is_none(), "sending leaves copy mode");
    let toast = h.core().toast.as_ref().map(|t| t.title.as_str());
    assert_eq!(toast, Some("Sent to agent"));
}

#[test]
fn a_mouse_selection_is_noted_and_review_drops_only_the_marked_note() {
    let mut h = Harness::start("a_mouse_selection_is_noted_and_review_drops_only_the_marked_note");
    let pane = h.core().focused_pane.expect("attached");
    h.type_text("printf 'alpha-one beta-two\\ngamma-three\\n'\n");
    h.wait_line("gamma-three");
    let (row, col) = h.locate_line("alpha-one beta-two");
    let note_prompt = |core: &super::AppCore| {
        let modal = core.modal.as_ref()?;
        (modal.origin == ModalOrigin::ReplyNote).then_some(())
    };
    let noted = |core: &super::AppCore| {
        core.reply_notes
            .get(&pane)
            .map(|list| {
                list.iter()
                    .map(|n| (n.quote.clone(), n.note.clone()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };

    // In copy mode a drag copies part of a line; `c` right after notes what was dragged, not
    // the whole line under the cursor.
    h.key("ctrl+shift+x");
    h.wait_until("copy mode", |core, _| core.copy_mode.as_ref().map(|_| ()));
    h.drag(row, col, col + 8, InputMods::default());
    h.wait_until("the dragged text on the clipboard", |_, effects| {
        clipboard_sets(effects).contains(&"alpha-one").then_some(())
    });
    assert!(h.core().copy_mode.is_some(), "a mouse copy keeps copy mode");
    h.type_text("c");
    h.wait_until("the note prompt", |core, _| note_prompt(core));
    h.type_text("first\n");
    // A single click elsewhere after a drag forgets the drag selection: `c` notes only the
    // clicked line, not the span from the old drag anchor to the click.
    h.drag(row, col + 10, col + 17, InputMods::default());
    let (gamma_row, gamma_col) = h.locate_line("gamma-three");
    h.click(gamma_row, gamma_col, 1, InputMods::default());
    h.type_text("c");
    h.wait_until("the second note prompt", |core, _| note_prompt(core));
    h.type_text("second\n");
    let both = vec![
        ("alpha-one".to_string(), "first".to_string()),
        ("gamma-three".to_string(), "second".to_string()),
    ];
    h.wait_until("the server to have both notes", |core, _| {
        (noted(core) == both).then_some(())
    });

    // Review: filter down to the second note and drop it; the first stays.
    h.type_text("q");
    h.wait_until("copy mode closed", |core, _| {
        core.copy_mode.is_none().then_some(())
    });
    run_from_palette(&mut h, "review notes", "Agent: Review Notes");
    h.wait_until("the review picker", |core, _| {
        let modal = core.modal.as_ref()?;
        matches!(modal.origin, ModalOrigin::ReviewNotes(_)).then_some(())
    });
    h.type_text("gamma");
    h.key("enter");
    h.wait_until("the picker closed", |core, _| {
        core.modal.is_none().then_some(())
    });
    assert_eq!(
        noted(h.core()),
        vec![("alpha-one".to_string(), "first".to_string())]
    );
}

#[test]
fn notes_belong_to_the_pane_and_are_the_same_in_every_window() {
    let mut h = Harness::start("notes_belong_to_the_pane_and_are_the_same_in_every_window");
    let pane = h.core().focused_pane.expect("attached");
    h.type_text("echo note-me\n");
    h.wait_line("note-me");
    h.key("ctrl+shift+x");
    h.wait_until("copy mode", |core, _| core.copy_mode.as_ref().map(|_| ()));
    h.type_text("kVc");
    h.wait_until("the note prompt", |core, _| {
        (core.modal.as_ref()?.origin == ModalOrigin::ReplyNote).then_some(())
    });
    h.type_text("remember\n");
    h.wait_until("the note", |core, _| {
        core.reply_notes.get(&pane).map(|_| ())
    });

    // A window opened later has it, and still does once the window that took it has closed.
    let mut second = h.attach_another("notes_belong_to_the_pane_second_window");
    drop(h);
    let mut third = second.attach_another("notes_belong_to_the_pane_third_window");
    for window in [&mut second, &mut third] {
        window.wait_until("the note in another window", |core, _| {
            let notes = core.reply_notes.get(&pane)?;
            (notes.len() == 1 && notes[0].quote == "note-me" && notes[0].note == "remember")
                .then_some(())
        });
    }

    // Dropping it in one window drops it in the other.
    run_from_palette(&mut second, "clear notes", "Agent: Clear Notes");
    third.wait_until("the note gone in the other window", |core, _| {
        core.reply_notes.is_empty().then_some(())
    });
}

#[test]
fn copy_mode_notes_a_scrollback_spanning_selection() {
    let mut h = Harness::start("copy_mode_notes_a_scrollback_spanning_selection");
    let pane = h.core().focused_pane.expect("attached");
    // Print enough lines to push `scroll-start` well above the visible viewport so extracting
    // from `scroll-end` to `scroll-start` must go through `ClientMsg::Request(ExtractRange)`.
    h.type_text("printf 'scroll-start\\n'; seq 1 120; printf 'scroll-end\\n'\n");
    h.wait_line("scroll-end");

    h.key("ctrl+shift+x");
    h.wait_until("copy mode", |core, _| core.copy_mode.as_ref().map(|_| ()));
    // Select from `scroll-end` all the way to the top of scrollback, then note it.
    h.type_text("kVgg");
    h.wait_until("scrolled to top of scrollback", |core, _| {
        let sb = core.pane_scrollbars.get(&pane)?;
        (sb.offset == 0 && core.frames.contains_key(&pane)).then_some(())
    });
    h.type_text("c");
    h.wait_until("the note prompt from server ExtractRange", |core, _| {
        let modal = core.modal.as_ref()?;
        (modal.origin == ModalOrigin::ReplyNote).then_some(())
    });
    h.type_text("spans scrollback\n");
    h.wait_until("the note to be stored", |core, _| {
        (core.reply_notes.contains_key(&pane) && core.pending_requests.is_empty()).then_some(())
    });
    let notes = h
        .core()
        .reply_notes
        .get(&pane)
        .expect("a note stored on the pane");
    assert_eq!(notes.len(), 1);
    assert!(
        notes[0].quote.contains("scroll-start") && notes[0].quote.contains("scroll-end"),
        "expected scrollback-spanning quote, got: {:?}",
        notes[0].quote
    );
    assert_eq!(notes[0].note, "spans scrollback");
    assert!(
        h.core().pending_requests.is_empty(),
        "completed requests leave pending_requests"
    );
}

#[test]
fn the_theme_picker_previews_locally_and_commits_to_the_server() {
    let mut h = Harness::start("the_theme_picker_previews_locally_and_commits_to_the_server");
    let pane = h.core().focused_pane.expect("attached");
    h.wait_until("the first frame", |core, _| {
        core.frames.get(&pane).map(|_| ())
    });
    let original = h.core().theme().clone();
    let server_bg = |h: &Harness| h.core().frames[&pane].default_bg;
    let bg_before = server_bg(&h);
    let light = iskra_config::ThemePalette::by_name("gruvbox-light").expect("built-in theme");
    let light_bg = iskra_vt::Rgb::new(light.background.r, light.background.g, light.background.b);
    assert_ne!(bg_before, light_bg);

    let open_picker = |h: &mut Harness| {
        run_from_palette(h, "switch theme", "Theme: Switch Theme");
        h.wait_until("the theme picker", |core, _| {
            core.themes.preview.as_ref().map(|_| ())
        });
        h.type_text("gruvbox-light");
    };

    // Moving through the picker repaints this window only.
    open_picker(&mut h);
    h.wait_until("gruvbox-light previewed", |core, _| {
        (core.theme().name == "gruvbox-light").then_some(())
    });
    assert_eq!(
        server_bg(&h),
        bg_before,
        "a preview does not reach the server"
    );

    // Esc puts the original back.
    h.key("escape");
    h.wait_until("the original theme restored", |core, _| {
        (*core.theme() == original && core.themes.preview.is_none()).then_some(())
    });

    // Enter commits: the server repaints the pane with the new default colours.
    open_picker(&mut h);
    h.key("enter");
    h.wait_until("the server's frames in gruvbox-light", |core, _| {
        (core.frames[&pane].default_bg == light_bg).then_some(())
    });
    assert_eq!(h.core().theme().name, "gruvbox-light");
    assert!(h.core().modal.is_none());
}

#[test]
fn a_config_file_change_applies_theme_and_font_size_live() {
    let mut h = Harness::start("a_config_file_change_applies_theme_and_font_size_live");
    let pane = h.core().focused_pane.expect("attached");
    let cols = |core: &crate::app::AppCore| {
        let layout = core.layout.as_ref()?;
        layout.panes.iter().find(|p| p.pane == pane).map(|p| p.cols)
    };
    let cols_before = h.wait_until("the pane's size", |core, _| cols(core));

    h.edit_config("[font]\nsize = 20.0\n\n[theme]\nname = \"rose-pine\"\n");

    let rose = iskra_config::ThemePalette::by_name("rose-pine").expect("built-in theme");
    let rose_bg = iskra_vt::Rgb::new(rose.background.r, rose.background.g, rose.background.b);
    h.wait_until("the server's frames in rose-pine", |core, _| {
        (core.frames.get(&pane)?.default_bg == rose_bg).then_some(())
    });
    // A bigger font means fewer cells; the server resized the PTY to match.
    let cols_after = h.wait_until("the pane to shrink to the bigger font", |core, _| {
        cols(core).filter(|c| *c < cols_before)
    });
    h.type_text("stty size\n");
    h.wait_screen("the shell to see the new width", |screen| {
        screen
            .lines()
            .any(|l| l.trim().ends_with(&format!(" {cols_after}")))
    });
    let toast = h.core().toast.as_ref().map(|t| t.title.as_str());
    assert_eq!(toast, Some("Config reloaded"));
}

#[test]
fn a_second_gui_shares_the_session_and_detaches_without_closing_it() {
    let mut first =
        Harness::start("a_second_gui_shares_the_session_and_detaches_without_closing_it");
    let pane = first.core().focused_pane.expect("attached");
    first.type_text("echo typed-in-first\n");
    first.wait_line("typed-in-first");

    let mut second = first.attach_another("a_second_gui_shares_the_session__second_window");
    // It starts from the session as it is: same pane, existing screen.
    assert_eq!(second.core().focused_pane, Some(pane));
    second.wait_line("typed-in-first");
    second.type_text("echo typed-in-second\n");
    first.wait_line("typed-in-second");

    // Closing the second window detaches it; the pane and the first window carry on.
    drop(second);
    first.wait_prompt();
    first.type_text("echo still-running\n");
    first.wait_line("still-running");
    assert_eq!(first.core().focused_pane, Some(pane));
}

#[test]
fn only_the_window_used_last_gets_clipboard_writes_and_notifications() {
    let mut first =
        Harness::start("only_the_window_used_last_gets_clipboard_writes_and_notifications");
    let mut second = first.attach_another("only_the_window_used_last__second_window");

    // `text` is what the base64 payload decodes to. The marker is printed after both sequences,
    // so a window that shows it has been sent everything that came before.
    fn copy_and_notify(text: &str, payload: &str) -> String {
        format!("printf '\\033]52;c;{payload}\\007\\033]9;note {text}\\007'; echo sent-{text}\n")
    }
    fn notified(h: &Harness) -> Vec<&str> {
        h.effects()
            .iter()
            .filter_map(|e| match e {
                PlatformEffect::Notify(n) => Some(n.body.as_str()),
                _ => None,
            })
            .collect()
    }

    // The second window attached later, but the first is the one in use.
    second.set_focus(false);
    first.set_focus(true);
    first.type_text(&copy_and_notify("one", "b25l"));
    first.wait_line("sent-one");
    second.wait_line("sent-one");
    assert_eq!(clipboard_sets(first.effects()), ["one"]);
    assert!(clipboard_sets(second.effects()).is_empty());
    let toast = first.core().toast.as_ref().map(|t| t.body.as_str());
    assert_eq!(toast, Some("note one"));
    assert!(second.core().toast.is_none());

    // Focusing the second window moves them there.
    first.set_focus(false);
    second.set_focus(true);
    second.type_text(&copy_and_notify("two", "dHdv"));
    second.wait_line("sent-two");
    first.wait_line("sent-two");
    assert_eq!(clipboard_sets(second.effects()), ["two"]);
    assert_eq!(clipboard_sets(first.effects()), ["one"]);

    // With neither window focused, the one used last raises the only desktop notification.
    second.wait_prompt();
    second.type_text(&format!(
        "echo reading; read _; {}",
        copy_and_notify("three", "dGhyZWU=")
    ));
    // An Enter that arrives while the shell still edits the line is not a newline to `read`.
    first.wait_line("reading");
    second.set_focus(false);
    first.set_focus(true);
    first.set_focus(false);
    first.type_text("\n");
    first.wait_line("sent-three");
    second.wait_line("sent-three");
    assert_eq!(notified(&first), ["note three"]);
    assert!(notified(&second).is_empty());
    assert_eq!(clipboard_sets(first.effects()), ["one", "three"]);
    assert_eq!(clipboard_sets(second.effects()), ["two"]);
}

#[test]
fn the_attention_key_jumps_to_a_waiting_agent_in_another_tab() {
    let mut h = Harness::start("the_attention_key_jumps_to_a_waiting_agent_in_another_tab");
    let agent = h.core().focused_pane.expect("attached");
    let agent_tab = become_agent(&mut h, "blocked:kind=question");

    h.key("ctrl+b");
    h.key("c");
    h.wait_until("a second tab with focus", |core, _| {
        let layout = core.layout.as_ref()?;
        (layout.tabs.len() == 2 && layout.active_tab != agent_tab).then_some(())
    });
    assert_ne!(h.core().focused_pane, Some(agent));

    h.key("ctrl+shift+a");
    h.wait_until("focus on the waiting agent", |core, _| {
        let layout = core.layout.as_ref()?;
        (core.focused_pane == Some(agent) && layout.active_tab == agent_tab).then_some(())
    });
}

/// Press the last-pane key and wait for `pane`, in `session`, to have the focus.
fn last_pane(h: &mut Harness, session: &str, pane: PaneId) {
    h.key("ctrl+b");
    h.key(";");
    h.wait_until(&format!("focus on {pane:?} in {session}"), |core, _| {
        let layout = core.layout.as_ref()?;
        (core.session_name == session && layout.focused_pane == pane).then_some(())
    });
}

#[test]
fn the_last_pane_key_goes_back_and_forth_across_tabs_and_sessions() {
    let mut h = Harness::start("the_last_pane_key_goes_back_and_forth_across_tabs_and_sessions");
    h.key("ctrl+b");
    h.key(";");
    wait_toast(&mut h, "Last pane");

    // In one tab.
    let (left, right) = split_in_two(&mut h);
    last_pane(&mut h, "main", left);
    last_pane(&mut h, "main", right);

    // Across tabs.
    h.key("ctrl+b");
    h.key("c");
    let second_tab = h.wait_until("a second tab with focus", |core, _| {
        let layout = core.layout.as_ref()?;
        (layout.tabs.len() == 2 && layout.focused_pane != right).then_some(layout.focused_pane)
    });
    last_pane(&mut h, "main", right);

    // Across sessions, and the pane it lands on takes the keyboard.
    h.key("ctrl+b");
    h.key("w");
    h.type_text("work\n");
    let work = h.wait_until("the window on session work", |core, _| {
        let layout = core.layout.as_ref()?;
        (layout.session_name == "work").then_some(layout.focused_pane)
    });
    last_pane(&mut h, "main", right);
    last_pane(&mut h, "work", work);
    h.type_text("echo in-$((40+2))\n");
    h.wait_line("in-42");

    // A tab picked in another session: the pane that session showed before was never focused.
    let target = h
        .core()
        .focus_history
        .last_before(Some((ServerId::HOME, work)));
    assert_eq!(target, Some((ServerId::HOME, right, "main")));
    h.key("ctrl+b");
    h.key("B");
    let is_second_tab = |core: &super::AppCore| {
        let rows = core.sidebar.visible_rows(&core.session_name);
        let tabs: Vec<_> = rows
            .iter()
            .map(|r| r.target())
            .filter(
                |t| matches!(t, SidebarTarget::Tab { session_name, .. } if session_name == "main"),
            )
            .collect();
        let selected = rows.get(core.sidebar.selected_idx)?.target();
        (tabs.len() == 2).then(|| tabs[1] == selected)
    };
    h.wait_until("both tabs of main in the sidebar", |core, _| {
        is_second_tab(core).map(|_| ())
    });
    for _ in 0..5 {
        if is_second_tab(h.core()) == Some(true) {
            break;
        }
        h.key("j");
    }
    h.key("enter");
    h.wait_until("the second tab of main", |core, _| {
        (core.layout.as_ref()?.focused_pane == second_tab).then_some(())
    });
    last_pane(&mut h, "work", work);

    // A pane that closed is skipped: back on the second tab, close `work`.
    last_pane(&mut h, "main", second_tab);
    h.cli_request(&ClientMsg::KillSession {
        target: "work".to_string(),
    });
    h.wait_until("the pane of work to be forgotten", |core, _| {
        core.focus_history
            .rank(ServerId::HOME, work)
            .is_none()
            .then_some(())
    });
    last_pane(&mut h, "main", right);

    // A popup keeps the focus.
    h.key("ctrl+b");
    h.key("f");
    h.wait_until("the popup", |core, _| {
        core.has_floating_popup().then_some(())
    });
    h.key("ctrl+b");
    h.key(";");
    h.wait_until("the toast about the popup", |core, _| {
        (core.toast.as_ref()?.body == "Close the popup first").then_some(())
    });
}

#[test]
fn a_quiet_working_agent_shows_as_stalled_until_it_reports_again() {
    let mut h = Harness::start_with_server_config(
        "a_quiet_working_agent_shows_as_stalled_until_it_reports_again",
        "[agents]\nstall_after = \"1s\"\n",
    );
    let pane = h.core().focused_pane.expect("attached");
    let report = "printf '\\033]7501;state=working:app=claude-code\\033\\\\'\n";
    // The pane's effective status: whether it is stalled, and the glyph and label the tab pill
    // and sidebar draw for it.
    let pane_status = |core: &crate::app::AppCore| {
        let layout = core.layout.as_ref()?;
        let st = layout
            .panes
            .iter()
            .find(|p| p.pane == pane)?
            .agent
            .clone()?;
        Some((
            st.is_stalled(),
            crate::sidebar::agent_status_glyph(&st),
            // Five minutes after the last report.
            crate::sidebar::agent_status_elapsed(st.updated_at_ms + 5 * 60_000, &st),
        ))
    };

    h.type_text(report);
    h.wait_until("the agent working", |core, _| {
        pane_status(core).filter(|(stalled, ..)| !stalled)
    });
    let (_, glyph, label) = h.wait_until("the quiet agent marked stalled", |core, _| {
        pane_status(core).filter(|(stalled, ..)| *stalled)
    });
    assert_eq!((glyph, label.as_str()), ("◌", "stalled 5m"));

    // Any report clears the stall, and a new one follows once the agent goes quiet again.
    h.type_text(report);
    h.wait_until("the stall cleared by the report", |core, _| {
        pane_status(core).filter(|(stalled, ..)| !stalled)
    });
    h.wait_until("the agent stalled again", |core, _| {
        pane_status(core).filter(|(stalled, ..)| *stalled)
    });
}

#[test]
fn a_custom_shader_follows_the_cursor_and_animates_until_it_settles() {
    let mut h = Harness::start("a_custom_shader_follows_the_cursor_and_animates_until_it_settles");
    let shader_file = h
        .core()
        .config_path
        .parent()
        .expect("config directory")
        .join("probe.glsl");
    let config = "[shader]\npath = \"probe.glsl\"\nanimation_secs = 0.2\n";
    std::fs::write(
        &shader_file,
        "void mainImage(out vec4 fragColor, in vec2 fragCoord) {\n    fragColor = texture(iChannel0, fragCoord / iResolution.xy);\n}\n",
    )
    .expect("write shader");
    h.edit_config(config);

    // Loading it plays the focus flash; then nothing asks for another frame.
    let before = h.wait_until(
        "the shader to load and its focus flash to end",
        |core, _| {
            let shader = core.custom_shader.as_ref()?;
            let g = shader.globals();
            (g.cursor_visible == 1 && g.focus == 1 && !shader.animating()).then_some(*g)
        },
    );
    assert!(!h.core().needs_redraw, "idle draws nothing");

    h.type_text("abc");
    let cell = h.core().text.metrics().width;
    let moved = h.wait_until("the cursor uniform three cells to the right", |core, _| {
        let g = core.custom_shader.as_ref()?.globals();
        ((g.current_cursor[0] - before.current_cursor[0] - 3.0 * cell).abs() < 0.01).then_some(*g)
    });
    assert!(
        moved.previous_cursor[0] < moved.current_cursor[0],
        "the shader is told where the cursor came from: {:?} -> {:?}",
        moved.previous_cursor,
        moved.current_cursor
    );
    assert_eq!(moved.current_cursor[1], before.current_cursor[1]);
    assert!(moved.time_cursor_change > before.time);
    assert!(h.core().custom_shader.as_ref().unwrap().animating());

    // With no more input, frame callbacks alone carry the animation to its end.
    let settled = h.wait_until("the animation to end", |core, _| {
        let shader = core.custom_shader.as_ref()?;
        (!shader.animating()).then_some(*shader.globals())
    });
    assert!(
        settled.frame > moved.frame + 2,
        "frames drawn while animating: {} -> {}",
        moved.frame,
        settled.frame
    );
    assert!(settled.time - settled.time_cursor_change >= 0.2);
    assert!(!h.core().needs_redraw, "and then the window is idle again");

    // On a wide character it is told of both cells.
    h.key("ctrl+c");
    h.wait_prompt();
    h.type_text("printf '\\343\\201\\202\\033[2D'; exec cat\n");
    h.wait_until("the cursor uniform two cells wide", |core, _| {
        let g = core.custom_shader.as_ref()?.globals();
        ((g.current_cursor[2] - 2.0 * cell).abs() < 0.01).then_some(())
    });

    // A shader that does not compile says so and is turned off.
    std::fs::write(
        &shader_file,
        "void mainImage(out vec4 fragColor, in vec2 fragCoord) {\n    fragColor = nope;\n}\n",
    )
    .expect("write shader");
    h.edit_config(config);
    let toast = h.wait_until("the shader error toast", |core, _| {
        let toast = core.toast.as_ref()?;
        (toast.title == "Shader error").then(|| toast.body.clone())
    });
    assert!(toast.starts_with("line 2: "), "{toast}");
    assert!(h.core().custom_shader.is_none());
    assert!(!h.core().wants_frame_callback());
}

#[test]
fn a_window_shader_sees_the_cursor_across_panes_and_keeps_to_its_frame_rate() {
    let mut h =
        Harness::start("a_window_shader_sees_the_cursor_across_panes_and_keeps_to_its_frame_rate");
    let first_pane = h.core().focused_pane.expect("attached");
    std::fs::write(
        h.core()
            .config_path
            .parent()
            .expect("config directory")
            .join("probe.glsl"),
        "void mainImage(out vec4 fragColor, in vec2 fragCoord) {\n    fragColor = texture(iChannel0, fragCoord / iResolution.xy);\n}\n",
    )
    .expect("write shader");
    let config = |animation: &str| {
        format!(
            "[shader]\npath = \"probe.glsl\"\nscope = \"window\"\nanimation = \"{animation}\"\nanimation_secs = 0.2\nmax_fps = 20\n"
        )
    };
    h.edit_config(&config("always"));
    h.type_text("echo ready\n");
    h.wait_line("ready");

    // The window is the shader's screen.
    let start = h.wait_until("the shader to see the cursor", |core, _| {
        let g = core.custom_shader.as_ref()?.globals();
        (g.cursor_visible == 1).then_some(*g)
    });
    let (width, height) = h.core().physical_size();
    assert_eq!(start.resolution, [width as f32, height as f32, 1.0]);

    // `always` needs no input to keep drawing, and `max_fps` holds it back: the harness
    // answers every frame callback at once, far more often than 20 times a second.
    let later = h.wait_until("half a second of animation with no input", |core, _| {
        let g = core.custom_shader.as_ref()?.globals();
        (g.time - start.time >= 0.5).then_some(*g)
    });
    let frames = (later.frame - start.frame) as f32;
    let secs = later.time - start.time;
    assert!(frames >= 3.0, "{frames} frames in {secs}s");
    assert!(
        frames <= secs * 20.0 * 1.25 + 5.0,
        "more than 20 fps: {frames} frames in {secs}s"
    );

    // Splitting moves focus to the new pane on the right. The cursor is given in window
    // pixels, so it is now right of where that pane begins.
    h.key("ctrl+b");
    h.key("%");
    let (cursor_x, pane_x) = h.wait_until("the cursor uniform in the new pane", |core, _| {
        let pane = core.focused_pane.filter(|p| *p != first_pane)?;
        let (grid_x, grid_y, ..) = core.pane_origin_and_size(pane)?;
        let cursor = core.frames.get(&pane)?.cursor?;
        let m = core.text.metrics();
        let g = core.custom_shader.as_ref()?.globals();
        let left = grid_x + f32::from(cursor.x) * m.width;
        let bottom = grid_y + (f32::from(cursor.y) + 1.0) * m.height;
        ((g.current_cursor[0] - left).abs() < 0.01 && (g.current_cursor[1] - bottom).abs() < 0.01)
            .then_some((g.current_cursor[0], grid_x))
    });
    assert!(pane_x > width as f32 / 4.0, "the new pane is on the right");
    assert!(cursor_x >= pane_x);

    // `focused` draws all the time only while the window has keyboard focus.
    h.edit_config(&config("focused"));
    h.wait_until("frames with focus", |core, _| {
        let shader = core.custom_shader.as_ref()?;
        (shader.animating() && shader.globals().frame > 3).then_some(())
    });
    h.set_focus(false);
    let idle = h.wait_until("no more frames without focus", |core, _| {
        let shader = core.custom_shader.as_ref()?;
        (!shader.animating() && !core.will_draw() && core.shader_frame_due.is_none())
            .then_some(shader.globals().frame)
    });
    h.set_focus(true);
    h.wait_until("frames again with focus", |core, _| {
        let shader = core.custom_shader.as_ref()?;
        (shader.animating() && shader.globals().frame > idle + 3).then_some(())
    });
}

#[test]
fn closing_a_tab_lands_on_the_tab_before_it_then_after_it_then_on_another_session() {
    let mut h = Harness::start(
        "closing_a_tab_lands_on_the_tab_before_it_then_after_it_then_on_another_session",
    );
    let main_pane = h.core().focused_pane.expect("attached");
    h.type_text("echo in-main\n");
    h.wait_line("in-main");

    // A second session, made from the switcher, with three tabs.
    h.key("ctrl+b");
    h.key("w");
    h.type_text("work\n");
    h.wait_until("the window on session work", |core, _| {
        (core.session_name == "work" && core.focused_pane != Some(main_pane)).then_some(())
    });
    for tabs in 2..=3 {
        h.key("ctrl+b");
        h.key("c");
        h.wait_until("another tab", |core, _| {
            (core.layout.as_ref()?.tabs.len() == tabs).then_some(())
        });
    }
    let tabs = |core: &super::AppCore| {
        let layout = core.layout.as_ref()?;
        let ids = layout.tabs.iter().map(|t| t.id).collect::<Vec<TabId>>();
        Some((ids, layout.active_tab))
    };
    let (ids, _) = tabs(h.core()).expect("layout");
    let [first, middle, last] = ids[..] else {
        panic!("three tabs, got {ids:?}");
    };

    // The middle tab closes: the window lands on the tab before it, not the one after.
    h.key("ctrl+b");
    h.key("p");
    h.wait_until("the middle tab on screen", |core, _| {
        (tabs(core)?.1 == middle).then_some(())
    });
    h.key("ctrl+b");
    h.key("&");
    h.wait_until("the first tab on screen", |core, _| {
        (tabs(core)? == (vec![first, last], first)).then_some(())
    });

    // The first tab has none before it: the window lands on the one after it.
    h.key("ctrl+b");
    h.key("&");
    h.wait_until("the last tab on screen", |core, _| {
        (tabs(core)? == (vec![last], last)).then_some(())
    });
    h.type_text("echo in-work\n");
    h.wait_line("in-work");

    // Closing its only tab ends `work`; the window goes back to `main` instead of closing.
    h.key("ctrl+b");
    h.key("&");
    h.wait_until("the window back on session main", |core, _| {
        (core.session_name == "main" && core.focused_pane == Some(main_pane)).then_some(())
    });
    h.wait_line("in-main");
    assert!(
        !h.core().exit,
        "the window closed with session main still open"
    );

    // With no session left to go to, closing the last tab closes the window.
    h.key("ctrl+b");
    h.key("&");
    h.wait_until("the window to close", |core, _| core.exit.then_some(()));
}

#[test]
fn zooming_a_pane_reports_its_new_size_to_an_app_that_asked_for_it_in_band() {
    let mut h =
        Harness::start("zooming_a_pane_reports_its_new_size_to_an_app_that_asked_for_it_in_band");
    let left = h.core().focused_pane.expect("attached");
    h.key("ctrl+b");
    h.key("%");
    let right = h.wait_until("a second pane beside the first", |core, _| {
        let layout = core.layout.as_ref()?;
        (layout.panes.len() == 2).then_some(())?;
        core.focused_pane.filter(|p| *p != left)
    });
    let grid = |core: &crate::app::AppCore| {
        let layout = core.layout.as_ref()?;
        let p = layout.panes.iter().find(|p| p.pane == right)?;
        Some((layout.zoomed, p.cols, p.rows))
    };
    // What the app is sent, as the tty echoes it: `CSI 48 ; rows ; cols ; height ; width t`.
    // The echo wraps at the pane's edge.
    let reports = |screen: &str, cols: u16, rows: u16| {
        screen
            .replace('\n', "")
            .matches(&format!("^[[48;{rows};{cols};"))
            .count()
    };

    // An app that takes its size from in-band reports (mode 2048) and stays quiet, as Neovim
    // does: it ignores SIGWINCH, so the reports are all it hears of its size.
    let (_, split_cols, split_rows) = grid(h.core()).expect("pane geometry");
    h.type_text("printf '\\033[?2048h'; cat -v\n");
    h.wait_screen("the size reported when the mode is set", |screen| {
        reports(screen, split_cols, split_rows) == 1
    });

    h.key("ctrl+b");
    h.key("z");
    let (zoomed_cols, zoomed_rows) = h.wait_until("the pane zoomed", |core, _| {
        let (zoomed, cols, rows) = grid(core)?;
        (zoomed && cols > split_cols).then_some((cols, rows))
    });
    h.wait_screen("the zoomed size reported to the app", |screen| {
        reports(screen, zoomed_cols, zoomed_rows) == 1
    });

    h.key("ctrl+b");
    h.key("z");
    h.wait_until("the pane back in its split", |core, _| {
        grid(core).filter(|g| *g == (false, split_cols, split_rows))
    });
    h.wait_screen("the split size reported again", |screen| {
        reports(screen, split_cols, split_rows) == 2
    });
}

#[test]
fn a_bound_key_and_the_palette_run_a_named_command_in_its_own_pane() {
    let mut h = Harness::start("a_bound_key_and_the_palette_run_a_named_command_in_its_own_pane");
    let shell = h.core().focused_pane.expect("attached");
    // Each command prints a line and then waits for Enter, so its pane stays until asked.
    h.edit_config(
        r#"
[commands.where]
run = ["sh", "-c", "echo popup-in:$PWD from:$ISKRA_SOURCE_PANE; read _"]

[commands.greet]
run = "sh -c 'echo hello-from-the-palette; read _'"
in = "split_horizontal"

[keys.leader_bindings]
g = "run:where"
"#,
    );
    h.type_text("cd / && echo moved\n");
    h.wait_line("moved");

    // The bound key opens the popup, and the command starts in the shell's directory, told
    // which pane it was started from.
    h.key("ctrl+b");
    h.key("g");
    let popup = h.wait_until("a focused popup", |core, _| {
        let layout = core.layout.as_ref()?;
        let placed = layout.panes.iter().find(|p| p.floating && p.focused)?;
        Some(placed.pane)
    });
    assert_ne!(popup, shell);
    h.wait_line(&format!("popup-in:/ from:{}", shell.0));

    // The popup goes away with its command.
    h.key("enter");
    h.wait_until("the popup to close", |core, _| {
        (!core.has_floating_popup() && core.focused_pane == Some(shell)).then_some(())
    });

    // The palette lists the other command and runs it in a split.
    run_from_palette(&mut h, "greet", "Command: Run `greet`");
    h.wait_until("a focused split", |core, _| {
        let layout = core.layout.as_ref()?;
        let tiled = layout.panes.iter().filter(|p| !p.floating).count();
        (tiled == 2 && core.focused_pane != Some(shell)).then_some(())
    });
    h.wait_line("hello-from-the-palette");
    h.key("enter");
    h.wait_until("the split to close", |core, _| {
        let layout = core.layout.as_ref()?;
        (layout.panes.len() == 1 && core.focused_pane == Some(shell)).then_some(())
    });
}

/// The `iskra` CLI this workspace built, in `target/<profile>/` above the test binary, where
/// `cargo build` and the Nix build leave it. The test binary is in `deps/` there, or since cargo
/// 1.100 in `build/<crate>/<hash>/out/`. Never one from `PATH`, which is some other build.
/// Refuses one older than the CLI's or the wire contract's sources, which would test old code
/// without saying so.
fn workspace_cli() -> std::path::PathBuf {
    let exe = std::env::current_exe().expect("the test binary's path");
    let profile_dir = exe
        .ancestors()
        .skip(1)
        .take(5)
        .find(|dir| dir.join("iskra").is_file())
        .or_else(|| exe.parent().and_then(std::path::Path::parent))
        .expect("a test binary in target/<profile>/");
    let cli = profile_dir.join("iskra");
    let built = std::fs::metadata(&cli)
        .and_then(|m| m.modified())
        .unwrap_or_else(|e| {
            panic!(
                "{}: {e}; run `cargo build -p iskra-cli` first",
                cli.display()
            )
        });
    let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    for src in [
        "iskra-cli/src",
        "iskra-proto/src",
        "iskra-config/src",
        "iskra-nvim/src",
        "iskra-lua/src",
        "iskra-transfer/src",
        "iskra-version/src",
    ] {
        for entry in std::fs::read_dir(crates.join(src)).expect("the crate's sources") {
            let path = entry.expect("a source file").path();
            if path.is_dir() {
                continue;
            }
            let changed = std::fs::metadata(&path).and_then(|m| m.modified());
            assert!(
                changed.is_ok_and(|t| t <= built),
                "{} is newer than {}; run `cargo build -p iskra-cli` first",
                path.display(),
                cli.display()
            );
        }
    }
    cli
}

/// TOML's basic string for `s`; Rust's escapes agree with it for the paths used here.
fn toml_str(s: &str) -> String {
    format!("{s:?}")
}

#[test]
fn notes_written_in_neovim_on_an_agent_reply_reach_the_agents_prompt() {
    let mut h = Harness::start("notes_written_in_neovim_on_an_agent_reply_reach_the_agents_prompt");
    let agent = h.wait_until("a focused pane", |core, _| core.focused_pane);
    // An agent that shows what reaches its prompt: escapes as `^[`, no echo, and a line only once
    // it ends, so a paste that was not submitted leaves its closing `^[[201~` unprinted.
    h.type_text(concat!(
        "printf '\\033]7501;state=idle:app=claude-code\\033\\\\\\033[?2004h'; ",
        "stty -echo; clear; cat -v\n",
    ));
    h.wait_until("the server to report the agent", |core, _| {
        let layout = core.layout.as_ref()?;
        layout
            .panes
            .iter()
            .find(|p| p.pane == agent)?
            .agent
            .as_ref()
            .map(|_| ())
    });
    let reply = "# Migration plan\n\nDrop the old table after the migration.\n\n- backfill in batches\n- verify counts\n";
    for op in [
        WireTurnOp::Begin {
            app: Some("claude-code".to_string()),
            prompt: Some("plan the migration".to_string()),
        },
        WireTurnOp::End {
            app: None,
            text: reply.to_string(),
        },
    ] {
        assert_eq!(
            h.cli_request(&ClientMsg::SetTurn { pane: agent, op }),
            ServerMsg::Ok
        );
    }

    // The contrib script in a Neovim with no user config, keeping its files in the test's
    // directory, run on a key as the docs suggest.
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../contrib/nvim/iskra-annotate.lua");
    let open = format!(
        "lua dofile('{}').setup({{ iskra = '{}' }}).open()",
        script.display(),
        workspace_cli().display()
    );
    let mut run = clean_nvim(&h);
    run.extend(["-c", &open].map(str::to_string));
    let run: Vec<String> = run.iter().map(|a| toml_str(a)).collect();
    h.edit_config(&format!(
        "[commands.annotate]\nrun = [{}]\n\n[keys.leader_bindings]\nr = \"run:annotate\"\n",
        run.join(", ")
    ));
    let annotate = |h: &mut Harness| {
        h.key("ctrl+b");
        h.key("r");
        h.wait_until("a focused popup", |core, _| {
            let layout = core.layout.as_ref()?;
            layout
                .panes
                .iter()
                .any(|p| p.floating && p.focused)
                .then_some(())
        });
        h.wait_screen("the newest reply in Neovim", |screen| {
            screen.contains("Drop the old table after the migration.")
                && screen.contains("reply 1/1")
        });
    };
    let popup_closed = |h: &mut Harness| {
        h.wait_until("Neovim to quit and its popup to close", |core, _| {
            (!core.has_floating_popup() && core.focused_pane == Some(agent)).then_some(())
        });
    };

    // A note on the line under the cursor, then one on a selection of two lines with the `?`
    // shorthand. Each shows under what it quotes.
    annotate(&mut h);
    h.key("j");
    h.key("j");
    h.key("enter");
    h.wait_screen("the note editor", |screen| screen.contains("<CR> save"));
    h.type_in_program("keep it until the backfill is verified");
    h.key("enter");
    h.wait_screen("the note under its line", |screen| {
        screen.contains("▎ keep it until the backfill is verified")
    });
    h.key("j");
    h.key("j");
    h.key("V");
    h.key("j");
    h.key("enter");
    h.wait_screen("the note editor", |screen| screen.contains("<CR> save"));
    h.key("?");
    h.key("enter");
    h.wait_screen("the expanded shorthand under the selection", |screen| {
        screen.contains("▎ explain this to me")
    });

    // Shift+Enter pastes both into the agent's prompt without submitting them.
    h.key("shift+enter");
    popup_closed(&mut h);
    let notes = [
        "^[[200~Notes on your reply:",
        "1. > Drop the old table after the migration.",
        "   keep it until the backfill is verified",
        "2. > - backfill in batches",
        "   > - verify counts",
        "   explain this to me",
    ];
    h.wait_pane(agent, "the notes in the agent's prompt", |text| {
        let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
        notes.iter().all(|n| lines.contains(n))
    });
    assert!(
        !h.screen().contains("^[[201~"),
        "Shift+Enter submitted the paste:\n{}",
        h.screen()
    );

    // Ctrl+Enter submits: the agent gets Enter after the paste.
    annotate(&mut h);
    h.key("enter");
    h.wait_screen("the note editor", |screen| screen.contains("<CR> save"));
    h.key("y");
    h.key("enter");
    h.wait_screen("the note", |screen| screen.contains("▎ yes"));
    h.key("ctrl+enter");
    popup_closed(&mut h);
    h.wait_pane(agent, "the submitted notes", |text| {
        let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
        lines.contains(&"1. > # Migration plan")
            && lines.contains(&"   yes")
            && lines.last() == Some(&"^[[201~")
    });
}

#[test]
fn an_agent_pane_can_ask_for_a_new_worktree_instead_of_a_fork() {
    let mut h = Harness::start("an_agent_pane_can_ask_for_a_new_worktree_instead_of_a_fork");
    become_agent(&mut h, "idle");
    let agent = h.core().focused_pane.expect("attached");
    let runs = |effects: &[PlatformEffect], kind: AgentCliKind| {
        let run = PlatformEffect::RunAgentCli {
            server: ServerId::HOME,
            kind,
            pane: agent,
        };
        effects.iter().filter(|e| **e == run).count()
    };
    let new = AgentCliKind::NewWorktree;

    // The default key, the palette, and a key bound by name.
    h.key("ctrl+b");
    h.key("A");
    h.wait_until("the key to ask for a new worktree", |_, effects| {
        (runs(effects, new) == 1).then_some(())
    });
    run_from_palette(&mut h, "new worktree", "Agent: New Worktree");
    h.wait_until("the palette to ask for one", |_, effects| {
        (runs(effects, new) == 2).then_some(())
    });
    h.edit_config("[keys.leader_bindings]\ny = \"new_worktree\"\n");
    h.key("ctrl+b");
    h.key("y");
    h.wait_until("the bound key to ask for one", |_, effects| {
        (runs(effects, new) == 3).then_some(())
    });
    assert_eq!(runs(h.effects(), AgentCliKind::ForkWorktree), 0);
}

#[test]
fn ctrl_u_clears_a_prefilled_prompt_wherever_the_cursor_is() {
    let mut h = Harness::start("ctrl_u_clears_a_prefilled_prompt_wherever_the_cursor_is");
    let prompt = |h: &Harness| match &h.core().modal.as_ref().expect("a prompt").kind {
        ModalKind::Input(st) => (st.field.value.clone(), st.footer()),
        ModalKind::Pick(_) | ModalKind::History(_) => panic!("expected a text prompt"),
    };
    run_from_palette(&mut h, "rename tab", "Tab: Rename Tab");
    h.wait_until("the rename prompt", |core, _| {
        matches!(core.modal.as_ref()?.origin, ModalOrigin::RenameTab(_)).then_some(())
    });
    let (suggested, footer) = prompt(&h);
    assert!(!suggested.is_empty());
    assert!(footer.contains("Ctrl+U clear"), "{footer}");

    h.key("left");
    h.key("ctrl+u");
    let (cleared, footer) = prompt(&h);
    assert_eq!(cleared, "");
    assert!(!footer.contains("Ctrl+U"), "{footer}");

    h.type_text("mine\n");
    h.wait_until("the tab renamed to what was typed", |core, _| {
        let layout = core.layout.as_ref()?;
        layout.tabs.iter().any(|t| t.name == "mine").then_some(())
    });
}

#[test]
fn a_prompt_that_needs_an_answer_stays_open_when_confirmed_blank() {
    let mut h = Harness::start("a_prompt_that_needs_an_answer_stays_open_when_confirmed_blank");
    // What `iskra fork --wt --ask` sends for the branch name.
    let mut cli = h.cli_send(&ClientMsg::RequestUiPrompt {
        session: None,
        prompt: WireUiPromptKind::Input {
            title: "New worktree: branch".to_string(),
            placeholder: Some("branch name".to_string()),
            initial_value: "wt/repo-1".to_string(),
            confirm_label: None,
            password: false,
            required: true,
        },
    });
    h.wait_until("the prompt", |core, _| core.modal.as_ref().map(|_| ()));
    let footer = |h: &Harness| match &h.core().modal.as_ref().expect("the prompt").kind {
        ModalKind::Input(st) => st.footer(),
        ModalKind::Pick(_) | ModalKind::History(_) => panic!("expected a text prompt"),
    };

    h.key("ctrl+u");
    h.key("enter");
    assert!(footer(&h).contains("Cannot be empty"), "{}", footer(&h));
    h.type_text(" \n");
    assert!(footer(&h).contains("Cannot be empty"), "{}", footer(&h));

    h.key("ctrl+u");
    h.type_text("mine");
    assert!(footer(&h).contains("Enter confirm"), "{}", footer(&h));
    h.key("enter");
    h.wait_until("the prompt to close", |core, _| {
        core.modal.is_none().then_some(())
    });
    let reply = Harness::cli_reply(&mut cli);
    let ServerMsg::UiPromptResponse { result, .. } = reply else {
        panic!("expected the answer, got {reply:?}");
    };
    assert_eq!(
        result,
        WireUiPromptResult::Submitted {
            values: vec!["mine".to_string()],
            indices: Vec::new(),
        }
    );
}

fn cli_input(title: &str) -> ClientMsg {
    ClientMsg::RequestUiPrompt {
        session: None,
        prompt: WireUiPromptKind::Input {
            title: title.to_string(),
            placeholder: None,
            initial_value: String::new(),
            confirm_label: None,
            password: false,
            required: false,
        },
    }
}

#[test]
fn a_scripted_prompt_waits_for_the_line_being_typed() {
    let mut h = Harness::start("a_scripted_prompt_waits_for_the_line_being_typed");
    h.wait_prompt();
    h.type_text("echo first");
    // However long the prompt takes to arrive on a busy machine, the user has not paused.
    assert!(h.core().typed_at.is_some());
    h.core_mut().typed_at = Some(Instant::now() + Duration::from_secs(60));
    let mut cli = h.cli_send(&cli_input("From a script"));
    h.wait_until("the prompt to be held back", |core, _| {
        (core.held_prompts.len() == 1).then_some(())
    });
    assert!(h.core().modal.is_none());
    h.type_text("-second\n");
    h.wait_line("first-second");
    h.wait_until("the prompt once the line is entered", |core, _| {
        core.modal.as_ref().map(|_| ())
    });
    h.type_text("answer\n");
    let ServerMsg::UiPromptResponse { result, .. } = Harness::cli_reply(&mut cli) else {
        panic!("expected an answer");
    };
    assert_eq!(
        result,
        WireUiPromptResult::Submitted {
            values: vec!["answer".to_string()],
            indices: Vec::new(),
        }
    );
}

#[test]
fn a_prompt_that_opens_after_the_leader_ends_it() {
    let mut h = Harness::start("a_prompt_that_opens_after_the_leader_ends_it");
    h.wait_prompt();
    h.key("ctrl+b");
    let _cli = h.cli_send(&cli_input("From a script"));
    h.wait_until("the prompt", |core, _| core.modal.as_ref().map(|_| ()));
    h.type_text("answer\n");
    assert!(h.core().modal.is_none());
    h.type_text("echo in-$((40+2))\n");
    h.wait_line("in-42");
}

#[test]
fn whoever_waits_on_a_prompt_hears_that_another_took_its_place() {
    let mut h = Harness::start("whoever_waits_on_a_prompt_hears_that_another_took_its_place");
    h.wait_prompt();
    h.core_mut()
        .show_toast("Something", "to read back", Duration::from_secs(1));
    for action in [
        LocalAction::CommandPalette,
        LocalAction::ToastHistory,
        LocalAction::ConnectHost,
    ] {
        let mut cli = h.cli_send(&cli_input("From a script"));
        h.wait_until("the prompt", |core, _| {
            matches!(core.modal.as_ref()?.origin, ModalOrigin::Remote(_)).then_some(())
        });
        h.core_mut()
            .dispatch_local_action(action, WireKeyAction::Press);
        h.pump();
        let ServerMsg::UiPromptResponse { result, .. } = Harness::cli_reply(&mut cli) else {
            panic!("expected an answer");
        };
        assert!(
            !matches!(result, WireUiPromptResult::Submitted { .. }),
            "{result:?}"
        );
        h.key("escape");
        assert!(h.core().modal.is_none());
    }
}

#[test]
fn a_note_being_written_comes_back_after_a_scripted_prompt() {
    let mut h = Harness::start("a_note_being_written_comes_back_after_a_scripted_prompt");
    h.wait_prompt();
    h.type_text("echo quoted\n");
    h.wait_line("quoted");
    let pane = h.core().focused_pane.expect("attached");
    h.core_mut().begin_note(pane, "quoted");
    h.type_text("half a no");
    let mut cli = h.cli_send(&cli_input("From a script"));
    let origin = |core: &super::AppCore| core.modal.as_ref().map(|m| m.origin.clone());
    h.wait_until("the prompt after a pause", |core, _| {
        matches!(origin(core)?, ModalOrigin::Remote(_)).then_some(())
    });
    h.key("escape");
    Harness::cli_reply(&mut cli);
    h.wait_until("the note again", |core, _| {
        (origin(core)? == ModalOrigin::ReplyNote).then_some(())
    });
    h.type_text("te\n");
    h.wait_until("the whole note", |core, _| {
        (core.reply_notes.get(&pane)?.first()?.note == "half a note").then_some(())
    });
}

#[test]
fn two_lua_runs_that_ask_until_answered_take_turns() {
    let config = r#"
local iskra = require("iskra")
local function ask(title)
  return function()
    local answer
    repeat answer = iskra.ui.input({ prompt = title, required = true }) until answer
    iskra.window.toast(title, answer)
  end
end
iskra.action("one", ask("One"))
iskra.action("two", ask("Two"))
return {}
"#;
    let mut h = Harness::start_with_lua_config(
        "two_lua_runs_that_ask_until_answered_take_turns",
        config,
        &[],
    );
    h.wait_prompt();
    for action in 0..2 {
        h.core_mut().run_lua_action(action);
    }
    for title in ["One", "Two"] {
        h.wait_until(title, |core, _| match &core.modal.as_ref()?.kind {
            ModalKind::Input(input) => (input.title == title).then_some(()),
            ModalKind::Pick(_) | ModalKind::History(_) => None,
        });
        h.type_text("yes\n");
        assert_eq!(wait_toast_body(&mut h, title), "yes");
    }
    assert_eq!(h.core().lua.as_ref().map(|lua| lua.waiting()), Some(0));
}

#[test]
fn a_reply_counts_only_from_the_server_that_was_asked() {
    let mut h = Harness::start("a_reply_counts_only_from_the_server_that_was_asked");
    let core = h.core_mut();
    let id = core.new_request_id(ServerId::HOME);
    core.pending_requests.insert(
        id,
        super::PendingRequest::InboxAction(ServerId::HOME, "asked"),
    );
    let reply = || iskra_proto::WireReply::Error {
        message: "no".to_string(),
    };
    core.handle_reply(ServerId(1), id, reply());
    assert!(core.pending_requests.contains_key(&id));
    core.handle_reply(ServerId::HOME, id, reply());
    assert!(!core.pending_requests.contains_key(&id));
}

#[test]
fn a_notification_that_has_gone_is_read_back_and_copied_from_the_history() {
    let mut h =
        Harness::start("a_notification_that_has_gone_is_read_back_and_copied_from_the_history");
    let shown = |core: &super::AppCore| {
        let toast = core.toast.as_ref()?;
        Some((toast.title.clone(), toast.body.clone()))
    };

    // Nothing shown yet: the history has nothing to list.
    run_from_palette(&mut h, "notification history", "Help: Notification History");
    h.wait_until("the empty-history toast", |core, _| {
        shown(core).filter(|(title, _)| title == "Notification history")
    });
    assert!(h.core().modal.is_none(), "no picker over an empty history");

    // A program's OSC 9 notification, longer than a toast shows, then a second one in its place.
    let long = "deploy failed: the staging cluster refused the rollout because quota ran out";
    h.type_text(&format!("printf '\\033]9;{long}\\007'\n"));
    h.wait_until("the first notification's toast", |core, _| {
        shown(core).filter(|(_, body)| body == long)
    });
    h.type_text("printf '\\033]777;notify;CI;tests passed\\007'\n");
    h.wait_until("the second toast in its place", |core, _| {
        shown(core).filter(|(title, body)| title == "CI" && body == "tests passed")
    });

    // The history lists both, newest first, and not the toast about the empty history.
    run_from_palette(&mut h, "notification history", "Help: Notification History");
    let rows = h.wait_until("the history picker", |core, _| {
        let modal = core.modal.as_ref()?;
        (modal.origin == ModalOrigin::ToastHistory).then_some(())?;
        match &modal.kind {
            ModalKind::Pick(pick) => Some(
                pick.options
                    .iter()
                    .map(|o| o.label.clone())
                    .collect::<Vec<_>>(),
            ),
            ModalKind::Input(_) | ModalKind::History(_) => None,
        }
    });
    assert_eq!(rows, vec!["CI: tests passed".to_string(), long.to_string()]);

    // Filter to the one that was replaced; Enter copies it in full.
    h.type_text("deploy");
    h.wait_until("the picker on the first notification", |core, _| {
        (core.modal.as_ref()?.highlighted_label()? == long).then_some(())
    });
    h.key("enter");
    h.wait_until("the whole notification on the clipboard", |_, effects| {
        clipboard_sets(effects).contains(&long).then_some(())
    });
    assert!(h.core().modal.is_none(), "the picker closes after copying");
}

#[test]
fn the_output_of_an_earlier_command_is_found_by_name_and_copied() {
    let mut h = Harness::start("the_output_of_an_earlier_command_is_found_by_name_and_copied");

    // No command has been marked yet.
    run_from_palette(
        &mut h,
        "output history",
        "Prompt: Command Output / Agent Reply History",
    );
    h.wait_until("the nothing-found toast", |core, _| {
        (core.toast.as_ref()?.title == "Output history").then_some(())
    });
    assert!(h.core().modal.is_none(), "no picker over an empty list");

    // Three finished commands, marked with OSC 133 as shell integration would.
    h.type_text(concat!(
        "run() { printf \"\\033]133;A\\007\\$ \\033]133;B\\007$1\\r\\n",
        "\\033]133;C\\007$2\\r\\n\\033]133;D;0\\007\"; }; clear; ",
        "run 'make test' 'compiling\\r\\n7 passed'; run 'git status' 'nothing to commit'; ",
        "run 'ls docs' 'adr plans'; printf '\\033]133;A\\007'\n",
    ));
    h.wait_line("adr plans");

    run_from_palette(
        &mut h,
        "output history",
        "Prompt: Command Output / Agent Reply History",
    );
    let rows = h.wait_until("the list of past commands", |core, _| {
        let modal = core.modal.as_ref()?;
        match (&modal.origin, &modal.kind) {
            (ModalOrigin::OutputHistory { .. }, ModalKind::Pick(pick)) => Some(
                pick.options
                    .iter()
                    .map(|o| (o.label.clone(), o.detail.clone().unwrap_or_default()))
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        }
    });
    let expected = [
        ("ls docs", "1 line · adr plans"),
        ("git status", "1 line · nothing to commit"),
        ("make test", "2 lines · 7 passed"),
    ];
    assert_eq!(
        rows,
        expected.map(|(command, detail)| (command.to_string(), detail.to_string()))
    );

    // Neither the last command nor the one before: filter to it, and Enter copies all it printed.
    h.type_text("test");
    h.wait_until("the picker on the first command", |core, _| {
        (core.modal.as_ref()?.highlighted_label()? == "make test").then_some(())
    });
    h.key("enter");
    h.wait_until("its output on the clipboard", |_, effects| {
        clipboard_sets(effects)
            .contains(&"compiling\n7 passed")
            .then_some(())
    });
    assert!(h.core().modal.is_none(), "the picker closes after copying");
}

#[test]
fn an_earlier_agent_reply_is_found_by_its_prompt_and_copied() {
    let mut h = Harness::start("an_earlier_agent_reply_is_found_by_its_prompt_and_copied");
    let pane = h.wait_until("a focused pane", |core, _| core.focused_pane);

    // A finished command, then two turns reported the way the Claude Code hooks do.
    h.type_text(concat!(
        "clear; printf '\\033]133;A\\007$ \\033]133;B\\007make test\\r\\n",
        "\\033]133;C\\0077 passed\\r\\n\\033]133;D;0\\007\\033]133;A\\007'\n",
    ));
    h.wait_line("7 passed");
    let reply = "## Cause\n\n- a **stale** lock";
    for (prompt, text) in [("why does it hang", reply), ("thanks", "Any time.")] {
        for op in [
            WireTurnOp::Begin {
                app: Some("claude-code".to_string()),
                prompt: Some(prompt.to_string()),
            },
            WireTurnOp::End {
                app: None,
                text: text.to_string(),
            },
        ] {
            assert_eq!(
                h.cli_request(&ClientMsg::SetTurn { pane, op }),
                ServerMsg::Ok
            );
        }
    }

    run_from_palette(
        &mut h,
        "output history",
        "Prompt: Command Output / Agent Reply History",
    );
    let rows = h.wait_until("the list of outputs and replies", |core, _| {
        let modal = core.modal.as_ref()?;
        match (&modal.origin, &modal.kind) {
            (ModalOrigin::OutputHistory { .. }, ModalKind::Pick(pick)) => Some(
                pick.options
                    .iter()
                    .map(|o| (o.label.clone(), o.detail.clone().unwrap_or_default()))
                    .collect::<Vec<_>>(),
            ),
            _ => None,
        }
    });
    let expected = [
        ("thanks", "claude-code reply · 1 line · Any time."),
        ("why does it hang", "claude-code reply · 3 lines · ## Cause"),
        ("make test", "1 line · 7 passed"),
    ];
    assert_eq!(
        rows,
        expected.map(|(label, detail)| (label.to_string(), detail.to_string()))
    );

    // Enter copies the reply as the agent wrote it, not what the screen shows.
    h.type_text("hang");
    h.wait_until("the picker on the first reply", |core, _| {
        (core.modal.as_ref()?.highlighted_label()? == "why does it hang").then_some(())
    });
    h.key("enter");
    h.wait_until("the reply on the clipboard", |_, effects| {
        clipboard_sets(effects).contains(&reply).then_some(())
    });
}

#[test]
fn copy_mode_jumps_between_prompts_and_copies_the_output_it_landed_on() {
    let mut h =
        Harness::start("copy_mode_jumps_between_prompts_and_copies_the_output_it_landed_on");
    let offset = |core: &super::AppCore| {
        let pane = core.focused_pane?;
        Some(core.pane_scrollbars.get(&pane)?.offset)
    };
    let cursor_row = |core: &super::AppCore| Some(core.copy_mode.as_ref()?.cursor.0);

    // Three finished commands and an idle prompt, all on screen: there is nothing to scroll.
    h.type_text(concat!(
        "run() { printf \"\\033]133;A\\007\\$ \\033]133;B\\007$1\\r\\n",
        "\\033]133;C\\007$2\\r\\n\\033]133;D;0\\007\"; }; clear; ",
        "run one 'out-one'; run two 'out-two'; run three 'out-three'; printf '\\033]133;A\\007'\n",
    ));
    h.wait_line("out-three");
    h.key("ctrl+shift+x");
    let start = h.wait_until("copy mode", |core, _| cursor_row(core));

    // Each jump lands one prompt higher, and quick presses add up.
    h.key("{");
    h.wait_until("the prompt above", |core, _| {
        (cursor_row(core)? == start - 2).then_some(())
    });
    h.key("{");
    h.key("{");
    h.wait_until("the first prompt", |core, _| {
        (cursor_row(core)? == start - 6).then_some(())
    });
    h.key("}");
    h.wait_until("the second prompt", |core, _| {
        (cursor_row(core)? == start - 4).then_some(())
    });
    assert_eq!(offset(h.core()), Some(0), "every prompt was in view");

    h.type_text("Y");
    h.wait_until("the second command's output", |_, effects| {
        clipboard_sets(effects).contains(&"out-two").then_some(())
    });

    // With the prompts scrolled away, the view follows the cursor.
    h.type_text("seq 200; printf '\\033]133;A\\007'\n");
    h.wait_line("200");
    h.key("ctrl+shift+x");
    h.wait_until("copy mode at the bottom", |core, _| {
        (cursor_row(core)? > 200).then_some(())
    });
    for _ in 0..3 {
        h.key("{");
    }
    h.wait_until("a prompt above the long output in view", |core, _| {
        let (row, top) = (cursor_row(core)?, offset(core)?);
        (row <= start && top <= row).then_some(())
    });
    for _ in 0..9 {
        h.key("}");
    }
    h.wait_until("the bottom again", |core, _| {
        (cursor_row(core)? > 200 && offset(core)? > 100).then_some(())
    });
}

#[test]
fn a_server_that_goes_away_is_reported_with_its_log() {
    let mut h = Harness::start("a_server_that_goes_away_is_reported_with_its_log");
    // The daemon's log, opened the way whoever starts a daemon opens it (ADR-0021).
    let log = h.server_log();
    drop(iskra_proto::logs::open(&log).expect("create the server log"));

    h.stop_server();

    // The window is about to close, so the reason has to reach the desktop.
    let notification = h.wait_until("the GUI to report the lost server", |core, effects| {
        core.exit.then_some(())?;
        effects.iter().find_map(|e| match e {
            PlatformEffect::Notify(n) => Some(n.clone()),
            _ => None,
        })
    });
    assert!(h.core().exit_error, "losing the server is a failed exit");
    assert_eq!(notification.urgency, Urgency::Critical);
    assert!(
        notification.body.contains(&log.display().to_string()),
        "the notification names the daemon's log: {notification:?}"
    );
}

#[test]
fn a_lua_config_and_the_modules_it_requires_hot_reload() {
    let config = "local theme = require('theme_local')\n\
                  return {\n\
                    theme = theme,\n\
                    keys = { direct = { ['ctrl+shift+y'] = 'toggle_sidebar' } },\n\
                  }\n";
    let mut h = Harness::start_with_lua_config(
        "a_lua_config_and_the_modules_it_requires_hot_reload",
        config,
        &[("lua/theme_local.lua", "return { name = 'nord' }\n")],
    );
    let dir = h
        .core()
        .config_path
        .parent()
        .expect("config directory")
        .to_path_buf();
    assert_eq!(h.core().theme().name, "nord");
    assert_eq!(
        h.watched_config_files(),
        [dir.join("config.lua"), dir.join("lua/theme_local.lua")]
    );
    h.key("ctrl+shift+y");
    h.wait_until("the key bound in Lua to open the sidebar", |core, _| {
        core.sidebar.open.then_some(())
    });

    // Editing a required module reloads the config.
    assert!(h.write_config_file("lua/theme_local.lua", "return { name = 'rose-pine' }\n"));
    h.wait_until("the module's new theme", |core, _| {
        (core.theme().name == "rose-pine").then_some(())
    });
    assert_eq!(
        h.core().toast.as_ref().map(|t| t.title.as_str()),
        Some("Config reloaded")
    );

    // A module is watched from the reload that first requires it.
    assert!(
        !h.write_config_file("lua/font.lua", "return { size = 15 }\n"),
        "nothing requires it yet"
    );
    let with_font = config.replace("theme = theme,", "theme = theme, font = require('font'),");
    assert!(h.write_config_file("config.lua", &with_font));
    assert_eq!(h.core().config.font.size, 15.0);
    assert!(h.watched_config_files().contains(&dir.join("lua/font.lua")));
    assert!(h.write_config_file("lua/font.lua", "return { size = 16 }\n"));
    assert_eq!(h.core().config.font.size, 16.0);

    // A broken module leaves the working config in place and says where the error is; fixing
    // the file loads it again.
    assert!(h.write_config_file("lua/theme_local.lua", "return { name = \n"));
    let toast = h.wait_until("the config error toast", |core, _| {
        let toast = core.toast.as_ref()?;
        (toast.title == "Config error").then(|| toast.body.clone())
    });
    assert!(toast.starts_with("lua/theme_local.lua:"), "{toast}");
    assert_eq!(h.core().theme().name, "rose-pine");
    assert!(h.write_config_file(
        "lua/theme_local.lua",
        "return { name = 'kanagawa-dragon' }\n"
    ));
    assert_eq!(h.core().theme().name, "kanagawa-dragon");

    // So does a module that is required before it exists, once it is created.
    let with_flash =
        with_font.replace("theme = theme,", "theme = theme, flash = require('flash'),");
    assert!(h.write_config_file("config.lua", &with_flash));
    let toast = h.wait_until("the missing-module toast", |core, _| {
        let toast = core.toast.as_ref()?;
        (toast.title == "Config error").then(|| toast.body.clone())
    });
    assert!(toast.contains("module `flash` not found"), "{toast}");
    assert!(h.write_config_file("lua/flash.lua", "return { scope = 'pane' }\n"));
    assert_eq!(h.core().config.flash.scope, iskra_config::FlashScope::Pane);
}

#[test]
fn a_lua_config_reaches_the_server_through_the_gui() {
    let mut h = Harness::start_with_lua_config(
        "a_lua_config_reaches_the_server_through_the_gui",
        "return { theme = { name = 'nord' }, terminal = { scrollback_lines = 0 } }\n",
        &[],
    );
    let pane = h.core().focused_pane.expect("attached");
    let bg = |name: &str| {
        let theme = iskra_config::ThemePalette::by_name(name).expect("built-in theme");
        iskra_vt::Rgb::new(theme.background.r, theme.background.g, theme.background.b)
    };
    // The server never reads a config.lua, yet its frames have the file's colors...
    h.wait_until("the server's frames in nord", |core, _| {
        (core.frames.get(&pane)?.default_bg == bg("nord")).then_some(())
    });
    // ...and the session's first pane was made with its scrollback: none.
    h.type_text("seq 1 300\n");
    h.wait_line("300");
    let (total, rows) = h.wait_until("the pane's scrollbar", |core, _| {
        let scrollbar = core.pane_scrollbars.get(&pane)?;
        Some((scrollbar.total, core.frames.get(&pane)?.rows))
    });
    assert_eq!(total, u64::from(rows), "no scrollback kept");

    // A reload sends the changed settings.
    assert!(h.write_config_file(
        "config.lua",
        "return { theme = { name = 'rose-pine' }, terminal = { scrollback_lines = 0 } }\n",
    ));
    h.wait_until("the server's frames in rose-pine", |core, _| {
        (core.frames.get(&pane)?.default_bg == bg("rose-pine")).then_some(())
    });

    // `iskra reload-config` evaluates the file itself and has the server announce it: this
    // window reloads its own config then.
    let config_path = h.core().config_path.clone();
    std::fs::write(
        &config_path,
        "return { theme = { name = 'rose-pine' }, font = { size = 18 } }\n",
    )
    .expect("edit config.lua");
    let loaded = iskra_lua::load_config_file(&config_path).expect("load config.lua");
    let reply = h.cli_request(&ClientMsg::ApplyServerConfig {
        config: loaded.config.server_settings().to_wire(),
        announce: true,
    });
    assert_eq!(reply, ServerMsg::Ok);
    h.wait_until("the window to reload its config", |core, _| {
        (core.config.font.size == 18.0).then_some(())
    });
}

/// The ids in a toast body like `agent=4 review=5`, by name.
fn ids_in(body: &str) -> std::collections::HashMap<String, PaneId> {
    body.split_whitespace()
        .filter_map(|pair| {
            let (name, id) = pair.split_once('=')?;
            Some((name.to_string(), PaneId(id.parse().ok()?)))
        })
        .collect()
}

/// Wait for a toast titled `title`, and return its body.
/// Wait for a `title` toast whose body says `needle`.
fn wait_toast_saying(h: &mut Harness, title: &str, needle: &str) {
    h.wait_until(
        &format!("a {title:?} toast saying {needle:?}"),
        |core, _| {
            let toast = core.toast.as_ref()?;
            (toast.title == title && toast.body.contains(needle)).then_some(())
        },
    );
}

fn wait_toast_body(h: &mut Harness, title: &str) -> String {
    h.wait_until(&format!("a {title:?} toast"), |core, _| {
        let toast = core.toast.as_ref()?;
        (toast.title == title).then(|| toast.body.clone())
    })
}

#[test]
fn a_lua_action_builds_a_four_pane_workspace_whose_panes_know_each_other() {
    let config = r#"
local iskra = require("iskra")
local ws -- the panes of the last workspace, for the action that reports on it

iskra.action("agent-workspace", {
  title = "Workspace: Agent + Review + Logs",
  run = function(ctx)
    local tab = iskra.new_tab({ name = "agents", cwd = ctx.cwd })
    local agent = tab.pane
    local review = agent:split("horizontal", {
      cmd = { "sh", "-c", "echo review-of=$AGENT_PANE; exec cat" },
      env = { AGENT_PANE = agent.id },
    })
    local logs = review:split("vertical", {
      ratio = 0.6,
      cmd = { "sh", "-c", "echo logs-for=$AGENT_PANE,$REVIEW_PANE; exec cat" },
      env = { AGENT_PANE = agent.id, REVIEW_PANE = review.id },
    })
    local shell = agent:split("vertical", { ratio = 0.7 })
    review:send("ping\n")
    agent:focus()
    ws = { agent = agent, review = review, logs = logs, shell = shell }
    iskra.window.toast("Workspace ready", string.format(
      "agent=%d review=%d logs=%d shell=%d", agent.id, review.id, logs.id, shell.id))
  end,
})

iskra.action("report", function()
  iskra.window.toast("Review pane", ws.review:capture({ lines = 5 }))
end)

return { keys = { leader_bindings = { W = "lua:agent-workspace", R = "lua:report" } } }
"#;
    let mut h = Harness::start_with_lua_config(
        "a_lua_action_builds_a_four_pane_workspace_whose_panes_know_each_other",
        config,
        &[],
    );
    let first = h.core().focused_pane.expect("attached");
    h.key("ctrl+b");
    h.key("W");
    let ids = ids_in(&wait_toast_body(&mut h, "Workspace ready"));
    let (agent, review, logs, shell) = (ids["agent"], ids["review"], ids["logs"], ids["shell"]);

    // One new tab holds the four panes, and the first pane, its agent, has the focus.
    h.wait_until("the workspace tab with four panes", |core, _| {
        let layout = core.layout.as_ref()?;
        let tab = layout.tabs.iter().find(|t| t.id == layout.active_tab)?;
        let mut shown: Vec<u64> = layout.panes.iter().map(|p| p.pane.0).collect();
        shown.sort_unstable();
        let mut want = vec![agent.0, review.0, logs.0, shell.0];
        want.sort_unstable();
        (tab.name == "agents" && shown == want && core.focused_pane == Some(agent)).then_some(())
    });
    assert!(!ids.values().any(|&p| p == first), "all four are new panes");

    // Each program was started knowing its siblings' ids.
    h.wait_pane(review, "the review pane's env", |text| {
        text.contains(&format!("review-of={}", agent.0))
    });
    h.wait_pane(logs, "the logs pane's env", |text| {
        text.contains(&format!("logs-for={},{}", agent.0, review.0))
    });
    // What the action sent reached the review pane's `cat` (echoed, then printed back).
    h.wait_pane(review, "the text sent to the review pane", |text| {
        text.lines().filter(|l| l.trim() == "ping").count() == 2
    });

    // A second action reads that pane through the handle the first one kept.
    h.key("ctrl+b");
    h.key("R");
    let captured = wait_toast_body(&mut h, "Review pane");
    assert!(
        captured.contains(&format!("review-of={}", agent.0)) && captured.contains("ping"),
        "{captured}"
    );
}

#[test]
fn a_lua_action_from_the_palette_asks_for_a_name_and_opens_that_tab() {
    let config = r#"
local iskra = require("iskra")
iskra.action("named-tab", {
  title = "Tab: Open a Named Tab",
  run = function(ctx)
    local name = iskra.ui.input({ prompt = "Tab name", default = "work", required = true })
    if not name then
      iskra.window.toast("No tab", "cancelled")
      return
    end
    iskra.new_tab({ name = name, cwd = ctx.cwd })
  end,
})
return {}
"#;
    let mut h = Harness::start_with_lua_config(
        "a_lua_action_from_the_palette_asks_for_a_name_and_opens_that_tab",
        config,
        &[],
    );
    h.wait_prompt();
    let lua_prompt = |core: &super::AppCore| {
        matches!(
            core.modal.as_ref().map(|m| &m.origin),
            Some(ModalOrigin::Lua(_))
        )
    };

    run_from_palette(&mut h, "named tab", "Tab: Open a Named Tab");
    h.wait_until("the action's prompt", |core, _| {
        lua_prompt(core).then_some(())
    });
    h.key("ctrl+u");
    h.type_text("api-review");
    h.key("enter");
    h.wait_until("the tab named as typed", |core, _| {
        let layout = core.layout.as_ref()?;
        let tab = layout.tabs.iter().find(|t| t.id == layout.active_tab)?;
        (tab.name == "api-review" && layout.tabs.len() == 2).then_some(())
    });
    assert!(h.core().modal.is_none());

    // Escape answers nil: the action ends without a tab.
    run_from_palette(&mut h, "named tab", "Tab: Open a Named Tab");
    h.wait_until("the action's prompt again", |core, _| {
        lua_prompt(core).then_some(())
    });
    h.key("escape");
    assert_eq!(wait_toast_body(&mut h, "No tab"), "cancelled");
    assert_eq!(h.core().layout.as_ref().map(|l| l.tabs.len()), Some(2));
    assert_eq!(h.core().lua.as_ref().map(|lua| lua.waiting()), Some(0));

    // A prompt from `iskra input` takes the action's place, which reads nil, never hangs.
    run_from_palette(&mut h, "named tab", "Tab: Open a Named Tab");
    h.wait_until("the action's prompt a third time", |core, _| {
        lua_prompt(core).then_some(())
    });
    let mut cli = h.cli_send(&ClientMsg::RequestUiPrompt {
        session: None,
        prompt: WireUiPromptKind::Input {
            title: "From the CLI".to_string(),
            placeholder: None,
            initial_value: String::new(),
            confirm_label: None,
            password: false,
            required: false,
        },
    });
    h.wait_until("the CLI's prompt in its place", |core, _| {
        matches!(
            core.modal.as_ref().map(|m| &m.origin),
            Some(ModalOrigin::Remote(_))
        )
        .then_some(())
    });
    h.wait_until("the action to end", |core, _| {
        (core.lua.as_ref()?.waiting() == 0 && core.lua_prompts.is_empty()).then_some(())
    });
    h.key("escape");
    assert!(matches!(
        Harness::cli_reply(&mut cli),
        ServerMsg::UiPromptResponse {
            result: WireUiPromptResult::Cancelled { .. },
            ..
        }
    ));
    assert_eq!(h.core().layout.as_ref().map(|l| l.tabs.len()), Some(2));
}

#[test]
fn a_lua_action_recolors_the_window_until_reset_or_reload() {
    let config = r##"
local iskra = require("iskra")
iskra.action("alert", function()
  iskra.window.set_chrome({ active_border = "#ff0055" })
  iskra.window.set_theme("nord")
end)
iskra.action("calm", function()
  iskra.window.reset_chrome()
  iskra.window.reset_theme()
end)
return { keys = { leader_bindings = { a = "lua:alert", z = "lua:calm" } } }
"##;
    let mut h = Harness::start_with_lua_config(
        "a_lua_action_recolors_the_window_until_reset_or_reload",
        config,
        &[],
    );
    let pane = h.core().focused_pane.expect("attached");
    let config_border = h.core().chrome_colors.active_border;
    let bg = |name: &str| {
        let theme = iskra_config::ThemePalette::by_name(name).expect("built-in theme");
        iskra_vt::Rgb::new(theme.background.r, theme.background.g, theme.background.b)
    };
    let alert_border = |core: &super::AppCore| {
        let red = iskra_config::ChromeOverrides {
            active_border: Some(iskra_proto::WireRgb {
                r: 0xff,
                g: 0x00,
                b: 0x55,
            }),
            ..Default::default()
        };
        core.theme().derive_chrome(&red).active_border
    };

    h.key("ctrl+b");
    h.key("a");
    h.wait_until("the alert border", |core, _| {
        (core.chrome_colors.active_border == alert_border(core)).then_some(())
    });
    assert_ne!(h.core().chrome_colors.active_border, config_border);
    assert_eq!(h.core().theme().name, "nord");
    // The theme reaches the daemon too: the pane's own colors change.
    h.wait_until("the pane in nord", |core, _| {
        (core.frames.get(&pane)?.default_bg == bg("nord")).then_some(())
    });

    h.key("ctrl+b");
    h.key("z");
    h.wait_until("the config's colors back", |core, _| {
        (core.chrome_colors.active_border == config_border && core.theme().name == "kanagawa")
            .then_some(())
    });
    h.wait_until("the pane in kanagawa", |core, _| {
        (core.frames.get(&pane)?.default_bg == bg("kanagawa")).then_some(())
    });

    // A reload drops what actions changed.
    h.key("ctrl+b");
    h.key("a");
    h.wait_until("the alert border again", |core, _| {
        (core.chrome_colors.active_border == alert_border(core)).then_some(())
    });
    assert!(h.write_config_file("config.lua", config));
    assert_eq!(h.core().chrome_colors.active_border, config_border);
    assert_eq!(h.core().theme().name, "kanagawa");
}

#[test]
fn a_failing_or_endless_lua_action_is_reported_and_the_window_carries_on() {
    let config = r#"
local iskra = require("iskra")
iskra.action("broken", function(ctx)
  local missing = nil
  return missing.field
end)
iskra.action("spin", function()
  while true do pcall(function() while true do end end) end
end)
return { keys = { leader_bindings = { b = "lua:broken", s = "lua:spin" } } }
"#;
    let mut h = Harness::start_with_lua_config(
        "a_failing_or_endless_lua_action_is_reported_and_the_window_carries_on",
        config,
        &[],
    );
    h.key("ctrl+b");
    h.key("b");
    let error = wait_toast_body(&mut h, "Lua error");
    assert!(
        error.starts_with("config.lua:5: attempt to index"),
        "{error}"
    );

    h.key("ctrl+b");
    h.key("s");
    let error = h.wait_until("the endless loop's error", |core, _| {
        let toast = core.toast.as_ref()?;
        (toast.title == "Lua error" && toast.body.contains("ran too long"))
            .then(|| toast.body.clone())
    });
    assert!(error.starts_with("config.lua:8:"), "{error}");
    assert_eq!(h.core().lua.as_ref().map(|lua| lua.waiting()), Some(0));

    // The keyboard still reaches the shell.
    h.type_text("echo still-typing\n");
    h.wait_line("still-typing");
}

#[test]
fn a_lua_action_reload_stops_stale_commands_and_handles_replaced_prompts() {
    let config = r##"
local iskra = require("iskra")
iskra.action("reload-then-tint", function()
  iskra.action_run("reload_config")
  iskra.window.set_chrome({ active_border = "#ff0055" })
  iskra.window.set_theme("nord")
end)
iskra.action("prompt-then-fallback", function()
  local answer = iskra.ui.input({ prompt = "First" })
  if not answer then
    local fallback = iskra.ui.input({ prompt = "Fallback" })
    if not fallback then
      iskra.window.toast("Fallback", "cancelled")
    end
  end
end)
return { keys = { leader_bindings = { x = "lua:reload-then-tint", p = "lua:prompt-then-fallback" } } }
"##;
    let mut h = Harness::start_with_lua_config(
        "a_lua_action_reload_stops_stale_commands_and_handles_replaced_prompts",
        config,
        &[],
    );
    let config_border = h.core().chrome_colors.active_border;

    // Commands queued after `reload_config` in the same step do not overwrite the reloaded config.
    h.key("ctrl+b");
    h.key("x");
    h.wait_until("config reloaded toast", |core, _| {
        (core.toast.as_ref()?.title == "Config reloaded").then_some(())
    });
    assert_eq!(h.core().chrome_colors.active_border, config_border);
    assert_eq!(h.core().theme().name, "kanagawa");

    // A Lua prompt that is replaced answers nil. The one its action asks next waits for the
    // prompt that took its place.
    h.key("ctrl+b");
    h.key("p");
    h.wait_until("first Lua prompt", |core, _| {
        matches!(
            core.modal.as_ref().map(|m| &m.origin),
            Some(ModalOrigin::Lua(_))
        )
        .then_some(())
    });
    let mut cli = h.cli_send(&ClientMsg::RequestUiPrompt {
        session: None,
        prompt: WireUiPromptKind::Input {
            title: "From CLI".to_string(),
            placeholder: None,
            initial_value: String::new(),
            confirm_label: None,
            password: false,
            required: false,
        },
    });
    let title = |core: &super::AppCore| match &core.modal.as_ref()?.kind {
        ModalKind::Input(input) => Some(input.title.clone()),
        ModalKind::Pick(_) | ModalKind::History(_) => None,
    };
    h.wait_until("the CLI prompt, with the fallback behind it", |core, _| {
        (title(core)? == "From CLI" && core.lua_prompts.len() == 1).then_some(())
    });
    h.type_text("mine\n");
    assert!(matches!(
        Harness::cli_reply(&mut cli),
        ServerMsg::UiPromptResponse {
            result: WireUiPromptResult::Submitted { .. },
            ..
        }
    ));
    h.wait_until("the fallback prompt", |core, _| {
        (title(core)? == "Fallback").then_some(())
    });
    h.key("escape");
    assert_eq!(wait_toast_body(&mut h, "Fallback"), "cancelled");
    assert!(h.core().modal.is_none());
    assert_eq!(h.core().lua.as_ref().map(|lua| lua.waiting()), Some(0));
}

#[test]
fn lua_on_status_changed_tints_chrome_and_session_attached_fires() {
    let config = r##"
local iskra = require("iskra")
iskra.on("session.attached", function(ev)
  iskra.window.toast("Attached", ev.session_name)
end)
iskra.on("status.changed", function(ev)
  if ev.session ~= iskra.window.session_id() then return end
  if ev.state == "waiting" then
    iskra.window.set_chrome({ active_border = "#e0af68" })
  elseif ev.state == "working" or ev.state == "done" then
    iskra.window.reset_chrome()
  end
end)
return {}
"##;
    let mut h = Harness::start_with_lua_config(
        "lua_on_status_changed_tints_chrome_and_session_attached_fires",
        config,
        &[],
    );
    assert_eq!(wait_toast_body(&mut h, "Attached"), "main");
    let config_border = h.core().chrome_colors.active_border;
    let amber_border = {
        let amber = iskra_config::ChromeOverrides {
            active_border: Some(iskra_proto::WireRgb {
                r: 0xe0,
                g: 0xaf,
                b: 0x68,
            }),
            ..Default::default()
        };
        h.core().theme().derive_chrome(&amber).active_border
    };

    h.wait_prompt();
    h.type_text("printf '\\033]7501;state=blocked:kind=permission:app=claude-code\\033\\\\'\n");
    h.wait_until("active border turns amber on waiting", |core, _| {
        (core.chrome_colors.active_border == amber_border).then_some(())
    });

    h.type_text("printf '\\033]7501;state=working:app=claude-code\\033\\\\'\n");
    h.wait_until("active border resets on working", |core, _| {
        (core.chrome_colors.active_border == config_border).then_some(())
    });
}

#[test]
fn a_reload_of_the_config_lets_lua_handlers_set_the_session_theme_again() {
    let config = |size: u32| {
        format!(
            r#"
local iskra = require("iskra")
iskra.on("session.attached", function() iskra.window.toast("Attached") end)
iskra.on({{ "session.attached", "window.reloaded" }}, function(ev)
  if ev.session_name == "main" then
    iskra.window.set_theme("nord", {{ scope = "session" }})
  end
end)
return {{ theme = {{ name = "kanagawa" }}, font = {{ size = {size} }} }}
"#
        )
    };
    let mut h = Harness::start_with_lua_config(
        "a_reload_of_the_config_lets_lua_handlers_set_the_session_theme_again",
        &config(13),
        &[],
    );
    let nord = {
        let c = iskra_config::ThemePalette::by_name("nord").expect("built-in theme");
        iskra_vt::Rgb::new(c.background.r, c.background.g, c.background.b)
    };
    let in_nord = |core: &super::AppCore, size: f32| {
        let pane = core.focused_pane?;
        (core.config.font.size == size
            && core.theme().name == "nord"
            && core.frames.get(&pane)?.default_bg == nord)
            .then_some(())
    };
    h.wait_until("the theme of the session", |core, _| in_nord(core, 13.0));
    h.wait_prompt();
    assert!(h.write_config_file("config.lua", &config(14)));
    h.wait_until("the theme after the reload", |core, _| in_nord(core, 14.0));
    // The colors of the reload are behind what this prints.
    h.type_text("echo after\n");
    h.wait_line("after");
    h.wait_until("the theme still there", |core, _| in_nord(core, 14.0));
    // The window attached once.
    let toast = h.core().toast.as_ref().map(|t| t.title.as_str());
    assert_eq!(toast, Some("Config reloaded"));
}

#[test]
fn lua_no_handlers_keeps_baseline_event_subscription() {
    let h = Harness::start_with_lua_config(
        "lua_no_handlers_keeps_baseline_event_subscription",
        "return { font = { size = 13 } }\n",
        &[],
    );
    assert!(
        h.core().lua.is_none(),
        "no persistent Lua state without actions or handlers"
    );
    assert_eq!(
        h.core().servers.home().expect("home server").event_filters,
        vec![
            "inbox".to_string(),
            "mail".to_string(),
            "pane.exited".to_string(),
            "status.changed".to_string(),
            "status.stalled".to_string(),
        ]
    );
}

#[test]
fn lua_event_storm_is_bounded_without_hanging() {
    let config = r#"
local iskra = require("iskra")
iskra.on("tab.renamed", function(ev)
  local tabs = iskra.overview()[1].tabs
  for _, t in ipairs(tabs) do
    if t.id == ev.tab then
      t:rename("storm-" .. tostring(ev.seq))
    end
  end
end)
return {}
"#;
    let mut h =
        Harness::start_with_lua_config("lua_event_storm_is_bounded_without_hanging", config, &[]);
    h.wait_prompt();
    let tab = h.core().layout.as_ref().expect("layout").active_tab;
    assert_eq!(
        h.cli_request(&ClientMsg::RenameTab {
            tab,
            name: "kick".to_string(),
        }),
        ServerMsg::Ok
    );
    h.wait_until("storm guardrail toast", |core, _| {
        (core.toast.as_ref()?.title == "Lua events busy").then_some(())
    });
    // The window stays responsive to normal keyboard input.
    h.type_text("echo after-storm\n");
    h.wait_line("after-storm");
}

#[test]
fn lua_session_theme_override_transitions_to_global_and_resets() {
    let config = r#"
local iskra = require("iskra")
iskra.action("sess-nord", function()
  iskra.window.set_theme("nord", { scope = "session" })
end)
iskra.action("global-gruvbox", function()
  iskra.window.set_theme("gruvbox")
end)
iskra.action("reset", function()
  iskra.window.reset_theme()
end)
return {
  theme = { name = "kanagawa" },
  keys = { leader_bindings = { s = "lua:sess-nord", g = "lua:global-gruvbox", r = "lua:reset" } },
}
"#;
    let mut h = Harness::start_with_lua_config(
        "lua_session_theme_override_transitions_to_global_and_resets",
        config,
        &[],
    );
    h.wait_prompt();
    let pane = h.core().focused_pane.expect("focused pane");
    let bg = |name: &str| {
        let c = iskra_config::theme_file::resolve_theme(name)
            .unwrap()
            .background;
        iskra_vt::Rgb {
            r: c.r,
            g: c.g,
            b: c.b,
        }
    };

    h.key("ctrl+b");
    h.key("s");
    h.wait_until("session override sets pane to nord", |core, _| {
        (core.frames.get(&pane)?.default_bg == bg("nord")).then_some(())
    });

    // Switching from a session-scoped theme to a global theme clears the session override first,
    // so the pane updates to gruvbox rather than staying stuck on nord.
    h.key("ctrl+b");
    h.key("g");
    h.wait_until("global theme replaces session override", |core, _| {
        (core.frames.get(&pane)?.default_bg == bg("gruvbox")).then_some(())
    });

    // Session override followed by reset_theme restores the config's kanagawa palette.
    h.key("ctrl+b");
    h.key("s");
    h.wait_until("session override sets pane to nord again", |core, _| {
        (core.frames.get(&pane)?.default_bg == bg("nord")).then_some(())
    });
    h.key("ctrl+b");
    h.key("r");
    h.wait_until("reset restores kanagawa", |core, _| {
        (core.frames.get(&pane)?.default_bg == bg("kanagawa")).then_some(())
    });
}

#[test]
fn a_held_key_does_its_work_once_and_reaches_nothing_it_opened_or_uncovered() {
    let mut h =
        Harness::start("a_held_key_does_its_work_once_and_reaches_nothing_it_opened_or_uncovered");
    h.wait_prompt();
    let query = |core: &super::AppCore| match &core.modal.as_ref()?.kind {
        ModalKind::Pick(pick) => Some(pick.field.value.clone()),
        ModalKind::Input(_) | ModalKind::History(_) => None,
    };

    // The key that opens a dialog is not typed into it, and one pressed there repeats as usual.
    h.key("ctrl+b");
    h.hold_key(":");
    assert_eq!(query(h.core()).as_deref(), Some(""));
    h.hold_key(":");
    assert_eq!(query(h.core()).as_deref(), Some(":::::"));
    h.key("escape");

    // A half-written command stays that way: neither the Enter that picks an entry of the palette
    // nor the `q` that leaves copy mode goes on into the shell.
    h.type_text("echo not-run");
    h.key("ctrl+b");
    h.key(":");
    h.type_text("toggle sidebar");
    h.hold_key("enter");
    assert!(h.core().modal.is_none() && h.core().sidebar.open);
    h.key("ctrl+b");
    h.key("[");
    h.wait_until("copy mode", |core, _| core.copy_mode.as_ref().map(|_| ()));
    h.hold_key("q");
    assert!(h.core().copy_mode.is_none());
    h.type_text("-yet\n");
    h.wait_line("not-run-yet");
}

#[test]
fn a_paste_into_the_open_search_is_searched_for_and_not_run() {
    let mut h = Harness::start("a_paste_into_the_open_search_is_searched_for_and_not_run");
    h.wait_prompt();
    h.type_text("echo need''le\n");
    h.wait_line("needle");
    h.copy_elsewhere(crate::pasted::Pasted::Text(
        "eedle\necho was-run\n".to_string(),
    ));
    h.key("ctrl+shift+f");
    h.type_text("n");
    h.key("ctrl+shift+v");
    h.wait_until("the match", |core, _| {
        let search = &core.copy_mode.as_ref()?.search;
        (search.editing && search.query == "needle" && search.matches.len() == 1).then_some(())
    });
    h.key("escape");
    h.type_text("echo the-end\n");
    h.wait_line("the-end");
    assert!(!h.screen().contains("was-run"));
}

#[test]
fn a_search_begun_in_copy_mode_starts_at_the_cursor() {
    let mut h = Harness::start("a_search_begun_in_copy_mode_starts_at_the_cursor");
    h.wait_prompt();
    h.type_text("printf '%s\\n' 1needle filler 2needle between 3needle end''ed\n");
    h.wait_line("ended");
    h.key("ctrl+shift+x");
    let cursor = |core: &super::AppCore| core.copy_mode.as_ref().map(|cm| cm.cursor.0);
    let prompt = h.wait_until("copy mode", |core, _| cursor(core));
    // The line between the second and the third.
    h.type_text("kkk/needle");
    h.wait_until("the next match", |core, _| {
        (cursor(core)? == prompt - 2).then_some(())
    });
    h.key("enter");
    h.type_text("k?needle");
    h.wait_until("the match before", |core, _| {
        (cursor(core)? == prompt - 4).then_some(())
    });
}

#[test]
fn a_search_finds_the_newest_match_and_goes_through_the_others() {
    let mut h = Harness::start("a_search_finds_the_newest_match_and_goes_through_the_others");
    h.wait_prompt();
    h.type_text("i=0; while [ $i -lt 200 ]; do i=$((i+1)); echo nee''dle $i; done; echo d''one\n");
    h.wait_line("done");
    h.key("ctrl+shift+f");
    h.type_text("needle");
    // The line under the cursor, once the view is there.
    let on_match = |h: &mut Harness, line: &str| {
        h.wait_until(line, |core, _| {
            let copy_mode = core.copy_mode.as_ref()?;
            let frame = core.frames.get(&copy_mode.pane)?;
            let sb = core.pane_scrollbar(copy_mode.pane, frame);
            let (row, _) = copy_mode.visible_cursor(frame, sb)?;
            let text: String = (0..frame.cols)
                .filter_map(|col| Some(frame.cell(row, col)?.text.as_str().to_string()))
                .collect();
            (text.trim_end() == line).then_some(())
        });
    };
    on_match(&mut h, "needle 200");
    let found = |h: &Harness| h.core().copy_mode.as_ref().map(|c| c.search.matches.len());
    assert_eq!(found(&h), Some(200));
    h.key("enter");
    // On in the direction of the search, back again, and round from one end to the other.
    h.type_text("nn");
    on_match(&mut h, "needle 198");
    h.type_text("NN");
    on_match(&mut h, "needle 200");
    h.type_text("N");
    on_match(&mut h, "needle 1");
    h.type_text("n");
    on_match(&mut h, "needle 200");
}

#[test]
fn a_pane_is_swapped_with_the_one_whose_label_is_pressed_or_clicked() {
    let mut h = Harness::start("a_pane_is_swapped_with_the_one_whose_label_is_pressed_or_clicked");
    let (left, middle) = split_in_two(&mut h);
    h.key("ctrl+b");
    h.key("%");
    let right = h.wait_until("a third pane with focus", |core, _| {
        let layout = core.layout.as_ref()?;
        let focused = core.focused_pane?;
        (layout.panes.len() == 3 && focused != middle).then_some(focused)
    });
    let order = |core: &super::AppCore| {
        let mut panes = core.layout.as_ref()?.panes.clone();
        panes.sort_by_key(|p| p.area.x);
        Some(panes.iter().map(|p| p.pane).collect::<Vec<_>>())
    };
    let label = |h: &mut Harness, pane: PaneId| {
        h.key("ctrl+b");
        h.key("S");
        h.wait_until("the labels", |core, _| {
            core.pane_pick.as_ref()?.label_for(pane)
        })
    };
    assert_eq!(order(h.core()), Some(vec![left, middle, right]));

    // With Alt it is no label, and any other key ends the pick too.
    let key = label(&mut h, left);
    h.key(&format!("alt+{key}"));
    assert!(h.core().pane_pick.is_none());

    let key = label(&mut h, left);
    h.type_in_program(&key.to_string());
    h.wait_until("the outer panes swapped", |core, _| {
        (order(core)? == [right, middle, left]).then_some(())
    });
    assert_eq!(h.core().focused_pane, Some(right));

    label(&mut h, middle);
    let (x, y, _, _) = h
        .core()
        .pane_origin_and_size(middle)
        .expect("the middle pane");
    h.click_scene_px(x + 5.0, y + 5.0);
    h.wait_until("the first two swapped", |core, _| {
        (order(core)? == [middle, right, left]).then_some(())
    });
    assert_eq!(h.core().focused_pane, Some(right));
}

#[test]
fn panes_can_be_dragged_to_swap_split_and_dock_in_swap_mode() {
    let mut h = Harness::start("panes_can_be_dragged_to_swap_split_and_dock_in_swap_mode");
    let (a, b) = split_in_two(&mut h);

    let area_of = |core: &super::AppCore, pane: PaneId| -> crate::pane_geom::Area {
        let geom = core.pane_geom().expect("pane geom");
        let p = core
            .layout
            .as_ref()
            .expect("layout")
            .panes
            .iter()
            .find(|p| p.pane == pane)
            .expect("pane placement");
        geom.area(p)
    };
    let center = |r: crate::pane_geom::Area| (r.x + r.w * 0.5, r.y + r.h * 0.5);

    // 1. With 2 panes, Ctrl+b S opens the picker (so drag-docking works) and Enter swaps them.
    h.key("ctrl+b");
    h.key("S");
    h.wait_until("two-pane picker open", |core, _| {
        core.pane_pick.as_ref().map(|_| ())
    });
    let a_before = area_of(h.core(), a);
    let b_before = area_of(h.core(), b);
    assert!(a_before.x < b_before.x);

    h.key("enter");
    h.wait_until("Enter swapped the two panes", |core, _| {
        let ra = area_of(core, a);
        let rb = area_of(core, b);
        (rb.x < ra.x && core.pane_pick.is_none()).then_some(())
    });

    // 2. Drag the right pane (`a`) onto the bottom edge of the left pane (`b`) to reorient `b / a`.
    h.key("ctrl+b");
    h.key("S");
    h.wait_until("picker reopened", |core, _| {
        core.pane_pick.as_ref().map(|_| ())
    });
    let ra = area_of(h.core(), a);
    let rb = area_of(h.core(), b);
    let effects_before = h.effects().len();
    h.drag_scene_px(center(ra), (rb.x + rb.w * 0.5, rb.y + rb.h - 10.0));
    let drag_cursors: Vec<CursorIcon> = h.effects()[effects_before..]
        .iter()
        .filter_map(|e| match e {
            PlatformEffect::SetCursor(icon) => Some(*icon),
            _ => None,
        })
        .collect();
    assert!(
        drag_cursors.contains(&CursorIcon::Grab) && drag_cursors.contains(&CursorIcon::Grabbing),
        "expected Grab and Grabbing cursors during drag, got {drag_cursors:?}"
    );
    assert_eq!(drag_cursors.last().copied(), Some(CursorIcon::Text));
    h.wait_until("reoriented into top/bottom split", |core, _| {
        let ra = area_of(core, a);
        let rb = area_of(core, b);
        (core.pane_pick.is_none()
            && (ra.x - rb.x).abs() < 2.0
            && (ra.w - rb.w).abs() < 2.0
            && rb.y < ra.y)
            .then_some(())
    });

    // 3. Split a 3rd pane (`c`) below `a`, so we have 3 stacked panes (`b / a / c`),
    // then drag a non-focused pane (`b`) onto the center of `a` to swap them.
    h.key("ctrl+b");
    h.key("\"");
    let c = h.wait_until("third pane created", |core, _| {
        let layout = core.layout.as_ref()?;
        let focused = core.focused_pane?;
        (layout.panes.len() == 3 && focused != a && focused != b).then_some(focused)
    });
    assert_eq!(h.core().focused_pane, Some(c));

    h.key("ctrl+b");
    h.key("S");
    h.wait_until("picker open with 3 panes", |core, _| {
        core.pane_pick.as_ref().map(|_| ())
    });
    let rb = area_of(h.core(), b);
    let ra = area_of(h.core(), a);
    assert!(rb.y < ra.y);
    h.drag_scene_px(center(rb), center(ra));
    h.wait_until(
        "center drag swapped non-focused panes b and a",
        |core, _| {
            let ra = area_of(core, a);
            let rb = area_of(core, b);
            (core.pane_pick.is_none() && ra.y < rb.y).then_some(())
        },
    );

    // 4. Drag `c` to the outer left edge of the tab so it spans the full height on the left.
    h.key("ctrl+b");
    h.key("S");
    h.wait_until("picker open for edge dock", |core, _| {
        core.pane_pick.as_ref().map(|_| ())
    });
    let rc = area_of(h.core(), c);
    let ra = area_of(h.core(), a);
    h.drag_scene_px(center(rc), (ra.x + 4.0, ra.y + ra.h * 0.5));
    h.wait_until("edge drag docked c across full left edge", |core, _| {
        let rc = area_of(core, c);
        let ra = area_of(core, a);
        let rb = area_of(core, b);
        (core.pane_pick.is_none() && rc.x < ra.x && rc.h > ra.h + 10.0 && rc.h > rb.h + 10.0)
            .then_some(())
    });

    // 5. Dragging a pane onto itself cancels without changing layout.
    let before: Vec<_> = h
        .core()
        .layout
        .as_ref()
        .expect("layout")
        .panes
        .iter()
        .map(|p| (p.pane, p.area))
        .collect();
    h.key("ctrl+b");
    h.key("S");
    h.wait_until("picker open for self-drop", |core, _| {
        core.pane_pick.as_ref().map(|_| ())
    });
    let rc = area_of(h.core(), c);
    h.drag_scene_px(center(rc), (rc.x + rc.w * 0.5 + 20.0, rc.y + rc.h * 0.5));
    assert!(h.core().pane_pick.is_none());
    let after: Vec<_> = h
        .core()
        .layout
        .as_ref()
        .expect("layout")
        .panes
        .iter()
        .map(|p| (p.pane, p.area))
        .collect();
    assert_eq!(before, after);
}

#[test]
fn opening_swap_picker_while_holding_mouse_releases_the_button_in_the_program() {
    let mut h = Harness::start(
        "opening_swap_picker_while_holding_mouse_releases_the_button_in_the_program",
    );
    let (_left, _right) = split_in_two(&mut h);
    h.type_text("printf '\\033[?1002h\\033[?1006h'; echo ready; cat -v\n");
    h.wait_line("ready");

    // Press left button inside the mouse-tracking program, then open Ctrl+b S before releasing.
    h.pointer(3, 3, PointerKind::Motion);
    h.pointer(3, 3, PointerKind::Press(PointerButton::Left));
    h.wait_screen("press delivered to program", |s| s.contains("^[[<0;4;4M"));
    assert!(h.core().mouse_captured_pane.is_some());
    assert_ne!(h.core().pointer_buttons_down, 0);

    h.key("ctrl+b");
    h.key("S");
    h.wait_until("picker open", |core, _| core.pane_pick.as_ref().map(|_| ()));
    // `S` is Shift+s, so the SGR release carries Shift (bit 4).
    h.wait_screen("release delivered on picker open", |s| {
        s.contains("^[[<4;4;4m")
    });
    assert!(h.core().mouse_captured_pane.is_none());
    assert_eq!(h.core().pointer_buttons_down, 0);

    // Releasing the button and cancelling leaves no stuck drag on subsequent motion.
    h.pointer(3, 3, PointerKind::Release(PointerButton::Left));
    h.key("escape");
    assert!(h.core().pane_pick.is_none());
    h.pointer(5, 5, PointerKind::Motion);
    h.type_text("end\n");
    h.wait_screen("trailing text", |s| s.contains("end"));
    assert!(!h.screen().contains("^[[<32;"), "{}", h.screen());
}

#[test]
fn a_binding_takes_every_spelling_of_a_key_and_a_misspelled_one_is_reported() {
    let mut h =
        Harness::start("a_binding_takes_every_spelling_of_a_key_and_a_misspelled_one_is_reported");
    h.wait_prompt();
    h.edit_config(
        "[keys.direct]\n\"shift+insert\" = \"command_palette\"\n\
         [keys.leader_bindings]\n\"pageup\" = \"toggle_sidebar\"\n\"ctlr+x\" = \"new_tab\"\n",
    );
    let toast = h.core().toast.as_ref().expect("the reload toast");
    assert_eq!(toast.title, "Config reloaded");
    assert!(toast.body.ends_with("(1 warning)"), "{}", toast.body);

    h.key("shift+insert");
    h.wait_until("the palette", |core, _| core.modal.as_ref().map(|_| ()));
    h.key("escape");
    h.key("ctrl+b");
    h.key("page_up");
    h.wait_until("the sidebar", |core, _| core.sidebar.open.then_some(()));
}

#[test]
fn a_session_theme_colors_the_window_only_while_it_shows_that_session() {
    let config = r#"
local iskra = require("iskra")
iskra.on("session.attached", function(ev)
  if ev.session_name:match("^prod") then
    iskra.window.set_theme("nord", { scope = "session" })
  end
end)
iskra.action("reset", function() iskra.window.reset_theme() end)
iskra.action("tint", function() iskra.window.set_theme("nord", { scope = "session" }) end)
for _, name in ipairs({ "prod-a", "prod-b", "dev" }) do
  iskra.action(name, function() iskra.switch_session(name, { create = true }) end)
end
return {
  theme = { name = "kanagawa" },
  keys = { leader_bindings = {
    a = "lua:prod-a", b = "lua:prod-b", d = "lua:dev", r = "lua:reset", t = "lua:tint",
  } },
}
"#;
    let mut h = Harness::start_with_lua_config(
        "a_session_theme_colors_the_window_only_while_it_shows_that_session",
        config,
        &[],
    );
    h.wait_prompt();
    let bg = |name: &str| {
        let c = iskra_config::ThemePalette::by_name(name)
            .expect("built-in theme")
            .background;
        iskra_vt::Rgb::new(c.r, c.g, c.b)
    };
    let kanagawa_chrome = h.core().chrome_colors;
    // The chrome and the panes show the same theme.
    let goes_to = |h: &mut Harness, key: &str, session: &str, theme: &str| {
        h.key("ctrl+b");
        h.key(key);
        h.wait_until(&format!("{session} in {theme}"), |core, _| {
            let pane = core.focused_pane?;
            (core.session_name == session
                && core.theme().name == theme
                && core.fallback_frame.default_bg == bg(theme)
                && (core.chrome_colors == kanagawa_chrome) == (theme == "kanagawa")
                && core.frames.get(&pane)?.default_bg == bg(theme))
            .then_some(())
        });
    };
    goes_to(&mut h, "a", "prod-a", "nord");
    let prod_a = h.core().focused_pane.expect("prod-a's pane");
    // The colors that pane has now, whatever this window shows.
    let prod_a_bg = |h: &Harness| {
        let mut conn = h.cli_send(&ClientMsg::WatchPane {
            pane: prod_a,
            enabled: true,
        });
        loop {
            if let ServerMsg::FrameUpdate(frame) = Harness::cli_reply(&mut conn) {
                assert_eq!(frame.pane, prod_a);
                let c = frame.default_bg;
                break iskra_vt::Rgb::new(c.r, c.g, c.b);
            }
        }
    };
    goes_to(&mut h, "d", "dev", "kanagawa");
    // A theme for a second session leaves the first one's, which another window may show.
    goes_to(&mut h, "b", "prod-b", "nord");
    assert_eq!(prod_a_bg(&h), bg("nord"));

    // Resetting reaches every session that had one.
    goes_to(&mut h, "d", "dev", "kanagawa");
    h.key("ctrl+b");
    h.key("r");
    // The window asks on its own connection, which the server may read after this one.
    let deadline = Instant::now() + Duration::from_secs(10);
    while prod_a_bg(&h) != bg("kanagawa") {
        assert!(Instant::now() < deadline, "prod-a still has its theme");
    }

    // A session made anew under the name of one that had a theme starts without it.
    h.key("ctrl+b");
    h.key("t");
    h.wait_until("dev in nord", |core, _| {
        (core.frames.get(&core.focused_pane?)?.default_bg == bg("nord")).then_some(())
    });
    goes_to(&mut h, "a", "prod-a", "nord");
    h.cli_request(&ClientMsg::KillSession {
        target: "dev".to_string(),
    });
    goes_to(&mut h, "d", "dev", "kanagawa");
}

#[test]
fn a_window_follows_a_move_between_config_formats() {
    let mut h = Harness::start_with_lua_config(
        "a_window_follows_a_move_between_config_formats",
        "return { font = { size = 14 } }\n",
        &[],
    );
    h.wait_prompt();
    h.search_for_config();
    let lua = h.core().config_path.clone();
    assert!(h.write_config_file("config.toml", "[font]\nsize = 15\n"));
    assert_eq!(h.core().config.font.size, 14.0, "the config.lua wins");

    std::fs::remove_file(&lua).expect("remove config.lua");
    assert_eq!(h.cli_request(&ClientMsg::ReloadConfig), ServerMsg::Ok);
    h.wait_until("the settings of config.toml", |core, _| {
        (core.config.font.size == 15.0).then_some(())
    });

    assert!(h.write_config_file("config.lua", "return { font = { size = 16 } }\n"));
    assert_eq!(h.core().config.font.size, 16.0);
    assert_eq!(h.core().config_path, lua);
}

#[test]
fn a_window_with_a_config_of_its_own_puts_it_back_after_a_reload() {
    let mut h = Harness::start_with_lua_config(
        "a_window_with_a_config_of_its_own_puts_it_back_after_a_reload",
        "return { theme = { name = 'nord' }, font = { size = 14 } }\n",
        &[],
    );
    let bg = |name: &str| {
        let c = iskra_config::ThemePalette::by_name(name)
            .expect("built-in theme")
            .background;
        iskra_vt::Rgb::new(c.r, c.g, c.b)
    };
    h.wait_prompt();

    // `iskra reload-config` in a shell that knows only the default file.
    let other = iskra_config::Config {
        theme: iskra_config::ThemePalette::by_name("rose-pine").expect("built-in theme"),
        ..Default::default()
    };
    let config = other.server_settings().to_wire();
    let config_path = h.core().config_path.clone();
    let edited = "return { theme = { name = 'nord' }, font = { size = 18 } }\n";
    std::fs::write(config_path, edited).expect("edit config.lua");
    let reply = h.cli_request(&ClientMsg::ApplyServerConfig {
        config,
        announce: true,
    });
    assert_eq!(reply, ServerMsg::Ok);
    h.wait_until("the window to reload its config", |core, _| {
        (core.config.font.size == 18.0).then_some(())
    });
    // A pane made after that has the colors the server has now.
    let (_, new) = split_in_two(&mut h);
    assert_eq!(h.core().frames[&new].default_bg, bg("nord"));
}

#[test]
fn reset_theme_undoes_a_session_theme_from_elsewhere() {
    let config = r#"
local iskra = require("iskra")
iskra.action("reset", function() iskra.window.reset_theme() end)
return { theme = { name = "kanagawa" }, keys = { leader_bindings = { r = "lua:reset" } } }
"#;
    let mut h = Harness::start_with_lua_config(
        "reset_theme_undoes_a_session_theme_from_elsewhere",
        config,
        &[],
    );
    h.wait_prompt();
    let theme = |name: &str| iskra_config::ThemePalette::by_name(name).expect("built-in theme");
    let shows = |h: &mut Harness, name: &str| {
        let c = theme(name).background;
        h.wait_until(name, |core, _| {
            let frame = core.frames.get(&core.focused_pane?)?;
            (frame.default_bg == iskra_vt::Rgb::new(c.r, c.g, c.b)).then_some(())
        });
    };
    let reply = h.cli_request(&ClientMsg::SetTheme {
        session: Some("main".to_string()),
        theme: Some(theme("nord").to_wire()),
    });
    assert_eq!(reply, ServerMsg::Ok);
    shows(&mut h, "nord");
    h.key("ctrl+b");
    h.key("r");
    shows(&mut h, "kanagawa");
}

#[test]
fn saving_the_theme_an_action_tried_in_one_session_gives_it_to_the_panes() {
    let config = r#"
local iskra = require("iskra")
iskra.action("try", function() iskra.window.set_theme("nord", { scope = "session" }) end)
return { theme = { name = "kanagawa" }, keys = { leader_bindings = { t = "lua:try" } } }
"#;
    let mut h = Harness::start_with_lua_config(
        "saving_the_theme_an_action_tried_in_one_session_gives_it_to_the_panes",
        config,
        &[],
    );
    h.wait_prompt();
    let pane = h.core().focused_pane.expect("attached");
    let nord = iskra_config::ThemePalette::by_name("nord").expect("built-in theme");
    let nord_bg = iskra_vt::Rgb::new(nord.background.r, nord.background.g, nord.background.b);
    h.key("ctrl+b");
    h.key("t");
    h.wait_until("the session in nord", |core, _| {
        (core.frames.get(&pane)?.default_bg == nord_bg).then_some(())
    });

    assert!(h.write_config_file("config.lua", &config.replace("kanagawa", "nord")));
    assert_eq!(h.core().theme().name, "nord");
    // What the server has once it handled everything the reload sent, not a frame from before.
    h.type_text("echo after-reload\n");
    h.wait_line("after-reload");
    assert_eq!(h.core().frames[&pane].default_bg, nord_bg);
}

#[test]
fn project_sessions_and_new_tab_cwd() {
    use crate::projects::{CreatedProject, ProjectEntry, ProjectList, ProjectWorkerEvent};

    let base = std::env::temp_dir().join(format!("iskra-scenario-projects-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let alpha = base.join("alpha");
    let beta = base.join("beta");
    let other = base.join("worktree-other");
    let gamma = base.join("gamma");
    std::fs::create_dir_all(alpha.join(".git")).unwrap();
    std::fs::create_dir_all(beta.join(".git")).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    let alpha_s = std::fs::canonicalize(&alpha)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let beta_s = std::fs::canonicalize(&beta)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let other_s = std::fs::canonicalize(&other)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let base_s = std::fs::canonicalize(&base)
        .unwrap()
        .to_string_lossy()
        .into_owned();

    let mut h = Harness::start("project_sessions_and_new_tab_cwd");
    h.wait_prompt();

    // 1. `Ctrl+b O` asks the platform to scan configured projects.
    h.key("ctrl+b");
    h.key("O");
    h.wait_until("ListProjects effect queued", |_, effects| {
        effects
            .iter()
            .any(|e| matches!(e, PlatformEffect::ListProjects { .. }))
            .then_some(())
    });

    // 2. Deliver discovered git projects and pick `alpha`.
    let project_list = ProjectList {
        default_dir: Some(base_s.clone()),
        default_dir_display: Some(base_s.clone()),
        sessions: Vec::new(),
        projects: vec![
            ProjectEntry {
                name: "alpha".to_string(),
                path: alpha_s.clone(),
                display_path: alpha_s.clone(),
                session: None,
            },
            ProjectEntry {
                name: "beta".to_string(),
                path: beta_s.clone(),
                display_path: beta_s.clone(),
                session: None,
            },
        ],
        hint: None,
    };
    h.deliver_project_event(ProjectWorkerEvent::Listed(Ok(project_list.clone())));
    assert!(matches!(
        h.core().modal.as_ref().map(|m| &m.origin),
        Some(ModalOrigin::OpenProject { .. })
    ));
    h.type_text("alpha");
    h.key("enter");

    h.wait_until("switched to project session alpha", |core, _| {
        (core.session_name == "alpha" && core.session_cwd.as_deref() == Some(alpha_s.as_str()))
            .then_some(())
    });
    h.wait_prompt();
    h.type_text("pwd\n");
    h.wait_line(&alpha_s);

    // 3. `cd` to another directory (e.g. a worktree) inside tab 1.
    h.type_text(&format!("cd {other_s} && pwd\n"));
    h.wait_line(&other_s);

    // Splitting stays in the focused pane's directory (`other_s`).
    let tab1_pane = h.core().focused_pane.expect("tab1 pane");
    h.key("ctrl+b");
    h.key("%");
    h.wait_until("split created", |core, _| {
        let p = core.focused_pane?;
        (p != tab1_pane).then_some(())
    });
    h.wait_prompt();
    // The split is half the window wide, where the full path wraps onto a second row once the
    // temp dir or the pid in it is long enough, so ask for the directory's name alone.
    h.type_text("basename \"$PWD\"\n");
    h.wait_line("worktree-other");

    // Opening a new tab (`Ctrl+b c`) lands in the session root (`alpha_s`), not `other_s`.
    let split_pane = h.core().focused_pane.expect("split pane");
    h.key("ctrl+b");
    h.key("c");
    h.wait_until("new tab created in session root", |core, _| {
        let p = core.focused_pane?;
        (p != split_pane && core.layout.as_ref()?.tabs.len() == 2).then_some(())
    });
    h.wait_prompt();
    h.type_text("pwd\n");
    h.wait_line(&alpha_s);

    // 4. Create a brand-new project `gamma` directly from the project picker.
    h.key("ctrl+b");
    h.key("O");
    h.deliver_project_event(ProjectWorkerEvent::Listed(Ok(project_list)));
    h.type_text("gamma");
    // Verify the live `+ Create gamma` option is visible and selected.
    let create_label = match &h.core().modal.as_ref().expect("modal").kind {
        crate::palette::ModalKind::Pick(pick) => {
            let &(idx, _) = pick.filtered.get(pick.selected_pos).expect("create row");
            pick.options[idx].label.clone()
        }
        _ => panic!("expected Pick modal"),
    };
    assert_eq!(create_label, "+ Create gamma");
    h.key("enter");
    h.wait_until("CreateProjectDir effect queued", |_, effects| {
        effects
            .iter()
            .any(
                |e| matches!(e, PlatformEffect::CreateProjectDir { query, .. } if query == "gamma"),
            )
            .then_some(())
    });

    std::fs::create_dir_all(&gamma).unwrap();
    let gamma_s = std::fs::canonicalize(&gamma)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    h.deliver_project_event(ProjectWorkerEvent::Created(Ok(CreatedProject {
        name: "gamma".to_string(),
        path: gamma_s.clone(),
        created_dir: true,
        session: None,
    })));
    h.wait_until("switched to newly created session gamma", |core, _| {
        (core.session_name == "gamma" && core.session_cwd.as_deref() == Some(gamma_s.as_str()))
            .then_some(())
    });
    h.wait_prompt();
    h.type_text("pwd\n");
    h.wait_line(&gamma_s);

    // 5. Pin a different directory as the session root via the command palette.
    h.type_text(&format!("cd {beta_s} && pwd\n"));
    h.wait_line(&beta_s);
    h.key("ctrl+shift+p");
    h.type_text("Set Root Directory");
    h.key("enter");
    h.wait_until("session root updated to beta", |core, _| {
        (core.session_cwd.as_deref() == Some(beta_s.as_str())).then_some(())
    });

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn a_new_tab_from_a_worktree_opens_in_the_main_checkout() {
    let mut h = Harness::start("a_new_tab_from_a_worktree_opens_in_the_main_checkout");
    h.wait_prompt();
    let root = h.home_server().dir().canonicalize().expect("a real path");
    let repo = root.join("repo");
    std::fs::create_dir_all(repo.join("main-sub")).expect("create the repository");
    let git = |args: &[&str]| {
        let done = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
            .args(args)
            .current_dir(&repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("run git");
        assert!(done.status.success(), "{args:?}: {done:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["commit", "-q", "--allow-empty", "-m", "first"]);
    // Inside the main checkout, where only its `.git` file tells it from a plain directory.
    git(&["worktree", "add", "-q", "-b", "feat", ".worktrees/feat"]);
    std::fs::create_dir(repo.join(".worktrees/feat/sub")).expect("create a directory");

    let go_to = |h: &mut Harness, dir: &str| {
        let dir = repo.join(dir);
        h.type_text(&format!(
            "cd {} && echo \"went:${{PWD##*/}}:\"\n",
            dir.display()
        ));
        let name = dir.file_name().expect("a name").to_string_lossy();
        h.wait_line(&format!("went:{name}:"));
    };
    let new_tab = |h: &mut Harness| {
        let before = h.core().focused_pane;
        h.key("ctrl+b");
        h.key("c");
        h.wait_until("a new tab", |core, _| {
            (core.focused_pane.is_some() && core.focused_pane != before).then_some(())
        });
        h.wait_prompt();
        h.type_text("echo \"in:${PWD##*/}:\"\n");
    };

    go_to(&mut h, ".worktrees/feat/sub");
    new_tab(&mut h);
    h.wait_line("in:repo:");

    // In the main checkout a new tab stays in the pane's directory.
    go_to(&mut h, "main-sub");
    new_tab(&mut h);
    h.wait_line("in:main-sub:");

    // `"pane"` stays in a worktree as well.
    let mut config = iskra_config::Config::default();
    config.terminal.new_tab_cwd = iskra_config::NewTabCwd::Pane;
    let applied = h.cli_request(&ClientMsg::ApplyServerConfig {
        config: config.server_settings().to_wire(),
        announce: false,
    });
    assert_eq!(applied, ServerMsg::Ok);
    go_to(&mut h, ".worktrees/feat/sub");
    new_tab(&mut h);
    h.wait_line("in:sub:");
}

#[test]
fn creating_a_project_that_has_a_session_already_shows_that_session() {
    let mut h = Harness::start("creating_a_project_that_has_a_session_already_shows_that_session");
    let server = Rc::clone(h.home_server());
    let dir = server.dir().join("gamma");
    std::fs::create_dir(&dir).expect("create the project");
    // A session is at the path it was given, a symlink here.
    let link = server.dir().join("link");
    std::os::unix::fs::symlink(server.dir(), &link).expect("link the directory");
    let there = link.join("gamma").to_string_lossy().into_owned();
    let mut ctl = server.connect();
    let new_session = ClientMsg::NewSession {
        name: "gamma".to_string(),
        cols: 80,
        rows: 24,
        cwd: Some(there),
        command: Vec::new(),
        pinned: false,
        hidden: false,
    };
    write_frame_blocking(&mut ctl, &new_session).expect("ask for a session");
    let reply: Option<ServerMsg> = read_frame_blocking(&mut ctl).expect("an answer");
    assert!(
        matches!(reply, Some(ServerMsg::PaneCreated { .. })),
        "{reply:?}"
    );
    let path = dir.to_string_lossy().into_owned();
    let (code, out) = run_cli(&server, None, &["projects", "mkdir", "--json", "--", &path]);
    assert_eq!(code, Some(0), "{out}");
    let created = crate::projects::parse_created_project(&out).expect("the CLI's answer");
    assert_eq!(created.session.as_deref(), Some("gamma"), "{out}");

    h.deliver_project_event(crate::projects::ProjectWorkerEvent::Created(Ok(created)));
    h.wait_until("the session that is there", |core, _| {
        (core.session_name == "gamma").then_some(())
    });
}

#[test]
fn a_server_of_another_version_is_named_as_the_reason() {
    let mut h = Harness::start("a_server_of_another_version_is_named_as_the_reason");
    // What a daemon of another version answers `Hello` with.
    let home = crate::servers::ServerId::HOME;
    h.core_mut().servers.get_mut(home).expect("home").welcomed = false;
    let message = "protocol mismatch: client v58, server v57".to_string();
    h.core_mut()
        .handle_server_msg(home, ServerMsg::Error { message });
    h.wait_until("the reason, and where the sessions are", |core, effects| {
        let told = effects.iter().any(|e| {
            matches!(e, PlatformEffect::Notify(n)
                if n.body.contains("server v57") && n.body.contains("iskra daemons"))
        });
        (told && core.exit).then_some(())
    });
}

#[test]
fn project_picker_says_how_to_configure_projects() {
    use crate::projects::{ProjectWorkerEvent, parse_project_list};

    let mut h = Harness::start("project_picker_says_how_to_configure_projects");
    h.wait_prompt();

    let config =
        std::env::temp_dir().join(format!("iskra-scenario-no-projects-{}", std::process::id()));
    std::fs::write(&config, "").unwrap();
    let out = std::process::Command::new(workspace_cli())
        .args(["projects", "list", "--json"])
        .env("ISKRA_CONFIG", &config)
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&config);
    assert!(out.status.success(), "{out:?}");
    let list = parse_project_list(&String::from_utf8_lossy(&out.stdout));

    h.key("ctrl+b");
    h.key("O");
    h.deliver_project_event(ProjectWorkerEvent::Listed(list));
    let crate::palette::ModalKind::Pick(pick) = &h.core().modal.as_ref().expect("modal").kind
    else {
        panic!("expected Pick modal");
    };
    assert!(pick.filtered.is_empty());
    let message = pick.empty_message.as_deref().expect("a hint");
    assert!(message.contains("[projects] dirs"), "{message}");
}

#[test]
fn inbox_modal_approves_waiting_agent_answers_question_and_replies_to_mail() {
    let mut h =
        Harness::start("inbox_modal_approves_waiting_agent_answers_question_and_replies_to_mail");
    let main_pane = h.core().focused_pane.expect("focused pane");

    // Open a background worker tab running `cat`, with bracketed paste on as an agent has it, so
    // we can verify exact PTY bytes written.
    let worker_pane = match h.cli_request(&ClientMsg::NewTab {
        session: None,
        name: Some("worker".to_string()),
        cwd: None,
        command: Some(vec![
            "sh".into(),
            "-c".into(),
            "printf '\\033[?2004h'; echo PERMISSION_PROMPT_READY; cat".into(),
        ]),
        focus: false,
    }) {
        ServerMsg::PaneCreated { pane, .. } => pane,
        other => panic!("expected PaneCreated, got {other:?}"),
    };
    let wait_worker_contains = |h: &Harness, needle: &str| {
        iskra_server::testing::wait_until(&format!("worker pane to contain {needle:?}"), || match h
            .cli_request(&ClientMsg::CapturePane {
                pane: worker_pane,
                lines: None,
            }) {
            ServerMsg::CapturedText { text, .. } if text.contains(needle) => Some(text),
            _ => None,
        })
    };
    wait_worker_contains(&h, "PERMISSION_PROMPT_READY");

    // 1. Mark worker pane as waiting on a claude-code permission prompt.
    assert_eq!(
        h.cli_request(&ClientMsg::SetAgentStatus {
            pane: worker_pane,
            id: None,
            state: Some(WireAgentState::Waiting),
            kind: Some(iskra_proto::WireBlockedKind::Permission),
            progress: None,
            app: Some("claude-code".to_string()),
            title: Some("Bash".to_string()),
            message: "Allow cargo test?".to_string(),
        }),
        ServerMsg::Ok
    );

    // 2. Queue an `ask-human` question with fixed options from an agent connection.
    let mut asker = h.cli_send(&ClientMsg::AskHuman {
        pane: Some(main_pane),
        app: Some("codex".to_string()),
        title: Some("Deploy target".to_string()),
        question: "Which environment?".to_string(),
        options: vec![
            iskra_proto::WirePickOption {
                value: "staging".to_string(),
                label: "Staging".to_string(),
                detail: None,
            },
            iskra_proto::WirePickOption {
                value: "prod".to_string(),
                label: "Production".to_string(),
                detail: None,
            },
        ],
        allow_custom: false,
    });

    // 3. Send an agent mail targeting the waiting worker pane — must stay Pending (never types
    //    into the permission prompt!).
    let sent_mail = match h.cli_request(&ClientMsg::Request {
        id: iskra_proto::RequestId(901),
        request: iskra_proto::WireRequest::SendMail {
            from_pane: Some(main_pane),
            from_app: Some("codex".to_string()),
            to_pane: Some(worker_pane),
            kind: iskra_proto::WireMailKind::Question,
            subject: Some("Build status".to_string()),
            body: "MAIL_BODY_QUEUED_SAFE".to_string(),
            reply_to: None,
            deliver_to_pty: true,
        },
    }) {
        ServerMsg::Reply {
            reply: iskra_proto::WireReply::MailSent(m),
            ..
        } => m,
        other => panic!("expected MailSent, got {other:?}"),
    };
    assert_eq!(sent_mail.delivery, iskra_proto::WireMailDelivery::Pending);

    // Register a reply waiter for `sent_mail`.
    let mut mail_waiter = h.cli_send(&ClientMsg::WaitMailReply { id: sent_mail.id });

    // Badge updates live from server events (`1 question + 1 unread mail = 2`).
    h.wait_until(
        "inbox badge reflects queued question and mail",
        |core, _| (core.inbox_badge_count == 2).then_some(()),
    );

    // 4. Open Inbox with `Ctrl+b i` and verify sorting + live screen preview of the waiting pane.
    h.key("ctrl+b");
    h.key("i");
    h.wait_until("inbox loaded all 3 items and preview", |core, _| {
        let inbox = core.inbox.as_ref()?;
        (!inbox.loading
            && inbox.items.len() == 3
            && inbox.preview.as_ref().is_some_and(|(p, lines)| {
                *p == (ServerId::HOME, worker_pane)
                    && lines.iter().any(|l| l.contains("PERMISSION_PROMPT_READY"))
            }))
        .then_some(())
    });
    {
        let inbox = h.core().inbox.as_ref().expect("inbox open");
        assert!(matches!(
            inbox.items[0].item,
            crate::inbox::InboxItem::Attention(ref it) if it.pane == worker_pane
        ));
        assert!(matches!(
            inbox.items[1].item,
            crate::inbox::InboxItem::Question(_)
        ));
        assert!(matches!(
            inbox.items[2].item,
            crate::inbox::InboxItem::Mail(ref m) if m.id == sent_mail.id
        ));
    }

    // 5. One-key approve (`a`) sends claude-code's configured key (`1`) to `worker_pane`,
    //    without leaving `main_pane`!
    h.key("a");
    assert_eq!(h.core().focused_pane, Some(main_pane));
    let cap = wait_worker_contains(&h, "1");
    assert!(
        !cap.contains("MAIL_BODY_QUEUED_SAFE"),
        "mail must not type while pane is still waiting:\n{cap}"
    );

    // Transition worker pane out of `waiting` -> pending mail auto-delivers safely!
    assert_eq!(
        h.cli_request(&ClientMsg::SetAgentStatus {
            pane: worker_pane,
            id: None,
            state: Some(WireAgentState::Working),
            kind: None,
            progress: None,
            app: Some("claude-code".to_string()),
            title: None,
            message: "running".to_string(),
        }),
        ServerMsg::Ok
    );
    wait_worker_contains(&h, "MAIL_BODY_QUEUED_SAFE");

    // 6. Now the queued `ask-human` question is at the top of the Inbox; press `1` to pick
    //    "Staging" directly from the modal and verify `verified: true`!
    h.wait_until("question promoted to first inbox row", |core, _| {
        let inbox = core.inbox.as_ref()?;
        matches!(
            inbox.selected_item(),
            Some(crate::inbox::InboxItem::Question(_))
        )
        .then_some(())
    });
    h.key("1");
    let answer = Harness::cli_reply(&mut asker);
    assert!(
        matches!(
            answer,
            ServerMsg::HumanQuestionAnswered {
                answer: iskra_proto::WireHumanAnswer::Answered {
                    ref value,
                    option_index: Some(0),
                    verified: true,
                },
                ..
            } if value == "staging"
        ),
        "expected verified Staging answer, got {answer:?}"
    );

    // 7. Mail item is now selected; press `r`, type a reply, hit Enter -> `WaitMailReply` wakes
    //    with `from_human: true` (verified).
    h.wait_until("mail promoted to selected inbox row", |core, _| {
        let inbox = core.inbox.as_ref()?;
        matches!(
            inbox.selected_item(),
            Some(crate::inbox::InboxItem::Mail(_))
        )
        .then_some(())
    });
    h.key("r");
    h.type_text("all green");
    h.key("enter");
    let mail_reply = Harness::cli_reply(&mut mail_waiter);
    assert!(
        matches!(
            mail_reply,
            ServerMsg::MailReply {
                id,
                reply: Some(ref msg),
                gone: false,
            } if id == sent_mail.id && msg.from_human && msg.body == "all green"
        ),
        "expected verified human mail reply, got {mail_reply:?}"
    );

    // 8. Close the Inbox with `Esc` cleanly.
    h.key("escape");
    assert!(h.core().inbox.is_none());
}

/// Open tabs 1, 2 and 3, close tab 2 from inside it, and return the tab numbers left together
/// with the tab that was number 3.
fn close_the_middle_of_three_tabs(h: &mut Harness) -> (Vec<usize>, TabId) {
    for tabs in 2..=3 {
        h.key("ctrl+b");
        h.key("c");
        h.wait_until("another tab", |core, _| {
            (core.layout.as_ref()?.tabs.len() == tabs).then_some(())
        });
    }
    let third = h.core().layout.as_ref().expect("layout").active_tab;
    h.key("alt+2");
    h.wait_until("tab 2 on screen", |core, _| {
        let layout = core.layout.as_ref()?;
        (layout.tabs.iter().find(|t| t.active)?.index == 2).then_some(())
    });
    h.key("ctrl+b");
    h.key("&");
    let left = h.wait_until("two tabs left", |core, _| {
        let tabs = &core.layout.as_ref()?.tabs;
        (tabs.len() == 2).then(|| tabs.iter().map(|t| t.index).collect())
    });
    (left, third)
}

#[test]
fn closing_a_tab_renumbers_the_tabs_after_it() {
    let mut h = Harness::start("closing_a_tab_renumbers_the_tabs_after_it");
    let (left, third) = close_the_middle_of_three_tabs(&mut h);
    assert_eq!(left, vec![1, 2]);

    // `Alt+2` now goes to what was tab 3, and opens nothing.
    h.key("alt+2");
    h.wait_until("the old tab 3 on screen", |core, _| {
        (core.layout.as_ref()?.active_tab == third).then_some(())
    });
    assert_eq!(h.core().layout.as_ref().expect("layout").tabs.len(), 2);
}

#[test]
fn tabs_keep_their_numbers_with_renumber_tabs_off() {
    let mut h = Harness::start_with_server_config(
        "tabs_keep_their_numbers_with_renumber_tabs_off",
        "[terminal]\nrenumber_tabs = false\n",
    );
    let (left, third) = close_the_middle_of_three_tabs(&mut h);
    assert_eq!(left, vec![1, 3]);

    h.key("alt+3");
    h.wait_until("tab 3 on screen", |core, _| {
        (core.layout.as_ref()?.active_tab == third).then_some(())
    });
    assert_eq!(h.core().layout.as_ref().expect("layout").tabs.len(), 2);
}

#[test]
fn files_copied_or_dropped_reach_the_program_as_paths() {
    let mut h = Harness::start("files_copied_or_dropped_reach_the_program_as_paths");
    let first = h.core().focused_pane.expect("attached");

    // Copied in a file manager and pasted: each file is one word of the command line.
    h.copy_elsewhere(Pasted::UriList(
        "file:///tmp/My%20Shot.png\r\nfile:///tmp/b.txt\r\n".to_string(),
    ));
    h.type_text("printf '<%s>' ");
    h.key("ctrl+shift+v");
    h.type_text("; echo\n");
    h.wait_line("</tmp/My Shot.png></tmp/b.txt>");

    // Dropped on a pane without the focus: the path goes to that pane, and so does the focus.
    h.wait_prompt();
    h.type_text("printf '<%s>' ");
    h.key("ctrl+b");
    h.key("%");
    h.wait_until("a second pane with focus", |core, _| {
        let layout = core.layout.as_ref()?;
        (layout.panes.len() == 2 && core.focused_pane != Some(first)).then_some(())
    });
    h.drop_on(
        first,
        Pasted::UriList("file:///tmp/dropped%20(1).txt\r\n".to_string()),
    );
    h.wait_until("focus on the pane dropped on", |core, _| {
        (core.focused_pane == Some(first)).then_some(())
    });
    h.type_text("; echo\n");
    h.wait_line("</tmp/dropped (1).txt>");

    // Dragged text is pasted as it is.
    h.wait_prompt();
    h.drop_on(first, Pasted::Text("echo dropped-text".to_string()));
    h.type_text("\n");
    h.wait_line("dropped-text");
}

#[test]
fn a_paste_that_is_too_long_is_refused_whole() {
    let mut h = Harness::start("a_paste_that_is_too_long_is_refused_whole");
    h.wait_prompt();
    let pane = h.core().focused_pane.expect("attached");
    let target = crate::platform::PasteTarget::Pane(ServerId::HOME, pane);
    // As much as the window reads of a longer one.
    let long = "x".repeat(target.max_bytes());
    h.core_mut().on_paste(target, Pasted::Text(long));
    h.pump();
    assert_eq!(
        wait_toast_body(&mut h, "Not pasted"),
        "It is longer than 16 MiB"
    );
    h.type_text("echo still-$((40+2))\n");
    h.wait_line("still-42");
    assert!(!h.screen().contains("xxx"), "{}", h.screen());
}

/// A window on `build-box`, whose programs keep their caches in the returned directory, apart
/// from this machine's. ssh runs its command here, and says it is a live master when asked.
fn on_build_box(name: &str) -> (Harness, std::path::PathBuf) {
    let mut h = Harness::start_remote(name, "build-box");
    let cache = h.server_dir().join("box-cache");
    let ssh = h.server_dir().join("ssh");
    write_script(
        &ssh,
        &format!(
            r#"#!/bin/sh
case " $* " in *" -O check "*) exit 0 ;; esac
while [ "$1" != -- ]; do shift; done
shift 2
echo "Welcome to build-box"
XDG_CACHE_HOME='{}' exec sh -c "$*"
"#,
            cache.display()
        ),
    );
    h.reach_home_by_ssh("build-box", &ssh, &workspace_cli());
    (h, cache.join("iskra/pasted"))
}

/// The files kept for pastes under `dir`, each a directory of its own.
fn kept_pastes(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flat_map(|paste| std::fs::read_dir(paste.expect("a paste").path()).expect("a paste"))
        .map(|file| file.expect("a file").path())
        .collect()
}

#[test]
fn a_layout_and_the_projects_of_another_host_are_what_its_config_says() {
    let mut h = Harness::start_remote(
        "a_layout_and_the_projects_of_another_host_are_what_its_config_says",
        "build-box",
    );
    let home = Rc::clone(h.home_server());
    let first = h.core().focused_pane.expect("attached");
    // build-box has a config of its own, with a layout of the window's name and no projects.
    // ssh runs its command here as it would there: with that config and the host's daemon, in no
    // pane.
    let box_config = h.server_dir().join("box.toml");
    std::fs::write(
        &box_config,
        r#"[layouts.dev]
panes = [
  { command = "sh -c 'echo box-left-$((40+2)); cat'", focus = true },
  { split = "horizontal", ratio = 0.3, command = "sh -c 'echo box-right-$((40+2)); cat'" },
]
"#,
    )
    .expect("write build-box's config");
    let ssh = h.server_dir().join("ssh");
    write_script(
        &ssh,
        &format!(
            r#"#!/bin/sh
case " $* " in *" -O check "*) exit 0 ;; esac
while [ "$1" != -- ]; do shift; done
shift 2
unset ISKRA_SESSION ISKRA_TAB ISKRA_PANE
export ISKRA_SOCKET='{socket}' ISKRA_CONFIG='{config}'
exec sh -c "$*"
"#,
            socket = home.socket().display(),
            config = box_config.display(),
        ),
    );
    h.reach_home_by_ssh("build-box", &ssh, &workspace_cli());
    // The window's config: its own `dev`, and a layout build-box does not have.
    h.edit_config(
        r#"[layouts.dev]
panes = [{ command = "sh -c 'echo from-the-window; cat'" }]

[layouts.mine]
panes = [{ command = "cat" }]

[projects]
dirs = ["~/workspace"]
"#,
    );

    // A layout the host does not have opens nothing, and says where it is missing.
    run_from_palette(&mut h, "layout mine", "Layout: Apply `mine`");
    assert_eq!(
        wait_toast_body(&mut h, "Layout `mine` failed on build-box"),
        "layout `mine` not found in config or .iskra.toml"
    );
    assert_eq!(panes_of(&home, "main").0.len(), 1);

    // One it has opens as the host's config has it, not as the window's.
    run_from_palette(&mut h, "layout dev", "Layout: Apply `dev`");
    let (left, right) = h.wait_until("the host's two panes in a new tab", |core, _| {
        let layout = core.layout.as_ref()?;
        match layout.panes.as_slice() {
            [left, right] if left.pane != first => Some((left.clone(), right.clone())),
            _ => None,
        }
    });
    iskra_server::testing::wait_until("both commands to run on build-box", || {
        (capture_on(&home, left.pane).contains("box-left-42")
            && capture_on(&home, right.pane).contains("box-right-42"))
        .then_some(())
    });
    assert_eq!(h.core().focused_pane, Some(left.pane));
    assert!(left.cols < right.cols, "{left:?} {right:?}");

    // The project picker lists the host's projects. It has none configured, whatever the
    // window's config says, and the hint names the machine whose config that is.
    h.key("ctrl+b");
    h.key("O");
    h.wait_until(
        "the picker to ask build-box for its projects",
        |_, effects| {
            let asked = PlatformEffect::ListProjects {
                server: ServerId::HOME,
            };
            effects.contains(&asked).then_some(())
        },
    );
    let runner = h.core().runner(ServerId::HOME).cloned().expect("a runner");
    let listed = runner
        .command(&["projects", "list", "--json"], &h.core().config_path)
        .output()
        .expect("run iskra projects on build-box");
    let list = crate::projects::parse_project_list(&String::from_utf8_lossy(&listed.stdout));
    h.deliver_project_event(crate::projects::ProjectWorkerEvent::Listed(list));
    let hint = h.wait_until("the picker to open", |core, _| {
        match &core.modal.as_ref()?.kind {
            crate::palette::ModalKind::Pick(pick) => pick.empty_message.clone(),
            _ => None,
        }
    });
    assert_eq!(
        hint,
        "On build-box: Set `[projects] dirs = [\"~/workspace\"]` in your config."
    );
}

#[test]
fn files_of_this_machine_are_copied_to_the_host_of_the_pane() {
    let (mut h, kept) = on_build_box("files_of_this_machine_are_copied_to_the_host_of_the_pane");
    let pane = h.core().focused_pane.expect("attached");
    let here = h.server_dir().join("here");
    std::fs::create_dir_all(here.join("other")).expect("mkdir");
    std::fs::write(here.join("my notes.txt"), "from-the-laptop\n").expect("write");
    std::fs::write(here.join("other/my notes.txt"), "another-one\n").expect("write");

    // Two files of one name, with a link between them, which stays as it is.
    let list = format!(
        "file://{0}/my%20notes.txt\r\nhttps://example.org/x\r\nfile://{0}/other/my%20notes.txt\r\n",
        here.display()
    );
    h.type_text("show() { cat \"$1\" \"$3\"; echo \"link=$2\"; }\n");
    h.wait_prompt();
    h.type_text("show ");
    h.drop_on(pane, Pasted::UriList(list));
    h.type_text("\n");
    h.wait_line("from-the-laptop");
    h.wait_line("another-one");
    h.wait_line("link=https://example.org/x");
    let mut copies = kept_pastes(&kept);
    copies.sort();
    let names: Vec<_> = copies.iter().filter_map(|p| p.file_name()).collect();
    assert_eq!(names, ["my notes-2.txt", "my notes.txt"]);

    // A file that cannot be read is not pasted, a toast says why, and nothing is left there.
    h.copy_elsewhere(Pasted::UriList("file:///nonexistent/a.png\r\n".to_string()));
    h.wait_prompt();
    h.type_text("echo [");
    h.key("ctrl+shift+v");
    h.type_text("]\n");
    h.wait_line("[]");
    let toast = h.core().toast.as_ref().expect("a toast saying why");
    assert_eq!(toast.title, "Files not pasted");
    assert!(toast.body.contains("/nonexistent/a.png"), "{}", toast.body);
    assert_eq!(kept_pastes(&kept).len(), 2);

    // A prompt of the window takes text only.
    h.key("ctrl+shift+p");
    h.key("ctrl+shift+v");
    let toast = h.core().toast.as_ref().expect("a toast saying why");
    assert!(toast.body.contains("not on build-box"), "{}", toast.body);
    h.key("escape");
}

#[test]
fn a_pasted_image_is_a_file_on_the_host_of_the_pane() {
    let (mut h, kept) = on_build_box("a_pasted_image_is_a_file_on_the_host_of_the_pane");
    h.copy_elsewhere(Pasted::Image(PastedImage {
        ext: "png",
        bytes: b"not-really-a-png\n".to_vec(),
    }));
    h.type_text("cat ");
    h.key("ctrl+shift+v");
    h.type_text("\n");
    h.wait_line("not-really-a-png");
    let copies = kept_pastes(&kept);
    assert_eq!(copies.len(), 1);
    assert!(copies[0].ends_with("image.png"), "{copies:?}");

    // A prompt of the window refuses an image.
    h.key("ctrl+shift+p");
    h.key("ctrl+shift+v");
    let toast = h.core().toast.as_ref().expect("a toast saying why");
    assert_eq!(toast.title, "Image not pasted");
    assert!(toast.body.contains("text only"), "{}", toast.body);
    h.key("escape");
}

#[test]
fn upload_and_download_copy_files_through_ssh_with_force_and_home_expansion() {
    use std::process::Command;

    let cli = workspace_cli();
    let dir = std::env::temp_dir().join(format!("iskra-updown-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let here = dir.join("here");
    let remote_home = dir.join("remote-home");
    let back = dir.join("back");
    std::fs::create_dir_all(here.join("tree/sub")).expect("mkdir here");
    std::fs::create_dir_all(remote_home.join("work")).expect("mkdir remote");
    std::fs::create_dir_all(&back).expect("mkdir back");
    std::fs::write(here.join("tree/sub/note.txt"), "hello-remote\n").expect("write note");
    std::fs::write(here.join("one.txt"), "v1\n").expect("write one");

    let ssh = dir.join("ssh");
    write_script(
        &ssh,
        &format!(
            r#"#!/bin/sh
case " $* " in *" -O check "*) exit 0 ;; esac
while [ "$1" != -- ]; do shift; done
shift 2
echo "Welcome to box"
HOME='{}' exec sh -c "$*"
"#,
            remote_home.display()
        ),
    );

    let run = |args: &[&str]| {
        Command::new(&cli)
            .args(args)
            .env("ISKRA_REMOTE", "box")
            .env("ISKRA_REMOTE_CONTROL", dir.join("box.ctl"))
            .env("ISKRA_SSH", &ssh)
            .env("ISKRA_REMOTE_BIN", &cli)
            .output()
            .expect("run iskra")
    };

    // Upload a directory and a file into `~//work` (expanded inside remote HOME).
    let out = run(&[
        "upload",
        "box",
        here.join("tree").to_str().unwrap(),
        here.join("one.txt").to_str().unwrap(),
        "--to",
        "~//work",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "upload failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let uploaded = crate::projects::parse_string_list(&stdout, "paths").expect("json paths");
    assert_eq!(uploaded.len(), 2);
    assert_eq!(
        std::fs::read_to_string(remote_home.join("work/tree/sub/note.txt")).unwrap(),
        "hello-remote\n"
    );

    // Re-uploading without --force is refused; with --force replaces a file.
    std::fs::write(here.join("one.txt"), "v2\n").expect("write v2");
    let refused = run(&[
        "upload",
        "box",
        here.join("one.txt").to_str().unwrap(),
        "--to",
        "~/work",
    ]);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("already exists"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    let forced = run(&[
        "upload",
        "box",
        here.join("one.txt").to_str().unwrap(),
        "--to",
        "~/work",
        "--force",
    ]);
    assert!(
        forced.status.success(),
        "{}",
        String::from_utf8_lossy(&forced.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(remote_home.join("work/one.txt")).unwrap(),
        "v2\n"
    );

    // Download both back using `~/work/...` on the remote.
    let out = run(&[
        "download",
        "box",
        "~/work/tree",
        "~//work/one.txt",
        "--to",
        back.to_str().unwrap(),
        "--json",
    ]);
    assert!(
        out.status.success(),
        "download failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let downloaded =
        crate::projects::parse_string_list(&String::from_utf8_lossy(&out.stdout), "paths")
            .expect("json paths");
    assert_eq!(downloaded.len(), 2);
    assert_eq!(
        std::fs::read_to_string(back.join("tree/sub/note.txt")).unwrap(),
        "hello-remote\n"
    );
    assert_eq!(
        std::fs::read_to_string(back.join("one.txt")).unwrap(),
        "v2\n"
    );

    // Re-downloading a directory is refused even with --force.
    let refused_dir = run(&[
        "download",
        "box",
        "~/work/tree",
        "--to",
        back.to_str().unwrap(),
        "--force",
    ]);
    assert!(!refused_dir.status.success());
    assert!(
        String::from_utf8_lossy(&refused_dir.stderr).contains("already exists"),
        "{}",
        String::from_utf8_lossy(&refused_dir.stderr)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_download_that_is_told_to_end_leaves_no_half_of_a_file() {
    let cli = workspace_cli();
    let dir = std::env::temp_dir().join(format!("iskra-cut-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let back = dir.join("back");
    std::fs::create_dir_all(&back).expect("mkdir back");
    std::fs::write(dir.join("big.bin"), vec![7u8; 1 << 20]).expect("write a file");
    // Half of the file comes, and then nothing more while the connection stays.
    let ssh = dir.join("ssh");
    write_script(
        &ssh,
        &format!(
            r#"#!/bin/sh
case " $* " in *" -O check "*) exit 0 ;; esac
while [ "$1" != -- ]; do shift; done
shift 2
cd '{}'
sh -c "$*" 2>/dev/null | head -c 500000
exec sleep 600
"#,
            dir.display()
        ),
    );
    let files = |dir: &std::path::Path| std::fs::read_dir(dir).expect("read").count();
    for signal in [libc::SIGHUP, libc::SIGTERM, libc::SIGINT] {
        let mut download = std::process::Command::new(&cli)
            .args(["download", "box", "big.bin", "--to"])
            .arg(&back)
            .env("ISKRA_REMOTE", "box")
            .env("ISKRA_REMOTE_CONTROL", dir.join("box.ctl"))
            .env("ISKRA_SSH", &ssh)
            .env("ISKRA_REMOTE_BIN", &cli)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("run iskra");
        let started = std::time::Instant::now();
        let wait_for = |what: &str, done: &mut dyn FnMut() -> bool| {
            while !done() {
                assert!(started.elapsed().as_secs() < 30, "{what}");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        };
        wait_for("part of the file", &mut || files(&back) > 0);
        // SAFETY: a plain syscall, on our own child.
        unsafe {
            libc::kill(download.id().cast_signed(), signal);
        }
        let mut status = None;
        wait_for("the end of the download", &mut || {
            status = download.try_wait().expect("wait");
            status.is_some()
        });
        assert!(!status.expect("ended").success());
        assert_eq!(files(&back), 0, "after signal {signal}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn closing_a_pane_or_a_tab_asks_only_while_a_program_runs_in_it() {
    let mut h = Harness::start("closing_a_pane_or_a_tab_asks_only_while_a_program_runs_in_it");
    fn panes(core: &super::AppCore) -> usize {
        core.layout.as_ref().map_or(0, |l| l.panes.len())
    }
    fn tabs(core: &super::AppCore) -> usize {
        core.layout.as_ref().map_or(0, |l| l.tabs.len())
    }
    fn asked(core: &super::AppCore) -> Option<String> {
        match core.modal.as_ref()? {
            crate::palette::UiModal {
                origin: ModalOrigin::ConfirmClose { .. },
                kind: ModalKind::Pick(pick),
            } => Some(pick.title.clone()),
            _ => None,
        }
    }
    fn split(h: &mut Harness) {
        h.key("ctrl+b");
        h.key("%");
        h.wait_until("a second pane", |core, _| (panes(core) == 2).then_some(()));
    }
    // A program that has the terminal as soon as its first line shows, under a fixed name.
    fn run_a_program(h: &mut Harness) {
        h.type_text("sh -c 'echo started; cat; true'\n");
        h.wait_line("started");
    }

    // A shell at its prompt closes at once.
    split(&mut h);
    h.type_text("echo idle\n");
    h.wait_line("idle");
    h.wait_prompt();
    h.key("ctrl+b");
    h.key("x");
    h.wait_until("the idle pane to close", |core, _| {
        (panes(core) == 1).then_some(())
    });
    assert!(h.core().modal.is_none());

    // With a program running the close is asked about; Esc and default Enter both keep the pane.
    split(&mut h);
    run_a_program(&mut h);
    h.key("ctrl+b");
    h.key("x");
    let title = h.wait_until("to be asked about the program", |core, _| asked(core));
    assert_eq!(title, "Close pane? sh is running");
    h.key("escape");
    assert!(h.core().modal.is_none());
    h.type_text("still-here\n");
    h.wait_line("still-here");
    h.key("ctrl+b");
    h.key("x");
    h.wait_until("to be asked again", |core, _| asked(core));
    h.key("enter");
    assert!(h.core().modal.is_none());
    assert_eq!(panes(h.core()), 2, "default Enter keeps the running pane");
    h.key("ctrl+b");
    h.key("x");
    h.wait_until("to be asked a third time", |core, _| asked(core));
    h.key("down");
    h.key("enter");
    h.wait_until("the pane to close", |core, _| {
        (panes(core) == 1).then_some(())
    });

    // A tab is asked about by its number and name, as its pill shows them.
    h.key("ctrl+b");
    h.key("c");
    h.wait_until("a second tab", |core, _| (tabs(core) == 2).then_some(()));
    run_a_program(&mut h);
    h.key("ctrl+b");
    h.key("&");
    let title = h.wait_until("to be asked about the tab", |core, _| asked(core));
    assert!(
        title.starts_with("Close tab “2") && title.ends_with("”? sh is running"),
        "{title}"
    );
    h.key("down");
    h.key("enter");
    h.wait_until("the tab to close", |core, _| {
        (tabs(core) == 1).then_some(())
    });

    // `never` ends a running program without asking.
    h.edit_config("[terminal]\nconfirm_close = \"never\"\n");
    split(&mut h);
    run_a_program(&mut h);
    h.key("ctrl+b");
    h.key("x");
    h.wait_until("the busy pane to close", |core, _| {
        (panes(core) == 1).then_some(())
    });
    assert!(h.core().modal.is_none());

    // `always` asks about a shell at its prompt too.
    h.edit_config("[terminal]\nconfirm_close = \"always\"\n");
    split(&mut h);
    h.key("ctrl+b");
    h.key("x");
    let title = h.wait_until("to be asked about an idle pane", |core, _| asked(core));
    assert_eq!(title, "Close pane?");
    h.key("down");
    h.key("enter");
    h.wait_until("the pane to close", |core, _| {
        (panes(core) == 1).then_some(())
    });
}

/// A shell iskra has never heard of, with a name longer than Linux keeps of one.
#[test]
fn a_shell_of_ones_own_at_its_prompt_closes_without_a_question() {
    const NAME: &str = "shell-of-my-company";
    let home = TestHome::with(&[("bin/x", ""), ("real/x", "")]);
    let real = iskra_server::testing::program_named(&home.path().join("real"), NAME);
    let shell = home.path().join("bin").join(NAME);
    // Without the startup files of whoever runs the test.
    write_script(
        &shell,
        &format!("#!/bin/sh\nexec '{}' --norc \"$@\"\n", real.display()),
    );
    let mut h = Harness::start_with_server(
        "a_shell_of_ones_own_at_its_prompt_closes_without_a_question",
        TestServer::start_with_shell(&shell),
    );
    h.run_line("echo \"runs ${0##*/}\"");
    h.wait_line(&format!("runs {NAME}"));
    let panes = |core: &super::AppCore| core.layout.as_ref().map_or(0, |l| l.panes.len());
    h.key("ctrl+b");
    h.key("%");
    h.wait_until("a second pane", |core, _| (panes(core) == 2).then_some(()));
    h.wait_prompt();
    h.key("ctrl+b");
    h.key("x");
    h.wait_until("the idle pane to close", |core, _| {
        assert!(core.modal.is_none(), "asked about an idle shell");
        (panes(core) == 1).then_some(())
    });
}

/// What an input method, an emoji picker or dictation types is text that is no key's.
#[test]
fn text_that_no_key_brought_is_typed_into_the_pane() {
    let mut h = Harness::start("text_that_no_key_brought_is_typed_into_the_pane");
    h.type_text("cat\n");
    for text in ["🎉", "several words at once"] {
        h.insert_text(text);
        h.type_in_program("\n");
        h.wait_screen("the text twice, echoed and from `cat`", |screen| {
            screen.matches(text).count() == 2
        });
    }
}

#[test]
fn a_long_command_that_finishes_out_of_view_is_reported() {
    let mut h = Harness::start("a_long_command_that_finishes_out_of_view_is_reported");
    h.edit_config("[notifications]\ncommand_finished_after = \"1s\"\n");
    // What the shell integration prints around a command: OSC 133;C before it, 133;D after.
    fn marked(command: &str, exit: u8, done: &str) -> String {
        format!(
            "printf '\\033]133;C\\007'; {command}; printf '\\033]133;D;{exit}\\007'; echo {done}\n"
        )
    }
    fn notified(h: &Harness) -> Vec<(&str, &str)> {
        h.effects()
            .iter()
            .filter_map(|e| match e {
                PlatformEffect::Notify(n) => Some((n.summary.as_str(), n.body.as_str())),
                _ => None,
            })
            .collect()
    }
    fn command_toast(core: &super::AppCore) -> Option<&str> {
        let toast = core.toast.as_ref()?;
        toast
            .title
            .starts_with("Command")
            .then_some(toast.title.as_str())
    }

    // A quick command is never reported, nor a long one the user is looking at. The mark is
    // printed before the line waited for, so the window has heard of the command by then.
    h.set_focus(false);
    h.type_text(&marked("true", 0, "quick"));
    h.wait_line("quick");
    h.set_focus(true);
    h.wait_prompt();
    h.type_text(&marked("sleep 1.2", 0, "watched"));
    h.wait_line("watched");
    assert!(notified(&h).is_empty(), "{:?}", notified(&h));
    assert_eq!(command_toast(h.core()), None);

    // Unfocused, a desktop notification says how it ended, where, and after how long.
    h.wait_prompt();
    h.set_focus(false);
    h.type_text(&marked("sleep 1.2", 3, "failed"));
    h.wait_line("failed");
    let [(summary, body)] = notified(&h)[..] else {
        panic!("one notification, got {:?}", notified(&h));
    };
    assert_eq!(summary, "Command failed (exit 3)");
    assert!(
        body.starts_with("tab 1") && body.contains(" · after 1"),
        "{body}"
    );

    // Focused on another tab: a toast, and a mark on the tab the command ran in.
    h.set_focus(true);
    h.wait_prompt();
    let ran_in = h.core().layout.as_ref().expect("layout").active_tab;
    h.type_text(&marked("sleep 1.2", 0, "elsewhere"));
    h.key("ctrl+b");
    h.key("c");
    h.wait_until("the toast about the command", |core, _| {
        (command_toast(core) == Some("Command finished")).then_some(())
    });
    assert!(h.core().attention_tabs.contains(&ran_in));
    assert_eq!(notified(&h).len(), 1, "none while the window is focused");

    // Turned off, nothing is reported.
    h.edit_config("[notifications]\ncommand_finished_after = \"off\"\n");
    h.set_focus(false);
    h.type_text(&marked("sleep 1.2", 0, "silenced"));
    h.wait_line("silenced");
    assert_eq!(notified(&h).len(), 1);
}

#[test]
fn a_bell_or_notification_in_any_split_marks_the_tab() {
    for (what, sequence) in [("bell", "\\007"), ("notification", "\\033]9;ready\\007")] {
        let mut h = Harness::start(&format!("a_{what}_in_any_split_marks_the_tab"));
        h.wait_prompt();
        let rings = h.core().focused_pane.expect("attached");
        let tab = h.core().layout.as_ref().expect("layout").active_tab;
        // It waits for a line, sent once its tab is out of view.
        h.type_text(&format!("echo waiting; read _; printf '{sequence}'\n"));
        h.wait_line("waiting");
        h.key("ctrl+b");
        h.key("%");
        h.wait_until("the focus in the other split", |core, _| {
            (core.focused_pane != Some(rings)).then_some(())
        });
        h.key("ctrl+b");
        h.key("c");
        h.wait_until("another tab", |core, _| {
            (core.layout.as_ref()?.active_tab != tab).then_some(())
        });
        assert!(!h.core().attention_tabs.contains(&tab));
        h.cli_request(&ClientMsg::SendText {
            pane: rings,
            text: "\n".to_string(),
            refuse_if_waiting: false,
            bracketed: false,
            require_bracketed: false,
            require_agent: false,
        });
        h.wait_until(&format!("the {what} to mark the tab"), |core, _| {
            core.attention_tabs.contains(&tab).then_some(())
        });
    }
}

#[test]
fn only_the_window_used_last_announces_a_finished_command() {
    const SLOW: &str = "printf '\\033]133;C\\007'; sleep 1.2; printf '\\033]133;D;0\\007'";
    let mut used = Harness::start("only_the_window_used_last_announces_a_finished_command");
    let mut other = used.attach_another("only_the_window_used_last_announces__other_window");
    for h in [&mut used, &mut other] {
        h.edit_config("[notifications]\ncommand_finished_after = \"1s\"\n");
    }
    let quiet = |h: &Harness| {
        let told = |e: &PlatformEffect| matches!(e, PlatformEffect::Notify(_));
        let toast = h.core().toast.as_ref();
        !toast.is_some_and(|t| t.title.starts_with("Command")) && !h.effects().iter().any(told)
    };
    other.set_focus(false);
    used.set_focus(true);

    // Watched in the window in use: neither says a word.
    used.wait_prompt();
    used.type_text(&format!("{SLOW}; echo watched\n"));
    used.wait_line("watched");
    other.wait_line("watched");
    assert!(quiet(&used) && quiet(&other));

    // In a tab neither shows: both mark it, the one in use tells.
    used.wait_prompt();
    let ran_in = used.core().layout.as_ref().expect("layout").active_tab;
    used.type_text(&format!("{SLOW}\n"));
    used.key("ctrl+b");
    used.key("c");
    for h in [&mut used, &mut other] {
        h.wait_until("the mark on the tab", |core, _| {
            core.attention_tabs.contains(&ran_in).then_some(())
        });
    }
    let toast = used.core().toast.as_ref().map(|t| t.title.as_str());
    assert_eq!(toast, Some("Command finished"));
    assert!(quiet(&other));
}

#[test]
fn zsh_reports_its_commands_with_no_setup() {
    // A plain zsh: nothing in its startup files knows about iskra.
    let home = TestHome::with(&[(".zshrc", "PS1='$ '\n")]);
    let mut h = Harness::start_with_zsh(
        "zsh_reports_its_commands_with_no_setup",
        &home,
        "[notifications]\ncommand_finished_after = \"1s\"\n",
    );
    h.edit_config("[notifications]\ncommand_finished_after = \"1s\"\n");
    h.set_focus(false);
    let notified = |effects: &[PlatformEffect], count: usize| {
        let mut notes = effects.iter().filter_map(|e| match e {
            PlatformEffect::Notify(n) => Some((n.summary.clone(), n.body.clone())),
            _ => None,
        });
        notes.nth(count - 1)
    };
    h.type_text("(sleep 1.2; exit 3)\n");
    let (summary, body) = h.wait_until("the notification about the command", |_, effects| {
        notified(effects, 1)
    });
    assert_eq!(summary, "Command failed (exit 3)");
    assert!(body.starts_with("(sleep 1.2; exit 3) · tab 1"), "{body}");

    // One that is not recorded is not named, and of a long one the start is.
    h.wait_prompt();
    h.type_text(" sleep 1.2\n");
    let (_, body) = h.wait_until("the second one", |_, effects| notified(effects, 2));
    assert!(body.starts_with("tab 1"), "{body}");
    h.wait_prompt();
    h.type_text("sleep 1.2 && echo this is a long command\n");
    let (_, body) = h.wait_until("the third one", |_, effects| notified(effects, 3));
    let start = "sleep 1.2 && echo this is a long com… · tab 1";
    assert!(body.starts_with(start), "{body}");
}

/// The search of the command history, when it shows the answer to what is typed.
fn history_search(core: &super::AppCore) -> Option<&HistorySearch> {
    match &core.modal.as_ref()?.kind {
        ModalKind::History(search) => search.is_current().then_some(search),
        _ => None,
    }
}

fn history_rows(h: &mut Harness) -> Vec<String> {
    h.wait_until("the history search", |core, _| {
        let rows = &history_search(core)?.rows;
        Some(rows.iter().map(|r| r.entry.text.clone()).collect())
    })
}

/// Wait until the search lists exactly `want`.
fn wait_history(h: &mut Harness, want: &[&str]) {
    h.wait_until(&format!("the history to list {want:?}"), |core, _| {
        let rows = &history_search(core)?.rows;
        rows.iter()
            .map(|r| r.entry.text.as_str())
            .eq(want.iter().copied())
            .then_some(())
    });
}

#[test]
fn ctrl_r_searches_the_history_in_the_window() {
    let home = TestHome::with(&[
        (".zshrc", "PS1='$ '\nbindkey -e\n"),
        ("repo/.git/HEAD", "ref: refs/heads/main\n"),
        ("repo/lib/x", ""),
        ("other/x", ""),
    ]);
    let mut h = Harness::start_with_zsh("ctrl_r_searches_the_history_in_the_window", &home, "");
    let dir = home.path().display().to_string();
    for line in [
        format!("cd {dir}/other"),
        "echo out of the repository".to_string(),
        format!("cd {dir}/repo/lib"),
        "print -l line-{1..60}".to_string(),
        "echo 'two\nlines'".to_string(),
        "(exit 3)".to_string(),
        format!("cd {dir}/repo"),
        "echo checkout main".to_string(),
    ] {
        h.run_line(&line);
    }

    // It opens on the project, with what is on the line, and Enter only changes the line, held or
    // not.
    h.type_text("eco main");
    h.key("ctrl+r");
    wait_history(&mut h, &["echo checkout main"]);
    h.hold_key("enter");
    h.wait_until("the command on the line", |core, _| {
        core.modal.is_none().then_some(())
    });
    h.wait_screen("the command on the line", |s| {
        s.trim_end().ends_with("$ echo checkout main")
    });

    // Cancelling leaves the line alone.
    h.key("ctrl+r");
    assert_eq!(history_rows(&mut h), ["echo checkout main"]);
    h.key("escape");
    h.run_line(" again");

    // From the project to the directory, the session, the host and back; and what failed.
    h.key("ctrl+r");
    let project = history_rows(&mut h);
    assert!(project.contains(&"(exit 3)".to_string()), "{project:?}");
    assert!(!project.contains(&"echo out of the repository".to_string()));
    h.key("ctrl+r");
    let in_dir = history_rows(&mut h);
    assert_eq!(in_dir[0], "echo checkout main again");
    h.key("ctrl+r");
    let session = history_rows(&mut h);
    assert!(session.contains(&"echo out of the repository".to_string()));
    h.key("ctrl+r");
    assert_eq!(history_rows(&mut h).len(), session.len());
    h.key("ctrl+r");
    assert_eq!(history_rows(&mut h), project);
    // And the other way: from the project around to the host, the session and the directory.
    // The window does not take the key for its own `reload_config`.
    for scope in ["this host", "session", "dir"] {
        h.key("ctrl+shift+r");
        h.wait_until(&format!("the search of {scope}"), |core, _| {
            let labels = history_search(core)?.scope_labels();
            labels
                .iter()
                .any(|(label, searched)| *searched && label.starts_with(scope))
                .then_some(())
        });
    }
    assert_eq!(history_rows(&mut h), in_dir);
    h.key("ctrl+shift+r");
    assert_eq!(history_rows(&mut h), project);
    h.key("alt+f");
    wait_history(&mut h, &["(exit 3)"]);
    h.key("alt+f");

    // To the output of a command that has left the screen.
    h.type_text("line");
    h.wait_until("the listing", |core, _| {
        let rows = &history_search(core)?.rows;
        (rows.len() == 2).then_some(())
    });
    h.key("backspace");
    h.type_text("e-");
    wait_history(&mut h, &["print -l line-{1..60}"]);
    h.key("alt+o");
    h.wait_screen("its output", |s| {
        s.contains("print -l line-") && s.contains("\nline-1")
    });
    // The shell got its line back, and keys go to it.
    h.run_line("echo back");

    // A split where the command ran, with the command on its prompt; several lines are kept.
    h.type_text("two");
    h.key("ctrl+r");
    wait_history(&mut h, &["echo 'two\nlines'"]);
    h.key("alt+s");
    let split = h.wait_until("the split", |core, _| {
        let panes = &core.layout.as_ref()?.panes;
        (panes.len() == 2).then_some(core.focused_pane?)
    });
    h.wait_pane(split, "the command on its prompt", |s| {
        s.contains("$ echo 'two") && s.contains("lines'")
    });
    h.key("enter");
    h.wait_pane(split, "its output", |s| s.contains("\ntwo"));
    h.type_text("echo in ${PWD##*/} -$ISKRA_PREFILL-\n");
    h.wait_pane(split, "where it is", |s| s.contains("in lib --"));

    // Not where the directory is gone; and every run by itself.
    let gone_dir = home.path().join("other/gone");
    h.run_line(&format!("mkdir {0}; cd {0}", gone_dir.display()));
    for _ in 0..2 {
        h.run_line("true nowhere");
    }
    h.run_line("cd ../../repo; rmdir ../other/gone");
    h.edit_config("[history]\nscope = \"host\"\n");
    h.type_text("nowhere");
    h.key("ctrl+r");
    wait_history(&mut h, &["true nowhere"]);
    h.key("alt+e");
    wait_history(&mut h, &["true nowhere", "true nowhere"]);
    h.key("alt+s");
    h.wait_until("why not", |core, _| {
        let notice = history_search(core)?.notice.as_deref()?;
        (notice == "The directory it ran in is gone").then_some(())
    });
    h.key("escape");
    h.key("ctrl+u");
    h.edit_config("");

    // A key set to what another has by default takes it from that one: here from `prev_scope`.
    h.edit_config("[history.keys]\nfailed = [\"ctrl+shift+r\", \"shift+tab\"]\n");
    h.key("ctrl+r");
    assert!(history_rows(&mut h).len() > 1);
    h.key("ctrl+shift+r");
    wait_history(&mut h, &["(exit 3)"]);
    let search = history_search(h.core()).expect("the search");
    let scopes = search.scope_labels();
    assert!(scopes[0].1, "still the project: {scopes:?}");
    assert!(!search.hints()[1].contains("previous"), "it has no key");
    h.key("escape");
    h.edit_config("");

    // Deleting takes the key twice.
    h.type_text("cekout");
    h.key("ctrl+r");
    assert_eq!(history_rows(&mut h).len(), 2);
    h.key("alt+d");
    h.key("down");
    h.key("up");
    assert_eq!(history_rows(&mut h).len(), 2);
    // Not when it is held.
    let gone = history_rows(&mut h)[0].clone();
    h.hold_key("alt+d");
    h.wait_until("the question", |core, _| {
        let notice = history_search(core)?.notice.as_deref()?;
        notice.contains("again deletes").then_some(())
    });
    assert_eq!(history_rows(&mut h).len(), 2);
    h.key("alt+d");
    h.wait_until("one to be gone", |core, _| {
        let search = history_search(core)?;
        (search.rows.len() == 1 && search.rows[0].entry.text != gone).then_some(())
    });
    let left = history_rows(&mut h)[0].clone();
    h.key("alt+c");
    h.wait_until("the copy", |core, effects| {
        let copied = effects
            .iter()
            .any(|e| matches!(e, PlatformEffect::SetClipboard(text) if *text == left));
        (copied && core.modal.is_none()).then_some(())
    });
}

/// Ctrl+R in a project where nothing matches shows what matches elsewhere.
#[test]
fn a_history_search_without_a_match_goes_on_to_the_next_scope() {
    let home = TestHome::with(&[
        (".zshrc", "PS1='$ '\nbindkey -e\n"),
        ("repo/.git/HEAD", "ref: refs/heads/main\n"),
    ]);
    let mut h = Harness::start_with_zsh(
        "a_history_search_without_a_match_goes_on_to_the_next_scope",
        &home,
        "",
    );
    let searched = |h: &mut Harness, scope: &str| {
        h.wait_until(&format!("the search of {scope}"), |core, _| {
            let labels = history_search(core)?.scope_labels();
            let (label, _) = labels.iter().find(|(_, searched)| *searched)?;
            label.starts_with(scope).then_some(())
        });
    };
    h.run_line("echo elsewhere");
    h.run_line(&format!("cd {}/repo", home.path().display()));
    h.run_line("echo everything here");

    // The project has what is on the line first, and then not any more.
    h.type_text("eve");
    h.key("ctrl+r");
    wait_history(&mut h, &["echo everything here"]);
    searched(&mut h, "project");
    h.key("ctrl+u");
    h.type_text("elsewhere");
    wait_history(&mut h, &["echo elsewhere"]);
    searched(&mut h, "session");
    let widened = history_search(h.core()).expect("the search");
    assert!(widened.widened());
    assert_eq!(widened.counts(), "1 · none in project");

    // Nothing anywhere: still the project, which is searched first for the next letters, too.
    h.type_text("zzz");
    wait_history(&mut h, &[]);
    searched(&mut h, "project");
    h.key("ctrl+u");
    h.type_text("here");
    wait_history(&mut h, &["echo everything here"]);
    searched(&mut h, "project");

    // A scope chosen with the key is shown, match or not.
    h.key("ctrl+u");
    h.type_text("elsewhere");
    searched(&mut h, "session");
    h.key("shift+tab");
    wait_history(&mut h, &[]);
    searched(&mut h, "directory");
    h.key("tab");
    wait_history(&mut h, &["echo elsewhere"]);
    searched(&mut h, "session");

    // Not with the setting off.
    h.key("escape");
    h.key("ctrl+u");
    h.edit_config("[history]\nwiden_scope = false\n");
    h.type_text("elsewhere");
    h.key("ctrl+r");
    wait_history(&mut h, &[]);
    searched(&mut h, "project");
    h.key("tab");
    h.key("tab");
    wait_history(&mut h, &["echo elsewhere"]);
    h.key("enter");
    h.wait_screen("the command on the line", |s| {
        s.trim_end().ends_with("$ echo elsewhere")
    });
}

#[test]
fn a_history_search_covers_every_connected_host() {
    let home = TestHome::with(&[(".zshrc", "PS1='$ '\nbindkey -v\n")]);
    let mut h = Harness::start_with_zsh("a_history_search_covers_every_connected_host", &home, "");
    let there = h.add_host_server("there");
    // What the shell of that host reports.
    let report = |id: u32, text: &str| {
        let socket = there.socket().with_extension("history");
        let mut shell = std::os::unix::net::UnixStream::connect(socket).expect("connect");
        let report = format!("start\0{}\0{id}\0\0/srv\0{text}", 1000 * id);
        std::io::Write::write_all(&mut shell, report.as_bytes()).expect("report");
    };
    report(1, "echo remote one");
    report(2, "echo remote two");
    h.core_mut().connect_host("there");
    h.wait_until("the host", |core, _| {
        (core.servers.up().len() == 2).then_some(())
    });
    h.type_text("echo local one\n");
    h.wait_line("local one");

    // This host is the scope after the last.
    h.edit_config("[history]\nscope = \"host\"\n");
    h.type_text("one");
    h.key("ctrl+r");
    wait_history(&mut h, &["echo local one"]);
    h.key("ctrl+r");
    h.wait_until("both hosts", |core, _| {
        let hosts = history_search(core)?.rows.iter().map(|r| r.host.as_str());
        hosts.eq(["this machine", "there"]).then_some(())
    });
    h.key("down");
    h.key("alt+o");
    h.wait_until("why not", |core, _| {
        let notice = history_search(core)?.notice.as_deref()?;
        (notice == "That entry is of another host").then_some(())
    });
    h.key("enter");
    h.wait_screen("the command of the other host", |s| {
        s.trim_end().ends_with("$ echo remote one")
    });
}

/// A reboot under a running agent: its pane is back in the same conversation, started by the
/// shell from the user's own command, and a conversation the user ended stays ended.
#[test]
fn an_agent_is_back_in_its_conversation_after_a_restart() {
    let cli = workspace_cli();
    // Reports as an agent's hooks do, and shows what it was started with.
    let agent = r#"#!/bin/sh
id=conv-1
[ "$1" = --resume ] && id=$2
iskra set-agent-session --app claude-code --id "$id" --cwd "$PWD" --owner $$
echo "agent [$*] in ${PWD##*/}"
read -r line
iskra set-agent-session --clear --owner $$
echo "agent ended"
"#;
    let home = TestHome::with(&[("agent/claude", agent), ("config.toml", ""), ("work/x", "")]);
    let claude = home.path().join("agent/claude");
    std::fs::set_permissions(&claude, std::os::unix::fs::PermissionsExt::from_mode(0o755))
        .expect("make the agent executable");
    // `precmd` puts the agent on PATH, as direnv does: later than the startup files.
    let zshrc = format!(
        "PS1='$ '\nexport ISKRA_CONFIG='{home}/config.toml'\npath=('{cli}' $path)\n\
         precmd() {{ path=('{home}/agent' ${{path:#*/agent}}) }}\n",
        home = home.path().display(),
        cli = cli.parent().expect("a directory").display(),
    );
    std::fs::write(home.path().join(".zshrc"), zshrc).expect("write .zshrc");

    let mut server = TestServer::start_with_zsh(&home, "");
    let mut ctl = server.connect();
    let mut ask = |msg: &ClientMsg| -> ServerMsg {
        write_frame_blocking(&mut ctl, msg).expect("send");
        read_frame_blocking(&mut ctl)
            .expect("read")
            .expect("an answer")
    };
    let pane = match ask(&ClientMsg::NewSession {
        name: "main".to_string(),
        cols: 80,
        rows: 24,
        cwd: Some(home.path().join("work").display().to_string()),
        command: Vec::new(),
        pinned: false,
        hidden: false,
    }) {
        ServerMsg::PaneCreated { pane, .. } => pane,
        other => panic!("expected PaneCreated, got {other:?}"),
    };
    server.wait_capture_contains(pane, "$");
    let start = ClientMsg::SendText {
        pane,
        text: "claude --verbose\n".to_string(),
        refuse_if_waiting: false,
        bracketed: false,
        require_bracketed: false,
        require_agent: false,
    };
    assert_eq!(ask(&start), ServerMsg::Ok);
    server.wait_capture_contains(pane, "agent [--verbose] in work");

    // With a config that has an error nothing is resumed, and nothing is lost.
    let config = home.path().join("config.toml");
    std::fs::write(&config, "[terminal]\nshell = \n").expect("write config");
    server.restart();
    drop(server.connect());
    server.wait_capture_contains(PaneId(1), "syntax error");
    std::fs::write(&config, "").expect("write config");
    server.restart();

    let mut h = Harness::start_with_server(
        "an_agent_is_back_in_its_conversation_after_a_restart",
        server,
    );
    h.wait_line("agent [--resume conv-1] in work");
    assert!(h.screen().contains("iskra resume"), "{}", h.screen());
    h.type_in_program("bye\n");
    h.wait_line("agent ended");
    // Back in the shell, which can start it again; the user ended the conversation, so nothing
    // will.
    h.wait_prompt();
    let saved = h.home_server().saved_sessions_path();
    h.wait_until("the conversation to be forgotten", |_, _| {
        let saved = std::fs::read_to_string(&saved).ok()?;
        (saved.contains("work") && !saved.contains("conv-1")).then_some(())
    });
}

/// The Enter was pressed before the answer to what was typed was there, and is still held when the
/// search closes.
#[test]
fn an_enter_held_until_the_history_answers_does_not_run_the_command() {
    let home = TestHome::with(&[(".zshrc", "PS1='$ '\nbindkey -e\n")]);
    let mut h = Harness::start_with_zsh(
        "an_enter_held_until_the_history_answers_does_not_run_the_command",
        &home,
        "",
    );
    h.run_line("echo a-$((40+2))");
    h.run_line("echo b");
    h.key("ctrl+r");
    history_rows(&mut h);
    h.hold_key_until(&["a", "-"], "enter", |core| core.modal.is_none());
    h.wait_screen("the command on the line", |s| {
        s.contains("\n$ echo b\nb\n$ echo a-$((40+2))")
    });
    h.key("ctrl+u");
    h.type_text("echo last\n");
    h.wait_line("last");
    assert_eq!(h.screen().matches("\na-42").count(), 1, "{}", h.screen());
}

/// Keys pressed before the window has the search go to the terminal, and none of them may run what
/// is chosen in it.
#[test]
fn keys_typed_before_the_history_search_opens_do_not_reach_the_shell() {
    let home = TestHome::with(&[(".zshrc", "PS1='$ '\nbindkey -e\n")]);
    let mut h = Harness::start_with_zsh(
        "keys_typed_before_the_history_search_opens_do_not_reach_the_shell",
        &home,
        "",
    );
    h.run_line("echo a-$((40+2))");
    for early in [["ctrl+r", "e", "enter"], ["ctrl+r", "enter", "x"]] {
        h.keys_in_one_turn(&early);
        history_rows(&mut h);
        h.key("enter");
        h.wait_until("the search to close", |core, _| {
            core.modal.is_none().then_some(())
        });
        h.wait_screen("the command on the line", |s| {
            s.trim_end().ends_with("\n$ echo a-$((40+2))")
        });
        h.key("ctrl+u");
    }
    h.run_line("echo last");
    assert_eq!(h.screen().matches("\na-42").count(), 1, "{}", h.screen());
    assert!(h.screen().contains("\nlast"), "{}", h.screen());
}

#[test]
fn a_split_from_the_history_opens_where_the_command_ran_whatever_the_name() {
    let home = TestHome::with(&[
        (".zshrc", "PS1='$ '\nbindkey -e\n"),
        ("app/x", ""),
        ("app:8080/x", ""),
        ("only:7/x", ""),
    ]);
    let mut h = Harness::start_with_zsh(
        "a_split_from_the_history_opens_where_the_command_ran_whatever_the_name",
        &home,
        "",
    );
    let dir = home.path().display().to_string();
    for name in ["app:8080", "only:7"] {
        h.run_line(&format!("cd {dir}/{name}"));
        h.run_line(&format!("echo ran in {name}"));
        h.run_line(&format!("cd {dir}"));
    }
    for (count, name) in [(2, "app:8080"), (3, "only:7")] {
        h.type_text(&format!("echo {name}"));
        h.key("ctrl+r");
        wait_history(&mut h, &[&format!("echo ran in {name}")]);
        h.key("alt+s");
        let split = h.wait_until("the split", |core, _| {
            let panes = &core.layout.as_ref()?.panes;
            (panes.len() == count).then_some(core.focused_pane?)
        });
        h.wait_pane(split, "the command on its line", |s| {
            s.trim_end().ends_with(&format!("$ echo ran in {name}"))
        });
        h.key("ctrl+u");
        h.type_text("echo now in ${PWD##*/}.\n");
        h.wait_pane(split, "the directory", |s| {
            s.contains(&format!("\nnow in {name}."))
        });
        // The search opens on the directory.
        h.run_line("cd ..");
    }
}

/// The shell that asked for the search is not on screen any more.
#[test]
fn a_history_search_closes_when_the_window_shows_another_session() {
    let home = TestHome::with(&[(".zshrc", "")]);
    let slow = home.path().join("slow");
    // While there is a file `slow`, the shell does not get to read that the search is open.
    let zshrc = format!(
        "PS1='$ '\nbindkey -e\n\
         read() {{ while [[ -e '{}' ]]; do sleep 0.02; done; builtin read \"$@\" }}\n",
        slow.display()
    );
    std::fs::write(home.path().join(".zshrc"), zshrc).expect("write .zshrc");
    let mut h = Harness::start_with_zsh(
        "a_history_search_closes_when_the_window_shows_another_session",
        &home,
        "",
    );
    h.run_line("echo one");
    let first = h.core().focused_pane.expect("a pane");
    let session = h.core().session_name.clone();
    let new = ClientMsg::NewSession {
        name: "second".to_string(),
        cols: 80,
        rows: 24,
        cwd: None,
        command: Vec::new(),
        pinned: false,
        hidden: false,
    };
    let second = match h.cli_request(&new) {
        ServerMsg::PaneCreated { pane, .. } => pane,
        other => panic!("expected PaneCreated, got {other:?}"),
    };
    h.type_text("echo t");
    std::fs::write(&slow, "").expect("slow the shell down");
    // The `x` is still for the search.
    h.keys_in_one_turn(&["ctrl+r", "x"]);
    history_rows(&mut h);
    h.core_mut().focus_pane_in("second", second);
    h.wait_until("the other session without the search", |core, _| {
        (core.session_name == "second" && core.modal.is_none()).then_some(())
    });
    // The shell does not wait for an answer any more, and has its line.
    h.core_mut().focus_pane_in(&session, first);
    h.wait_until("the first session", |core, _| {
        (core.focused_pane == Some(first) && core.session_name == session).then_some(())
    });
    // Typed at the prompt, even if the shell gets to the search only now.
    h.type_text("wo\n");
    std::fs::remove_file(&slow).expect("let the shell go on");
    h.wait_line("two");
}

/// The terminal does not know a row for a prompt any more once a resize has wrapped it anew.
#[test]
fn a_failed_command_keeps_its_bar_when_the_window_changes_its_width() {
    let zshrc = "PS1='$ '\nbindkey -e\nf() { print $1; return 3 }\n\
                 full() { print -n '\\e[?1049hfull screen\\n'; read; print -n '\\e[?1049l' }\n";
    let home = TestHome::with(&[(".zshrc", zshrc)]);
    let mut h = Harness::start_with_zsh(
        "a_failed_command_keeps_its_bar_when_the_window_changes_its_width",
        &home,
        "",
    );
    let width = |h: &mut Harness, width: u32| {
        let cols = |core: &super::AppCore| Some(core.frames.get(&core.focused_pane?)?.cols);
        let before = cols(h.core());
        let info = h.core().window_info;
        h.core_mut().on_configure(Some(width), Some(700), info);
        h.core_mut().after_configure();
        h.wait_until("the new width", |core, _| {
            (cols(core) != before).then_some(())
        });
    };
    let bars = |h: &mut Harness, when: &str, want: usize| {
        h.wait_until(when, |core, _| {
            let marks = failure_marks(core);
            let all = marks.iter().all(|m| m[0].starts_with("$ f "));
            (all && marks.len() == want).then_some(())
        });
    };
    width(&mut h, 500);
    // The next prompt is drawn with the new width for sure.
    h.run_line("print narrow");
    // The first scrolls away and comes back.
    h.run_line(&format!("f first {}", "x".repeat(80)));
    h.run_line("seq 60");
    h.run_line(&format!("f second {}", "y".repeat(80)));
    bars(&mut h, "a bar", 1);
    width(&mut h, 1300);
    bars(&mut h, "the bar in the wide window", 1);
    h.run_line("print next");
    bars(&mut h, "the bar after another command", 1);
    width(&mut h, 480);
    h.run_line("print again");
    bars(&mut h, "the bar in the narrow window", 1);
    // Under a full-screen program, too, which has a screen of its own.
    h.run_line(&format!("f third {}", "z".repeat(80)));
    bars(&mut h, "two bars", 2);
    h.type_text("full\n");
    h.wait_line("full screen");
    width(&mut h, 1300);
    h.type_in_program("\n");
    h.wait_prompt();
    h.run_line("print more");
    bars(&mut h, "two bars after the program", 2);
    h.edit_config("[keys.direct]\n\"ctrl+shift+k\" = \"failed_command_prev\"\n");
    for _ in 0..3 {
        h.key("ctrl+shift+k");
    }
    h.wait_until("the first one at the top", |core, _| {
        let marks = failure_marks(core);
        marks
            .first()?
            .first()?
            .starts_with("$ f first")
            .then_some(())
    });
    h.key("ctrl+shift+j");

    // What is wiped still loses it.
    h.type_text("q");
    h.key("backspace");
    h.key("ctrl+l");
    bars(&mut h, "no bar on a wiped screen", 0);
}

/// What `direnv` says before a prompt belongs to neither the prompt nor the last command.
#[test]
fn a_hook_that_prints_before_the_prompt_is_not_marked() {
    let zshrc = "PS1='$ '\nhook() { print 'direnv: loading' }\nprecmd_functions+=(hook)\n";
    let home = TestHome::with(&[(".zshrc", zshrc)]);
    let mut h = Harness::start_with_zsh(
        "a_hook_that_prints_before_the_prompt_is_not_marked",
        &home,
        "",
    );
    h.run_line("seq 60");
    h.run_line("(print two; exit 3)");
    h.wait_until("the bar beside the command only", |core, _| {
        (failure_marks(core) == [["$ (print two; exit 3)"]]).then_some(())
    });
    let pane = h.core().focused_pane.expect("a pane");
    let last_output = ClientMsg::QueryCommandOutput {
        pane,
        at_row: None,
        yank: true,
        source: iskra_proto::WireBlockSource::Command,
    };
    match h.cli_request(&last_output) {
        ServerMsg::CommandOutputRange { text, .. } => assert_eq!(text.as_deref(), Some("two")),
        other => panic!("expected the output, got {other:?}"),
    }
}

/// The time marks on the focused pane, top to bottom: the text of the row each is on, and what
/// it says after the time.
fn time_marks(core: &super::AppCore) -> Vec<(String, String)> {
    let Some((pane, frame)) = core
        .focused_pane
        .and_then(|pane| Some((pane, core.frames.get(&pane)?)))
    else {
        return Vec::new();
    };
    let mut marks = core.time_marks(pane);
    marks.sort_by_key(|m| m.row);
    marks
        .into_iter()
        .map(|m| {
            let row: String = (0..frame.cols)
                .filter_map(|col| Some(frame.cell(m.row, col)?.text.as_str()))
                .collect();
            let (time, outcome) = m.text.split_at(8);
            assert!(
                time.bytes().filter(u8::is_ascii_digit).count() == 6,
                "{time}"
            );
            // A duration depends on the machine.
            let outcome = outcome
                .split(" · ")
                .map(|part| if part.ends_with("ms") { "ms" } else { part })
                .collect::<Vec<_>>()
                .join(" ");
            (row.trim().to_string(), outcome.trim().to_string())
        })
        .collect()
}

#[test]
fn time_marks_label_commands_also_those_run_before_they_were_shown() {
    // A prompt of an empty line, the directory and the input, as themes like starship print.
    // `wipe` prints what `clear` does, which is not installed everywhere.
    let zshrc = "PS1=$'\\n~\\n$ '\nwipe() { print -n '\\e[H\\e[2J\\e[3J' }\n";
    let home = TestHome::with(&[(".zshrc", zshrc)]);
    let mut h = Harness::start_with_zsh(
        "time_marks_label_commands_also_those_run_before_they_were_shown",
        &home,
        "",
    );
    fn expect(h: &mut Harness, what: &str, outcomes: &[&str]) {
        let expected: Vec<(String, String)> = outcomes
            .iter()
            .map(|o| ("~".to_string(), (*o).to_string()))
            .collect();
        h.wait_until(what, |core, _| (time_marks(core) == expected).then_some(()));
    }
    h.type_text("print one\n");
    h.wait_line("one");
    h.wait_prompt();
    h.type_text("(print two; exit 3)\n");
    h.wait_line("two");
    h.wait_prompt();
    assert_eq!(time_marks(h.core()), []);

    h.key("ctrl+b");
    h.key("t");
    expect(&mut h, "both commands labelled", &["ms", "ms exit 3"]);

    // One that runs now, and an Enter on an empty line, which is no command.
    h.type_text("read answer\n");
    expect(
        &mut h,
        "the running command labelled",
        &["ms", "ms exit 3", "running"],
    );
    h.type_in_program("x\n");
    h.wait_until("the command to end", |core, _| {
        time_marks(core)
            .last()
            .is_some_and(|(_, outcome)| outcome != "running")
            .then_some(())
    });
    h.wait_prompt();
    h.type_text("\n");
    h.wait_prompt();
    assert_eq!(time_marks(h.core()).len(), 3);

    // Scrolled away and found again in the scrollback.
    h.type_text("seq 200\n");
    h.wait_line("200");
    expect(&mut h, "no label left on screen", &[]);
    h.key("shift+home");
    h.wait_until("the labels in the scrollback", |core, _| {
        (time_marks(core).len() == 4).then_some(())
    });
    let rows: Vec<String> = time_marks(h.core()).into_iter().map(|m| m.0).collect();
    assert_eq!(rows, ["~"; 4]);
    h.key("shift+end");
    expect(&mut h, "no label at the bottom", &[]);

    // Splitting the pane makes every row narrower and the shell draws its prompt again.
    h.wait_prompt();
    h.type_text("print narrow\n");
    h.wait_line("narrow");
    expect(&mut h, "a label before the split", &["ms"]);
    h.wait_prompt();
    h.key("ctrl+b");
    h.key("%");
    h.wait_until("two panes", |core, _| {
        (core.layout.as_ref()?.panes.len() == 2).then_some(())
    });
    h.key("ctrl+b");
    h.key("h");
    expect(&mut h, "the label after the split", &["ms"]);

    // Wiped rows take their labels along, by a command and by Ctrl+L at the prompt.
    h.wait_prompt();
    h.type_text("wipe; print cleared\n");
    h.wait_line("cleared");
    h.wait_prompt();
    expect(&mut h, "no label on a cleared screen", &[]);
    h.type_text("print three\n");
    h.wait_line("three");
    expect(&mut h, "a label after clearing", &["ms"]);
    h.wait_prompt();
    h.key("ctrl+l");
    expect(&mut h, "no label after Ctrl+L", &[]);
    h.wait_prompt();

    h.type_text("print four\n");
    h.wait_line("four");
    h.wait_until("a label after Ctrl+L", |core, _| {
        (time_marks(core).len() == 1).then_some(())
    });
    // An alternate-screen app emitting OSC 133 must not end the outer command's running mark.
    h.wait_prompt();
    h.type_text("(print -n '\\e[?1049h\\e]133;A\\a\\e]133;C\\a\\e[?1049l'; print alt; exit 2)\n");
    h.wait_line("alt");
    h.wait_prompt();
    h.wait_until(
        "alt-screen OSC 133 leaves the outer command's duration and exit code intact",
        |core, _| {
            let marks = time_marks(core);
            (marks.len() == 2 && marks[1] == ("~".to_string(), "ms exit 2".to_string()))
                .then_some(())
        },
    );
    h.key("ctrl+b");
    h.key("t");
    assert_eq!(time_marks(h.core()), []);
}

/// What the bars on the focused pane are beside, top to bottom: the text of the rows of each.
fn failure_marks(core: &super::AppCore) -> Vec<Vec<String>> {
    let Some((pane, frame)) = core
        .focused_pane
        .and_then(|pane| Some((pane, core.frames.get(&pane)?)))
    else {
        return Vec::new();
    };
    let mut marks = core.failure_marks(pane);
    marks.sort_by_key(|m| m.row);
    let row_text = |row: u16| -> String {
        let cells = (0..frame.cols).filter_map(|col| Some(frame.cell(row, col)?.text.as_str()));
        cells.collect::<String>().trim().to_string()
    };
    marks
        .into_iter()
        .map(|m| (m.row..m.row + m.rows).map(row_text).collect())
        .collect()
}

#[test]
fn failed_commands_are_marked_and_can_be_jumped_to() {
    let home = TestHome::with(&[(".zshrc", "PS1=$'\\n~\\n$ '\n")]);
    let mut h =
        Harness::start_with_zsh("failed_commands_are_marked_and_can_be_jumped_to", &home, "");
    let keys = "[keys.direct]
\"ctrl+shift+j\" = \"failed_command_next\"
\
                \"ctrl+shift+k\" = \"failed_command_prev\"
";
    h.edit_config(keys);
    let first = ["~", "$ (print one; exit 3)"].map(str::to_string).to_vec();
    let second = ["~", "$ (print two; exit 1)"].map(str::to_string).to_vec();

    h.type_text("(print one; exit 3)\n");
    h.wait_line("one");
    h.wait_until("a bar beside the prompt and the command", |core, _| {
        (failure_marks(core) == [first.clone()]).then_some(())
    });
    // Neither one that worked nor one the user stopped, or suspended.
    h.wait_prompt();
    // The program says so itself, so it has the terminal, and gets the Ctrl+C, by then.
    h.type_text("sh -c 'echo fine; exec sleep 30'\n");
    h.wait_line("fine");
    h.key("ctrl+c");
    h.wait_prompt();
    h.type_text("sh -c 'echo held; exec sleep 30'\n");
    h.wait_line("held");
    h.key("ctrl+z");
    h.wait_prompt();
    h.run_line("kill %1; wait");
    h.type_text("(print two; exit 1)\n");
    h.wait_line("two");
    h.wait_until("a bar beside the second failure", |core, _| {
        (failure_marks(core) == [first.clone(), second.clone()]).then_some(())
    });

    h.wait_prompt();
    h.type_text("seq 200\n");
    h.wait_line("200");
    h.wait_prompt();
    assert_eq!(failure_marks(h.core()), Vec::<Vec<String>>::new());

    // Each jump puts the command at the top of the pane.
    fn at_top(h: &mut Harness, what: &str, command: &[String]) {
        h.wait_until(what, |core, _| {
            let pane = core.focused_pane?;
            let marks = core.failure_marks(pane);
            let top = marks.iter().any(|m| m.row == 0);
            (top && failure_marks(core).first()?.as_slice() == command).then_some(())
        });
    }
    h.key("ctrl+shift+k");
    at_top(&mut h, "the last failure at the top", &second);
    h.key("ctrl+shift+k");
    at_top(&mut h, "the one before it", &first);
    h.key("ctrl+shift+j");
    at_top(&mut h, "the last one again", &second);
    h.key("ctrl+shift+j");
    h.wait_until("back at the bottom", |core, _| {
        let sb = core.pane_scrollbars.get(&core.focused_pane?)?;
        (sb.offset + sb.len == sb.total).then_some(())
    });

    // In copy mode the cursor goes there.
    h.key("ctrl+shift+x");
    h.key("ctrl+shift+k");
    h.key("ctrl+shift+k");
    h.wait_until("the cursor on the first failure", |core, _| {
        let row = core.copy_mode.as_ref()?.cursor.0;
        let sb = core.pane_scrollbars.get(&core.focused_pane?)?;
        let marks = core.failure_marks(core.focused_pane?);
        let first = marks.iter().map(|m| sb.offset + u64::from(m.row)).min()?;
        (row == first && failure_marks(core).len() == 2).then_some(())
    });

    // Jumps of two kinds without waiting for the first one's answer: the prompt after it.
    h.key("G");
    h.key("ctrl+shift+k");
    h.key("ctrl+shift+k");
    h.key("}");
    h.wait_until("the cursor on the command after it", |core, _| {
        let cm = core.copy_mode.as_ref()?;
        let sb = core.pane_scrollbars.get(&core.focused_pane?)?;
        let frame = core.frames.get(&cm.pane)?;
        let below = u16::try_from(cm.cursor.0.checked_sub(sb.offset)? + 2).ok()?;
        let cells = (0..frame.cols).filter_map(|col| Some(frame.cell(below, col)?.text.as_str()));
        let text = cells.collect::<String>();
        text.contains("echo fine").then_some(())
    });
    h.key("escape");
    h.key("shift+end");

    // The bar stays beside what is left of the command when its first row is off the screen.
    h.key("ctrl+shift+k");
    at_top(&mut h, "the second failure at the top", &second);
    h.edit_config(&format!("{keys}\"shift+page_down\" = \"scroll_down:1\"\n"));
    h.key("shift+page_down");
    h.wait_until("a bar beside the row that is left", |core, _| {
        (failure_marks(core) == [second[1..].to_vec()]).then_some(())
    });
    h.key("shift+end");

    // Ctrl+L on a full screen moves the old prompt into the scrollback.
    h.wait_prompt();
    h.key("ctrl+l");
    h.wait_until("a cleared screen", |core, _| {
        let row = |row: u16| -> String {
            let frame = core.focused_pane.and_then(|p| core.frames.get(&p));
            let cell = |col| Some(frame?.cell(row, col)?.text.as_str());
            (0..5).filter_map(cell).collect()
        };
        (row(2).starts_with('$') && row(4).trim().is_empty()).then_some(())
    });
    h.type_text("(print three; exit 4)\n");
    h.wait_line("three");
    h.wait_until("a bar beside the command after Ctrl+L", |core, _| {
        (failure_marks(core) == [["$ (print three; exit 4)".to_string()]]).then_some(())
    });

    h.edit_config(&format!("[window]\nfailure_marks = false\n{keys}"));
    h.wait_until("no bars once turned off", |core, _| {
        failure_marks(core).is_empty().then_some(())
    });
}

#[test]
fn a_failed_command_is_marked_when_its_output_arrives_with_its_start() {
    let mut h = Harness::start("a_failed_command_is_marked_when_its_output_arrives_with_its_start");
    let output = (1..=200).map(|n| format!("{n}\r\n")).collect::<String>();
    let burst = format!(
        "\x1b]133;A\x07~\r\n$ burst\r\n\x1b]133;C\x07{output}\x1b]133;D;1\x07\x1b]133;A\x07"
    );
    let path = escape_file("burst", &burst);
    h.type_text(&format!("cat {}\n", path.display()));
    h.wait_line("200");
    h.key("shift+home");
    h.wait_until("the bar in the scrollback", |core, _| {
        (failure_marks(core) == [["~", "$ burst"]]).then_some(())
    });
}

/// A file of escape sequences for a scenario's pane to `cat`, so it need not be typed. Returns its
/// path.
fn escape_file(name: &str, contents: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("iskra-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let path = dir.join("seq.txt");
    std::fs::write(&path, contents).expect("escape file");
    path
}

/// The image upload the GUI has queued for `image_id` in `pane`.
fn queued_upload(
    core: &crate::app::AppCore,
    pane: PaneId,
    image_id: u32,
) -> Option<crate::images::CompletedImage> {
    core.images
        .queued_ops()
        .iter()
        .rev()
        .find_map(|op| match op {
            crate::images::ImageOp::Upload(img) if img.key == (pane, image_id) => Some(img.clone()),
            _ => None,
        })
}

#[test]
fn a_unicode_placeholder_shows_its_slice_of_the_image() {
    let mut h = Harness::start("a_unicode_placeholder_shows_its_slice_of_the_image");
    let pane = h.core().focused_pane.expect("a pane");
    // A 2x2 image (id 7), a virtual placement of it two cells wide, and the two placeholder
    // cells (image row 0, columns 0 and 1, the image id in the 256-color foreground) before a
    // word, as tmux passes them on.
    let seq = escape_file(
        "placeholder",
        concat!(
            "\x1b_Ga=t,f=32,s=2,v=2,i=7,q=2;/wAA/wD/AP8AAP//////gA==\x1b\\",
            "\x1b_Ga=p,i=7,U=1,c=2,r=1,q=2\x1b\\",
            "\x1b[38;5;7m\u{10EEEE}\u{0305}\u{0305}\u{10EEEE}\u{0305}\u{030D}\x1b[0m",
            "placed\n",
        ),
    );
    h.type_text(&format!("cat {}\n", seq.display()));
    // The placeholders are blank cells, so the line reads as the word alone.
    h.wait_line("placed");
    let (row, _) = h.locate_line("placed");

    let placement = h.wait_until("a placement for the placeholder cells", |core, _| {
        core.pane_placements
            .get(&pane)?
            .iter()
            .find(|p| p.image_id == 7)
            .copied()
    });
    assert_eq!((placement.col, placement.row), (0, i32::from(row)));
    assert_eq!(placement.layer, iskra_proto::WireImageLayer::BelowText);
    assert_eq!(
        (placement.source_width, placement.source_height),
        (2, 2),
        "two cells for a square image of one row: all of it"
    );
    let image = h.wait_until("the image's pixels", |core, _| queued_upload(core, pane, 7));
    assert_eq!((image.width, image.height), (2, 2));
}

#[test]
fn turning_graphics_off_takes_the_images_off_the_screen() {
    let mut h = Harness::start("turning_graphics_off_takes_the_images_off_the_screen");
    let pane = h.core().focused_pane.expect("a pane");
    let seq = escape_file(
        "graphics-off",
        "\x1b_Ga=T,f=32,s=2,v=2,i=7,q=2;/wAA/wD/AP8AAP//////gA==\x1b\\\nshown\n",
    );
    h.type_text(&format!("cat {}\n", seq.display()));
    h.wait_line("shown");
    let placed = |core: &super::AppCore| {
        let placements = core.pane_placements.get(&pane);
        placements.is_some_and(|p| p.iter().any(|p| p.image_id == 7))
    };
    h.wait_until("the image", |core, _| placed(core).then_some(()));
    h.wait_prompt();
    h.edit_config("[graphics]\nenabled = false\n");
    h.wait_until("no image, with nothing printed", |core, _| {
        (!placed(core)).then_some(())
    });
}

#[test]
fn a_gpu_reset_brings_the_images_back_and_turns_the_shader_off() {
    let mut h = Harness::start("a_gpu_reset_brings_the_images_back_and_turns_the_shader_off");
    let pane = h.core().focused_pane.expect("a pane");
    let seq = escape_file(
        "reset",
        "\x1b_Ga=T,f=32,s=2,v=2,i=7,q=2;/wAA/wD/AP8AAP//////gA==\x1b\\\nshown\n",
    );
    h.type_text(&format!("cat {}\n", seq.display()));
    let image = h.wait_until("the image", |core, _| queued_upload(core, pane, 7));
    let shader = h.server_dir().join("plain.glsl");
    std::fs::write(
        &shader,
        "void mainImage(out vec4 c, in vec2 p) { c = texture(iChannel0, p / iResolution.xy); }\n",
    )
    .expect("write the shader");
    let config = format!("[shader]\npath = \"{}\"\n", shader.display());
    h.edit_config(&config);
    assert!(h.core().custom_shader.is_some());

    // The renderer has uploaded the image, and then its textures are gone.
    h.core_mut().images.take_ops();
    h.core_mut().on_renderer_lost();
    let again = h.wait_until("the image again", |core, _| queued_upload(core, pane, 7));
    assert_eq!(again, image);
    assert!(h.core().custom_shader.is_none());
    wait_toast_body(&mut h, "Shader off");
    h.edit_config(&config);
    assert!(h.core().custom_shader.is_some());
}

#[test]
fn a_gui_attached_through_iskra_remote_gets_images_compressed() {
    let mut h = Harness::start_remote(
        "a_gui_attached_through_iskra_remote_gets_images_compressed",
        "build-box",
    );
    let pane = h.core().focused_pane.expect("a pane");
    assert_image_arrives_compressed(&mut h, pane, "remote-image");
}

/// `cat` a 64x64 transparent image (id 88, 16 KiB of zero bytes, which zstd shrinks to a few
/// bytes) in `pane`, and check that its pixels arrived compressed.
fn assert_image_arrives_compressed(h: &mut Harness, pane: PaneId, name: &str) {
    let payload = format!("{}AA==", "AAAA".repeat(16384 / 3));
    let mut seq = String::new();
    let parts: Vec<&str> = payload
        .as_bytes()
        .chunks(4096)
        .map(|c| std::str::from_utf8(c).expect("base64"))
        .collect();
    for (i, part) in parts.iter().enumerate() {
        let more = u8::from(i + 1 < parts.len());
        let control = if i == 0 {
            format!("a=T,f=32,s=64,v=64,i=88,q=2,m={more}")
        } else {
            format!("m={more}")
        };
        seq.push_str(&format!("\x1b_G{control};{part}\x1b\\"));
    }
    seq.push_str("\nsent\n");
    let path = escape_file(name, &seq);
    h.type_text(&format!("cat {}\n", path.display()));

    let image = h.wait_until("the image's pixels", |core, _| {
        queued_upload(core, pane, 88)
    });
    assert_eq!(image.rgba, vec![0u8; 16384]);
    let traffic = h.core().images.traffic();
    assert_eq!(traffic.pixel_bytes, 16384);
    assert!(
        traffic.wire_bytes < 1024,
        "compressed on the wire: {traffic:?}"
    );
}

#[test]
fn copy_mode_entered_scrolled_back_stays_there_as_output_arrives() {
    let mut h = Harness::start("copy_mode_entered_scrolled_back_stays_there_as_output_arrives");
    let pane = h.core().focused_pane.expect("attached");
    // More output after a pause, which lands while the scenario reads history.
    h.type_text("seq 1 300; read go; seq 1001 1040\n");
    h.wait_line("300");
    let (row, col) = h.locate_line("300");
    let top = |screen: &str| {
        screen
            .lines()
            .next()
            .and_then(|l| l.trim().parse::<u32>().ok())
    };

    // Scrolled back with the wheel, then into copy mode: the keys that open it are no
    // keystroke for the pane and leave the view where it is.
    let reading_top = top(&h.screen()).expect("a number on the first row") - 15;
    h.scroll(row, col, -5);
    h.wait_screen("the view fifteen lines further back", |screen| {
        top(screen) == Some(reading_top)
    });
    let reading = h.screen();
    h.key("ctrl+shift+x");
    h.wait_until("copy mode", |core, _| core.copy_mode.as_ref().map(|_| ()));
    h.pump();
    assert_eq!(h.screen(), reading, "entering copy mode moved the view");

    // The output arrives. Copy mode reads on where it was.
    let before = h.core().pane_scrollbars[&pane].total;
    let reply = h.cli_request(&ClientMsg::SendText {
        pane,
        text: "\n".to_string(),
        refuse_if_waiting: false,
        bracketed: false,
        require_bracketed: false,
        require_agent: false,
    });
    assert_eq!(reply, ServerMsg::Ok);
    h.wait_until("the new rows", |core, _| {
        (core.pane_scrollbars.get(&pane)?.total >= before + 40).then_some(())
    });
    assert!(h.core().copy_mode.is_some(), "copy mode stays open");
    assert_eq!(h.screen(), reading, "the output moved the view");

    // Leaving copy mode goes back to the bottom, where the output is.
    h.key("escape");
    h.wait_line("1040");
}

#[test]
fn copy_mode_holds_the_view_while_output_arrives() {
    let mut h = Harness::start("copy_mode_holds_the_view_while_output_arrives");
    let pane = h.core().focused_pane.expect("attached");
    // Output in parts, each after a line the scenario sends.
    h.type_text("seq 1 300; read a; seq 1001 1040; read b; seq 2001 2040; read c; seq 3001 3040\n");
    h.wait_line("300");
    fn more_output(h: &mut Harness, pane: PaneId) {
        let before = h.core().pane_scrollbars[&pane].total;
        let reply = h.cli_request(&ClientMsg::SendText {
            pane,
            text: "\n".to_string(),
            refuse_if_waiting: false,
            bracketed: false,
            require_bracketed: false,
            require_agent: false,
        });
        assert_eq!(reply, ServerMsg::Ok);
        h.wait_until("the next part of the output", |core, _| {
            (core.pane_scrollbars.get(&pane)?.total >= before + 40).then_some(())
        });
    }
    let position = |core: &super::AppCore| {
        crate::renderer::scroll_position_label(*core.pane_scrollbars.get(&pane)?)
    };

    // Copy mode opened at the bottom holds the text there. The output goes below it, and the
    // status bar says how far.
    h.key("ctrl+shift+x");
    h.wait_until("copy mode", |core, _| core.copy_mode.as_ref().map(|_| ()));
    let reading = h.screen();
    more_output(&mut h, pane);
    assert_eq!(h.screen(), reading, "output moved the text in copy mode");
    assert!(position(h.core()).is_some(), "no word of the output below");

    // `G` goes to the bottom, and holds the text there too.
    h.type_text("G");
    h.wait_line("1040");
    let reading = h.screen();
    more_output(&mut h, pane);
    assert_eq!(h.screen(), reading, "output moved the text after `G`");

    // A yank leaves copy mode on the bottom it held, so the pane is followed again.
    h.type_text("kVy");
    h.wait_until("the line on the clipboard", |_, effects| {
        clipboard_sets(effects)
            .iter()
            .any(|text| text.trim() == "1040")
            .then_some(())
    });
    h.wait_until("copy mode to close", |core, _| {
        core.copy_mode.is_none().then_some(())
    });
    h.wait_line("2040");
    assert_eq!(position(h.core()), None);

    // Scrolled back in copy mode, a yank leaves the view where it was: that is where the
    // reader is, not at the bottom.
    h.key("ctrl+shift+x");
    h.wait_until("copy mode", |core, _| core.copy_mode.as_ref().map(|_| ()));
    h.key("ctrl+u");
    h.wait_until("the view scrolled back", |core, _| {
        position(core).map(|_| ())
    });
    let reading = h.screen();
    more_output(&mut h, pane);
    assert_eq!(h.screen(), reading, "output moved the text scrolled back");
    h.type_text("Vy");
    h.wait_until("copy mode to close", |core, _| {
        core.copy_mode.is_none().then_some(())
    });
    h.pump();
    assert_eq!(h.screen(), reading, "the yank took the view away");
    assert!(position(h.core()).is_some());
}

#[test]
fn switching_panes_from_copy_mode_exits_copy_mode_and_keeps_scroll_position() {
    let mut h =
        Harness::start("switching_panes_from_copy_mode_exits_copy_mode_and_keeps_scroll_position");
    let left = h.core().focused_pane.expect("attached");
    h.type_text("seq 1 300; read go; seq 1001 1040\n");
    h.wait_line("300");

    h.key("ctrl+b");
    h.key("%");
    let right = h.wait_until("a second pane with focus", |core, _| {
        (core.layout.as_ref()?.panes.len() == 2).then_some(())?;
        core.focused_pane.filter(|p| *p != left)
    });

    // Focus left, enter copy mode, and scroll up into history.
    h.key("alt+left");
    h.wait_until("focus on left", |core, _| {
        (core.focused_pane == Some(left)).then_some(())
    });
    h.key("ctrl+shift+x");
    h.wait_until("copy mode on left", |core, _| {
        (core.copy_mode.as_ref()?.pane == left).then_some(())
    });
    let before_off = h.core().pane_scrollbars[&left].offset;
    h.key("ctrl+u");
    h.wait_until("left scrolled back", |core, _| {
        (core.pane_scrollbars.get(&left)?.offset < before_off).then_some(())
    });
    let after_u = h.core().pane_scrollbars[&left].offset;

    // Leader pressed twice sends the prefix key to copy mode (`Ctrl+b` vi page-up).
    h.key("ctrl+b");
    assert!(
        h.core().keys.is_leader_active(),
        "leader activates in copy mode"
    );
    h.key("ctrl+b");
    assert!(!h.core().keys.is_leader_active());
    h.wait_until("left paged further up", |core, _| {
        (core.pane_scrollbars.get(&left)?.offset < after_u).then_some(())
    });
    let reading_left = h.pane_screen(left);
    let reading_off = h.core().pane_scrollbars[&left].offset;

    // Direct pane focus (`Alt+Right`) switches to right, exits copy mode, and preserves left's
    // scroll position even while new output arrives in left.
    h.key("alt+right");
    h.wait_until("focus moved to right and copy mode closed", |core, _| {
        (core.focused_pane == Some(right) && core.copy_mode.is_none()).then_some(())
    });
    let before_total = h.core().pane_scrollbars[&left].total;
    let reply = h.cli_request(&ClientMsg::SendText {
        pane: left,
        text: "\n".to_string(),
        refuse_if_waiting: false,
        bracketed: false,
        require_bracketed: false,
        require_agent: false,
    });
    assert_eq!(reply, ServerMsg::Ok);
    h.wait_until("new output arrived in left", |core, _| {
        (core.pane_scrollbars.get(&left)?.total >= before_total + 40).then_some(())
    });
    assert_eq!(
        h.pane_screen(left),
        reading_left,
        "left's scroll position stayed put after switching away from copy mode"
    );
    assert_eq!(h.core().pane_scrollbars[&left].offset, reading_off);

    // Typing works normally in right.
    h.type_text("echo right-is-live\n");
    h.wait_line("right-is-live");

    // Leader pane focus (`Ctrl+b h`) also switches panes from copy mode.
    h.key("ctrl+shift+x");
    h.wait_until("copy mode on right", |core, _| {
        (core.copy_mode.as_ref()?.pane == right).then_some(())
    });
    h.key("ctrl+b");
    assert!(h.core().keys.is_leader_active());
    h.key("h");
    h.wait_until("focus back on left and copy mode closed", |core, _| {
        (core.focused_pane == Some(left) && core.copy_mode.is_none()).then_some(())
    });
    assert_eq!(
        h.pane_screen(left),
        reading_left,
        "left kept its scroll position on return"
    );
}

// ---- One window, several servers (ADR-0029) ---------------------------------------------------

/// The window's server for `host`, once it is connected.
fn wait_host_up(h: &mut Harness, host: &str) -> ServerId {
    h.wait_until(&format!("{host} to connect"), |core, _| {
        let id = core.servers.find_host(host)?;
        core.servers.get(id)?.is_up().then_some(id)
    })
}

/// A new session `name` on `remote`, and its pane.
fn new_session_on(remote: &iskra_server::testing::TestServer, name: &str) -> PaneId {
    let mut ctl = remote.connect();
    let reply = Harness::cli_reply(&mut {
        iskra_proto::framing::write_frame_blocking(
            &mut ctl,
            &ClientMsg::NewSession {
                name: name.to_string(),
                cols: 80,
                rows: 24,
                cwd: None,
                command: Vec::new(),
                pinned: false,
                hidden: false,
            },
        )
        .expect("ask for a session");
        ctl
    });
    match reply {
        ServerMsg::PaneCreated { pane, .. } => pane,
        other => panic!("expected PaneCreated, got {other:?}"),
    }
}

/// What `remote` says it holds in `pane` now.
fn capture_on(remote: &iskra_server::testing::TestServer, pane: PaneId) -> String {
    let mut ctl = remote.connect();
    iskra_proto::framing::write_frame_blocking(
        &mut ctl,
        &ClientMsg::CapturePane { pane, lines: None },
    )
    .expect("ask for the pane's text");
    match Harness::cli_reply(&mut ctl) {
        ServerMsg::CapturedText { text, .. } => text,
        other => panic!("expected CapturedText, got {other:?}"),
    }
}

/// How many windows `server` says show its session `name`.
fn attached_on(server: &iskra_server::testing::TestServer, name: &str) -> u32 {
    let mut ctl = server.connect();
    iskra_proto::framing::write_frame_blocking(&mut ctl, &ClientMsg::ListSessions)
        .expect("list sessions");
    match Harness::cli_reply(&mut ctl) {
        ServerMsg::Sessions(list) => list
            .iter()
            .find(|s| s.name == name)
            .map_or(0, |s| s.attached_clients),
        other => panic!("expected Sessions, got {other:?}"),
    }
}

/// Focus the sidebar and move its cursor onto the first row `is` picks.
fn select_sidebar_row(h: &mut Harness, what: &str, is: impl Fn(&SidebarRow) -> bool) {
    if !h.core().sidebar.dock_focused() {
        h.key("ctrl+b");
        h.key("B");
    }
    h.wait_until(&format!("{what} in the sidebar"), |core, _| {
        core.sidebar
            .visible_rows(&core.session_name)
            .iter()
            .position(&is)
    });
    // Rows come and go while servers report: look for the row again at every step.
    for _ in 0..40 {
        let core = h.core();
        let rows = core.sidebar.visible_rows(&core.session_name);
        if rows.get(core.sidebar.selected_idx).is_some_and(&is) {
            return;
        }
        h.key("j");
    }
    panic!("could not reach the row for {what}");
}

/// Show `session` of `host` through the sidebar, and wait until the window shows it.
fn show_host_session(h: &mut Harness, host: &str, server: ServerId, session: &str) {
    select_sidebar_row(h, &format!("{host}:{session}"), |r| {
        matches!(r, SidebarRow::Session { server: s, host: Some(h), name, .. }
            if *s == server && h == host && name == session)
    });
    h.key("enter");
    h.wait_until(
        &format!("the window to show {host}:{session}"),
        |core, _| {
            (core.servers.shown == server
                && core.session_name == session
                && core.shown_notice.is_none()
                && core
                    .focused_pane
                    .is_some_and(|p| core.frames.contains_key(&p)))
            .then_some(())
        },
    );
}

#[test]
fn the_window_shows_a_session_of_another_host_and_comes_back() {
    let mut h = Harness::start_with_hosts(
        "the_window_shows_a_session_of_another_host_and_comes_back",
        &["box"],
    );
    let home_pane = h.core().focused_pane.expect("attached");
    let box_id = wait_host_up(&mut h, "box");
    let remote = h.host_server("box");
    let work = new_session_on(&remote, "work");

    // The sidebar lists both machines; the other one's sessions are `box:work`.
    show_host_session(&mut h, "box", box_id, "work");
    assert_eq!(h.core().focused_pane, Some(work));
    assert!(
        h.core().window_title.contains("box:work"),
        "{}",
        h.core().window_title
    );
    // The window left its home session for box's, which now has it.
    let home = Rc::clone(h.home_server());
    h.wait_until("home to count one window fewer", |_, _| {
        (attached_on(&home, "main") == 0).then_some(())
    });
    assert_eq!(attached_on(&remote, "work"), 1);

    // Keys reach box's pane, and only it.
    h.wait_prompt();
    h.type_text("echo ON_$((40+2))_BOX\n");
    h.wait_line("ON_42_BOX");
    assert!(capture_on(&remote, work).contains("ON_42_BOX"));
    assert!(!capture_on(&home, home_pane).contains("ON_42_BOX"));

    // Back to the home session through the sidebar.
    select_sidebar_row(&mut h, "the home session", |r| {
        matches!(r, SidebarRow::Session { server, host: None, name, .. }
            if *server == ServerId::HOME && name == "main")
    });
    h.key("enter");
    h.wait_until("the window back home", |core, _| {
        (core.servers.shown == ServerId::HOME && core.focused_pane == Some(home_pane)).then_some(())
    });
    h.wait_until("box to count one window fewer", |_, _| {
        (attached_on(&remote, "work") == 0).then_some(())
    });
    assert_eq!(attached_on(&home, "main"), 1);
}

/// Whether `server` holds a session `name`.
fn has_session(server: &iskra_server::testing::TestServer, name: &str) -> bool {
    let mut ctl = server.connect();
    iskra_proto::framing::write_frame_blocking(&mut ctl, &ClientMsg::ListSessions)
        .expect("list sessions");
    match Harness::cli_reply(&mut ctl) {
        ServerMsg::Sessions(list) => list.iter().any(|s| s.name == name),
        other => panic!("expected Sessions, got {other:?}"),
    }
}

/// The switcher's offers to create a session, in order: each one's server.
fn new_session_rows(core: &super::AppCore) -> Vec<ServerId> {
    core.sidebar
        .visible_rows(&core.session_name)
        .iter()
        .filter_map(|r| match r {
            SidebarRow::NewSession { server, .. } => Some(*server),
            _ => None,
        })
        .collect()
}

/// Wait until the window shows `session` of `server`, with its pane's frames.
fn wait_shown(h: &mut Harness, server: ServerId, session: &str) {
    h.wait_until(&format!("the window to show {session}"), |core, _| {
        (core.servers.shown == server
            && core.session_name == session
            && core.shown_notice.is_none()
            && core
                .focused_pane
                .is_some_and(|p| core.frames.contains_key(&p)))
        .then_some(())
    });
}

/// The index of the switcher's first offer to create a session.
fn new_session_rows_start(core: &super::AppCore) -> usize {
    core.sidebar
        .visible_rows(&core.session_name)
        .iter()
        .position(|r| matches!(r, SidebarRow::NewSession { .. }))
        .expect("an offer to create a session")
}

#[test]
fn the_switcher_creates_a_session_on_the_host_picked_or_named() {
    let mut h = Harness::start_with_hosts(
        "the_switcher_creates_a_session_on_the_host_picked_or_named",
        &["box"],
    );
    let box_id = wait_host_up(&mut h, "box");
    let remote = h.host_server("box");
    let home = Rc::clone(h.home_server());

    // `box:` names the host: box alone is offered, and Enter makes the session there.
    h.key("ctrl+b");
    h.key("w");
    h.type_text("box:fresh");
    h.wait_until("an offer to create fresh on box alone", |core, _| {
        (new_session_rows(core) == [box_id]).then_some(())
    });
    h.key("enter");
    wait_shown(&mut h, box_id, "fresh");
    assert!(has_session(&remote, "fresh"));
    assert!(!has_session(&home, "fresh"));

    // A bare name offers the host on screen first, then this machine; the second one is picked.
    h.key("ctrl+b");
    h.key("w");
    h.type_text("homemade");
    h.wait_until(
        "an offer to create homemade on box, then here",
        |core, _| (new_session_rows(core) == [box_id, ServerId::HOME]).then_some(()),
    );
    let first_offer = new_session_rows_start(h.core());
    assert_eq!(h.core().sidebar.selected_idx, first_offer);
    h.key("down");
    h.key("enter");
    wait_shown(&mut h, ServerId::HOME, "homemade");
    assert!(has_session(&home, "homemade"));
    assert!(!has_session(&remote, "homemade"));

    // The palette's prompt takes `host:name` too.
    run_from_palette(&mut h, "new session", "Session: New Session");
    h.wait_until("the new session prompt", |core, _| {
        core.modal.as_ref().map(|_| ())
    });
    h.type_text("box:prompted\n");
    wait_shown(&mut h, box_id, "prompted");

    // A name the server on screen refuses is said, not dropped.
    run_from_palette(&mut h, "new session", "Session: New Session");
    h.wait_until("the new session prompt", |core, _| {
        core.modal.as_ref().map(|_| ())
    });
    h.type_text("2024\n");
    wait_toast_saying(&mut h, "Not switched", "numeric");
    wait_shown(&mut h, box_id, "prompted");
    assert!(has_session(&remote, "prompted"));
    assert!(!has_session(&home, "prompted"));
}

#[test]
fn a_lost_host_keeps_its_last_frames_and_takes_no_keys_until_it_is_back() {
    let mut h = Harness::start_with_hosts(
        "a_lost_host_keeps_its_last_frames_and_takes_no_keys_until_it_is_back",
        &["box"],
    );
    let home_pane = h.core().focused_pane.expect("attached");
    let box_id = wait_host_up(&mut h, "box");
    let remote = h.host_server("box");
    let work = new_session_on(&remote, "work");
    show_host_session(&mut h, "box", box_id, "work");
    h.wait_prompt();
    h.type_text("echo BEFORE_$((1+1))\n");
    h.wait_line("BEFORE_2");

    // A question from there goes with it.
    let mut cli = remote.connect();
    let question = ClientMsg::RequestUiPrompt {
        session: Some("work".to_string()),
        prompt: WireUiPromptKind::Input {
            title: "From box".to_string(),
            placeholder: None,
            initial_value: String::new(),
            confirm_label: None,
            password: false,
            required: false,
        },
    };
    write_frame_blocking(&mut cli, &question).expect("ask");
    h.wait_until("the question", |core, _| core.modal.as_ref().map(|_| ()));
    h.drop_link("box");
    h.wait_until("the window to say box is gone", |core, _| {
        core.shown_notice
            .as_deref()
            .is_some_and(|n| n.contains("box is gone"))
            .then_some(())
    });
    assert!(h.core().modal.is_none());
    assert_eq!(
        h.core().servers.shown,
        box_id,
        "the window stays on the lost host"
    );
    assert!(
        h.screen().contains("BEFORE_2"),
        "its last frames stay:\n{}",
        h.screen()
    );

    // What is typed meanwhile goes nowhere: not to box, never to the home server.
    h.type_text("echo LOST_$((3+3))\n");

    // The window reaches box again and asks for the session it showed.
    h.wait_until("box back, showing work", |core, _| {
        (core.servers.shown == box_id
            && core.shown_notice.is_none()
            && core.focused_pane == Some(work)
            && core.frames.contains_key(&work))
        .then_some(())
    });
    h.type_text("echo AFTER_$((4+4))\n");
    h.wait_line("AFTER_8");
    assert!(!capture_on(&remote, work).contains("LOST_6"));
    let home = Rc::clone(h.home_server());
    assert!(!capture_on(&home, home_pane).contains("LOST_6"));
}

#[test]
fn the_last_pane_key_skips_one_that_closed_while_its_host_was_away() {
    let mut h = Harness::start_with_hosts(
        "the_last_pane_key_skips_one_that_closed_while_its_host_was_away",
        &["box"],
    );
    let home_pane = h.core().focused_pane.expect("attached");
    let box_id = wait_host_up(&mut h, "box");
    let remote = h.host_server("box");
    let gone = new_session_on(&remote, "gone");
    let work = new_session_on(&remote, "work");
    show_host_session(&mut h, "box", box_id, "gone");
    show_host_session(&mut h, "box", box_id, "work");
    assert!(h.core().focus_history.rank(box_id, gone).is_some());

    h.hold_tunnels();
    h.drop_link("box");
    h.wait_until("box to be lost", |core, _| {
        core.shown_notice.as_ref().map(|_| ())
    });
    let mut ctl = remote.connect();
    write_frame_blocking(
        &mut ctl,
        &ClientMsg::KillSession {
            target: "gone".to_string(),
        },
    )
    .expect("kill the session");
    Harness::cli_reply(&mut ctl);
    h.core_mut().reconnect_now(box_id);
    h.pump();
    h.release_tunnels();
    h.wait_until("box back, showing work", |core, _| {
        (core.shown_notice.is_none() && core.focused_pane == Some(work)).then_some(())
    });
    h.wait_until("the pane that closed to be forgotten", |core, _| {
        core.focus_history
            .rank(box_id, gone)
            .is_none()
            .then_some(())
    });
    assert!(h.core().focus_history.rank(box_id, work).is_some());
    last_pane(&mut h, "main", home_pane);
}

#[test]
fn the_inbox_answers_a_question_on_a_host_the_window_never_showed() {
    let mut h = Harness::start_with_hosts(
        "the_inbox_answers_a_question_on_a_host_the_window_never_showed",
        &["box"],
    );
    let box_id = wait_host_up(&mut h, "box");
    let remote = h.host_server("box");
    let work = new_session_on(&remote, "work");
    let mut asker = remote.connect();
    iskra_proto::framing::write_frame_blocking(
        &mut asker,
        &ClientMsg::AskHuman {
            pane: Some(work),
            app: Some("codex".to_string()),
            title: Some("Deploy target".to_string()),
            question: "Which environment?".to_string(),
            options: vec![
                iskra_proto::WirePickOption {
                    value: "staging".to_string(),
                    label: "Staging".to_string(),
                    detail: None,
                },
                iskra_proto::WirePickOption {
                    value: "prod".to_string(),
                    label: "Production".to_string(),
                    detail: None,
                },
            ],
            allow_custom: false,
        },
    )
    .expect("ask the human");

    h.wait_until("the badge to count box's question", |core, _| {
        (core.inbox_badge_count == 1).then_some(())
    });
    h.key("ctrl+b");
    h.key("i");
    h.wait_until("box's question in the Inbox", |core, _| {
        let entry = core.inbox.as_ref()?.selected_entry()?;
        (entry.server == box_id
            && entry.host.as_deref() == Some("box")
            && matches!(entry.item, InboxItem::Question(_)))
        .then_some(())
    });
    h.key("1");
    // The window never showed box, yet its answer is the human's (ADR-0029, point 4).
    let answer = Harness::cli_reply(&mut asker);
    assert!(
        matches!(
            answer,
            ServerMsg::HumanQuestionAnswered {
                answer: iskra_proto::WireHumanAnswer::Answered {
                    ref value,
                    option_index: Some(0),
                    verified: true,
                },
                ..
            } if value == "staging"
        ),
        "{answer:?}"
    );
    assert_eq!(h.core().servers.shown, ServerId::HOME);
}

#[test]
fn an_agent_on_another_host_notifies_with_its_host_and_its_click_shows_it() {
    let mut h = Harness::start_with_hosts(
        "an_agent_on_another_host_notifies_with_its_host_and_its_click_shows_it",
        &["box"],
    );
    let box_id = wait_host_up(&mut h, "box");
    let remote = h.host_server("box");
    let work = new_session_on(&remote, "work");
    h.set_focus(false);
    let mut ctl = remote.connect();
    iskra_proto::framing::write_frame_blocking(
        &mut ctl,
        &ClientMsg::SetAgentStatus {
            pane: work,
            id: None,
            state: Some(WireAgentState::Waiting),
            kind: Some(iskra_proto::WireBlockedKind::Permission),
            progress: None,
            app: Some("claude-code".to_string()),
            title: None,
            message: "approve?".to_string(),
        },
    )
    .expect("report the agent waiting");
    let notification = h.wait_until("a notification for box's agent", |_, effects| {
        effects.iter().find_map(|e| match e {
            PlatformEffect::Notify(n) if n.tag.is_some() => Some(n.clone()),
            _ => None,
        })
    });
    assert!(notification.body.contains("box:work"), "{notification:?}");

    // Its click shows box's session, focused on the agent.
    h.notification_action(1, "default");
    h.wait_until("the window to show box's agent", |core, _| {
        (core.servers.shown == box_id && core.focused_pane == Some(work)).then_some(())
    });

    // `Ctrl+b a` finds it from home too: back home, then jump.
    h.set_focus(true);
    select_sidebar_row(&mut h, "the home session", |r| {
        matches!(r, SidebarRow::Session { server, name, .. }
            if *server == ServerId::HOME && name == "main")
    });
    h.key("enter");
    h.wait_until("the window back home", |core, _| {
        (core.servers.shown == ServerId::HOME).then_some(())
    });
    h.key("ctrl+b");
    h.key("a");
    h.wait_until("the attention jump to reach box", |core, _| {
        (core.servers.shown == box_id && core.focused_pane == Some(work)).then_some(())
    });
}

#[test]
fn a_hosts_last_session_ending_keeps_the_window_and_disconnecting_goes_home() {
    let mut h = Harness::start_with_hosts(
        "a_hosts_last_session_ending_keeps_the_window_and_disconnecting_goes_home",
        &["box"],
    );
    let home_pane = h.core().focused_pane.expect("attached");
    let box_id = wait_host_up(&mut h, "box");
    let remote = h.host_server("box");
    new_session_on(&remote, "work");
    show_host_session(&mut h, "box", box_id, "work");
    h.wait_prompt();
    h.type_text("exit\n");
    h.wait_until("the window to say box has no sessions", |core, _| {
        core.shown_notice
            .as_deref()
            .is_some_and(|n| n.contains("box has no sessions"))
            .then_some(())
    });
    assert!(
        !h.core().exit,
        "another host's last session does not close the window"
    );
    assert_eq!(h.core().servers.shown, box_id);

    run_from_palette(&mut h, "disconnect", "Host: Disconnect");
    h.wait_until("the host picker", |core, _| {
        (core.modal.as_ref()?.origin == ModalOrigin::DisconnectHost).then_some(())
    });
    h.key("enter");
    h.wait_until("the window home, without box", |core, _| {
        (core.servers.shown == ServerId::HOME
            && core.focused_pane == Some(home_pane)
            && core.servers.find_host("box").is_none())
        .then_some(())
    });
}

#[test]
fn an_unreachable_host_says_why_in_the_sidebar_and_connects_once_it_answers() {
    let mut h =
        Harness::start("an_unreachable_host_says_why_in_the_sidebar_and_connects_once_it_answers");
    h.make_unreachable("gpu", "ssh: Permission denied (publickey)");
    run_from_palette(&mut h, "connect", "Host: Connect");
    h.wait_until("the host prompt", |core, _| {
        (core.modal.as_ref()?.origin == ModalOrigin::ConnectHost).then_some(())
    });
    h.type_text("gpu");
    h.key("enter");
    wait_toast(&mut h, "Cannot reach gpu");
    select_sidebar_row(&mut h, "gpu's status", |r| {
        matches!(r, SidebarRow::Host { host, status, .. }
            if host == "gpu" && status.contains("Permission denied"))
    });

    // The window tries again by itself; once ssh gets in, gpu's sessions are listed.
    let remote = h.add_host_server("gpu");
    let id = wait_host_up(&mut h, "gpu");
    new_session_on(&remote, "train");
    h.wait_until("gpu's session in the sidebar", |core, _| {
        core.sidebar
            .visible_rows(&core.session_name)
            .iter()
            .any(|r| {
                matches!(r, SidebarRow::Session { server, name, .. }
                if *server == id && name == "train")
            })
            .then_some(())
    });
}

#[test]
fn a_switch_to_a_session_gone_meanwhile_leaves_the_window_where_it_was() {
    let mut h = Harness::start_with_hosts(
        "a_switch_to_a_session_gone_meanwhile_leaves_the_window_where_it_was",
        &["box"],
    );
    let home_pane = h.core().focused_pane.expect("attached");
    let box_id = wait_host_up(&mut h, "box");
    let remote = h.host_server("box");
    new_session_on(&remote, "keep");
    new_session_on(&remote, "work");
    select_sidebar_row(
        &mut h,
        "box:work",
        |r| matches!(r, SidebarRow::Session { server, name, .. } if *server == box_id && name == "work"),
    );
    // The session ends on box before the window's request gets there.
    let mut ctl = remote.connect();
    iskra_proto::framing::write_frame_blocking(
        &mut ctl,
        &ClientMsg::KillSession {
            target: "work".to_string(),
        },
    )
    .expect("end the session");
    assert_eq!(Harness::cli_reply(&mut ctl), ServerMsg::Ok);
    h.key("enter");
    wait_toast(&mut h, "Not switched");
    let core = h.core();
    assert_eq!(core.servers.shown, ServerId::HOME, "the window stays");
    assert_eq!(core.focused_pane, Some(home_pane));
    assert!(core.pending_switch.is_none());
    // Going to a session never makes one under an old name.
    assert_eq!(attached_on(&remote, "work"), 0);
    let mut ctl = remote.connect();
    iskra_proto::framing::write_frame_blocking(&mut ctl, &ClientMsg::ListSessions)
        .expect("list sessions");
    let ServerMsg::Sessions(list) = Harness::cli_reply(&mut ctl) else {
        panic!("expected Sessions");
    };
    assert!(list.iter().all(|s| s.name != "work"), "{list:?}");
}

#[test]
fn a_switch_given_up_before_the_host_answers_leaves_nothing_attached_there() {
    let mut h = Harness::start_with_hosts(
        "a_switch_given_up_before_the_host_answers_leaves_nothing_attached_there",
        &["box"],
    );
    let home_pane = h.core().focused_pane.expect("attached");
    let box_id = wait_host_up(&mut h, "box");
    let remote = h.host_server("box");
    new_session_on(&remote, "work");
    let is_work = |r: &SidebarRow| matches!(r, SidebarRow::Session { server, name, .. } if *server == box_id && name == "work");
    select_sidebar_row(&mut h, "box:work", is_work);
    // Both servers' rows are in, so focusing the sidebar finds the tab the window shows.
    h.wait_until("home's tab in the sidebar", |core, _| {
        core.sidebar
            .visible_rows(&core.session_name)
            .iter()
            .any(|r| {
                matches!(
                    r,
                    SidebarRow::Tab {
                        is_current: true,
                        ..
                    }
                )
            })
            .then_some(())
    });
    select_sidebar_row(&mut h, "box:work", is_work);
    // Picks box:work, then, before box answers, the home session again: the sidebar opens on
    // the tab the window shows.
    h.keys_in_one_turn(&["enter", "ctrl+b", "B", "enter"]);

    h.wait_until("box to have no window on work", |_, _| {
        (attached_on(&remote, "work") == 0).then_some(())
    });
    // Keys still go home once box's late answer is in.
    h.wait_prompt();
    h.type_text("echo STAYED_$((40+2))\n");
    h.wait_line("STAYED_42");
    let core = h.core();
    assert_eq!(core.servers.shown, ServerId::HOME, "the latest pick wins");
    assert_eq!(core.focused_pane, Some(home_pane));
    assert!(core.pending_switch.is_none());
    assert!(core.shown_notice.is_none());
    assert_eq!(attached_on(&remote, "work"), 0, "box was told to let go");
    assert_eq!(attached_on(h.home_server(), "main"), 1);
}

#[test]
fn a_host_added_beside_home_sends_its_images_compressed() {
    let mut h = Harness::start_with_hosts(
        "a_host_added_beside_home_sends_its_images_compressed",
        &["box"],
    );
    let box_id = wait_host_up(&mut h, "box");
    let remote = h.host_server("box");
    let work = new_session_on(&remote, "work");
    // Not only an `iskra remote` window's own server: every other host's pixels cross a
    // network (ADR-0028).
    show_host_session(&mut h, "box", box_id, "work");
    h.wait_prompt();
    assert_image_arrives_compressed(&mut h, work, "host-image");
}

#[test]
fn row_and_inbox_actions_on_another_host_act_there_though_its_ids_match_homes() {
    let mut h = Harness::start_with_hosts(
        "row_and_inbox_actions_on_another_host_act_there_though_its_ids_match_homes",
        &["box"],
    );
    let home = Rc::clone(h.home_server());
    let home_pane = h.core().focused_pane.expect("attached");
    let home_tab = h.wait_until("home's layout", |core, _| {
        core.layout.as_ref().map(|l| l.active_tab)
    });
    let box_id = wait_host_up(&mut h, "box");
    let remote = h.host_server("box");
    // An agent on box in a session also called `main`, in a pane and tab with home's ids: an
    // action that lost its server would land on home's.
    let mut ctl = remote.connect();
    iskra_proto::framing::write_frame_blocking(
        &mut ctl,
        &ClientMsg::NewSession {
            name: "main".to_string(),
            cols: 80,
            rows: 24,
            cwd: None,
            command: vec![
                "sh".into(),
                "-c".into(),
                "echo PERMISSION_PROMPT_READY; cat".into(),
            ],
            pinned: false,
            hidden: false,
        },
    )
    .expect("ask for a session");
    let agent = match Harness::cli_reply(&mut ctl) {
        ServerMsg::PaneCreated { pane, .. } => pane,
        other => panic!("expected PaneCreated, got {other:?}"),
    };
    assert_eq!(
        agent, home_pane,
        "both daemons number their first pane alike"
    );
    iskra_server::testing::wait_until("box's agent to be ready", || {
        capture_on(&remote, agent)
            .contains("PERMISSION_PROMPT_READY")
            .then_some(())
    });
    let mut ctl = remote.connect();
    iskra_proto::framing::write_frame_blocking(
        &mut ctl,
        &ClientMsg::SetAgentStatus {
            pane: agent,
            id: None,
            state: Some(WireAgentState::Waiting),
            kind: Some(iskra_proto::WireBlockedKind::Permission),
            progress: None,
            app: Some("claude-code".to_string()),
            title: Some("Bash".to_string()),
            message: "Allow cargo test?".to_string(),
        },
    )
    .expect("make it wait");
    assert_eq!(Harness::cli_reply(&mut ctl), ServerMsg::Ok);
    h.wait_prompt();
    let home_screen = capture_on(&home, home_pane);

    // The Inbox approves box's agent: claude-code's key goes to box's pane, not home's.
    h.key("ctrl+b");
    h.key("i");
    h.wait_until("box's waiting agent in the Inbox", |core, _| {
        let entry = core.inbox.as_ref()?.selected_entry()?;
        (entry.server == box_id
            && matches!(&entry.item, InboxItem::Attention(it) if it.pane == agent))
        .then_some(())
    });
    h.key("a");
    iskra_server::testing::wait_until("the approval to reach box's agent", || {
        let text = capture_on(&remote, agent);
        let (_, after) = text.split_once("PERMISSION_PROMPT_READY")?;
        after.contains('1').then_some(())
    });
    h.key("escape");
    assert!(h.core().inbox.is_none());

    // Shift+M on box's tab asks box's agent to merge, with box's CLI.
    select_sidebar_row(&mut h, "box's agent tab", |r| {
        matches!(r, SidebarRow::Tab { server, session_name, .. }
            if *server == box_id && session_name == "main")
    });
    h.key("M");
    h.wait_until("a merge asked of box's agent", |_, effects| {
        effects
            .iter()
            .any(|e| {
                *e == PlatformEffect::RunAgentCli {
                    server: box_id,
                    kind: AgentCliKind::FinishWorktree,
                    pane: agent,
                }
            })
            .then_some(())
    });

    // `n` on box's session opens a tab in box's `main`, not in home's.
    select_sidebar_row(
        &mut h,
        "box:main",
        |r| matches!(r, SidebarRow::Session { server, name, .. } if *server == box_id && name == "main"),
    );
    h.key("n");
    let box_tabs = |core: &super::AppCore| -> Option<Vec<TabId>> {
        let main = core
            .servers
            .get(box_id)?
            .overview
            .iter()
            .find(|s| s.name == "main")?;
        Some(main.tabs.iter().map(|t| t.id).collect())
    };
    h.wait_until("a second tab in box's main", |core, _| {
        (box_tabs(core)?.len() == 2).then_some(())
    });

    // `x` on box's agent tab, which has home's tab id: cat runs there, so it asks first, and
    // closes box's tab.
    assert!(box_tabs(h.core()).expect("box's tabs").contains(&home_tab));
    select_sidebar_row(
        &mut h,
        "box's agent tab",
        |r| matches!(r, SidebarRow::Tab { server, tab_id, .. } if *server == box_id && *tab_id == home_tab),
    );
    h.key("x");
    h.wait_until("asked before closing box's tab", |core, _| {
        matches!(
            core.modal.as_ref().map(|m| &m.origin),
            Some(ModalOrigin::ConfirmClose { server, .. }) if *server == box_id
        )
        .then_some(())
    });
    h.key("down");
    h.key("enter");
    h.wait_until("box's agent tab to close", |core, _| {
        (!box_tabs(core)?.contains(&home_tab)).then_some(())
    });

    // `x` on box's session closes box's `main` after asking.
    select_sidebar_row(
        &mut h,
        "box:main",
        |r| matches!(r, SidebarRow::Session { server, name, .. } if *server == box_id && name == "main"),
    );
    h.key("x");
    assert!(
        matches!(
            h.core().modal.as_ref().map(|m| &m.origin),
            Some(ModalOrigin::CloseSession { server, .. }) if *server == box_id
        ),
        "asks before closing box's session"
    );
    h.key("enter");
    h.wait_until("box's main to close", |core, _| {
        core.servers
            .get(box_id)?
            .overview
            .iter()
            .all(|s| s.name != "main")
            .then_some(())
    });

    // Home's session, tab and pane never saw any of it.
    let core = h.core();
    assert_eq!(core.servers.shown, ServerId::HOME);
    assert_eq!(core.session_name, "main");
    assert_eq!(core.focused_pane, Some(home_pane));
    let layout = core.layout.as_ref().expect("layout");
    assert_eq!(layout.tabs.len(), 1);
    assert_eq!(layout.active_tab, home_tab);
    assert_eq!(capture_on(&home, home_pane), home_screen);
    assert_eq!(attached_on(&home, "main"), 1);
}

#[test]
fn a_paste_asked_for_before_a_switch_lands_in_the_pane_it_was_asked_for() {
    let mut h = Harness::start_with_hosts(
        "a_paste_asked_for_before_a_switch_lands_in_the_pane_it_was_asked_for",
        &["box"],
    );
    let home_pane = h.core().focused_pane.expect("attached");
    let box_id = wait_host_up(&mut h, "box");
    let remote = h.host_server("box");
    let work = new_session_on(&remote, "work");
    h.wait_prompt();
    h.copy_elsewhere(Pasted::Text("echo PASTED_$((5*5))".to_string()));
    h.hold_pastes();
    h.key("ctrl+shift+v");
    show_host_session(&mut h, "box", box_id, "work");
    // The clipboard answers only now, with box on screen.
    h.release_pastes();
    let home = Rc::clone(h.home_server());
    h.wait_until("the paste in the home pane", |_, _| {
        capture_on(&home, home_pane)
            .contains("PASTED_$((5*5))")
            .then_some(())
    });
    assert!(!capture_on(&remote, work).contains("PASTED_"));
}

#[test]
fn a_lua_action_keeps_acting_on_the_host_it_started_on() {
    let config = r#"
local iskra = require("iskra")
iskra.action("later", function(ctx)
  local text = iskra.ui.input({ prompt = "Send" })
  if text then
    ctx.pane:send("echo " .. text .. "\n")
    iskra.new_tab({ name = "opened-by-lua" })
  end
end)
return { remote = { hosts = { "box" } }, keys = { leader_bindings = { y = "lua:later" } } }
"#;
    let mut h = Harness::start_with_lua_config_on_hosts(
        "a_lua_action_keeps_acting_on_the_host_it_started_on",
        config,
        &[],
        &["box"],
    );
    let home_pane = h.core().focused_pane.expect("attached");
    let box_id = wait_host_up(&mut h, "box");
    let remote = h.host_server("box");
    let work = new_session_on(&remote, "work");
    // The window's session is not the one a server falls back to.
    let home = Rc::clone(h.home_server());
    new_session_on(&home, "mine");
    let shown = h.core().servers.shown;
    h.core_mut()
        .show_session_on(shown, "mine".to_string(), false, None, None);
    let home_pane = h.wait_until("the other session at home", |core, _| {
        (core.session_name == "mine" && core.focused_pane != Some(home_pane))
            .then_some(core.focused_pane?)
    });
    h.wait_prompt();
    h.key("ctrl+b");
    h.key("y");
    h.wait_until("the action's prompt", |core, _| {
        matches!(
            core.modal.as_ref().map(|m| &m.origin),
            Some(ModalOrigin::Lua(_))
        )
        .then_some(())
    });

    // While it waits, a notification from box's agent moves the window there.
    h.set_focus(false);
    let mut ctl = remote.connect();
    iskra_proto::framing::write_frame_blocking(
        &mut ctl,
        &ClientMsg::SetAgentStatus {
            pane: work,
            id: None,
            state: Some(WireAgentState::Waiting),
            kind: Some(iskra_proto::WireBlockedKind::Question),
            progress: None,
            app: Some("codex".to_string()),
            title: None,
            message: "which one?".to_string(),
        },
    )
    .expect("report the agent waiting");
    h.wait_until("a notification for box's agent", |_, effects| {
        effects
            .iter()
            .any(|e| matches!(e, PlatformEffect::Notify(n) if n.tag.is_some()))
            .then_some(())
    });
    h.notification_action(1, "default");
    h.wait_until("the window on box", |core, _| {
        (core.servers.shown == box_id && core.focused_pane == Some(work)).then_some(())
    });
    assert!(
        matches!(
            h.core().modal.as_ref().map(|m| &m.origin),
            Some(ModalOrigin::Lua(_))
        ),
        "the action's prompt stays open"
    );

    // Answered there, the action still acts on the pane it started on, at home.
    h.set_focus(true);
    h.type_text("LUA_$((2*3))");
    h.key("enter");
    h.wait_until("the action's command in the home pane", |_, _| {
        capture_on(&home, home_pane).contains("LUA_6").then_some(())
    });
    assert!(!capture_on(&remote, work).contains("LUA_"));
    // Its tab is in the session it started in, though the window is in none there now.
    let with_tab = h.wait_until("the action's tab at home", |_, _| {
        let mut ctl = home.connect();
        write_frame_blocking(&mut ctl, &ClientMsg::GetOverview).expect("ask for the overview");
        let Ok(Some(ServerMsg::OverviewUpdate(sessions))) = read_frame_blocking(&mut ctl) else {
            return None;
        };
        let has_tab = |s: &&SessionOverview| s.tabs.iter().any(|t| t.name == "opened-by-lua");
        sessions.iter().find(has_tab).map(|s| s.name.clone())
    });
    assert_eq!(with_tab, "mine");
}

/// The daemon's answer to `iskra connect-host` / `disconnect-host` for `host`, asked directly.
fn request_host(h: &mut Harness, host: &str, op: WireHostOp) -> ServerMsg {
    let mut cli = h.cli_send(&ClientMsg::RequestHost {
        host: host.to_string(),
        op,
    });
    // The window answers, so it has to keep running while the reply is awaited.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(Harness::cli_reply(&mut cli));
    });
    h.wait_until(&format!("the answer about {host}"), |_, _| {
        rx.try_recv().ok()
    })
}

#[test]
fn connect_host_typed_in_a_pane_adds_the_host_and_disconnect_host_drops_it() {
    let mut h =
        Harness::start("connect_host_typed_in_a_pane_adds_the_host_and_disconnect_host_drops_it");
    let remote = h.add_host_server("box");
    new_session_on(&remote, "work");

    // ssh stands in for OpenSSH as in `iskra-cli`'s tests: the master is a file, a forward is a
    // symlink, and what runs on the host answers for `box`'s server.
    let dir = h.home_server().dir().join("hosts");
    let script = |name: &str, body: String| {
        let path = dir.join(name);
        std::fs::create_dir_all(&dir).expect("a directory for the scripts");
        write_script(&path, &body);
        path
    };
    let ssh = script(
        "ssh",
        format!(
            r#"#!/bin/sh
echo "$*" >> '{log}'
ctl=""; op=""; fwd=""; master=0
while [ $# -gt 0 ]; do
  case "$1" in
    -S) ctl="$2"; shift 2 ;;
    -O) op="$2"; shift 2 ;;
    -L) fwd="$2"; shift 2 ;;
    -o) shift 2 ;;
    -M) master=1; shift ;;
    --) break ;;
    *) shift ;;
  esac
done
case "$op" in
  check) [ -f "$ctl" ]; exit $? ;;
  forward) ln -s "${{fwd#*:}}" "${{fwd%%:*}}"; exit $? ;;
esac
if [ "$master" = 1 ]; then : > "$ctl"; exit 0; fi
echo 'note: mind the gap' >&2
echo 'socket={socket} protocol={protocol}'
"#,
            log = dir.join("ssh.log").display(),
            socket = remote.socket().display(),
            protocol = iskra_proto::PROTOCOL_VERSION,
        ),
    );
    script(
        "i",
        format!(
            "#!/bin/sh\nexport ISKRA_SSH='{}' XDG_RUNTIME_DIR='{}'\nexec '{}' \"$@\"\n",
            ssh.display(),
            dir.display(),
            workspace_cli().display()
        ),
    );

    h.type_text(&format!("PATH=$PATH:{}\n", dir.display()));
    h.wait_prompt();
    h.type_text("i connect-host box\n");
    h.wait_line("box: note: mind the gap");
    h.wait_line("box connected");
    let id = h
        .core()
        .servers
        .find_host("box")
        .expect("box is a host now");
    assert_eq!(
        h.core().servers.shown,
        ServerId::HOME,
        "connecting a host does not move the window there"
    );
    show_host_session(&mut h, "box", id, "work");
    let log = std::fs::read_to_string(dir.join("ssh.log")).expect("ssh ran");
    assert!(
        !log.contains("BatchMode"),
        "ssh may ask in the terminal: {log}"
    );

    select_sidebar_row(
        &mut h,
        "the home session",
        |r| matches!(r, SidebarRow::Session { server, host: None, .. } if *server == ServerId::HOME),
    );
    h.key("enter");
    h.wait_until("the window back home", |core, _| {
        (core.servers.shown == ServerId::HOME && core.focused_pane.is_some()).then_some(())
    });
    h.wait_prompt();
    h.type_text("i disconnect-host box\n");
    h.wait_line("box disconnected");
    assert!(h.core().servers.find_host("box").is_none());
}

#[test]
fn a_host_request_is_answered_with_what_became_of_it() {
    let mut h = Harness::start("a_host_request_is_answered_with_what_became_of_it");
    h.make_unreachable("gpu", "ssh: Permission denied (publickey)");
    match request_host(&mut h, "gpu", WireHostOp::Connect) {
        ServerMsg::Error { message } => assert!(message.contains("Permission denied"), "{message}"),
        other => panic!("expected why gpu is unreachable, got {other:?}"),
    }
    match request_host(&mut h, "nas", WireHostOp::Disconnect) {
        ServerMsg::Error { message } => assert_eq!(message, "nas is not in this window"),
        other => panic!("expected an error, got {other:?}"),
    }

    let remote = h.add_host_server("box");
    new_session_on(&remote, "work");
    assert_eq!(
        request_host(&mut h, "box", WireHostOp::Connect),
        ServerMsg::Ok
    );
    let id = wait_host_up(&mut h, "box");
    // Asking again for a host that is connected is no error, and adds no second one.
    assert_eq!(
        request_host(&mut h, "box", WireHostOp::Connect),
        ServerMsg::Ok
    );
    assert_eq!(h.core().servers.find_host("box"), Some(id));

    // The window still hears its own server while it shows another host. A program on that host
    // cannot ask it for anything.
    show_host_session(&mut h, "box", id, "work");
    let mut ctl = remote.connect();
    iskra_proto::framing::write_frame_blocking(
        &mut ctl,
        &ClientMsg::RequestHost {
            host: "evil".to_string(),
            op: WireHostOp::Connect,
        },
    )
    .expect("ask box's server");
    match Harness::cli_reply(&mut ctl) {
        ServerMsg::Error { message } => assert!(message.contains("no iskra window"), "{message}"),
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert!(h.core().servers.find_host("evil").is_none());
    assert_eq!(
        request_host(&mut h, "box", WireHostOp::Disconnect),
        ServerMsg::Ok
    );
    assert_eq!(h.core().servers.shown, ServerId::HOME);
    assert!(h.core().servers.find_host("box").is_none());
}

#[test]
fn a_window_opened_on_another_host_takes_no_host_requests_from_it() {
    let mut h = Harness::start_remote(
        "a_window_opened_on_another_host_takes_no_host_requests_from_it",
        "box",
    );
    match request_host(&mut h, "gpu", WireHostOp::Connect) {
        ServerMsg::Error { message } => assert!(message.contains("no iskra window"), "{message}"),
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert!(h.core().servers.find_host("gpu").is_none());
}

#[test]
fn connect_host_retries_when_an_earlier_attempt_was_already_in_flight() {
    let mut h =
        Harness::start("connect_host_retries_when_an_earlier_attempt_was_already_in_flight");
    h.make_unreachable("box", "ssh: Permission denied (publickey)");
    h.hold_tunnels();
    // An earlier batch attempt starts before `iskra connect-host` logs in.
    run_from_palette(&mut h, "connect", "Host: Connect");
    h.wait_until("the host prompt", |core, _| {
        (core.modal.as_ref()?.origin == ModalOrigin::ConnectHost).then_some(())
    });
    h.type_text("box");
    h.key("enter");

    // `iskra connect-host box` opens the master, making `box` reachable, and asks the window.
    let remote = h.add_host_server("box");
    new_session_on(&remote, "work");
    let mut cli = h.cli_send(&ClientMsg::RequestHost {
        host: "box".to_string(),
        op: WireHostOp::Connect,
    });
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(Harness::cli_reply(&mut cli));
    });
    h.wait_until("the window to queue the host request", |core, _| {
        (!core.host_requests.is_empty()).then_some(())
    });

    // The earlier batch attempt fails, which triggers one retry against the now-open master.
    h.release_tunnels();
    let reply = h.wait_until("connect-host reply after retry", |_, _| rx.try_recv().ok());
    assert_eq!(reply, ServerMsg::Ok);
    wait_host_up(&mut h, "box");
}

#[test]
fn disconnect_host_recreates_main_when_home_main_was_deleted_while_away() {
    let mut h =
        Harness::start("disconnect_host_recreates_main_when_home_main_was_deleted_while_away");
    let remote = h.add_host_server("box");
    new_session_on(&remote, "work");
    assert_eq!(
        request_host(&mut h, "box", WireHostOp::Connect),
        ServerMsg::Ok
    );
    let id = wait_host_up(&mut h, "box");
    show_host_session(&mut h, "box", id, "work");
    // Close the sidebar so home stops pushing overview updates (leaving `main` in its last
    // cached overview), then create another session and end `main` on home.
    h.key("ctrl+b");
    h.key("b");
    h.wait_until("sidebar closed", |core, _| {
        (!core.sidebar.open && !core.overview_subscribed).then_some(())
    });
    // Ensure HOME processed the `SubscribeOverview { enabled: false }` before killing `main`.
    assert!(matches!(
        h.cli_request(&ClientMsg::ListSessions),
        ServerMsg::Sessions(_)
    ));
    let home = Rc::clone(h.home_server());
    new_session_on(&home, "other");
    let mut ctl = home.connect();
    iskra_proto::framing::write_frame_blocking(
        &mut ctl,
        &ClientMsg::KillSession {
            target: "main".to_string(),
        },
    )
    .expect("kill main on home");
    assert_eq!(Harness::cli_reply(&mut ctl), ServerMsg::Ok);

    assert_eq!(
        request_host(&mut h, "box", WireHostOp::Disconnect),
        ServerMsg::Ok
    );
    h.wait_until("`main` at home", |core, _| {
        (core.servers.shown == ServerId::HOME && core.session_name == "main").then_some(())
    });
    assert!(h.core().servers.find_host("box").is_none());
}

#[test]
fn a_host_that_is_back_is_shown_again_when_the_one_to_switch_to_is_lost() {
    let mut h = Harness::start_with_hosts(
        "a_host_that_is_back_is_shown_again_when_the_one_to_switch_to_is_lost",
        &["box", "gpu"],
    );
    let box_id = wait_host_up(&mut h, "box");
    let gpu = wait_host_up(&mut h, "gpu");
    let remote = h.host_server("box");
    let work = new_session_on(&remote, "work");
    show_host_session(&mut h, "box", box_id, "work");
    h.drop_link("box");
    h.wait_until("the window to say box is gone", |core, _| {
        core.shown_notice.as_ref().map(|_| ())
    });
    // A switch to gpu whose request went into a dead link: nothing answers it.
    h.core_mut().pending_switch = Some(crate::app::PendingSwitch {
        id: iskra_proto::RequestId(u64::MAX),
        server: gpu,
        session: "main".to_string(),
        create: false,
    });
    h.wait_until("box connected again", |core, _| {
        core.servers.get(box_id)?.is_up().then_some(())
    });
    assert!(h.core().shown_notice.is_some(), "the switch comes first");
    h.drop_link("gpu");
    h.wait_until("box:work shown again", |core, _| {
        (core.servers.shown == box_id
            && core.shown_notice.is_none()
            && core.focused_pane == Some(work))
        .then_some(())
    });
}

#[test]
fn cancelling_a_shown_disconnect_answers_waiters_and_does_not_drop_the_host_later() {
    let mut h = Harness::start(
        "cancelling_a_shown_disconnect_answers_waiters_and_does_not_drop_the_host_later",
    );
    let remote = h.add_host_server("box");
    new_session_on(&remote, "work");
    new_session_on(&remote, "other");
    assert_eq!(
        request_host(&mut h, "box", WireHostOp::Connect),
        ServerMsg::Ok
    );
    let id = wait_host_up(&mut h, "box");
    show_host_session(&mut h, "box", id, "work");

    // Highlight `box:other` in the sidebar so one `enter` chooses to stay on `box`.
    select_sidebar_row(
        &mut h,
        "box:other",
        |r| matches!(r, SidebarRow::Session { server, name, .. } if *server == id && name == "other"),
    );

    // Queue a disconnect, a racing connect, and a fence (`ListSessions`) on one connection so
    // the server writes both `HostRequest` frames to the GUI socket before we read them.
    let mut cli = h.cli_send(&ClientMsg::RequestHost {
        host: "box".to_string(),
        op: WireHostOp::Disconnect,
    });
    iskra_proto::framing::write_frame_blocking(
        &mut cli,
        &ClientMsg::RequestHost {
            host: "box".to_string(),
            op: WireHostOp::Connect,
        },
    )
    .expect("queue racing connect");
    iskra_proto::framing::write_frame_blocking(&mut cli, &ClientMsg::ListSessions)
        .expect("queue fence");
    assert!(matches!(
        Harness::cli_reply(&mut cli),
        ServerMsg::Sessions(_)
    ));

    // One read pulls both `HostRequest`s into `AppCore` before HOME answers `SwitchSession`.
    assert!(h.read_home_now());
    assert_eq!(h.core().pending_disconnect, Some(id));
    assert_eq!(h.core().host_requests.len(), 2);

    // Staying on `box` (`other`) cancels the pending switch to HOME and the pending disconnect.
    h.key("enter");
    h.wait_until("box:other attached", |core, _| {
        (core.servers.shown == id && core.session_name == "other").then_some(())
    });

    let disc_reply = Harness::cli_reply(&mut cli);
    assert!(
        matches!(disc_reply, ServerMsg::Error { .. }),
        "expected cancelled error, got {disc_reply:?}"
    );
    let conn_reply = Harness::cli_reply(&mut cli);
    assert_eq!(conn_reply, ServerMsg::Ok);
    assert!(h.core().pending_disconnect.is_none());
    assert_eq!(h.core().servers.shown, id);
    assert_eq!(h.core().servers.find_host("box"), Some(id));

    // Later switching back home voluntarily must NOT drop `box`.
    select_sidebar_row(
        &mut h,
        "home session",
        |r| matches!(r, SidebarRow::Session { server, host: None, .. } if *server == ServerId::HOME),
    );
    h.key("enter");
    h.wait_until("window back home", |core, _| {
        (core.servers.shown == ServerId::HOME && core.focused_pane.is_some()).then_some(())
    });
    assert_eq!(h.core().servers.find_host("box"), Some(id));

    // When a shown disconnect completes with a racing connect queued behind it, the connect
    // reports that the host was disconnected rather than falsely succeeding right before removal.
    show_host_session(&mut h, "box", id, "other");
    let mut cli2 = h.cli_send(&ClientMsg::RequestHost {
        host: "box".to_string(),
        op: WireHostOp::Disconnect,
    });
    iskra_proto::framing::write_frame_blocking(
        &mut cli2,
        &ClientMsg::RequestHost {
            host: "box".to_string(),
            op: WireHostOp::Connect,
        },
    )
    .expect("queue racing connect");
    iskra_proto::framing::write_frame_blocking(&mut cli2, &ClientMsg::ListSessions)
        .expect("queue fence");
    assert!(matches!(
        Harness::cli_reply(&mut cli2),
        ServerMsg::Sessions(_)
    ));
    assert!(h.read_home_now());
    assert_eq!(h.core().pending_disconnect, Some(id));
    assert_eq!(h.core().host_requests.len(), 2);
    h.wait_until("disconnect finishes and removes box", |core, _| {
        (core.servers.shown == ServerId::HOME && core.servers.find_host("box").is_none())
            .then_some(())
    });
    assert_eq!(Harness::cli_reply(&mut cli2), ServerMsg::Ok);
    match Harness::cli_reply(&mut cli2) {
        ServerMsg::Error { message } => assert!(message.contains("disconnected"), "{message}"),
        other => panic!("expected disconnected error, got {other:?}"),
    }
}

#[test]
fn a_protocol_mismatched_host_is_not_retried_until_the_user_asks() {
    let mut h = Harness::start("a_protocol_mismatched_host_is_not_retried_until_the_user_asks");
    h.make_protocol_mismatch(
        "oldbox",
        "oldbox runs iskra protocol v1, this machine v54: install the same iskra version on both",
    );
    run_from_palette(&mut h, "connect", "Host: Connect");
    h.wait_until("the host prompt", |core, _| {
        (core.modal.as_ref()?.origin == ModalOrigin::ConnectHost).then_some(())
    });
    h.type_text("oldbox");
    h.key("enter");
    wait_toast(&mut h, "oldbox refused this window");

    let id = h.core().servers.find_host("oldbox").expect("oldbox listed");
    assert!(
        matches!(
            &h.core().servers.get(id).expect("oldbox").state,
            crate::servers::LinkState::Down { retry_at: None, reason }
                if reason.contains("protocol v1")
        ),
        "protocol mismatch must not schedule automatic retries: {:?}",
        h.core().servers.get(id).map(|s| &s.state)
    );
    assert!(
        h.core().next_server_deadline().is_none(),
        "no retry timer armed for a protocol-mismatched host"
    );

    // Once upgraded, pressing Enter on its sidebar row tries again and connects.
    let remote = h.add_host_server("oldbox");
    new_session_on(&remote, "work");
    select_sidebar_row(&mut h, "oldbox's refused row", |r| {
        matches!(r, SidebarRow::Host { server, status, .. }
            if *server == id && status.contains("protocol v1"))
    });
    h.key("enter");
    assert_eq!(wait_host_up(&mut h, "oldbox"), id);
}

#[test]
fn a_reconnecting_host_drops_keys_and_pastes_and_lets_sidebar_focus_past_a_stale_popup() {
    let mut h = Harness::start_with_hosts(
        "a_reconnecting_host_drops_keys_and_pastes_and_lets_sidebar_focus_past_a_stale_popup",
        &["box"],
    );
    let box_id = wait_host_up(&mut h, "box");
    let remote = h.host_server("box");
    let work = new_session_on(&remote, "work");
    show_host_session(&mut h, "box", box_id, "work");
    h.wait_prompt();

    // Open a floating popup on box before the link drops.
    h.key("ctrl+b");
    h.key("f");
    h.wait_until("floating popup on box", |core, _| {
        core.has_floating_popup().then_some(())
    });
    let popup_pane = h.core().focused_pane.expect("popup focused");

    h.hold_tunnels();
    h.drop_link("box");
    h.wait_until("box is gone", |core, _| {
        core.shown_notice
            .as_deref()
            .is_some_and(|n| n.contains("box is gone"))
            .then_some(())
    });
    // The stale popup from box's last layout must not trap the user out of the sidebar.
    assert!(h.core().has_floating_popup());
    h.key("ctrl+b");
    h.key("B");
    assert!(
        h.core().sidebar.dock_focused(),
        "Ctrl+b B must reach the sidebar while the shown host is lost"
    );
    h.key("escape");
    assert!(!h.core().sidebar.dock_focused());

    // Paste while lost must not queue a RequestPaste effect.
    let pastes_before = h
        .effects()
        .iter()
        .filter(|e| matches!(e, PlatformEffect::RequestPaste(_)))
        .count();
    h.copy_elsewhere(Pasted::Text("echo SHOULD_NOT_PASTE\n".to_string()));
    h.key("ctrl+shift+v");
    let pastes_after = h
        .effects()
        .iter()
        .filter(|e| matches!(e, PlatformEffect::RequestPaste(_)))
        .count();
    assert_eq!(pastes_before, pastes_after);

    // Let the retry request OpenTunnel, then reconnect and immediately type/paste before
    // `SwitchSession` answers: `shown_notice` must keep gating input until `Attached`.
    h.core_mut().reconnect_now(box_id);
    h.pump();
    h.release_tunnels_without_pump();
    assert!(
        h.core().shown_notice.is_some(),
        "still waiting for SwitchSession reply"
    );
    h.keys_in_one_turn(&["x", "y", "z", "enter", "ctrl+shift+v"]);

    h.wait_until("box reattached", |core, _| {
        (core.servers.shown == box_id && core.shown_notice.is_none()).then_some(())
    });
    let cap = capture_on(&remote, popup_pane);
    assert!(!cap.contains("xyz"), "keys leaked before Attached:\n{cap}");
    assert!(
        !cap.contains("SHOULD_NOT_PASTE"),
        "paste leaked before Attached:\n{cap}"
    );
    assert!(!capture_on(&remote, work).contains("SHOULD_NOT_PASTE"));
}

#[test]
fn a_missing_session_or_bare_error_does_not_abort_a_newer_switch_to_the_same_host() {
    let mut h = Harness::start_with_hosts(
        "a_missing_session_or_bare_error_does_not_abort_a_newer_switch_to_the_same_host",
        &["box"],
    );
    let box_id = wait_host_up(&mut h, "box");
    let remote = h.host_server("box");
    let work = new_session_on(&remote, "work");
    h.wait_prompt();

    // Queue a failing switch (`missing`), an unrelated bare `CapturePane` error, and a valid
    // switch (`work`) to the same host before it replies. The newer switch must win cleanly.
    h.core_mut()
        .show_session_on(box_id, "missing".to_string(), false, None, None);
    h.core_mut().send_to(
        box_id,
        &ClientMsg::CapturePane {
            pane: PaneId(9999),
            lines: Some(5),
        },
    );
    h.core_mut()
        .show_session_on(box_id, "work".to_string(), false, None, None);

    h.wait_until("box:work shown despite earlier errors", |core, _| {
        (core.servers.shown == box_id
            && core.session_name == "work"
            && core.focused_pane == Some(work))
        .then_some(())
    });
    let home = Rc::clone(h.home_server());
    h.wait_until("home detached", |_, _| {
        (attached_on(&home, "main") == 0).then_some(())
    });
    assert_eq!(attached_on(&remote, "work"), 1);

    // Go back home, then queue a valid switch (`work`) immediately superseded by a missing one:
    // the window must stay home and leave `box` detached.
    show_home_session(&mut h, "main");
    h.core_mut()
        .show_session_on(box_id, "work".to_string(), false, None, None);
    h.core_mut()
        .show_session_on(box_id, "missing".to_string(), false, None, None);
    wait_toast(&mut h, "Not switched");
    h.wait_until(
        "box left detached after superseded switch failed",
        |_, _| (attached_on(&remote, "work") == 0).then_some(()),
    );
    assert_eq!(h.core().servers.shown, ServerId::HOME);
    assert_eq!(attached_on(&home, "main"), 1);
}

fn show_home_session(h: &mut Harness, session: &str) {
    select_sidebar_row(h, &format!("home:{session}"), |r| {
        matches!(r, SidebarRow::Session { server, host: None, name, .. }
            if *server == ServerId::HOME && name == session)
    });
    h.key("enter");
    h.wait_until(&format!("home:{session} shown"), |core, _| {
        (core.servers.shown == ServerId::HOME
            && core.session_name == session
            && core.shown_notice.is_none()
            && core.focused_pane.is_some())
        .then_some(())
    });
}

#[test]
fn the_open_project_key_starts_one_scan_at_a_time() {
    let mut h =
        Harness::start_with_hosts("the_open_project_key_starts_one_scan_at_a_time", &["box"]);
    let box_id = wait_host_up(&mut h, "box");
    new_session_on(&h.host_server("box"), "work");
    show_host_session(&mut h, "box", box_id, "work");
    let press = |h: &mut Harness| {
        h.key("ctrl+b");
        h.key("O");
        let scans = h.effects().iter();
        scans
            .filter(|e| matches!(e, PlatformEffect::ListProjects { server } if *server == box_id))
            .count()
    };
    assert_eq!(press(&mut h), 1);
    assert_eq!(press(&mut h), 1);

    // The answer that finds the window elsewhere opens nothing, and the scan is over.
    h.core_mut()
        .show_session_on(ServerId::HOME, "main".to_string(), false, None, None);
    h.wait_until("the window at home", |core, _| {
        (core.servers.shown == ServerId::HOME).then_some(())
    });
    let listed = crate::projects::ProjectWorkerEvent::Listed(Ok(Default::default()));
    h.core_mut()
        .handle_project_worker_event(box_id, listed.clone());
    assert!(h.core().modal.is_none());
    show_host_session(&mut h, "box", box_id, "work");
    assert_eq!(press(&mut h), 2);
    h.deliver_project_event(listed);
    assert!(matches!(
        h.core().modal.as_ref().map(|m| &m.origin),
        Some(ModalOrigin::OpenProject { .. })
    ));
}

#[test]
fn a_lua_action_whose_host_is_gone_ends_instead_of_acting_on_the_one_shown() {
    let config = r#"
local iskra = require("iskra")
iskra.action("switch_after_prompt", function(ctx)
  local name = iskra.ui.input({ prompt = "Session" })
  iskra.switch_session(name, { create = true })
end)
return { remote = { hosts = { "box" } }, keys = { leader_bindings = { z = "lua:switch_after_prompt" } } }
"#;
    let mut h = Harness::start_with_lua_config_on_hosts(
        "a_lua_action_whose_host_is_gone_ends_instead_of_acting_on_the_one_shown",
        config,
        &[],
        &["box"],
    );
    let box_id = wait_host_up(&mut h, "box");
    new_session_on(&h.host_server("box"), "work");
    show_host_session(&mut h, "box", box_id, "work");
    h.key("ctrl+b");
    h.key("z");
    h.wait_until("the action's prompt", |core, _| {
        matches!(
            core.modal.as_ref().map(|m| &m.origin),
            Some(ModalOrigin::Lua(_))
        )
        .then_some(())
    });
    h.core_mut()
        .show_session_on(ServerId::HOME, "main".to_string(), false, None, None);
    h.wait_until("the window at home", |core, _| {
        (core.servers.shown == ServerId::HOME).then_some(())
    });
    h.hold_tunnels();
    h.drop_link("box");
    h.wait_until("box to be lost", |core, _| {
        (!core.servers.get(box_id)?.is_up()).then_some(())
    });

    h.type_text("fromlua");
    h.key("enter");
    h.wait_until("the action to end", |core, _| {
        let toast = core.toast.as_ref()?;
        (toast.title == "Lua error" && toast.body == "its host is gone").then_some(())
    });
    let ServerMsg::Sessions(sessions) = h.cli_request(&ClientMsg::ListSessions) else {
        panic!("expected Sessions");
    };
    assert!(sessions.iter().all(|s| s.name != "fromlua"), "{sessions:?}");
}

#[test]
fn an_answer_that_may_be_lost_with_its_host_is_mentioned() {
    let mut h = Harness::start_with_hosts(
        "an_answer_that_may_be_lost_with_its_host_is_mentioned",
        &["box"],
    );
    let lost = |h: &mut Harness| {
        h.wait_until("the notice that box is lost", |core, _| {
            let toast = core.toast.as_ref()?;
            (toast.title == "Lost box").then(|| toast.body.clone())
        })
    };
    wait_host_up(&mut h, "box");
    h.drop_link("box");
    assert!(!lost(&mut h).contains("may not have arrived"));

    wait_host_up(&mut h, "box");
    let remote = h.host_server("box");
    let mut asker = remote.connect();
    let ask = ClientMsg::AskHuman {
        pane: None,
        app: Some("codex".to_string()),
        title: None,
        question: "Deploy?".to_string(),
        options: vec![iskra_proto::WirePickOption {
            value: "yes".to_string(),
            label: "Yes".to_string(),
            detail: None,
        }],
        allow_custom: false,
    };
    write_frame_blocking(&mut asker, &ask).expect("ask the human");
    h.wait_until("the badge to count box's question", |core, _| {
        (core.inbox_badge_count == 1).then_some(())
    });
    h.key("ctrl+b");
    h.key("i");
    h.wait_until("box's question in the Inbox", |core, _| {
        core.inbox.as_ref()?.selected_entry().map(|_| ())
    });
    // The answer cannot be written, so the host still has the question.
    h.break_link("box");
    h.key("1");
    let said = lost(&mut h);
    assert!(said.contains("may not have arrived"), "{said}");

    // The next notice reads the same.
    h.core_mut().toast = None;
    wait_host_up(&mut h, "box");
    h.wait_until("the badge to count box's question again", |core, _| {
        (core.inbox_badge_count == 1).then_some(())
    });
    if h.core().inbox.is_none() {
        h.key("ctrl+b");
        h.key("i");
    }
    h.wait_until("box's question in the Inbox again", |core, _| {
        core.inbox.as_ref()?.selected_entry().map(|_| ())
    });
    // This time it is written, and the reply never comes.
    h.stop_hearing("box");
    h.key("1");
    let said = lost(&mut h);
    assert!(said.contains("may not have arrived"), "{said}");
}

#[test]
fn a_lua_action_window_commands_stay_on_the_host_it_started_on() {
    let config = r#"
local iskra = require("iskra")
iskra.action("switch_after_prompt", function(ctx)
  iskra.window.set_theme("nord", { scope = "global" })
  local name = iskra.ui.input({ prompt = "Session" })
  if name then
    iskra.window.reset_theme()
    iskra.switch_session(name, { create = true })
  end
end)
return { remote = { hosts = { "box" } }, keys = { leader_bindings = { z = "lua:switch_after_prompt" } } }
"#;
    let mut h = Harness::start_with_lua_config_on_hosts(
        "a_lua_action_window_commands_stay_on_the_host_it_started_on",
        config,
        &[],
        &["box"],
    );
    let box_id = wait_host_up(&mut h, "box");
    let remote = h.host_server("box");
    let work = new_session_on(&remote, "work");
    h.wait_prompt();

    // Start the Lua action on HOME (sets global theme on HOME and opens prompt).
    h.key("ctrl+b");
    h.key("z");
    h.wait_until("the Lua prompt", |core, _| {
        matches!(
            core.modal.as_ref().map(|m| &m.origin),
            Some(ModalOrigin::Lua(_))
        )
        .then_some(())
    });

    // Move the window to box via a notification while the prompt is open.
    h.set_focus(false);
    let mut ctl = remote.connect();
    iskra_proto::framing::write_frame_blocking(
        &mut ctl,
        &ClientMsg::SetAgentStatus {
            pane: work,
            id: None,
            state: Some(WireAgentState::Waiting),
            kind: Some(iskra_proto::WireBlockedKind::Question),
            progress: None,
            app: Some("codex".to_string()),
            title: None,
            message: "check?".to_string(),
        },
    )
    .expect("report waiting");
    h.wait_until("notification from box", |_, effects| {
        effects
            .iter()
            .any(|e| matches!(e, PlatformEffect::Notify(n) if n.tag.is_some()))
            .then_some(())
    });
    h.notification_action(1, "default");
    h.wait_until("window moved to box", |core, _| {
        (core.servers.shown == box_id && core.focused_pane == Some(work)).then_some(())
    });

    // Answer the prompt while on box: `switch_session` must act on HOME (where the Lua run
    // started), creating `fromlua` on HOME and never on box.
    h.set_focus(true);
    h.type_text("fromlua");
    h.key("enter");
    h.wait_until("window switched to HOME:fromlua", |core, _| {
        (core.servers.shown == ServerId::HOME && core.session_name == "fromlua").then_some(())
    });
    assert_eq!(h.core().theme().name, h.core().config.theme.name);

    let mut box_ctl = remote.connect();
    iskra_proto::framing::write_frame_blocking(&mut box_ctl, &ClientMsg::ListSessions)
        .expect("list box sessions");
    let ServerMsg::Sessions(box_sessions) = Harness::cli_reply(&mut box_ctl) else {
        panic!("expected Sessions");
    };
    assert!(
        box_sessions.iter().all(|s| s.name != "fromlua"),
        "Lua switch_session must not create a session on box: {box_sessions:?}"
    );
}

/// Run the workspace's `iskra` on `h`'s server from inside `session`, or from outside any pane
/// when `None`: its exit code and what it printed.
fn run_cli(
    server: &iskra_server::testing::TestServer,
    session: Option<&str>,
    args: &[&str],
) -> (Option<i32>, String) {
    let env: Vec<(&str, String)> = session
        .map(|s| ("ISKRA_SESSION", s.to_string()))
        .into_iter()
        .collect();
    run_cli_in(server, server.dir(), &env, args)
}

/// [`run_cli`] in `dir`, with the variables `env` a pane would have.
fn run_cli_in(
    server: &iskra_server::testing::TestServer,
    dir: &std::path::Path,
    env: &[(&str, String)],
    args: &[&str],
) -> (Option<i32>, String) {
    let mut cmd = std::process::Command::new(workspace_cli());
    cmd.args(args)
        .current_dir(dir)
        .env("ISKRA_SOCKET", server.socket())
        .env("ISKRA_CONFIG", server.config_path());
    for var in ["ISKRA_SESSION", "ISKRA_TAB", "ISKRA_PANE"] {
        cmd.env_remove(var);
    }
    cmd.envs(env.iter().map(|(k, v)| (k, v)));
    let out = cmd.output().expect("run the iskra CLI");
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.code(), text)
}

#[test]
fn every_command_ends_with_the_code_for_a_pane_that_is_not_there() {
    let server = TestServer::start();
    drop(server.connect());
    for args in [
        &["split", "--pane", "gone:@focused"][..],
        &["open", "x", "--pane", "gone:@focused"],
        &["wt", "finish", "--pane", "gone:@focused"],
    ] {
        let (code, out) = run_cli(&server, None, args);
        assert_eq!(code, Some(5), "{args:?}: {out}");
    }
}

#[test]
fn a_wait_with_no_time_says_whether_it_is_so_now() {
    let server = TestServer::start();
    let run = |args: &[&str]| run_cli(&server, None, args);
    let (code, pane) = run(&["new-session", "work", "--", "cat"]);
    assert_eq!(code, Some(0), "{pane}");
    let (_, status) = run(&["status", "--json"]);
    let status: serde_json::Value = serde_json::from_str(&status).expect("JSON");
    let pane = status[0]["tabs"][0]["panes"][0]["id"].to_string();

    let wait = ["wait", &pane, "--status", "done", "--timeout", "0"];
    assert_eq!(run(&wait), (Some(124), "error: timeout\n".to_string()));
    let (code, out) = run(&["set-status", "done", "--pane", &pane]);
    assert_eq!(code, Some(0), "{out}");
    let (code, out) = run(&wait);
    assert_eq!(code, Some(0), "{out}");
}

#[test]
fn a_new_worktree_is_reported_as_json_whatever_its_hooks_print() {
    let server = TestServer::start();
    let repo = server.dir().join("repo");
    let git = |args: &[&str]| {
        let done = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.org"])
            .args(["-C", repo.to_str().expect("a UTF-8 path")])
            .args(args)
            .output()
            .expect("run git");
        assert!(done.status.success(), "{done:?}");
    };
    std::fs::create_dir(&repo).expect("create the repository");
    git(&["init", "-q", "-b", "main"]);
    git(&["commit", "-q", "--allow-empty", "-m", "first"]);
    let config = "[worktree]\npost_create = [\"echo installing\"]\n";
    std::fs::write(server.config_path(), config).expect("write the config");
    let add = |branch: &str, remote: Option<&str>| {
        let mut cmd = std::process::Command::new(workspace_cli());
        cmd.args(["wt", "add", branch, "--headless", "--json"])
            .current_dir(&repo)
            .env("ISKRA_SOCKET", server.socket())
            .env("ISKRA_CONFIG", server.config_path());
        for var in ["ISKRA_SESSION", "ISKRA_TAB", "ISKRA_PANE", "ISKRA_REMOTE"] {
            cmd.env_remove(var);
        }
        cmd.envs(remote.map(|host| ("ISKRA_REMOTE", host)));
        cmd.output().expect("run the iskra CLI")
    };

    let out = add("feat", None);
    let printed = String::from_utf8_lossy(&out.stdout);
    let json: Result<serde_json::Value, _> = serde_json::from_str(&printed);
    assert!(json.is_ok(), "{printed:?} {out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("installing"));

    // In a shell whose iskra talks to another machine it would be made on the wrong one.
    let out = add("other", Some("box"));
    assert!(!out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("box"),
        "{out:?}"
    );
    let branches = std::process::Command::new("git")
        .args([
            "-C",
            repo.to_str().expect("a UTF-8 path"),
            "branch",
            "--list",
            "other",
        ])
        .output()
        .expect("run git");
    assert!(branches.stdout.is_empty(), "{branches:?}");
}

#[test]
fn focused_target_is_the_pane_in_front_of_the_user() {
    let mut h = Harness::start("focused_target_is_the_pane_in_front_of_the_user");
    let server = Rc::clone(h.home_server());
    let left = h.wait_until("a focused pane", |core, _| core.focused_pane);

    // `split --pane @focused` splits it, and the new pane takes the focus and the target.
    let (code, out) = run_cli(&server, None, &["split", "-h", "--pane", "@focused"]);
    assert_eq!(code, Some(0), "{out}");
    let right = PaneId(out.trim().parse().expect("the new pane's id"));
    h.wait_until("focus on the new pane", |core, _| {
        (core.focused_pane == Some(right)).then_some(())
    });
    h.wait_prompt();
    let send = |session, target: &str, text: &str| {
        run_cli(&server, session, &["send", target, text, "--enter"])
    };
    assert_eq!(send(None, "@focused", "echo to-the-right").0, Some(0));
    h.wait_line("to-the-right");

    h.key("ctrl+b");
    h.key("h");
    h.wait_until("focus back on the left", |core, _| {
        (core.focused_pane == Some(left)).then_some(())
    });
    assert_eq!(send(None, "@focused", "echo to-the-left").0, Some(0));
    h.wait_line("to-the-left");
    assert!(!h.pane_screen(right).contains("to-the-left"));

    // An open popup has the focus.
    h.key("ctrl+b");
    h.key("f");
    h.wait_until("a focused popup", |core, _| {
        let layout = core.layout.as_ref()?;
        let popup = layout.panes.iter().find(|p| p.floating && p.focused)?;
        (core.focused_pane == Some(popup.pane)).then_some(())
    });
    h.wait_prompt();
    assert_eq!(send(None, "@focused", "echo to-the-popup").0, Some(0));
    h.wait_line("to-the-popup");
    let (code, out) = run_cli(&server, None, &["close-pane", "@focused"]);
    assert_eq!(code, Some(0), "{out}");
    h.wait_until("the popup to close", |core, _| {
        (!core.has_floating_popup() && core.focused_pane == Some(left)).then_some(())
    });

    // Another session: by name, and as the one the command runs in, whatever the window shows.
    let work = new_session_on(&server, "work");
    assert_eq!(send(None, "work:@focused", "echo by-name").0, Some(0));
    server.wait_capture_contains(work, "by-name");
    assert_eq!(
        send(Some("work"), "@focused", "echo from-inside").0,
        Some(0)
    );
    server.wait_capture_contains(work, "from-inside");
    assert!(!h.pane_screen(left).contains("from-inside"));

    // From outside, the session shown by the window used last.
    let mut second = h.attach_another("focused_target_is_the_pane__second_window");
    select_sidebar_row(
        &mut second,
        "work",
        |r| matches!(r, SidebarRow::Session { name, .. } if name == "work"),
    );
    second.key("enter");
    second.wait_until("the second window to show work", |core, _| {
        (core.focused_pane == Some(work)).then_some(())
    });
    h.set_focus(false);
    second.set_focus(true);
    second.wait_until("the server to know which window is in use", |_, _| {
        let (code, out) = run_cli(&server, None, &["capture", "@focused"]);
        assert_eq!(code, Some(0), "{out}");
        out.contains("from-inside").then_some(())
    });

    // A tab name does not pick a pane to close, and with no window open nothing is guessed.
    let (code, out) = run_cli(&server, None, &["close-pane", "work"]);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("expected a pane id or @focused"), "{out}");
    drop(second);
    drop(h);
    iskra_server::testing::wait_until("the windows to be gone", || {
        let (code, out) = run_cli(&server, None, &["send", "@focused", "echo nowhere"]);
        (code == Some(5) && out.contains("no iskra window")).then_some(())
    });
    assert_eq!(send(Some("work"), "@focused", "echo no-window").0, Some(0));
    server.wait_capture_contains(work, "no-window");
}

#[test]
fn pane_structured_state_and_rpc_bridge_between_panes() {
    let mut h = Harness::start("pane_structured_state_and_rpc_bridge_between_panes");
    let server = Rc::clone(h.home_server());
    let pane_a = h.wait_until("initial pane A", |core, _| core.focused_pane);
    let cli = workspace_cli();

    // Split pane B beside pane A (like an agent in pane A next to a file browser / TUI in pane B).
    let (code, out) = run_cli(&server, None, &["split", "-h"]);
    assert_eq!(code, Some(0), "{out}");
    let pane_b = PaneId(out.trim().parse().expect("pane B id"));
    h.wait_until("pane B focused", |core, _| {
        (core.focused_pane == Some(pane_b)).then_some(())
    });
    h.wait_prompt();

    // Write a tiny handler script for `--exec` mode that handles `open` and `fail`.
    let dir = h.server_dir().to_path_buf();
    let handler = dir.join("tui-handler.sh");
    write_script(
        &handler,
        "#!/bin/sh\n\
         method=\"$ISKRA_RPC_METHOD\"\n\
         body=$(cat)\n\
         case \"$method\" in\n\
           open)\n\
             printf '{\"opened\":true,\"pane\":%s,\"params\":%s}\\n' \"$ISKRA_RPC_PANE\" \"$body\"\n\
             ;;\n\
           fail)\n\
             echo 'permission denied' >&2\n\
             exit 1\n\
             ;;\n\
           *)\n\
             echo \"unknown method: $method\" >&2\n\
             exit 1\n\
             ;;\n\
         esac\n",
    );

    // Inside pane B (using its inherited $ISKRA_SOCKET and $ISKRA_PANE), publish structured state
    // and start serving named RPC methods.
    let start_cmd = format!(
        "'{}' pane set-state --json '{{\"selected_file\":\"/src/main.rs\",\"cursor\":{{\"line\":42}}}}' && '{}' pane serve --method 'open:Open a file in the TUI' --schema 'open={{\"path\":\"string\"}}' --exec '{}' --method fail --exec '{}' &\n",
        cli.display(),
        cli.display(),
        handler.display(),
        handler.display(),
    );
    h.type_text(&start_cmd);

    // Wait until pane B advertises its state and RPC methods in `iskra status --json`.
    let pane_b_str = pane_b.0.to_string();
    let status_json = h.wait_until("pane B capabilities visible in status", |_, _| {
        let (code, out) = run_cli(&server, None, &["status", "--json"]);
        (code == Some(0)
            && out.contains("\"state_keys\":[\"cursor\",\"selected_file\"]")
            && out.contains("\"rpc_methods\":[\"fail\",\"open\"]"))
        .then_some(out)
    });
    assert!(status_json.contains("\"rpc_methods\":[\"fail\",\"open\"]"));

    // Query pane B's structured state (single key and full JSON) from outside / pane A.
    let (code, single) = run_cli(
        &server,
        None,
        &["pane", "state", &pane_b_str, "selected_file"],
    );
    assert_eq!(code, Some(0), "{single}");
    assert_eq!(single.trim(), "/src/main.rs");

    let (code, state_json) = run_cli(&server, None, &["pane", "state", &pane_b_str, "--json"]);
    assert_eq!(code, Some(0), "{state_json}");
    assert!(
        state_json.contains(r#""selected_file":"/src/main.rs""#)
            && state_json.contains(r#""cursor":{"line":42}"#),
        "{state_json}"
    );

    // Discover capabilities on pane B and across all panes.
    let (code, caps_json) = run_cli(&server, None, &["pane", "caps", &pane_b_str, "--json"]);
    assert_eq!(code, Some(0), "{caps_json}");
    assert!(
        caps_json.contains(r#""name":"open""#)
            && caps_json.contains(r#""description":"Open a file in the TUI""#)
            && caps_json.contains(r#""params_schema":{"path":"string"}"#),
        "{caps_json}"
    );

    let (code, all_caps) = run_cli(&server, None, &["pane", "caps", "--all", "--json"]);
    assert_eq!(code, Some(0), "{all_caps}");
    assert!(
        all_caps.contains(&format!("\"pane\":{}", pane_b.0)),
        "{all_caps}"
    );

    // Invoke pane B's `open` RPC method and receive structured JSON back.
    let (code, call_out) = run_cli(
        &server,
        None,
        &[
            "pane",
            "call",
            &pane_b_str,
            "open",
            r#"{"path":"/src/lib.rs"}"#,
            "--json",
        ],
    );
    assert_eq!(code, Some(0), "{call_out}");
    assert!(
        call_out.contains(r#""ok":true"#)
            && call_out.contains(&format!("\"pane\":{}", pane_b.0))
            && call_out.contains(r#""opened":true"#)
            && call_out.contains(r#""path":"/src/lib.rs""#),
        "{call_out}"
    );

    // Invoke pane B's `fail` RPC method and verify structured error propagation.
    let (code, err_out) = run_cli(
        &server,
        None,
        &["pane", "call", &pane_b_str, "fail", "--json"],
    );
    assert_eq!(code, Some(1), "{err_out}");
    assert!(
        err_out.contains(r#""ok":false"#) && err_out.contains("permission denied"),
        "{err_out}"
    );

    // Also test JSON-lines stdio bridge mode (`iskra pane serve` without `--exec`) for pane A:
    // register `ping`, send a `set_state` message and reply to a `call` over stdin/stdout.
    let mut bridge = std::process::Command::new(&cli)
        .args([
            "pane",
            "serve",
            "--pane",
            &pane_a.0.to_string(),
            "--method",
            "ping:Health check",
        ])
        .env("ISKRA_SOCKET", server.socket())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn stdio bridge");
    let mut bridge_in = bridge.stdin.take().expect("bridge stdin");
    let bridge_out = bridge.stdout.take().expect("bridge stdout");

    h.wait_until("pane A ping method registered", |_, _| {
        let (code, out) = run_cli(
            &server,
            None,
            &["pane", "caps", &pane_a.0.to_string(), "--json"],
        );
        (code == Some(0) && out.contains(r#""name":"ping""#)).then_some(())
    });

    // Bridge pushes state over the same stdio connection.
    use std::io::{BufRead, Write};
    writeln!(
        bridge_in,
        r#"{{"type":"set_state","state":{{"mode":"insert"}}}}"#
    )
    .expect("write set_state");
    bridge_in.flush().expect("flush set_state");
    h.wait_until("pane A state updated via bridge", |_, _| {
        let (code, out) = run_cli(
            &server,
            None,
            &["pane", "state", &pane_a.0.to_string(), "mode"],
        );
        (code == Some(0) && out.trim() == "insert").then_some(())
    });

    // Call `ping` in a background thread while driving the bridge's stdout -> stdin reply.
    let server_sock = server.socket().to_path_buf();
    let cli_for_call = cli.clone();
    let pane_a_str = pane_a.0.to_string();
    let caller = std::thread::spawn(move || {
        std::process::Command::new(cli_for_call)
            .args(["pane", "call", &pane_a_str, "ping", r#"{"seq":7}"#])
            .env("ISKRA_SOCKET", server_sock)
            .output()
            .expect("call ping")
    });

    let mut reader = std::io::BufReader::new(bridge_out);
    let mut req_line = String::new();
    reader.read_line(&mut req_line).expect("read call line");
    assert!(
        req_line.contains(r#""type":"call""#)
            && req_line.contains(r#""method":"ping""#)
            && req_line.contains(r#""seq":7"#),
        "{req_line}"
    );
    let rpc_id: u64 = req_line
        .split("\"id\":")
        .nth(1)
        .and_then(|rest| rest.split(',').next())
        .and_then(|s| s.parse().ok())
        .expect("rpc id in call line");
    writeln!(bridge_in, r#"{{"id":{rpc_id},"result":{{"pong":7}}}}"#).expect("write reply");
    bridge_in.flush().expect("flush reply");

    let call_res = caller.join().expect("caller thread");
    assert!(
        call_res.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&call_res.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&call_res.stdout).trim(),
        r#"{"pong":7}"#
    );

    // Closing bridge stdin cleanly shuts down the bridge and unregisters `ping`.
    drop(bridge_in);
    let status = bridge.wait().expect("wait bridge");
    assert!(status.success(), "bridge exited {status}");
    h.wait_until("pane A ping method unregistered", |_, _| {
        let (code, out) = run_cli(
            &server,
            None,
            &["pane", "caps", &pane_a.0.to_string(), "--json"],
        );
        (code == Some(0) && !out.contains(r#""name":"ping""#)).then_some(())
    });

    // Clear one key and verify the other remains, then close pane B and confirm cleanup.
    let (code, out) = run_cli(
        &server,
        None,
        &["pane", "clear-state", "--pane", &pane_b_str, "cursor"],
    );
    assert_eq!(code, Some(0), "{out}");
    let (code, state_after) = run_cli(&server, None, &["pane", "state", &pane_b_str, "--json"]);
    assert_eq!(code, Some(0), "{state_after}");
    assert!(
        state_after.contains("selected_file") && !state_after.contains("cursor"),
        "{state_after}"
    );

    let (code, out) = run_cli(&server, None, &["close-pane", &pane_b_str]);
    assert_eq!(code, Some(0), "{out}");
    h.wait_until("pane B closed and focus back on pane A", |core, _| {
        (core.focused_pane == Some(pane_a)).then_some(())
    });
    let (code, gone_out) = run_cli(&server, None, &["pane", "call", &pane_b_str, "open"]);
    assert_eq!(code, Some(5), "expected pane not found (5), got {gone_out}");
}

/// The way a file manager's plugin serves its pane: commands filled in from the call, for as long
/// as the file manager runs, though its shell and pane go on.
#[test]
fn pane_methods_run_commands_until_their_process_ends() {
    let mut h = Harness::start("pane_methods_run_commands_until_their_process_ends");
    let server = Rc::clone(h.home_server());
    let pane = h.wait_until("the shell pane", |core, _| core.focused_pane);
    let pane_arg = pane.0.to_string();
    let log = h.server_dir().join("calls.log");
    let mut program = std::process::Command::new("sleep")
        .arg("600")
        .spawn()
        .expect("start the program");

    let serve = [
        "pane",
        "serve",
        "--pane",
        &pane_arg,
        "--while-pid",
        &program.id().to_string(),
        "--state",
        "cwd",
        "--method",
        "show",
        "--exec",
        &format!(
            "sh -c 'printf \"[%s]\" \"$@\" >> \"$0\"' {} {{path}} {{line}}",
            log.display()
        ),
    ]
    .map(str::to_string);
    let mut bridge = std::process::Command::new(workspace_cli())
        .args(&serve)
        .env("ISKRA_SOCKET", server.socket())
        .spawn()
        .expect("start `iskra pane serve`");
    let (code, out) = run_cli(
        &server,
        None,
        &[
            "pane",
            "set-state",
            "--pane",
            &pane_arg,
            "cwd=/src",
            "keep=1",
        ],
    );
    assert_eq!(code, Some(0), "{out}");
    let caps = |server: &iskra_server::testing::TestServer| {
        run_cli(server, None, &["pane", "caps", &pane_arg, "--json"]).1
    };
    h.wait_until("the method", |_, _| {
        caps(&server).contains(r#""name":"show""#).then_some(())
    });

    let call = |params: &str| {
        run_cli(
            &server,
            None,
            &["pane", "call", &pane_arg, "show", params, "--json"],
        )
    };
    let (code, out) = call(r#"{"path":"/src/a 'b' $(id).rs","line":7}"#);
    assert_eq!(code, Some(0), "{out}");
    assert_eq!(
        std::fs::read_to_string(&log).expect("the command's log"),
        "[/src/a 'b' $(id).rs][7]"
    );
    let (code, out) = call(r#"{"path":"/src/b.rs"}"#);
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("invalid_params") && out.contains("param `line` is required"),
        "{out}"
    );

    // A slow command holds up neither another method nor, by a program it leaves running, its own
    // answer. A call that was given up while it waited does not run.
    let calls = h.server_dir().join("slow.log");
    let gate = h.server_dir().join("gate");
    let made = std::process::Command::new("mkfifo").arg(&gate).status();
    assert!(made.expect("run mkfifo").success());
    let mut slow = std::process::Command::new(workspace_cli())
        .args([
            "pane", "serve", "--pane", &pane_arg, "--method", "slow", "--exec",
        ])
        .arg(format!(
            "sh -c 'echo \"$1\" >> {}; read line < {}; sleep 600 & echo $! >> {}' sh {{n}}",
            calls.display(),
            gate.display(),
            h.server_dir().join("left.pid").display(),
        ))
        .args(["--method", "quick", "--exec", "echo 1"])
        .env("ISKRA_SOCKET", server.socket())
        .spawn()
        .expect("start the second bridge");
    h.wait_until("the slow method", |_, _| {
        caps(&server).contains(r#""name":"slow""#).then_some(())
    });
    let call_slow = |n: &str, timeout: &str| {
        let params = format!(r#"{{"n":"{n}"}}"#);
        std::process::Command::new(workspace_cli())
            .args([
                "pane",
                "call",
                &pane_arg,
                "slow",
                &params,
                "--timeout",
                timeout,
            ])
            .env("ISKRA_SOCKET", server.socket())
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("call the slow method")
    };
    let lines = || std::fs::read_to_string(&calls).unwrap_or_default();
    let mut first = call_slow("first", "30");
    h.wait_until("the first call to run", |_, _| {
        (lines() == "first\n").then_some(())
    });
    let (code, out) = run_cli(&server, None, &["pane", "call", &pane_arg, "quick"]);
    assert_eq!((code, out.trim()), (Some(0), "1"));
    let given_up = call_slow("given-up", "0.2").wait().expect("the caller");
    assert_eq!(given_up.code(), Some(124));
    std::fs::write(&gate, "go\n").expect("let the first go on");
    assert!(first.wait().expect("the first caller").success());
    let mut last = call_slow("last", "30");
    h.wait_until("the last call to run", |_, _| {
        lines().contains("last\n").then_some(())
    });
    std::fs::write(&gate, "go\n").expect("let the last go on");
    assert!(last.wait().expect("the last caller").success());
    assert_eq!(lines(), "first\nlast\n");
    slow.kill().expect("end the second bridge");
    slow.wait().expect("reap the second bridge");
    let left = std::fs::read_to_string(h.server_dir().join("left.pid")).expect("what was left");
    for pid in left.lines() {
        let ended = std::process::Command::new("kill").arg(pid).status();
        assert!(ended.expect("run kill").success());
    }

    program.kill().expect("end the program");
    program.wait().expect("reap the program");
    assert!(bridge.wait().expect("the bridge ends too").success());
    h.wait_until("its method and its state gone, other state kept", |_, _| {
        let caps = caps(&server);
        (caps.contains(r#""methods":[]"#) && caps.contains(r#""state":{"keep":"1"}"#)).then_some(())
    });
}

/// Run `command` to its end while the window goes on working. `iskra open` asks the window to
/// route its target (ADR-0039): run with `output()` it would wait for a window that waits for it.
fn run_beside_window(h: &mut Harness, command: &mut std::process::Command) -> std::process::Output {
    use std::process::Stdio;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run the command");
    h.wait_until("the command to end", |_, _| {
        child.try_wait().expect("wait for the command")
    });
    child.wait_with_output().expect("what the command printed")
}

/// What an agent opens from a tab nobody looks at, or from another session, leaves the user where
/// they are unless it says `--focus`.
#[test]
fn a_pane_opened_from_elsewhere_does_not_take_the_focus() {
    let mut h = Harness::start("a_pane_opened_from_elsewhere_does_not_take_the_focus");
    let server = Rc::clone(h.home_server());
    h.edit_config("[editor]\nrun = [\"tail\", \"-f\"]\n");
    let file = h.server_dir().join("notes.txt");
    std::fs::write(&file, "some notes\n").expect("write a file");
    let file = file.display().to_string();
    let user = h.wait_until("the shell pane", |core, _| core.focused_pane);
    let home = h.core().session_name.clone();
    new_session_on(&server, "other");

    let in_background = |h: &mut Harness, session: &str| {
        let opened = h.cli_request(&ClientMsg::NewTab {
            session: Some(session.to_string()),
            cwd: None,
            command: Some(vec!["cat".to_string()]),
            focus: false,
            name: None,
        });
        match opened {
            ServerMsg::PaneCreated { pane, .. } => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        }
    };
    let focused_in = |h: &mut Harness, session: &str| {
        let ServerMsg::OverviewUpdate(overview) = h.cli_request(&ClientMsg::GetOverview) else {
            panic!("expected the overview");
        };
        let found = overview.iter().find(|s| s.name == session);
        found.expect("the session").focused_pane
    };
    let run = |h: &mut Harness, session: &str, own: PaneId, args: &[&str]| {
        let mut command = std::process::Command::new(workspace_cli());
        command
            .args(args)
            .env("ISKRA_SOCKET", server.socket())
            .env("ISKRA_CONFIG", server.config_path())
            .env("ISKRA_SESSION", session)
            .env("ISKRA_PANE", own.0.to_string())
            .env_remove("ISKRA_TAB");
        let out = run_beside_window(h, &mut command);
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    let commands: [&[&str]; 3] = [
        &["split", "-h", "--", "cat"],
        &["new-tab", "--", "cat"],
        &["open", &file, "--right"],
    ];
    for session in [home.as_str(), "other"] {
        let agent = in_background(&mut h, session);
        let before = focused_in(&mut h, session);
        for args in commands {
            run(&mut h, session, agent, args);
            assert_eq!(focused_in(&mut h, session), before, "{session}: {args:?}");
        }
    }
    assert_eq!(h.core().focused_pane, Some(user));
    assert_eq!(h.core().session_name, home);

    // Asked for, it does; and so it does from the pane that has the focus, unless told not to.
    let agent = in_background(&mut h, &home);
    let taken = run(&mut h, &home, agent, &["split", "--focus", "--", "cat"]);
    let taken = PaneId(taken.parse().expect("a pane id"));
    h.wait_until("the pane asked for", |core, _| {
        (core.focused_pane == Some(taken)).then_some(())
    });
    run(&mut h, &home, taken, &["split", "-b", "--", "cat"]);
    assert_eq!(focused_in(&mut h, &home), taken);
    let next = run(&mut h, &home, taken, &["split", "--", "cat"]);
    let next = PaneId(next.parse().expect("a pane id"));
    h.wait_until("the pane opened from the focused one", |core, _| {
        (core.focused_pane == Some(next)).then_some(())
    });
}

/// Several files opened at once (a file manager's selection) end up in one editor: the popup
/// started for the first is not replaced by the second.
#[test]
fn several_files_open_in_the_one_neovim_they_start() {
    let mut h = Harness::start("several_files_open_in_the_one_neovim_they_start");
    let server = Rc::clone(h.home_server());
    let shell = h.wait_until("the shell pane", |core, _| core.focused_pane);
    let run: Vec<String> = clean_nvim(&h).iter().map(|a| toml_str(a)).collect();
    // The window routes what is opened from its pane, the command what is opened from outside.
    let editor = format!("[editor]\nrun = [{}]\n", run.join(", "));
    h.edit_config(&editor);
    let config = h.server_dir().join("open.toml");
    std::fs::write(&config, editor).expect("write the config");
    let files = ["one", "two", "three"].map(|name| {
        let file = h.server_dir().join(format!("{name}.txt"));
        std::fs::write(&file, format!("text of {name}\n")).expect("write a file");
        file.display().to_string()
    });

    // From a pane, and from outside iskra.
    for source in [Some(shell), None] {
        let mut open = std::process::Command::new(workspace_cli());
        open.arg("open").args(&files);
        for var in ["ISKRA_SESSION", "ISKRA_TAB", "ISKRA_PANE"] {
            open.env_remove(var);
        }
        open.env("ISKRA_SOCKET", server.socket())
            .env("ISKRA_CONFIG", &config)
            .envs(source.map(|pane| ("ISKRA_PANE", pane.0.to_string())));
        let out = run_beside_window(&mut h, &mut open);
        assert!(out.status.success(), "{source:?}: {out:?}");
        let popup = PaneId(
            String::from_utf8_lossy(&out.stdout)
                .trim()
                .parse()
                .expect("one new pane"),
        );
        h.wait_until("the popup", |core, _| {
            (core.focused_pane == Some(popup)).then_some(())
        });
        h.wait_screen("the last file", |screen| screen.contains("text of three"));
        h.type_in_program(":ls\n");
        h.wait_screen("every file in the one Neovim", |screen| {
            ["one.txt", "two.txt", "three.txt"]
                .iter()
                .all(|name| screen.contains(name))
        });
        h.type_in_program("\n:qa\n");
        h.wait_until("the popup to close", |core, _| {
            (core.focused_pane == Some(shell)).then_some(())
        });
    }
}

#[test]
fn neovim_sends_a_selection_to_an_agent_it_starts_once_that_takes_text() {
    let mut h =
        Harness::start("neovim_sends_a_selection_to_an_agent_it_starts_once_that_takes_text");
    let dir = h.server_dir().to_path_buf();
    std::fs::create_dir_all(dir.join("sub")).expect("create sub");
    std::fs::write(dir.join("sub/lib.rs"), "one\ntwo\nthree\n").expect("write lib.rs");
    // Takes no pasted text until it is told to, as an agent that is starting does not.
    let agent = dir.join("agent");
    let ready = dir.join("ready");
    write_script(
        &agent,
        &format!(
            "#!/bin/sh\necho starting\nuntil [ -e '{}' ]; do sleep 0.02; done\n\
             printf '\\033[?2004h'\nexec cat\n",
            ready.display()
        ),
    );
    let shim = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contrib/nvim/claudecode-iskra.lua");
    let init_lua = dir.join("init-agent.lua");
    let setup = format!(
        "dofile({:?}).setup({{ agent = {:?}, iskra = {:?} }})\n",
        shim.to_string_lossy(),
        agent.to_string_lossy(),
        workspace_cli().to_string_lossy(),
    );
    std::fs::write(&init_lua, setup).expect("write init lua");

    // Neovim works in `sub`, and the agent might not.
    let argv: Vec<String> = clean_nvim(&h)
        .iter()
        .chain(&["-S".to_string(), init_lua.display().to_string()])
        .map(|arg| iskra_proto::remote::shell_quote(arg).to_string())
        .collect();
    h.type_text(&format!(
        "cd {} && {} lib.rs\n",
        dir.join("sub").display(),
        argv.join(" ")
    ));
    let editor = h.core().focused_pane.expect("attached");
    h.wait_screen("the file in Neovim", |screen| screen.contains("three"));
    h.type_in_program(":2,3IskraSendSelection\n");
    let pane = h.wait_until("the agent's pane", |core, _| {
        core.focused_pane.filter(|pane| *pane != editor)
    });
    h.wait_pane(pane, "the agent starting", |screen| {
        screen.contains("starting")
    });
    std::fs::write(&ready, "").expect("let the agent go on");
    let path = dir.join("sub/lib.rs").canonicalize().expect("a real path");
    let want = format!("@{}:2-3", path.display());
    h.wait_pane(pane, "the selection", |screen| {
        let text: String = screen.split('\n').collect();
        text.contains(&want) && screen.contains("three")
    });
}

/// A git repository beside `server`'s files, on `main` with one commit of `file`, and what the
/// tests of `iskra wt` do with it.
struct WtRepo {
    server: TestServer,
    root: std::path::PathBuf,
}

impl WtRepo {
    fn new(config: &str) -> Self {
        let server = TestServer::start();
        std::fs::write(server.config_path(), config).expect("write the config");
        let root = server.dir().canonicalize().expect("a real path");
        let repo = Self { server, root };
        std::fs::create_dir(repo.at("repo")).expect("create the repository");
        repo.git("repo", &["init", "-q", "-b", "main"]);
        repo.commit("repo", "file", "one\n");
        repo
    }

    fn at(&self, path: &str) -> std::path::PathBuf {
        self.root.join(path)
    }

    /// Where `iskra wt` puts the worktree `handle`.
    fn wt(&self, handle: &str) -> String {
        format!("repo__worktrees/{handle}")
    }

    fn env(&self) -> Vec<(&'static str, String)> {
        let global = self.at("gitconfig").display().to_string();
        [
            ("GIT_CONFIG_GLOBAL", global.as_str()),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_AUTHOR_NAME", "t"),
            ("GIT_AUTHOR_EMAIL", "t@example.org"),
            ("GIT_COMMITTER_NAME", "t"),
            ("GIT_COMMITTER_EMAIL", "t@example.org"),
        ]
        .map(|(k, v)| (k, v.to_string()))
        .to_vec()
    }

    /// What `git` printed in `dir`.
    fn git(&self, dir: &str, args: &[&str]) -> String {
        let done = std::process::Command::new("git")
            .args(args)
            .current_dir(self.at(dir))
            .envs(self.env())
            .output()
            .expect("run git");
        assert!(done.status.success(), "{args:?}: {done:?}");
        String::from_utf8_lossy(&done.stdout).trim_end().to_string()
    }

    fn commit(&self, dir: &str, file: &str, text: &str) {
        std::fs::write(self.at(dir).join(file), text).expect("write a file");
        self.git(dir, &["add", "-A"]);
        self.git(dir, &["commit", "-qm", &format!("change {file}")]);
    }

    fn read(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(self.at(path)).ok()
    }

    fn branches(&self, dir: &str) -> Vec<String> {
        let out = self.git(
            dir,
            &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
        );
        out.lines().map(str::to_string).collect()
    }

    /// `iskra wt <args>` in `dir`: whether it succeeded, and what it printed.
    fn run(&self, dir: &str, args: &[&str]) -> (bool, String) {
        let args: Vec<&str> = ["wt"].iter().chain(args).copied().collect();
        let (code, out) = run_cli_in(&self.server, &self.at(dir), &self.env(), &args);
        (code == Some(0), out)
    }

    fn ok(&self, dir: &str, args: &[&str]) -> String {
        let (ok, out) = self.run(dir, args);
        assert!(ok, "{args:?}: {out}");
        out
    }
}

#[test]
fn wt_merge_brings_the_commits_over_and_leaves_no_worktree_or_branch() {
    for strategy in ["--rebase", "--squash", "--merge"] {
        let repo = WtRepo::new("");
        // What git makes of `--squash` with it is an error.
        std::fs::write(repo.at("gitconfig"), "[merge]\n\tff = false\n").expect("write gitconfig");
        repo.ok("repo", &["add", "feat", "--headless"]);
        repo.commit(&repo.wt("feat"), "new", "from feat\n");
        repo.commit("repo", "other", "meanwhile\n");
        // The same file, not committed, as a fork leaves it in the checkout it came from.
        std::fs::write(repo.at("repo/new"), "from feat\n").expect("write new");
        let out = repo.ok("repo", &["merge", "feat", strategy]);
        assert!(out.contains("stashed 1 superseded"), "{out}");
        assert_eq!(repo.read("repo/new").as_deref(), Some("from feat\n"));
        assert_eq!(repo.read("repo/other").as_deref(), Some("meanwhile\n"));
        assert_eq!(
            repo.git("repo", &["status", "--porcelain"]),
            "",
            "{strategy}"
        );
        assert_eq!(repo.branches("repo"), ["main"], "{strategy}: {out}");
        assert!(!repo.at(&repo.wt("feat")).exists());
    }
}

#[test]
fn wt_merge_dry_run_says_how_the_config_merges_and_changes_nothing() {
    for strategy in ["rebase", "squash", "merge"] {
        let repo = WtRepo::new(&format!("[worktree]\nmerge_strategy = \"{strategy}\"\n"));
        repo.ok("repo", &["add", "feat", "--headless"]);
        let feat = repo.wt("feat");
        repo.commit(&feat, "new", "from feat\n");
        repo.commit(&feat, "more", "from feat\n");
        repo.commit("repo", "other", "meanwhile\n");
        let state = || {
            ["repo", feat.as_str()].map(|dir| {
                let status = repo.git(dir, &["status", "--porcelain", "--branch"]);
                (repo.git(dir, &["rev-parse", "HEAD"]), status)
            })
        };
        let before = state();
        // From inside the worktree, as the `/iskra:merge` skill asks.
        let out = repo.ok(&feat, &["merge", "--dry-run"]);
        let said = format!("would merge `feat` into `main` ({strategy}) in ");
        assert!(out.contains(&said), "{strategy}: {out}");
        assert_eq!(state(), before, "{strategy}");
        assert_eq!(repo.branches("repo"), ["feat", "main"], "{strategy}");

        // Without a flag, the merge is the one it announced.
        let out = repo.ok("repo", &["merge", "feat"]);
        let said = format!("merged `feat` into `main` ({strategy}) in ");
        assert!(out.contains(&said), "{strategy}: {out}");
        let subjects = repo.git("repo", &["log", "--format=%s", "-n", "3", "--first-parent"]);
        let expected = match strategy {
            "rebase" => "change more\nchange new\nchange other",
            _ => "Merge branch 'feat'\nchange other\nchange file",
        };
        assert_eq!(subjects, expected, "{strategy}");
        let parents = repo.git("repo", &["log", "--format=%p", "-n", "1"]);
        let merge_commit = parents.split_whitespace().count() == 2;
        assert_eq!(merge_commit, strategy == "merge", "{strategy}");
    }
}

#[test]
fn wt_merge_dry_run_refuses_what_the_merge_would_refuse() {
    let repo = WtRepo::new("[worktree]\nmerge_strategy = \"squash\"\n");
    repo.ok("repo", &["add", "feat", "--headless"]);
    let feat = repo.wt("feat");
    repo.commit(&feat, "file", "feat's\n");
    repo.commit("repo", "file", "main's\n");
    let (ok, out) = repo.run(&feat, &["merge", "--dry-run"]);
    assert!(!ok && out.contains("conflicts in file"), "{out}");
    assert!(out.contains("Merge `main` into `feat`"), "{out}");

    // Resolved in the worktree of the branch, as the message says, it can go ahead.
    repo.git(&feat, &["merge", "-q", "-s", "ours", "main"]);
    let out = repo.ok(&feat, &["merge", "--dry-run"]);
    assert!(
        out.contains("would merge `feat` into `main` (squash)"),
        "{out}"
    );
    // A flag still decides against the config.
    let out = repo.ok(&feat, &["merge", "--dry-run", "--merge"]);
    assert!(
        out.contains("would merge `feat` into `main` (merge)"),
        "{out}"
    );
}

#[test]
fn wt_merge_takes_the_branch_when_a_tag_has_its_name() {
    for strategy in ["--rebase", "--squash", "--merge"] {
        let repo = WtRepo::new("");
        repo.ok("repo", &["add", "feat", "--headless"]);
        repo.commit(&repo.wt("feat"), "first", "1\n");
        // Both names, each on a commit its branch has left behind.
        repo.git("repo", &["tag", "feat", "refs/heads/feat"]);
        repo.git("repo", &["tag", "main", "refs/heads/main"]);
        repo.commit(&repo.wt("feat"), "second", "2\n");
        repo.commit("repo", "other", "meanwhile\n");
        let out = repo.ok("repo", &["merge", "feat", strategy]);
        for file in ["first", "second", "other"] {
            assert!(
                repo.read(&format!("repo/{file}")).is_some(),
                "{strategy}: {file}: {out}"
            );
        }
        let on = repo.git("repo", &["symbolic-ref", "HEAD"]);
        assert_eq!(on, "refs/heads/main", "{strategy}");
        let left = repo.git(
            "repo",
            &["for-each-ref", "--format=%(refname)", "refs/heads"],
        );
        assert_eq!(left, "refs/heads/main", "{strategy}: {out}");
    }
}

#[test]
fn wt_merge_refuses_the_main_checkout_by_name() {
    let repo = WtRepo::new("");
    repo.ok("repo", &["add", "dev", "--headless"]);
    let dev = repo.git("repo", &["rev-parse", "dev"]);
    repo.commit("repo", "new", "from main\n");
    for handle in ["repo", "main"] {
        let (ok, out) = repo.run("repo", &["merge", handle, "--into", "dev"]);
        assert!(!ok && out.contains("the main worktree"), "{handle}: {out}");
        assert_eq!(repo.git("repo", &["rev-parse", "dev"]), dev, "{handle}");
    }
}

#[test]
fn wt_merge_into_the_branch_of_another_worktree_deletes_the_merged_one() {
    let repo = WtRepo::new("");
    repo.ok("repo", &["add", "dev", "--headless"]);
    repo.commit(&repo.wt("dev"), "dev", "dev\n");
    // Made in `dev`, so it goes back there, and `main` never has its commits.
    repo.ok(&repo.wt("dev"), &["add", "feat", "--headless"]);
    repo.commit(&repo.wt("feat"), "new", "from feat\n");
    let out = repo.ok("repo", &["merge", "feat"]);
    assert!(out.contains("into `dev`"), "{out}");
    assert_eq!(repo.branches("repo"), ["dev", "main"], "{out}");
    assert!(repo.read(&format!("{}/new", repo.wt("dev"))).is_some());
    assert_eq!(repo.read("repo/new"), None);

    // One that was merged nowhere is kept, and that is said.
    repo.ok("repo", &["add", "lone", "--headless"]);
    repo.commit(&repo.wt("lone"), "lone", "x\n");
    let out = repo.ok("repo", &["remove", "lone"]);
    assert!(out.contains("kept the branch `lone`"), "{out}");
    assert_eq!(repo.branches("repo"), ["dev", "lone", "main"]);
    // Unless it is to go anyway, with what is not committed.
    repo.ok("repo", &["add", "lone", "--headless"]);
    std::fs::write(repo.at(&repo.wt("lone")).join("lone"), "y\n").expect("write lone");
    let (ok, out) = repo.run("repo", &["remove", "lone"]);
    assert!(!ok && repo.at(&repo.wt("lone")).exists(), "{out}");
    let out = repo.ok("repo", &["remove", "lone", "--force"]);
    assert!(!out.contains("kept"), "{out}");
    assert_eq!(repo.branches("repo"), ["dev", "main"]);
}

/// `a` made from `main`, with a commit, and `a2` made from `a`, with one more.
fn repo_with_fork_of_a_fork() -> WtRepo {
    let repo = WtRepo::new("");
    repo.ok("repo", &["add", "a", "--headless"]);
    repo.commit(&repo.wt("a"), "a", "a\n");
    repo.ok(&repo.wt("a"), &["add", "a2", "--headless"]);
    repo.commit(&repo.wt("a2"), "a2", "a2\n");
    repo
}

#[test]
fn wt_merge_follows_a_base_that_iskra_merged_and_deleted() {
    for strategy in ["--rebase", "--squash", "--merge"] {
        let repo = repo_with_fork_of_a_fork();
        repo.commit("repo", "other", "meanwhile\n");
        repo.ok("repo", &["merge", "a", strategy]);
        let out = repo.ok(&repo.wt("a2"), &["merge", strategy]);
        assert!(out.contains("merged `a2` into `main`"), "{strategy}: {out}");
        assert!(repo.read("repo/a2").is_some(), "{strategy}");
        assert_eq!(repo.branches("repo"), ["main"], "{strategy}");
    }

    // Merged by hand, and then removed with iskra.
    let repo = repo_with_fork_of_a_fork();
    repo.git("repo", &["merge", "-q", "a"]);
    repo.ok("repo", &["remove", "a"]);
    let out = repo.ok(&repo.wt("a2"), &["merge"]);
    assert!(out.contains("merged `a2` into `main`"), "{out}");
}

#[test]
fn wt_merge_asks_where_to_when_the_base_is_already_merged() {
    let by_git: [&[&[&str]]; 4] = [
        &[&["merge", "-q", "--ff-only", "a"]],
        &[&["merge", "-q", "--no-ff", "--no-edit", "a"]],
        &[
            &["merge", "-q", "--squash", "a"],
            &["commit", "-qm", "squashed"],
        ],
        // As a rebased pull request.
        &[
            &["commit", "-q", "--allow-empty", "-m", "meanwhile"],
            &["cherry-pick", "a"],
        ],
    ];
    for steps in by_git {
        let repo = repo_with_fork_of_a_fork();
        for args in steps {
            repo.git("repo", args);
        }
        let a = repo.git("repo", &["rev-parse", "a"]);
        for args in [&["merge", "--dry-run"][..], &["merge"]] {
            let (ok, out) = repo.run(&repo.wt("a2"), args);
            assert!(!ok && out.contains("already merged into `main`"), "{out}");
            assert!(out.contains("iskra wt merge a2 --into main"), "{out}");
            assert!(out.contains("`--into a`"), "{out}");
        }
        assert_eq!(repo.git("repo", &["rev-parse", "a"]), a, "{steps:?}");
        // Either answer is taken.
        let out = repo.ok(&repo.wt("a2"), &["merge", "--dry-run", "--into", "a"]);
        assert!(out.contains("would merge `a2` into `a`"), "{out}");
        let out = repo.ok(&repo.wt("a2"), &["merge", "--into", "main"]);
        assert!(out.contains("merged `a2` into `main`"), "{out}");
    }

    // Kept after its merge, `a` may go on, and is the base again once it has.
    let repo = repo_with_fork_of_a_fork();
    repo.ok("repo", &["merge", "a", "--keep"]);
    let (ok, out) = repo.run(&repo.wt("a2"), &["merge", "--dry-run"]);
    assert!(!ok && out.contains("already merged into `main`"), "{out}");
    repo.commit(&repo.wt("a"), "more", "a\n");
    let out = repo.ok(&repo.wt("a2"), &["merge", "--dry-run"]);
    assert!(out.contains("would merge `a2` into `a`"), "{out}");

    // Gone without iskra, which then cannot tell where to.
    let repo = repo_with_fork_of_a_fork();
    repo.git(
        "repo",
        &[
            "worktree",
            "remove",
            &repo.at(&repo.wt("a")).display().to_string(),
        ],
    );
    repo.git("repo", &["branch", "-q", "-D", "a"]);
    let (ok, out) = repo.run(&repo.wt("a2"), &["merge"]);
    assert!(!ok && out.contains("no longer exists"), "{out}");
    assert!(out.contains("iskra wt merge a2 --into main"), "{out}");
}

#[test]
fn wt_merge_into_a_base_without_commits_of_its_own_does_not_ask() {
    let repo = WtRepo::new("");
    repo.ok("repo", &["add", "a", "--headless"]);
    // What is done in `a` is not committed yet, so `main` has all its commits.
    repo.ok(&repo.wt("a"), &["add", "a2", "--headless"]);
    repo.commit(&repo.wt("a2"), "a2", "a2\n");
    repo.commit("repo", "other", "meanwhile\n");
    let out = repo.ok(&repo.wt("a2"), &["merge"]);
    assert!(out.contains("merged `a2` into `a`"), "{out}");

    // Nor does one made from `main` while the main checkout is ahead on another branch.
    repo.git("repo", &["switch", "-q", "-c", "elsewhere"]);
    repo.commit("repo", "ahead", "x\n");
    repo.ok("repo", &["add", "b", "--base", "main", "--headless"]);
    repo.commit(&repo.wt("b"), "b", "b\n");
    let out = repo.ok(&repo.wt("b"), &["merge", "--dry-run"]);
    assert!(out.contains("would merge `b` into `main`"), "{out}");
}

#[test]
fn a_wt_merge_that_fails_leaves_the_target_as_it_was() {
    let repo = WtRepo::new("");
    repo.ok("repo", &["add", "feat", "--headless"]);
    let feat = repo.wt("feat");
    repo.commit(&feat, "file", "feat's\n");
    repo.commit(&feat, "new", "from feat\n");
    repo.commit("repo", "file", "main's\n");
    std::fs::write(repo.at("repo/new"), "from feat\n").expect("write new");
    let state = || {
        let status = repo.git("repo", &["status", "--porcelain", "--branch"]);
        let stashes = repo.git("repo", &["stash", "list"]);
        let texts = ["file", "new"].map(|f| repo.read(&format!("repo/{f}")));
        (
            repo.git("repo", &["rev-parse", "HEAD"]),
            status,
            stashes,
            texts,
        )
    };
    let before = state();
    for strategy in ["--squash", "--merge"] {
        let (ok, out) = repo.run("repo", &["merge", "feat", strategy]);
        assert!(!ok && out.contains("conflicts in file"), "{out}");
        assert_eq!(state(), before, "{strategy}");
    }

    // Refused by git later on: a hook of the repository.
    repo.git(&feat, &["merge", "-q", "-s", "ours", "main"]);
    let hook = repo.at("repo/.git/hooks/commit-msg");
    std::fs::create_dir_all(hook.parent().expect("a parent")).expect("create hooks");
    write_script(&hook, "#!/bin/sh\necho no such commits >&2\nexit 1\n");
    for strategy in ["--squash", "--merge"] {
        let (ok, out) = repo.run("repo", &["merge", "feat", strategy]);
        assert!(!ok && out.contains("no such commits"), "{out}");
        assert_eq!(state(), before, "{strategy}");
    }

    // The same with the target checked out nowhere: the main checkout goes back to its branch.
    std::fs::remove_file(repo.at("repo/new")).expect("remove new");
    repo.git("repo", &["checkout", "-q", "-b", "elsewhere"]);
    let before = state();
    let (ok, out) = repo.run("repo", &["merge", "feat", "--squash", "--into", "main"]);
    assert!(!ok && out.contains("no such commits"), "{out}");
    assert_eq!(state(), before);
}

#[test]
fn a_worktree_is_found_by_its_name_before_another_ones_branch() {
    let repo = WtRepo::new("");
    repo.ok("repo", &["add", "one", "--headless"]);
    repo.ok("repo", &["add", "two", "--headless"]);
    let [one, two] = ["one", "two"].map(|handle| repo.wt(handle));
    repo.git(&two, &["switch", "-q", "-c", "elsewhere"]);
    repo.git(&one, &["switch", "-q", "two"]);
    std::fs::write(repo.at(&one).join("file"), "not committed\n").expect("write file");
    repo.ok("repo", &["remove", "two", "--force"]);
    assert!(!repo.at(&two).exists());
    let kept = repo.read(&format!("{one}/file"));
    assert_eq!(kept.as_deref(), Some("not committed\n"));
    assert_eq!(repo.branches("repo"), ["main", "one", "two"]);
    // Without one of that name, the branch says which.
    assert!(repo.ok("repo", &["path", "two"]).trim().ends_with("/one"));
}

#[test]
fn wt_finish_types_nothing_into_the_shell_an_agent_left() {
    let repo = WtRepo::new("");
    repo.ok("repo", &["add", "feat", "--headless"]);
    let feat = repo.at(&repo.wt("feat")).display().to_string();
    let run = |args: &[&str]| {
        let (code, out) = run_cli(&repo.server, None, args);
        assert_eq!(code, Some(0), "{args:?}: {out}");
        out
    };
    run(&["new-session", "work", "--cwd", &feat]);
    let pane = || {
        let mut ctl = repo.server.connect();
        write_frame_blocking(&mut ctl, &ClientMsg::GetOverview).expect("ask");
        let ServerMsg::OverviewUpdate(sessions) = Harness::cli_reply(&mut ctl) else {
            panic!("expected OverviewUpdate");
        };
        let work = sessions.into_iter().find(|s| s.name == "work");
        work.expect("the session").tabs[0].panes[0].id.0.to_string()
    };
    let pane = pane();
    // Until the shell runs, the pane has the name of the daemon's program.
    iskra_server::testing::wait_until("the shell's prompt", || {
        (!run(&["capture", &pane]).trim().is_empty()).then_some(())
    });
    let id = "0b0e8e5c-0000-4000-8000-000000000000";
    run(&[
        "set-agent-session",
        "--pane",
        &pane,
        "--app",
        "claude-code",
        "--id",
        id,
        "--cwd",
        &feat,
    ]);
    let (ok, out) = repo.run("repo", &["finish", "feat"]);
    assert!(!ok && out.contains("no agent runs in pane"), "{out}");

    // With a program that reads the keys there, it gets them.
    run(&["send", &pane, "cat", "--enter"]);
    iskra_server::testing::wait_until("the command to arrive", || {
        repo.run("repo", &["finish", "feat"]).0.then_some(())
    });
    iskra_server::testing::wait_until("the command on the screen", || {
        run(&["capture", &pane])
            .contains("/iskra:merge")
            .then_some(())
    });
}

#[test]
fn removing_a_worktree_closes_its_tab_and_no_other() {
    let repo = WtRepo::new("");
    repo.ok("repo", &["add", "feat", "--headless"]);
    let feat = repo.at(&repo.wt("feat")).display().to_string();
    let main = repo.at("repo").display().to_string();
    let run = |args: &[&str]| {
        let (code, out) = run_cli(&repo.server, None, args);
        assert_eq!(code, Some(0), "{args:?}: {out}");
        out.trim().to_string()
    };
    run(&["new-session", "work", "--cwd", &main]);
    // The first tab has one split in the worktree, the second is the worktree's own.
    let env = [("ISKRA_SESSION", "work".to_string())];
    let in_work = |args: &[&str]| {
        let (code, out) = run_cli_in(&repo.server, &repo.at("repo"), &env, args);
        assert_eq!(code, Some(0), "{args:?}: {out}");
        out.trim().to_string()
    };
    in_work(&["split", "--cwd", &feat, "--", "sleep", "600"]);
    in_work(&[
        "new-tab", "--name", "own", "--cwd", &feat, "--", "sleep", "600",
    ]);
    let tabs = || {
        let mut ctl = repo.server.connect();
        write_frame_blocking(&mut ctl, &ClientMsg::GetOverview).expect("ask");
        let ServerMsg::OverviewUpdate(sessions) = Harness::cli_reply(&mut ctl) else {
            panic!("expected OverviewUpdate");
        };
        let work = sessions.into_iter().find(|s| s.name == "work");
        let tabs = work.expect("the session").tabs;
        tabs.iter().map(|t| t.panes.len()).collect::<Vec<_>>()
    };
    iskra_server::testing::wait_until("both tabs, with their directories", || {
        let list = repo.ok("repo", &["list"]);
        (tabs() == [2, 1] && list.contains("work:tab=")).then_some(())
    });
    repo.ok("repo", &["remove", "feat"]);
    iskra_server::testing::wait_until("the worktree's own tab to close", || {
        (tabs() == [2]).then_some(())
    });

    // With the shared tab alone, that is left as it is.
    repo.ok("repo", &["add", "feat", "--headless"]);
    in_work(&["split", "--cwd", &feat, "--", "sleep", "600"]);
    let (ok, out) = repo.run("repo", &["close", "feat"]);
    assert!(!ok && out.contains("outside the worktree"), "{out}");
    let out = repo.ok("repo", &["remove", "feat"]);
    assert!(out.contains("outside the worktree"), "{out}");
    assert_eq!(tabs(), [3]);
}

#[test]
fn worktrees_of_a_bare_repository_go_by_the_branch_of_its_head() {
    let repo = WtRepo::new("[worktree]\ncopy_files = [\".env\"]\n");
    repo.git(".", &["clone", "-q", "--bare", "repo", "bare.git"]);
    // git lists them by name, so `alpha` comes first.
    let [zmain, alpha] = ["zmain", "alpha"].map(|dir| repo.at(dir).display().to_string());
    repo.git("bare.git", &["worktree", "add", "-q", &zmain, "main"]);
    repo.git(
        "bare.git",
        &["worktree", "add", "-q", "-b", "alpha", &alpha, "main"],
    );
    for dir in ["zmain", "alpha"] {
        std::fs::write(repo.at(dir).join(".env"), dir).expect("write .env");
    }
    repo.ok("alpha", &["add", "x", "--base", "main", "--headless"]);
    // Beside the repository, under its name.
    assert_eq!(
        repo.read("bare__worktrees/x/.env").as_deref(),
        Some("zmain")
    );
    let (ok, out) = repo.run("alpha", &["remove", "zmain"]);
    assert!(!ok && out.contains("main worktree"), "{out}");
    repo.ok("zmain", &["remove", "alpha", "--force"]);

    let (_, out) = repo.run("zmain", &["path", "x"]);
    assert!(out.contains("bare__worktrees/x"), "{out}");
    repo.git("zmain", &["checkout", "-q", "--detach"]);
    let (ok, out) = repo.run("zmain", &["add", "y", "--headless"]);
    assert!(!ok && out.contains("no worktree on `main`"), "{out}");
}

#[test]
fn a_link_that_was_carried_or_is_tracked_does_not_stop_the_setup_of_a_worktree() {
    let repo = WtRepo::new("[worktree]\nsymlink_files = [\"deps\"]\ncopy_files = [\"link\"]\n");
    std::os::unix::fs::symlink("file", repo.at("repo/link")).expect("make a link");
    std::fs::create_dir(repo.at("repo/deps")).expect("create deps");
    std::fs::write(repo.at("repo/deps/data"), "x\n").expect("write data");
    std::os::unix::fs::symlink("nowhere", repo.at("repo/deps/dangling")).expect("make a link");
    repo.git("repo", &["add", "-A"]);
    repo.git("repo", &["commit", "-qm", "a tracked link"]);
    repo.ok("repo", &["add", "feat", "--headless"]);
    let wt = repo.at(&repo.wt("feat"));
    let link = std::fs::read_link(wt.join("link")).expect("still a link");
    assert_eq!(link, std::path::Path::new("file"));
}

#[test]
fn neovim_follow_shim_exposes_structured_state_and_rpc_capabilities() {
    let mut h = Harness::start("neovim_follow_shim_exposes_structured_state_and_rpc_capabilities");
    let server = Rc::clone(h.home_server());
    let shell_pane = h.wait_until("initial shell pane", |core, _| core.focused_pane);
    let cli = workspace_cli();

    let dir = h.server_dir().to_path_buf();
    let alpha = dir.join("alpha.txt");
    let beta = dir.join("beta.txt");
    std::fs::write(&alpha, "alpha-1\nalpha-2\nalpha-3\nalpha-4\nalpha-5\n").expect("write alpha");
    std::fs::write(&beta, "beta-1\nbeta-2\nbeta-3\nbeta-4\n").expect("write beta");

    let shim = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contrib/nvim/iskra-follow.lua");
    assert!(shim.is_file(), "missing {}", shim.display());
    let init_lua = dir.join("init-follow-caps.lua");
    std::fs::write(
        &init_lua,
        format!(
            "dofile({:?}).setup({{ enabled = true, notify = false, iskra = {:?}, state_debounce_ms = 20 }})\n",
            shim.to_string_lossy(),
            cli.to_string_lossy(),
        ),
    )
    .expect("write init lua");

    let mut nvim_cmd = clean_nvim(&h);
    nvim_cmd.insert(1, "name=nix-shell-env".to_string());
    nvim_cmd.extend([
        "-S".to_string(),
        init_lua.to_string_lossy().into_owned(),
        alpha.to_string_lossy().into_owned(),
    ]);
    let mut split_args: Vec<String> = vec!["split".into(), "-h".into(), "--".into()];
    split_args.extend(nvim_cmd);
    let split_refs: Vec<&str> = split_args.iter().map(String::as_str).collect();
    let (code, out) = run_cli(&server, None, &split_refs);
    assert_eq!(code, Some(0), "{out}");
    let nvim_pane = PaneId(out.trim().parse().expect("nvim pane id"));
    let nvim_pane_str = nvim_pane.0.to_string();

    // Wait until Neovim's `iskra pane serve` bridge publishes its methods and initial state.
    h.wait_until("neovim structured caps visible in status", |_, _| {
        let (code, out) = run_cli(&server, None, &["status", "--json"]);
        (code == Some(0)
            && out.contains(
                "\"rpc_methods\":[\"buffers\",\"diagnostics\",\"open\",\"reveal\",\"selection\"]",
            )
            && out.contains("\"editor\"")
            && out.contains("\"file\""))
        .then_some(())
    });

    let state_alpha = h.wait_until("neovim state reflects alpha.txt", |_, _| {
        let (code, out) = run_cli(&server, None, &["pane", "state", &nvim_pane_str, "--json"]);
        (code == Some(0)
            && out.contains(r#""editor":"nvim""#)
            && out.contains("alpha.txt")
            && out.contains(r#""follow":true"#))
        .then_some(out)
    });
    assert!(state_alpha.contains(r#""follow":true"#), "{state_alpha}");

    // Invoke `open` RPC to switch Neovim to beta.txt line 3.
    let open_params = format!(
        r#"{{"path":{:?},"line":3,"col":2}}"#,
        beta.to_string_lossy()
    );
    let (code, open_out) = run_cli(
        &server,
        None,
        &[
            "pane",
            "call",
            &nvim_pane_str,
            "open",
            &open_params,
            "--json",
        ],
    );
    assert_eq!(code, Some(0), "{open_out}");
    assert!(
        open_out.contains(r#""opened":true"#) && open_out.contains(r#""line":3"#),
        "{open_out}"
    );

    // Structured state updates to beta.txt at line 3.
    h.wait_until("neovim state updated to beta.txt line 3", |_, _| {
        let (code, out) = run_cli(&server, None, &["pane", "state", &nvim_pane_str, "--json"]);
        (code == Some(0) && out.contains("beta.txt") && out.contains(r#""line":3"#)).then_some(())
    });

    // Query `selection` and `buffers` RPC methods.
    let (code, sel_out) = run_cli(
        &server,
        None,
        &["pane", "call", &nvim_pane_str, "selection", "--json"],
    );
    assert_eq!(code, Some(0), "{sel_out}");
    assert!(
        sel_out.contains("beta-3") && sel_out.contains(r#""start_line":3"#),
        "{sel_out}"
    );

    let (code, bufs_out) = run_cli(
        &server,
        None,
        &["pane", "call", &nvim_pane_str, "buffers", "--json"],
    );
    assert_eq!(code, Some(0), "{bufs_out}");
    assert!(
        bufs_out.contains("alpha.txt") && bufs_out.contains("beta.txt"),
        "{bufs_out}"
    );

    // Run `iskra editor reveal` with XDG_RUNTIME_DIR removed so only capability-first RPC can work.
    let mut reveal_cmd = std::process::Command::new(&cli);
    reveal_cmd
        .args([
            "editor",
            "reveal",
            &alpha.to_string_lossy(),
            "--line",
            "4",
            "--flash",
            "--pane",
            &shell_pane.0.to_string(),
            "--json",
        ])
        .env("ISKRA_SOCKET", server.socket())
        .env_remove("XDG_RUNTIME_DIR");
    for var in ["ISKRA_SESSION", "ISKRA_TAB", "ISKRA_PANE"] {
        reveal_cmd.env_remove(var);
    }
    let reveal_res = reveal_cmd.output().expect("run iskra editor reveal");
    let reveal_stdout = String::from_utf8_lossy(&reveal_res.stdout);
    let reveal_stderr = String::from_utf8_lossy(&reveal_res.stderr);
    assert!(
        reveal_res.status.success(),
        "stdout={reveal_stdout} stderr={reveal_stderr}"
    );
    assert!(
        reveal_stdout.contains(r#""revealed":true"#)
            && reveal_stdout.contains(&format!(r#""pane":{}"#, nvim_pane.0)),
        "{reveal_stdout}"
    );

    // Confirm Neovim actually moved to alpha.txt line 4 via the reveal RPC.
    h.wait_until(
        "neovim state moved to alpha.txt line 4 after reveal",
        |_, _| {
            let (code, out) = run_cli(&server, None, &["pane", "state", &nvim_pane_str, "--json"]);
            (code == Some(0) && out.contains("alpha.txt") && out.contains(r#""line":4"#))
                .then_some(())
        },
    );

    // A `$name` in a file name stays, although there is a variable of that name.
    std::fs::write(dir.join("$name.txt"), "dollar\n").expect("write $name.txt");
    let params = format!(
        r#"{{"path":{:?}}}"#,
        dir.join("$name.txt").to_string_lossy()
    );
    let (code, out) = run_cli(
        &server,
        None,
        &["pane", "call", &nvim_pane_str, "open", &params],
    );
    assert_eq!(code, Some(0), "{out}");
    h.wait_until("neovim on $name.txt", |_, _| {
        let (_, out) = run_cli(&server, None, &["pane", "state", &nvim_pane_str, "--json"]);
        out.contains("/$name.txt").then_some(())
    });

    // Cleanly close Neovim so its `iskra pane serve` job shuts down.
    let (code, out) = run_cli(&server, None, &["close-pane", &nvim_pane_str]);
    assert_eq!(code, Some(0), "{out}");

    // Neovim started in a shell leaves nothing on the pane when it ends. A file name that is not
    // UTF-8 does not end its bridge; macOS has no such names.
    let name = if cfg!(target_os = "macos") {
        "caf\\303\\251.txt"
    } else {
        "caf\\351.txt"
    };
    h.wait_until("focus on the shell pane", |core, _| {
        (core.focused_pane == Some(shell_pane)).then_some(())
    });
    h.wait_prompt();
    let start = dir.join("start-nvim.sh");
    let argv: Vec<String> = clean_nvim(&h)
        .iter()
        .chain(&["-S".to_string(), init_lua.display().to_string()])
        .map(|arg| iskra_proto::remote::shell_quote(arg).to_string())
        .collect();
    write_script(
        &start,
        &format!(
            "#!/bin/sh\nexec {} \"$(printf '{}/{name}')\"\n",
            argv.join(" "),
            dir.display()
        ),
    );
    h.type_text(&format!("{}\n", start.display()));
    let shell_pane_str = shell_pane.0.to_string();
    h.wait_until("the state of the Neovim in the shell", |_, _| {
        let (_, out) = run_cli(&server, None, &["pane", "state", &shell_pane_str, "--json"]);
        (out.contains(r#""editor":"nvim""#) && out.contains("caf")).then_some(())
    });
    h.type_in_program(":q\n");
    h.wait_until("nothing left of it", |_, _| {
        let (_, out) = run_cli(&server, None, &["pane", "caps", &shell_pane_str, "--json"]);
        (out.contains(r#""methods":[]"#) && out.contains(r#""state":{}"#)).then_some(())
    });
}

#[test]
fn hint_open_falls_back_to_pane_open_rpc_when_no_neovim_is_present() {
    let mut h = Harness::start("hint_open_falls_back_to_pane_open_rpc_when_no_neovim_is_present");
    let server = Rc::clone(h.home_server());
    let shell_pane = h.wait_until("initial shell pane", |core, _| core.focused_pane);
    let cli = workspace_cli();

    let dir = h.server_dir().to_path_buf();
    let target = dir.join("demo.rs");
    std::fs::write(&target, "fn main() {}\n").expect("write target");
    let received_log = dir.join("rpc-open-received.json");
    let handler = dir.join("open-handler.sh");
    write_script(
        &handler,
        &format!(
            "#!/bin/sh\ncat > {:?}\nprintf '{{\"opened\":true}}\\n'\n",
            received_log.to_string_lossy()
        ),
    );

    // Split a non-Neovim pane serving an `open` RPC method.
    let (code, out) = run_cli(&server, None, &["split", "-h"]);
    assert_eq!(code, Some(0), "{out}");
    let editor_pane = PaneId(out.trim().parse().expect("editor pane id"));
    h.wait_until("editor pane focused", |core, _| {
        (core.focused_pane == Some(editor_pane)).then_some(())
    });
    h.wait_prompt();
    h.type_text(&format!(
        "'{}' pane serve --method open --exec '{}' &\n",
        cli.display(),
        handler.display(),
    ));

    h.wait_until("server shows open rpc on editor pane", |_, _| {
        let (code, out) = run_cli(
            &server,
            None,
            &["pane", "caps", &editor_pane.0.to_string(), "--json"],
        );
        (code == Some(0) && out.contains(r#""name":"open""#)).then_some(())
    });

    // Switch back to the shell pane, print a path:line:col, and open it with Hint OPEN.
    let (code, out) = run_cli(&server, None, &["focus", &shell_pane.0.to_string()]);
    assert_eq!(code, Some(0), "{out}");
    h.wait_until("focus back on shell pane", |core, _| {
        (core.focused_pane == Some(shell_pane)).then_some(())
    });
    let hint_text = format!("{}:12:4", target.display());
    h.type_text(&format!("echo {hint_text}\n"));
    h.wait_line(&hint_text);

    use_hint(&mut h, HintAction::Open, shell_pane, &hint_text);

    wait_toast(&mut h, "Opened in editor");
    h.wait_until("focus moved to rpc editor pane", |core, _| {
        (core.focused_pane == Some(editor_pane)).then_some(())
    });
    let payload = std::fs::read_to_string(&received_log).expect("read rpc payload");
    assert!(
        payload.contains("demo.rs")
            && payload.contains(r#""line":12"#)
            && payload.contains(r#""col":4"#),
        "{payload}"
    );
}

/// A stopped editor keeps its methods and never answers.
#[test]
fn opening_a_file_goes_on_without_an_editor_that_does_not_answer() {
    let mut h = Harness::start("opening_a_file_goes_on_without_an_editor_that_does_not_answer");
    let server = Rc::clone(h.home_server());
    let shell = h.wait_until("the shell pane", |core, _| core.focused_pane);
    let shell_arg = shell.0.to_string();
    let file = h.server_dir().join("demo.txt");
    std::fs::write(&file, "text of demo\n").expect("write a file");
    let run: Vec<String> = clean_nvim(&h).iter().map(|a| toml_str(a)).collect();
    // The window that shows the pane routes what is opened from it.
    h.edit_config(&format!("[editor]\nrun = [{}]\n", run.join(", ")));
    let mut silent = std::process::Command::new(workspace_cli())
        .args(["pane", "serve", "--pane", &shell_arg, "--method", "open"])
        .env("ISKRA_SOCKET", server.socket())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("serve `open`");
    h.wait_until("the method", |_, _| {
        let (_, out) = run_cli(&server, None, &["pane", "caps", &shell_arg, "--json"]);
        out.contains(r#""name":"open""#).then_some(())
    });

    let mut open = std::process::Command::new(workspace_cli());
    open.arg("open")
        .arg(&file)
        .env("ISKRA_SOCKET", server.socket())
        .env("ISKRA_PANE", &shell_arg);
    let out = run_beside_window(&mut h, &mut open);
    assert!(out.status.success(), "{out:?}");
    h.wait_screen("the file in a new editor", |s| s.contains("text of demo"));

    // The one that did not answer is told that the call is over.
    let mut told = std::io::BufReader::new(silent.stdout.take().expect("its stdout"));
    let mut lines = String::new();
    for _ in 0..2 {
        std::io::BufRead::read_line(&mut told, &mut lines).expect("read a line");
    }
    assert!(lines.contains(r#""type":"cancel""#), "{lines}");
    drop(silent.stdin.take());
    assert!(silent.wait().expect("the bridge").success());
}

/// The `open.rules`, one of them a function, and `iskra.open` of the scenario below. `@DIR@` is
/// the directory holding the files.
const OPEN_RULES_LUA: &str = r#"
local iskra = require("iskra")

iskra.action("open-shot", function()
  local r = iskra.open("@DIR@/shot.png")
  iskra.window.toast("Opened by action", r.rule .. " " .. r.action .. " " .. r.pane.id)
end)

return {
  editor = {
    run = { "sh", "-c", 'echo "EDIT ${0##*/}:$1"; exec cat', "{path}", "{line}" },
    ["in"] = "split_vertical",
  },
  open = {
    rules = {
      {
        name = "logs",
        ext = { "log" },
        run = function(t, ctx)
          if t.name == "skip.log" then
            return false
          end
          iskra.window.toast("Lua opened", t.name .. " from " .. ctx.pane.id)
        end,
      },
      {
        name = "tables",
        ext = { "csv" },
        run = { "sh", "-c", 'echo "VIEW $0 src=$ISKRA_SOURCE_PANE"; exec cat', "{path}" },
        ["in"] = "split_horizontal",
      },
      {
        name = "images",
        ext = { "png" },
        run = { "sh", "-c", 'echo "IMG $0"; exec sh', "{path}" },
        ["in"] = "popup",
      },
    },
  },
  keys = { leader_bindings = { O = "lua:open-shot" } },
}
"#;

#[test]
fn clicks_hints_lua_openers_and_iskra_open_follow_the_open_rules() {
    let name = "clicks_hints_lua_openers_and_iskra_open_follow_the_open_rules";
    let dir = std::env::temp_dir().join(format!("iskra-open-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the files' directory");
    for file in ["data.csv", "shot.png", "other.png", "app.log", "skip.log"] {
        std::fs::write(dir.join(file), "x\n").expect("write a file");
    }
    let dir = dir.canonicalize().expect("the directory's real path");
    let at = |file: &str| dir.join(file).display().to_string();
    let config = OPEN_RULES_LUA.replace("@DIR@", &dir.display().to_string());
    let mut h = Harness::start_with_lua_config(name, &config, &[]);
    let shell = h.core().focused_pane.expect("attached");
    let shift = InputMods {
        shift: true,
        ..InputMods::default()
    };
    h.type_text(&format!(
        "cd {} && printf '%s\\n' ./data.csv ./app.log ./skip.log:7\n",
        dir.display()
    ));
    h.wait_line("./skip.log:7");

    // Shift+click: the `tables` rule starts its viewer to the right, told the pane it came from.
    let (row, col) = h.locate_line("./data.csv");
    h.click(row, col + 3, 1, shift);
    let viewer = h.wait_until("a viewer to the right", |core, _| {
        let layout = core.layout.as_ref()?;
        let p = layout.panes.iter().find(|p| p.pane != shell)?;
        (core.focused_pane == Some(p.pane)).then_some(p.pane)
    });
    let want = format!("VIEW {} src={}", at("data.csv"), shell.0);
    h.wait_pane_line(viewer, "the viewer on the file", &want);

    // Hint OPEN: a Lua opener takes `.log` files...
    let label = start_hints(&mut h, shell, "./app.log");
    h.type_in_program(&label);
    h.type_in_program("o");
    wait_toast_saying(&mut h, "Lua opened", &format!("app.log from {}", shell.0));

    // ...unless it declines, and the default, the editor, has it at its line.
    let label = start_hints(&mut h, shell, "./skip.log:7");
    h.type_in_program(&label);
    h.type_in_program("o");
    let editor = h.wait_until("the editor below", |core, _| {
        let layout = core.layout.as_ref()?;
        let p = layout
            .panes
            .iter()
            .find(|p| p.pane != shell && p.pane != viewer)?;
        Some(p.pane)
    });
    let want = "EDIT skip.log:7";
    h.wait_pane(editor, "the editor on the file", |screen| {
        screen.contains(want)
    });

    // `iskra.open` from an action routes the same way, and says what took the target.
    h.key("ctrl+b");
    h.key("O");
    let said = wait_toast_body(&mut h, "Opened by action");
    let popup = h.wait_until("the image in a popup", |core, _| {
        let layout = core.layout.as_ref()?;
        layout.panes.iter().find(|p| p.floating).map(|p| p.pane)
    });
    assert_eq!(said, format!("images run {}", popup.0));
    let want = format!("IMG {}", at("shot.png"));
    h.wait_pane_line(popup, "the image viewer", &want);

    // `iskra open` in the popup (a file manager, say) opening another image replaces it.
    let config_path = h.core().config_path.display().to_string();
    let cli = workspace_cli().display().to_string();
    h.type_in_program(&format!(
        "ISKRA_CONFIG={config_path} {cli} open {}\n",
        at("other.png")
    ));
    let replaced = h.wait_until("another popup", |core, _| {
        let layout = core.layout.as_ref()?;
        let p = layout.panes.iter().find(|p| p.floating)?;
        (p.pane != popup).then_some(p.pane)
    });
    let want = format!("IMG {}", at("other.png"));
    h.wait_pane_line(replaced, "the other image", &want);

    // A split asked for from the popup splits the tab under it.
    h.type_in_program(&format!(
        "ISKRA_CONFIG={config_path} {cli} open --down {}\n",
        at("data.csv")
    ));
    let below = h.wait_until("a new pane in the tab", |core, _| {
        let layout = core.layout.as_ref()?;
        let known = [shell, viewer, editor, replaced];
        let p = layout.panes.iter().find(|p| !known.contains(&p.pane))?;
        (!p.floating).then_some(p.pane)
    });
    let want = format!("VIEW {} src={}", at("data.csv"), replaced.0);
    h.wait_pane_line(below, "the viewer the popup asked for", &want);
}

#[test]
fn gui_open_guards_lua_cycles_reload_missing_pane_links_and_bg_reuse() {
    let name = "gui_open_guards_lua_cycles_reload_missing_pane_links_and_bg_reuse";
    let dir = std::env::temp_dir().join(format!("iskra-open-guards-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create test dir");
    for file in ["cyc.cyc", "ask.ask", "own.own", "code.rs"] {
        std::fs::write(dir.join(file), "x\n").expect("write file");
    }
    let dir = dir.canonicalize().expect("canonical dir");
    let config = r#"
local iskra = require("iskra")
iskra.action("check-gone-link", function()
  local ok, err = pcall(iskra.open, "iskra://pane/999999")
  iskra.window.toast("Gone link", (ok and "ok" or "err:") .. tostring(err))
end)
iskra.action("check-own-pane", function(ctx)
  local res = iskra.open("@DIR@/own.own", { pane = ctx.pane })
  iskra.window.toast("Own pane", res.action .. " " .. tostring(res.pane and res.pane.id or "nil"))
end)
return {
  open = {
    rules = {
      -- It opens what routes back to it.
      { ext = "cyc", run = function(t) return iskra.open(t.path).pane end },
      { ext = "ask", run = function() iskra.ui.input({ prompt = "Wait" }) end },
      {
        ext = "own",
        run = function(t, ctx)
          return ctx.pane:split("horizontal", { cmd = { "sh", "-c", "echo OWN " .. t.name .. "; exec cat" } })
        end,
      },
      { name = "bg-code", ext = "rs", use = "editor", focus = false },
    },
  },
  keys = {
    leader_bindings = {
      G = "lua:check-gone-link",
      P = "lua:check-own-pane",
    },
  },
}
"#
    .replace("@DIR@", &dir.display().to_string());

    let mut h = Harness::start_with_lua_config(name, &config, &[]);
    let server = Rc::clone(h.home_server());
    let shell = h.core().focused_pane.expect("attached");
    let shift = InputMods {
        shift: true,
        ..InputMods::default()
    };

    // 1. `iskra.open("iskra://pane/999999")` fails with an error instead of returning success.
    h.key("ctrl+b");
    h.key("G");
    let body = wait_toast_body(&mut h, "Gone link");
    assert!(body.contains("err:") && body.contains("999999"), "{body}");

    // 2. Imperative Lua opener returning a `Pane` handle populates `res.pane`.
    h.key("ctrl+b");
    h.key("P");
    let own_pane = h.wait_until("own split pane", |core, _| {
        let layout = core.layout.as_ref()?;
        layout
            .panes
            .iter()
            .find(|p| p.pane != shell)
            .map(|p| p.pane)
    });
    let body = wait_toast_body(&mut h, "Own pane");
    assert_eq!(body, format!("lua {}", own_pane.0));

    // Focus back on shell and print targets.
    let (code, out) = run_cli(&server, None, &["focus", &shell.0.to_string()]);
    assert_eq!(code, Some(0), "{out}");
    h.wait_until("shell focused", |core, _| {
        (core.focused_pane == Some(shell)).then_some(())
    });
    h.type_text(&format!(
        "cd {} && printf '%s\\n' ./cyc.cyc ./ask.ask ./code.rs\n",
        dir.display()
    ));
    h.wait_line("./code.rs");

    // 3. A function that opens what routes back to it stops cleanly at MAX_OPEN_DEPTH.
    let (row, col) = h.locate_line("./cyc.cyc");
    h.click(row, col + 3, 1, shift);
    wait_toast_saying(&mut h, "Not opened", "nested more than");
    assert!(h.core().open_flows.is_empty());

    // 4. `use = "editor"` with `focus = false` reuses a sibling `open` RPC pane without stealing focus.
    let cli = workspace_cli();
    let handler = dir.join("open-rpc.sh");
    let log_file = dir.join("open-rpc.log");
    write_script(
        &handler,
        &format!("#!/bin/sh\ncat > '{}'\necho 'true'\n", log_file.display()),
    );
    let (code, out) = run_cli(&server, None, &["split", "-h"]);
    assert_eq!(code, Some(0), "{out}");
    let rpc_pane = PaneId(out.trim().parse().expect("rpc pane id"));
    h.wait_until("rpc pane focused", |core, _| {
        (core.focused_pane == Some(rpc_pane)).then_some(())
    });
    h.wait_prompt();
    h.type_text(&format!(
        "'{}' pane serve --method open --exec '{}' &\n",
        cli.display(),
        handler.display(),
    ));
    h.wait_until("rpc method registered", |_, _| {
        let (code, out) = run_cli(
            &server,
            None,
            &["pane", "caps", &rpc_pane.0.to_string(), "--json"],
        );
        (code == Some(0) && out.contains(r#""name":"open""#)).then_some(())
    });
    let (code, out) = run_cli(&server, None, &["focus", &shell.0.to_string()]);
    assert_eq!(code, Some(0), "{out}");
    h.wait_until("shell focused again", |core, _| {
        (core.focused_pane == Some(shell)).then_some(())
    });
    let (row, col) = h.locate_line("./code.rs");
    h.click(row, col + 3, 1, shift);
    wait_toast(&mut h, "Opened in editor");
    assert_eq!(
        h.core().focused_pane,
        Some(shell),
        "focus = false keeps focus on the source pane"
    );

    // 5. Config reload while a Lua opener is waiting on a prompt fails the flow instead of leaking it.
    let (row, col) = h.locate_line("./ask.ask");
    h.click(row, col + 3, 1, shift);
    h.wait_until("opener prompt visible", |core, _| {
        core.modal.as_ref().map(|_| ())
    });
    assert_eq!(h.core().open_flows.len(), 1);
    h.edit_config("return {}\n");
    assert!(
        h.core().open_flows.is_empty(),
        "reloaded config must not leak pending open flows"
    );
    assert!(
        h.core()
            .toast_log
            .newest_first()
            .any(|t| t.title == "Not opened" && t.body.contains("config was reloaded")),
        "expected reload failure toast in log: {:?}",
        h.core()
            .toast_log
            .newest_first()
            .map(|t| t.text())
            .collect::<Vec<_>>()
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// The tabs of `session` as `(id, name)`, in slot order.
fn cli_tabs(server: &iskra_server::testing::TestServer, session: &str) -> Vec<(u64, String)> {
    let (code, out) = run_cli(server, None, &["layout", session, "--json"]);
    assert_eq!(code, Some(0), "{out}");
    let layout: serde_json::Value = serde_json::from_str(&out).expect("layout JSON");
    let tabs = layout["tabs"].as_array().expect("tabs");
    tabs.iter()
        .map(|t| {
            let name = t["name"].as_str().expect("tab name");
            (t["id"].as_u64().expect("tab id"), name.to_string())
        })
        .collect()
}

#[test]
fn tab_commands_act_on_the_tab_they_name_or_run_in() {
    let server = iskra_server::testing::TestServer::start();
    let ok = |env: &[(&str, String)], args: &[&str]| {
        let (code, out) = run_cli_in(&server, server.dir(), env, args);
        assert_eq!(code, Some(0), "iskra {args:?}: {out}");
        out
    };
    // Tab ids count over all sessions, so `work`'s are not its slots.
    for (session, tabs) in [("other", ["o2", "o3"]), ("work", ["w2", "w3"])] {
        ok(&[], &["new-session", session, "--", "cat"]);
        for name in tabs {
            ok(
                &[],
                &["new-tab", "-s", session, "--name", name, "--", "cat"],
            );
        }
    }
    let others = cli_tabs(&server, "other");
    let work = cli_tabs(&server, "work");
    assert_eq!((others.len(), work.len()), (3, 3));
    assert_eq!(
        others[2].0, 3,
        "slot 3 of `work` is the id of a tab in `other`"
    );

    // A number is the slot in the tab bar, of the session that was named.
    ok(&[], &["close-tab", "3", "-s", "work"]);
    assert_eq!(cli_tabs(&server, "work"), work[..2]);
    assert_eq!(cli_tabs(&server, "other"), others);
    let (code, out) = run_cli(&server, None, &["close-tab", "7", "-s", "work"]);
    assert_eq!(code, Some(1));
    assert!(out.contains("has no tab 7"), "{out}");

    // An id goes after `--tab`, and has to be of that session.
    let foreign = others[1].0.to_string();
    let (code, out) = run_cli(
        &server,
        None,
        &["close-tab", "--tab", &foreign, "-s", "work"],
    );
    assert_eq!(code, Some(1), "{out}");
    assert_eq!(cli_tabs(&server, "other"), others);
    ok(&[], &["close-tab", "--tab", &foreign, "-s", "other"]);
    assert_eq!(cli_tabs(&server, "other").len(), 2);

    // In a pane, a command that names no tab means the pane's own, whatever is on screen.
    let first = work[0].0;
    ok(&[], &["select-tab", "2", "-s", "work"]);
    let pane_env = [
        ("ISKRA_SESSION", "work".to_string()),
        ("ISKRA_TAB", first.to_string()),
    ];
    ok(&pane_env, &["rename-tab", "build"]);
    let build = (first, "build".to_string());
    assert_eq!(cli_tabs(&server, "work"), [build.clone(), work[1].clone()]);
    ok(&pane_env, &["move-tab", "2"]);
    assert_eq!(cli_tabs(&server, "work"), [work[1].clone(), build]);
    ok(&pane_env, &["equalize"]);
    ok(&pane_env, &["close-tab"]);
    assert_eq!(cli_tabs(&server, "work"), [work[1].clone()]);
}

#[test]
fn a_relative_cwd_is_relative_to_where_the_command_runs() {
    let server = iskra_server::testing::TestServer::start_with_config(
        "[layouts.one]\npanes = [{ command = \"sh -c 'pwd; cat'\" }]\n",
    );
    let dir = std::fs::canonicalize(server.dir()).expect("server dir");
    let sub = dir.join("sub");
    std::fs::create_dir(&sub).expect("sub dir");
    let sub = sub.to_string_lossy().into_owned();
    let env = [("ISKRA_SESSION", "work".to_string())];

    let show = ["--", "sh", "-c", "pwd; cat"];
    for (command, program) in [
        (&["new-session", "work"][..], &show[..]),
        (&["new-tab"], &show),
        (&["split"], &show),
        (&["popup"], &show),
        (&["layout-apply", "one"], &[]),
    ] {
        let args = [command, &["--cwd", "sub"], program].concat();
        let (code, out) = run_cli_in(&server, &dir, &env, &args);
        assert_eq!(code, Some(0), "iskra {args:?}: {out}");
        // `split` and `popup` print the pane's id, the others `... pane=ID ...`.
        let pane = out
            .split_whitespace()
            .find_map(|w| w.strip_prefix("pane=").unwrap_or(w).parse().ok())
            .expect("a pane id");
        server.wait_capture_contains(PaneId(pane), &sub);
    }

    // The daemon would resolve it against its own directory, so it does not take one.
    let mut stream = server.connect();
    let split = ClientMsg::SplitPane {
        session: Some("work".to_string()),
        pane: None,
        axis: iskra_proto::SplitAxis::Horizontal,
        ratio: 0.5,
        cwd: Some("sub".to_string()),
        command: None,
        focus: true,
    };
    iskra_proto::framing::write_frame_blocking(&mut stream, &split).expect("send");
    let reply: Option<ServerMsg> =
        iskra_proto::framing::read_frame_blocking(&mut stream).expect("reply");
    assert!(
        matches!(&reply, Some(ServerMsg::Error { message }) if message.contains("absolute")),
        "{reply:?}"
    );
}

#[test]
fn a_command_does_nothing_when_it_does_not_know_an_argument() {
    let server = iskra_server::testing::TestServer::start();
    let run = |args: &[&str]| run_cli(&server, Some("work"), args);
    assert_eq!(run(&["new-session", "work", "--", "cat"]).0, Some(0));
    assert_eq!(run(&["split", "--", "cat"]).0, Some(0));
    assert_eq!(run(&["popup", "--", "cat"]).0, Some(0));
    // A pane has the name of the daemon's program until `cat` runs in it.
    let deadline = Instant::now() + iskra_server::testing::WAIT_TIMEOUT;
    let before = loop {
        let (_, layout) = run(&["layout", "--json"]);
        if layout.matches("\"process\":\"cat\"").count() == 3 {
            break layout;
        }
        assert!(Instant::now() < deadline, "{layout}");
    };

    let (code, out) = run(&["close-popup", "--help"]);
    assert_eq!(code, Some(0));
    assert!(out.contains("iskra close-popup"), "{out}");

    for args in [
        &["close-popup", "--now"][..],
        &["rename-tab", "my", "tab"],
        &["rename-tab", "--name", "x"],
        &["zoom", "on"],
        &["equalize", "--all"],
        &["focus", "left", "--session", "work"],
        &["swap", "left", "right"],
        &["resize", "left", "0.1", "0.2"],
        &["kill-session", "work", "--force"],
        &["attach", "--session", "work"],
        &["ls", "--jsn"],
        &["layout", "work", "other"],
        &["status", "--jsn"],
        &["attention", "all"],
    ] {
        let (code, out) = run(args);
        assert_eq!(code, Some(1), "iskra {args:?}: {out}");
        assert!(out.contains("unknown argument"), "iskra {args:?}: {out}");
    }
    let (_, after) = run(&["layout", "--json"]);
    assert_eq!(after, before);

    // What `iskra attach --help` used to create.
    let attach = ClientMsg::NewSession {
        name: "--help".to_string(),
        cols: 80,
        rows: 24,
        cwd: None,
        command: Vec::new(),
        pinned: false,
        hidden: false,
    };
    let mut stream = server.connect();
    iskra_proto::framing::write_frame_blocking(&mut stream, &attach).expect("send");
    let reply: Option<ServerMsg> =
        iskra_proto::framing::read_frame_blocking(&mut stream).expect("reply");
    assert!(
        matches!(&reply, Some(ServerMsg::Error { message }) if message.contains("cannot start")),
        "{reply:?}"
    );
}

#[test]
fn help_that_was_asked_for_goes_to_stdout() {
    let out = std::process::Command::new(workspace_cli())
        .arg("--help")
        .output()
        .expect("run the iskra CLI");
    assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("iskra split"));
}

#[test]
fn a_command_whose_reader_is_gone_ends_quietly() {
    let (reader, writer) = std::io::pipe().expect("a pipe");
    drop(reader);
    let out = std::process::Command::new(workspace_cli())
        .args(["config", "path"])
        .stdout(writer)
        .output()
        .expect("run the iskra CLI");
    assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
}

/// The panes of `session`, tab by tab, and its popup.
fn panes_of(server: &TestServer, session: &str) -> (Vec<Vec<PaneId>>, Option<PaneId>) {
    let mut ctl = server.connect();
    write_frame_blocking(&mut ctl, &ClientMsg::GetOverview).expect("ask");
    let ServerMsg::OverviewUpdate(sessions) = Harness::cli_reply(&mut ctl) else {
        panic!("expected OverviewUpdate");
    };
    let s = sessions.into_iter().find(|s| s.name == session);
    let s = s.expect("the session");
    let tabs = s.tabs.iter();
    let tabs = tabs.map(|t| t.panes.iter().map(|p| p.id).collect());
    (tabs.collect(), s.floating.map(|p| p.id))
}

#[test]
fn iskra_commands_that_return_something_print_it_as_json() {
    let server = TestServer::start();
    let env = [("ISKRA_SESSION", "work".to_string())];
    let run = |args: &[&str]| {
        let (code, out) = run_cli_in(&server, server.dir(), &env, args);
        let json: serde_json::Value =
            serde_json::from_str(&out).unwrap_or_else(|e| panic!("{args:?}: {e}: {out}"));
        (code, json)
    };
    let ok = |args: &[&str]| {
        let (code, json) = run(args);
        assert_eq!(code, Some(0), "{args:?}: {json}");
        json
    };
    let id = |json: &serde_json::Value, key: &str| {
        let id = json[key].as_u64();
        id.unwrap_or_else(|| panic!("no {key} in {json}"))
    };
    let first = ok(&["new-session", "work", "--json"]);
    let (session, tab, left) = (id(&first, "session"), id(&first, "tab"), id(&first, "pane"));

    // What follows `--` is the command's.
    let split = ok(&[
        "split",
        "--json",
        "--",
        "sh",
        "-c",
        "echo \"[$1]\"; cat",
        "sh",
        "--json",
    ]);
    assert_eq!((id(&split, "session"), id(&split, "tab")), (session, tab));
    let right = id(&split, "pane");
    let target = right.to_string();
    let seen = ok(&[
        "wait",
        &target,
        "--screen-contains",
        "[--json]",
        "--timeout",
        "10",
        "--json",
    ]);
    assert_eq!(seen, serde_json::json!({ "pane": right, "matched": true }));
    let screen = ok(&["capture", &target, "--json"]);
    assert_eq!(id(&screen, "pane"), right);
    let text = screen["text"].as_str().expect("the screen");
    assert!(text.contains("[--json]"), "{text}");

    assert_eq!(
        ok(&["focus", "left", "--json"]),
        serde_json::json!({ "moved": true, "pane": left })
    );
    // Nothing there: exit code 1, as without `--json`.
    let edge = serde_json::json!({ "moved": false, "pane": left });
    assert_eq!(run(&["focus", "left", "--json"]), (Some(1), edge));
    let back = ok(&["focus", &target, "--json"]);
    assert_eq!((id(&back, "pane"), &back["moved"]), (right, &true.into()));

    let popup = ok(&["popup", "--json", "--", "cat"]);
    assert_eq!(id(&popup, "session"), session);
    assert_eq!(
        Some(PaneId(id(&popup, "pane"))),
        panes_of(&server, "work").1
    );

    let opened = ok(&["new-tab", "--json", "--", "cat"]);
    assert_eq!(id(&opened, "session"), session);
    let (tabs, _) = panes_of(&server, "work");
    assert_eq!(tabs[1], [PaneId(id(&opened, "pane"))]);
    assert_ne!(id(&opened, "tab"), tab);

    std::fs::write(
        server.config_path(),
        "[layouts.two]\npanes = [{ focus = true }, { split = \"vertical\" }]\n",
    )
    .expect("write a layout");
    let laid_out = ok(&["layout-apply", "two", "--json"]);
    let (tabs, _) = panes_of(&server, "work");
    assert_eq!(id(&laid_out, "session"), session);
    assert_eq!((tabs[2].len(), tabs[2][0].0), (2, id(&laid_out, "pane")));

    ok_status(&server, &env, &target);
    let done = ok(&[
        "wait",
        &target,
        "--status",
        "done",
        "--timeout",
        "10",
        "--json",
    ]);
    assert_eq!(done["gone"], serde_json::json!([]));
    let matched = &done["matched"][0];
    assert_eq!(
        (id(matched, "pane"), &matched["state"]),
        (right, &"done".into())
    );
    assert_eq!(matched["status"]["message"], "all good");
}

/// Report the agent in `pane` as done.
fn ok_status(server: &TestServer, env: &[(&str, String)], pane: &str) {
    let args = [
        "set-status",
        "done",
        "--pane",
        pane,
        "--message",
        "all good",
    ];
    let (code, out) = run_cli_in(server, server.dir(), env, &args);
    assert_eq!(code, Some(0), "{out}");
}

#[test]
fn iskra_new_session_has_a_root_only_with_cwd() {
    let server = TestServer::start();
    let base = server.dir().canonicalize().expect("a real path");
    let [run_in, other] = ["run-in", "other"].map(|name| {
        let dir = base.join(name);
        std::fs::create_dir(&dir).expect("create a directory");
        dir
    });
    let other_arg = other.display().to_string();
    let run = |args: &[&str]| {
        let (code, out) = run_cli_in(&server, &run_in, &[], args);
        assert_eq!(code, Some(0), "{args:?}: {out}");
        out
    };
    // The root, and the directories of the first pane and of a tab opened after `cd ..` there.
    let dirs = |session: &str| {
        let overview = || {
            let all: serde_json::Value =
                serde_json::from_str(&run(&["status", "--json"])).expect("valid JSON");
            let all = all.as_array().expect("a list").clone();
            let ours = all.into_iter().find(|s| s["name"] == session);
            ours.expect("the session")
        };
        let cwd = |s: &serde_json::Value, tab: usize| {
            let pane = &s["tabs"][tab]["panes"][0];
            pane["cwd"].as_str().map(std::path::PathBuf::from)
        };
        let first = cwd(&overview(), 0);
        let target = format!("{session}:1");
        run(&["send", &target, "cd ..; echo moved-$((1+1))", "--enter"]);
        run(&[
            "wait",
            &target,
            "--screen-contains",
            "moved-2",
            "--timeout",
            "10",
        ]);
        run(&["new-tab", "--session", session]);
        let after = overview();
        let root = after["cwd"].as_str().map(std::path::PathBuf::from);
        (root, first, cwd(&after, 1))
    };
    run(&["new-session", "plain"]);
    assert_eq!(
        dirs("plain"),
        (None, Some(run_in.clone()), Some(base.clone()))
    );
    run(&["new-session", "rooted", "--cwd", &other_arg]);
    let other = Some(other);
    assert_eq!(dirs("rooted"), (other.clone(), other.clone(), other));
}

#[test]
fn iskra_split_in_a_pane_takes_the_session_it_is_given() {
    let server = TestServer::start();
    for name in ["here", "there"] {
        let (code, out) = run_cli(&server, None, &["new-session", name]);
        assert_eq!(code, Some(0), "{out}");
    }
    let env = [
        ("ISKRA_SESSION", "here".to_string()),
        (
            "ISKRA_PANE",
            panes_of(&server, "here").0[0][0].0.to_string(),
        ),
    ];
    let split = |args: &[&str]| {
        let (code, out) = run_cli_in(&server, server.dir(), &env, args);
        assert_eq!(code, Some(0), "{args:?}: {out}");
        ["here", "there"].map(|s| panes_of(&server, s).0[0].len())
    };
    assert_eq!(split(&["split", "--session", "there"]), [1, 2]);
    assert_eq!(split(&["split"]), [2, 2]);
}

#[test]
fn a_program_in_a_popup_splits_the_tab_under_it() {
    let server = TestServer::start();
    let run = |env: &[(&str, String)], args: &[&str]| run_cli_in(&server, server.dir(), env, args);
    let work = [("ISKRA_SESSION", "work".to_string())];
    assert_eq!(run(&[], &["new-session", "work"]).0, Some(0));
    let dir = server
        .dir()
        .canonicalize()
        .expect("a real path")
        .join("popup");
    std::fs::create_dir(&dir).expect("create a directory");
    let cwd = dir.display().to_string();
    let (code, out) = run(&work, &["popup", "--cwd", &cwd, "--", "sleep", "600"]);
    assert_eq!(code, Some(0), "{out}");
    let popup = panes_of(&server, "work").1.expect("the popup");
    let in_popup = [work[0].clone(), ("ISKRA_PANE", popup.0.to_string())];

    let (code, out) = run(
        &in_popup,
        &["split", "--", "sh", "-c", "pwd; exec sleep 600"],
    );
    assert_eq!(code, Some(0), "{out}");
    let (tabs, _) = panes_of(&server, "work");
    assert_eq!(tabs[0].len(), 2);
    let new = PaneId(out.trim().parse().expect("the id of the new pane"));
    assert!(tabs[0].contains(&new));
    server.wait_capture_contains(new, "/popup");

    for args in [["resize", "left"], ["swap", "left"]] {
        let (code, out) = run(&in_popup, &args);
        assert_eq!(code, Some(1), "{args:?}: {out}");
        assert!(out.contains("is a popup"), "{args:?}: {out}");
        let gone = [work[0].clone(), ("ISKRA_PANE", "9999".to_string())];
        let (code, out) = run(&gone, &args);
        assert_eq!(code, Some(1), "{args:?}: {out}");
        assert!(out.contains("pane 9999 not found"), "{args:?}: {out}");
    }
}

#[test]
fn closing_a_pane_that_does_not_exist_is_an_error() {
    let server = TestServer::start();
    assert_eq!(run_cli(&server, None, &["new-session", "work"]).0, Some(0));
    let (code, out) = run_cli(&server, Some("work"), &["close-pane", "9999"]);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("pane 9999 not found"), "{out}");
}

#[test]
fn the_status_of_a_target_that_does_not_exist_is_an_error() {
    let server = TestServer::start();
    assert_eq!(run_cli(&server, None, &["new-session", "work"]).0, Some(0));
    for args in [vec!["status", "9999"], vec!["status", "nope", "--json"]] {
        let (code, out) = run_cli(&server, None, &args);
        assert_eq!(code, Some(5), "{args:?}: {out}");
        assert!(!out.contains("[]"), "{args:?}: {out}");
    }
}

#[test]
fn a_config_file_that_does_not_exist_is_not_valid() {
    let server = TestServer::start();
    let (code, out) = run_cli(&server, None, &["config", "validate", "/no/config.toml"]);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("/no/config.toml does not exist"), "{out}");
    // The default one may be missing.
    let env = [("ISKRA_CONFIG", "/no/config.toml".to_string())];
    let (code, out) = run_cli_in(&server, server.dir(), &env, &["config", "validate"]);
    assert_eq!(code, Some(0), "{out}");
    assert!(out.contains("the defaults are used"), "{out}");
}

/// A socket in a directory of its own where `serve` answers the first program that connects.
fn stand_in_daemon(
    tag: &str,
    serve: impl FnOnce(std::os::unix::net::UnixStream) + Send + 'static,
) -> (TestHome, String) {
    let home = TestHome::with(&[(tag, "")]);
    let socket = home.path().join("iskra.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).expect("listen");
    std::thread::spawn(move || serve(listener.accept().expect("a program").0));
    (home, socket.display().to_string())
}

#[test]
fn iskra_events_fails_when_the_daemon_goes_away() {
    let (_home, socket) = stand_in_daemon("events", |mut conn| {
        let _: Option<ClientMsg> = read_frame_blocking(&mut conn).expect("Hello");
        let protocol_version = iskra_proto::PROTOCOL_VERSION;
        write_frame_blocking(&mut conn, &ServerMsg::Welcome { protocol_version }).expect("greet");
        let _: Option<ClientMsg> = read_frame_blocking(&mut conn).expect("SubscribeEvents");
        write_frame_blocking(&mut conn, &ServerMsg::Ok).expect("agree");
    });
    let out = std::process::Command::new(workspace_cli())
        .args(["events", "--count", "1"])
        .env("ISKRA_SOCKET", socket)
        .output()
        .expect("run the iskra CLI");
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("server closed connection"));
}

#[test]
fn a_daemon_that_does_not_answer_is_given_up_on() {
    let (_home, socket) = stand_in_daemon("silent", |conn| {
        std::thread::sleep(Duration::from_secs(60));
        drop(conn);
    });
    let mut cli = std::process::Command::new(workspace_cli())
        .arg("ls")
        .env("ISKRA_SOCKET", socket)
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("run the iskra CLI");
    let deadline = Instant::now() + Duration::from_secs(20);
    while cli.try_wait().expect("wait").is_none() {
        if Instant::now() > deadline {
            cli.kill().expect("stop the CLI");
            panic!("iskra ls still waits");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let out = cli.wait_with_output().expect("its output");
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("does not answer"));
}

#[test]
fn a_mail_reply_goes_to_the_sender_unless_it_names_someone_else() {
    let server = TestServer::start();
    let ok = |args: &[&str]| {
        let (code, out) = run_cli(&server, None, args);
        assert_eq!(code, Some(0), "{args:?}: {out}");
        out
    };
    let mut panes = Vec::new();
    for name in ["sender", "other"] {
        ok(&["new-session", name, "--", "cat"]);
        panes.push(panes_of(&server, name).0[0][0].0);
    }
    let (sender, other) = (panes[0].to_string(), panes[1].to_string());
    ok(&["mail", "send", &other, "passed?", "--from", &sender]);
    let to = |args: &[&str]| {
        let reply = [&["mail", "reply", "1", "yes", "--json"], args].concat();
        let sent: serde_json::Value = serde_json::from_str(&ok(&reply)).expect("JSON");
        assert_eq!(sent["reply_to"], 1, "{sent}");
        sent["to_pane"].as_u64()
    };
    assert_eq!(to(&[]), Some(panes[0]));
    assert_eq!(to(&["--to", &other]), Some(panes[1]));
    assert_eq!(to(&["--to", "human"]), None);
}

#[test]
fn a_message_or_question_may_start_with_a_dash() {
    let server = TestServer::start();
    let run = |args: &[&str]| run_cli(&server, None, args);
    let ok = |args: &[&str]| {
        let (code, out) = run(args);
        assert_eq!(code, Some(0), "{args:?}: {out}");
        out
    };
    ok(&[
        "mail",
        "send",
        "human",
        "--subject",
        "s",
        "--",
        "- fixed one",
    ]);
    let listed = ok(&["mail", "list", "--all", "--json"]);
    assert!(listed.contains("- fixed one"), "{listed}");
    ok(&["mail", "reply", "1", "--", "-- two"]);
    let listed = ok(&["mail", "list", "--all", "--json"]);
    assert!(listed.contains("-- two"), "{listed}");
    // Nobody answers it.
    let (code, out) = run(&["ask-human", "--timeout", "0.3", "--", "- why?"]);
    assert_eq!(code, Some(124), "{out}");

    let (code, out) = run(&["mail", "send", "human", "- fixed one"]);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("for `iskra mail send`"), "{out}");
    let (code, out) = run(&["mail", "send", "human", "one", "two"]);
    assert!(code == Some(1) && out.contains("Usage"), "{out}");
}

#[test]
fn iskra_daemons_in_a_pane_of_an_older_daemon_lists_its_sessions() {
    let server = TestServer::start();
    let (code, out) = run_cli(&server, None, &["new-session", "left-behind"]);
    assert_eq!(code, Some(0), "{out}");
    // Where a daemon of the version before listens, which answers `Inventory` alike.
    let home = TestHome::with(&[("runtime/iskra/x", "")]);
    let runtime = home.path().join("runtime");
    let older = iskra_proto::PROTOCOL_VERSION - 1;
    let socket = runtime.join(format!("iskra/server-v{older}.sock"));
    std::fs::hard_link(server.socket(), &socket).expect("link the socket");
    let out = std::process::Command::new(workspace_cli())
        .arg("daemons")
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("ISKRA_SOCKET", &socket)
        .output()
        .expect("run the iskra CLI");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("left-behind"), "{out:?}");
    assert!(!text.contains("current"), "{out:?}");
}

#[test]
fn a_file_at_the_path_of_the_socket_is_left_alone() {
    let home = TestHome::with(&[("private/notes", "mine\n")]);
    let notes = home.path().join("private/notes");
    let only_the_owner = std::os::unix::fs::PermissionsExt::from_mode(0o700);
    std::fs::set_permissions(home.path().join("private"), only_the_owner).expect("chmod");
    // It would stop at once.
    let stop = std::sync::Arc::new(true.into());
    let started = iskra_server::server::run_server(&notes, stop, None);
    let refused = started.expect_err("no socket there").to_string();
    assert!(refused.contains("is not a socket"), "{refused}");
    let out = std::process::Command::new(workspace_cli())
        .args(["daemons", "prune"])
        .env("XDG_RUNTIME_DIR", home.path())
        .env("ISKRA_SOCKET", &notes)
        .output()
        .expect("run the iskra CLI");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(std::fs::read_to_string(&notes).expect("the file"), "mine\n");
}

#[test]
fn a_host_tells_of_sessions_on_its_older_daemon() {
    let (current, old) = (TestServer::start(), TestServer::start());
    let (code, out) = run_cli(&old, None, &["new-session", "left-behind"]);
    assert_eq!(code, Some(0), "{out}");
    let home = TestHome::with(&[("runtime/iskra/x", "")]);
    let runtime = home.path().join("runtime");
    let version = iskra_proto::PROTOCOL_VERSION;
    for (server, v) in [(&current, version), (&old, version - 1)] {
        let at = runtime.join(format!("iskra/server-v{v}.sock"));
        std::fs::hard_link(server.socket(), at).expect("link the socket");
    }
    let out = std::process::Command::new(workspace_cli())
        .arg("ensure-server")
        .env("XDG_RUNTIME_DIR", &runtime)
        .env_remove("ISKRA_SOCKET")
        .output()
        .expect("run the iskra CLI");
    assert!(out.stdout.starts_with(b"socket="), "{out:?}");
    let told = String::from_utf8_lossy(&out.stderr);
    assert!(
        told.contains("1 session on an older iskra-server"),
        "{out:?}"
    );
}

#[test]
fn a_directory_with_control_characters_does_not_reach_the_terminal_raw() {
    let server = TestServer::start();
    let events = std::process::Command::new(workspace_cli())
        .args(["events", "--count", "1", "--filter", "pane.pwd_changed"])
        .env("ISKRA_SOCKET", server.socket())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("run the iskra CLI");
    let report = "sleep 0.5; printf '\\033]7;file:///tmp/%%1b[31mred\\033\\\\'; exec sleep 600";
    let (code, out) = run_cli(
        &server,
        None,
        &["new-session", "work", "--", "sh", "-c", report],
    );
    assert_eq!(code, Some(0), "{out}");
    iskra_server::testing::wait_until("the directory to be reported", || {
        let (_, out) = run_cli(&server, None, &["status", "--json"]);
        out.contains("\\u001b[31mred").then_some(())
    });
    let (_, listed) = run_cli(&server, None, &["status"]);
    let events = events.wait_with_output().expect("the event");
    let event = String::from_utf8_lossy(&events.stdout).into_owned();
    for shown in [listed, event] {
        assert!(shown.contains("/tmp/\\u{1b}[31mred"), "{shown:?}");
        assert!(!shown.contains('\x1b'), "{shown:?}");
    }
}

#[test]
fn claudes_reply_is_reported_before_it_is_done() {
    let plugin =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contrib/claude-plugin");
    let manifest = std::fs::read(plugin.join(".claude-plugin/plugin.json")).expect("the plugin");
    let manifest: serde_json::Value = serde_json::from_slice(&manifest).expect("JSON");
    let home = TestHome::with(&[("log", ""), ("hooks/README", "")]);
    // A build sandbox has no `/usr/bin/env`.
    for script in ["agent-turn.sh", "agent-status.sh"] {
        let text = std::fs::read_to_string(plugin.join("hooks").join(script)).expect("a hook");
        let text = text.replacen("#!/usr/bin/env sh", "#!/bin/sh", 1);
        write_script(&home.path().join("hooks").join(script), &text);
    }
    let log = home.path().join("log");
    let iskra = home.path().join("iskra");
    let slow = "[ \"$1\" != set-turn ] || { cat >/dev/null; sleep 0.3; }";
    write_script(
        &iskra,
        &format!("#!/bin/sh\n{slow}\necho \"$1\" >> '{}'\n", log.display()),
    );

    // Claude Code starts all hooks of an event at once.
    let hooks = manifest["hooks"]["Stop"][0]["hooks"]
        .as_array()
        .expect("hooks");
    let started: Vec<_> = hooks
        .iter()
        .map(|hook| {
            std::process::Command::new("sh")
                .args(["-c", hook["command"].as_str().expect("a command")])
                .env("CLAUDE_PLUGIN_ROOT", home.path())
                .env("ISKRA_BIN", &iskra)
                .env("ISKRA_PANE", "1")
                .stdin(std::process::Stdio::null())
                .spawn()
                .expect("run the hook")
        })
        .collect();
    for mut hook in started {
        assert!(hook.wait().expect("the hook").success());
    }
    let order = std::fs::read_to_string(&log).expect("the log");
    assert_eq!(order, "set-turn\nset-status\n");
}

#[test]
fn the_status_hook_finds_the_agents_terminal_on_a_host_without_iskra() {
    let mut h = Harness::start("the_status_hook_finds_the_agents_terminal_on_a_host_without_iskra");
    let pane = h.core().focused_pane.expect("a pane");
    let hook = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../contrib/claude-plugin/hooks/agent-status.sh");
    // As Claude Code runs it: by a shell that has no terminal, below a program that has one.
    h.type_text(&format!(
        "env -u ISKRA_PANE AGENT_APP=claude-code setsid -w sh -c 'sh \"{}\" waiting; true'\n",
        hook.display()
    ));
    h.wait_until("the agent's state", |core, _| {
        let seen = core.agent_seen.get(&(ServerId::HOME, pane))?;
        (seen.0 == WireAgentState::Waiting).then_some(())
    });
}

#[test]
fn a_fork_needs_a_layout_with_a_pane_for_the_agent() {
    let repo = WtRepo::new("[layouts.fixed]\npanes = [{ command = \"claude\" }]\n");
    let run = |args: &[&str]| run_cli_in(&repo.server, &repo.at("repo"), &repo.env(), args);
    let dir = repo.at("repo").display().to_string();
    let (code, out) = run(&["new-session", "work", "--cwd", &dir]);
    assert_eq!(code, Some(0), "{out}");
    let pane = panes_of(&repo.server, "work").0[0][0].0.to_string();
    let session = ["set-agent-session", "--app", "claude-code", "--id", "abc-1"];
    let (code, out) = run(&[&session[..], &["--pane", &pane]].concat());
    assert_eq!(code, Some(0), "{out}");
    let (code, out) = run(&["fork", &pane, "--wt", "try", "--layout", "fixed"]);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("layout `fixed` has no pane"), "{out}");
    assert_eq!(repo.branches("repo"), ["main"]);
}

/// An `iskra-server` process of its own, ended with the test.
struct ServerProcess(std::process::Child);

impl Drop for ServerProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The workspace's `iskra-server`.
fn workspace_server() -> std::path::PathBuf {
    let server = workspace_cli().with_file_name("iskra-server");
    assert!(
        server.is_file(),
        "{}: missing; run `cargo build -p iskra-server` first",
        server.display()
    );
    server
}

/// The environment that keeps everything of whoever runs the tests out of a program's reach: their
/// daemons, state and home.
fn dirs_of_its_own(root: &std::path::Path) -> Vec<(&'static str, String)> {
    [
        ("XDG_RUNTIME_DIR", "run"),
        ("XDG_STATE_HOME", "state"),
        ("HOME", "home"),
    ]
    .map(|(name, dir)| {
        let path = root.join(dir);
        std::fs::create_dir_all(&path).expect("create a directory");
        (name, path.display().to_string())
    })
    .to_vec()
}

#[test]
fn a_daemon_does_not_start_when_a_flag_has_no_value() {
    let other = TestServer::start();
    for flag in ["--socket", "--config"] {
        let mut daemon = ServerProcess(
            std::process::Command::new(workspace_server())
                .arg(flag)
                .envs(dirs_of_its_own(other.dir()))
                .env_remove("ISKRA_SOCKET")
                .env_remove("ISKRA_CONFIG")
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .expect("start iskra-server"),
        );
        let status = iskra_server::testing::wait_until("it to end", || {
            daemon.0.try_wait().expect("wait for iskra-server")
        });
        let stderr = daemon.0.stderr.take().expect("its stderr");
        let said = std::io::read_to_string(stderr).expect("read its stderr");
        assert_eq!(status.code(), Some(1), "{said}");
        assert!(said.contains(&format!("{flag} needs a value")), "{said}");
    }
}

#[test]
fn iskra_daemons_ends_and_removes_only_what_it_is_told_to() {
    let current = TestServer::start();
    let dir = |name: &str| current.dir().join(name);
    let sockets = dir("run/iskra");
    let env = dirs_of_its_own(current.dir());
    let run = |args: &[&str]| run_cli_in(&current, current.dir(), &env, args);
    let socket = |version: u32| {
        let file = iskra_proto::daemons::socket_file_name(version);
        sockets.join(file)
    };
    let (old, older) = (
        iskra_proto::PROTOCOL_VERSION - 1,
        iskra_proto::PROTOCOL_VERSION - 2,
    );

    let mut old_daemon = ServerProcess(
        std::process::Command::new(workspace_server())
            .arg("--socket")
            .arg(socket(old))
            .arg("--config")
            .arg(dir("none.toml"))
            .envs(env.iter().map(|(k, v)| (k, v)))
            .env("SHELL", "/bin/sh")
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("start a daemon"),
    );
    iskra_server::testing::wait_until("the old daemon to listen", || {
        std::os::unix::net::UnixStream::connect(socket(old)).ok()
    });
    // Left by a daemon that was killed.
    drop(std::os::unix::net::UnixListener::bind(socket(older)).expect("bind a socket"));
    let on_old = [
        env.clone(),
        vec![("ISKRA_SOCKET", socket(old).display().to_string())],
    ]
    .concat();
    let new_session = ["new-session", "precious", "--", "cat"];
    let (code, out) = run_cli_in(&current, current.dir(), &on_old, &new_session);
    assert_eq!(code, Some(0), "{out}");

    let (code, out) = run(&["daemons", "prune"]);
    assert_eq!(code, Some(0), "{out}");
    assert!(!socket(older).exists() && socket(old).exists(), "{out}");

    // Without a yes it only says what would be lost, and it never ends the one it talks to.
    let old_name = format!("v{old}");
    let (code, out) = run(&["daemons", "stop", &old_name]);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("precious") && out.contains("--yes"), "{out}");
    let current_name = format!("v{}", iskra_proto::PROTOCOL_VERSION);
    let (code, out) = run(&["daemons", "stop", &current_name, "--yes"]);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("refusing to stop the daemon"), "{out}");
    assert!(old_daemon.0.try_wait().expect("its state").is_none());

    let (code, out) = run(&["daemons", "stop", "old", "--yes"]);
    assert_eq!(code, Some(0), "{out}");
    assert!(
        out.contains(&format!("stopped iskra-server {old_name}")),
        "{out}"
    );
    assert!(old_daemon.0.wait().expect("its end").success());
    assert!(!socket(old).exists());
    // Its sessions were to end, so none is saved for the next one.
    let saved = std::fs::read_dir(dir("state/iskra/sessions"))
        .map(|files| files.count())
        .unwrap_or_default();
    assert_eq!(saved, 0);
    drop(current.connect());
}

#[test]
fn fork_review_and_handoff_start_the_other_agent_with_what_it_needs() {
    let repo = WtRepo::new("");
    let got = repo.at("got");
    let agent = repo.at("stand-in");
    write_script(
        &agent,
        &format!(
            "#!/bin/sh\n{{ pwd; printf '%s\\n' \"$@\"; }} > '{0}.new'\nmv '{0}.new' '{0}'\nexec cat\n",
            got.display()
        ),
    );
    let bin = agent.display();
    std::fs::write(
        repo.server.config_path(),
        format!(
            "[agents.adapters.stand-in]\nbin = \"{bin}\"\n\
             fork = [\"{bin}\", \"fork\", \"{{id}}\", \"{{prompt}}\"]\n\
             prompt = [\"{bin}\", \"start\", \"{{prompt}}\"]\n\
             review = [\"{bin}\", \"review\", \"{{prompt}}\"]\n"
        ),
    )
    .expect("write the config");
    let checkout = repo.at("repo").display().to_string();
    // Briefs go to the runtime directory.
    let env = [
        repo.env(),
        vec![("XDG_RUNTIME_DIR", repo.at("run").display().to_string())],
    ]
    .concat();
    std::fs::create_dir(repo.at("run")).expect("create the runtime directory");
    let run = |args: &[&str]| {
        let (code, out) = run_cli_in(&repo.server, &repo.at("repo"), &env, args);
        assert_eq!(code, Some(0), "{args:?}: {out}");
        out
    };
    // Where the agent was started, what for, and the rest of its arguments.
    let started = || {
        let text = iskra_server::testing::wait_until("the agent to start", || {
            std::fs::read_to_string(&got).ok()
        });
        std::fs::remove_file(&got).expect("remove the record");
        let mut lines = text.splitn(3, '\n').map(str::to_string);
        let mut next = || lines.next().expect("a line");
        (next(), next(), next())
    };

    run(&["new-session", "work", "--cwd", &checkout, "--", "cat"]);
    let pane = panes_of(&repo.server, "work").0[0][0].0.to_string();
    let register = |pane: &str| {
        let session = ["set-agent-session", "--app", "stand-in", "--id", "abc-1"];
        run(&[&session[..], &["--pane", pane]].concat());
    };
    register(&pane);
    std::fs::write(repo.at("repo/file"), "changed\n").expect("change a file");
    std::fs::write(repo.at("repo/added"), "new\n").expect("add a file");

    run(&["fork", &pane, "-p", "try the other way"]);
    let (dir, what, rest) = started();
    assert_eq!((dir.as_str(), what.as_str()), (checkout.as_str(), "fork"));
    assert_eq!(rest, "abc-1\ntry the other way\n");

    let out = run(&["fork", &pane, "--wt", "try", "-p", "and here", "--json"]);
    let made: serde_json::Value = serde_json::from_str(&out).expect("JSON");
    let (dir, what, rest) = started();
    assert_eq!(made["path"], dir.as_str());
    assert_eq!(
        (made["branch"].as_str(), what.as_str()),
        (Some("try"), "fork")
    );
    assert!(
        rest.starts_with("abc-1\n") && rest.contains("and here"),
        "{rest}"
    );
    assert!(rest.contains(&checkout) && rest.contains(&dir), "{rest}");
    let forked = std::path::Path::new(&dir);
    let read = |file: &str| std::fs::read_to_string(forked.join(file)).ok();
    assert_eq!(read("file").as_deref(), Some("changed\n"));
    assert_eq!(read("added").as_deref(), Some("new\n"));
    assert_eq!(repo.branches("repo"), ["main", "try"]);

    // Without a project config that nobody has trusted, and it says so.
    let project = repo.at("repo/.iskra.toml");
    std::fs::write(&project, "[worktree]\nbase_branch = \"main\"\n").expect("write .iskra.toml");
    let out = run(&["review", &pane, "--agent", "stand-in"]);
    assert!(out.contains("`iskra trust "), "{out}");
    std::fs::remove_file(&project).expect("remove .iskra.toml");
    let (dir, what, rest) = started();
    assert_eq!((dir.as_str(), what.as_str()), (checkout.as_str(), "review"));
    assert!(rest.contains("`git diff HEAD`"), "{rest}");

    // The receiver is pointed at a brief, which says what is to be done and how things stand.
    let brief = |out: &str| {
        let made: serde_json::Value = serde_json::from_str(out).expect("JSON");
        let path = made["brief"]
            .as_str()
            .expect("the brief's path")
            .to_string();
        let text = std::fs::read_to_string(&path).expect("the brief");
        assert!(text.contains("finish it"), "{text}");
        assert!(
            text.contains("`added`") && text.contains("`main`"),
            "{text}"
        );
        path
    };
    let task = ["-p", "finish it", "--json"];
    let to_new = [&["handoff", &pane, "--to-agent", "stand-in"][..], &task[..]].concat();
    let path = brief(&run(&to_new));
    let (dir, what, rest) = started();
    assert_eq!((dir.as_str(), what.as_str()), (checkout.as_str(), "start"));
    assert!(rest.contains(&path) && rest.contains("finish it"), "{rest}");

    // An agent that runs already gets it as one paste, with Enter only when asked.
    let reader = "printf '\\033[?2004hready\\n'; exec cat -v";
    run(&[
        "new-tab",
        "--session",
        "work",
        "--name",
        "other",
        "--",
        "sh",
        "-c",
        reader,
    ]);
    let tabs = panes_of(&repo.server, "work").0;
    let other = tabs.last().expect("the new tab")[0];
    repo.server.wait_capture_contains(other, "ready");
    let other = other.0.to_string();
    register(&other);
    let to_pane = [
        &["handoff", &pane, "--to-pane", &other, "--submit"][..],
        &task[..],
    ]
    .concat();
    brief(&run(&to_pane));
    let shown = iskra_server::testing::wait_until("the paste and Enter", || {
        let shown = run(&["capture", &other]);
        (shown.matches("^[[201~").count() == 2).then_some(shown)
    });
    assert!(shown.contains("^[[200~Handoff from stand-in"), "{shown}");
}

#[test]
fn a_program_cannot_sign_its_mail_as_the_human() {
    let server = TestServer::start();
    let send = |app: &str| {
        run_cli(
            &server,
            None,
            &["mail", "send", "human", "hi", "--app", app],
        )
    };
    for app in ["human", "Human", "human (verified)", "a\nb"] {
        let (code, out) = send(app);
        assert_eq!(code, Some(1), "{app:?}: {out}");
        assert!(out.contains("cannot be the name of an app"), "{out}");
    }
    let (code, out) = send("nightly-ci");
    assert_eq!(code, Some(0), "{out}");
}

#[test]
fn a_tab_shows_its_stalled_agent_before_the_one_that_works() {
    let server = TestServer::start_with_config("[agents]\nstall_after = \"1s\"\n");
    let run = |args: &[&str]| {
        let (code, out) = run_cli(&server, Some("work"), args);
        assert_eq!(code, Some(0), "{args:?}: {out}");
    };
    run(&["new-session", "work"]);
    run(&["split"]);
    let panes = panes_of(&server, "work").0[0].clone();
    let works = |pane: PaneId| {
        let pane = pane.0.to_string();
        run(&["set-status", "working", "--app", "codex", "--pane", &pane]);
    };
    let tab_stalled = || {
        let mut ctl = server.connect();
        write_frame_blocking(&mut ctl, &ClientMsg::GetOverview).expect("ask");
        let ServerMsg::OverviewUpdate(sessions) = Harness::cli_reply(&mut ctl) else {
            panic!("expected OverviewUpdate");
        };
        sessions[0].tabs[0]
            .agent
            .as_ref()
            .is_some_and(|a| a.is_stalled())
    };
    works(panes[0]);
    iskra_server::testing::wait_until("the agent to stall", || tab_stalled().then_some(()));
    works(panes[1]);
    assert!(tab_stalled());
}

#[test]
fn a_long_token_pasted_into_a_prompt_comes_back_whole() {
    let mut h = Harness::start("a_long_token_pasted_into_a_prompt_comes_back_whole");
    let token = "0123456789abcdef".repeat(500);
    let mut cli = h.cli_send(&ClientMsg::RequestUiPrompt {
        session: None,
        prompt: WireUiPromptKind::Input {
            title: "Token".to_string(),
            placeholder: None,
            initial_value: String::new(),
            confirm_label: None,
            password: true,
            required: true,
        },
    });
    h.wait_until("the prompt", |core, _| core.modal.as_ref().map(|_| ()));
    let modal = h.core_mut().modal.as_mut().expect("the prompt");
    assert!(modal.paste_text(&token));
    h.key("enter");
    let ServerMsg::UiPromptResponse {
        result: WireUiPromptResult::Submitted { values, .. },
        ..
    } = Harness::cli_reply(&mut cli)
    else {
        panic!("expected the answer");
    };
    assert_eq!(values, [token]);
}

#[test]
fn a_title_and_a_mode_set_without_output_reach_the_window() {
    let mut h = Harness::start("a_title_and_a_mode_set_without_output_reach_the_window");
    h.type_text(
        "stty -echo; echo ready; read x; printf '\\033]2;quiet\\007\\033[?1000h'; exec cat\n",
    );
    h.wait_line("ready");
    h.type_in_program("\n");
    h.wait_until("the title and the mouse mode", |core, _| {
        let mouse = core.pane_mouse_tracking.get(&core.focused_pane?) == Some(&true);
        (mouse && core.window_title.starts_with("quiet")).then_some(())
    });
}

#[test]
fn the_window_is_named_after_the_pane_with_the_focus() {
    let mut h = Harness::start("the_window_is_named_after_the_pane_with_the_focus");
    h.wait_prompt();
    let left = h.core().focused_pane.expect("attached");
    // A program that says nothing after its title, and wants key releases.
    h.type_text("printf '\\033]2;editor\\007\\033[>2u'; exec cat -v\n");
    h.wait_until("the title of the left pane", |core, _| {
        core.window_title.starts_with("editor").then_some(())
    });
    let untitled = h.cli_request(&ClientMsg::SplitPane {
        session: None,
        pane: Some(left),
        axis: iskra_proto::SplitAxis::Horizontal,
        ratio: 0.5,
        cwd: None,
        command: Some(vec!["sleep".to_string(), "600".to_string()]),
        focus: true,
    });
    let ServerMsg::PaneCreated { pane: right, .. } = untitled else {
        panic!("expected PaneCreated, got {untitled:?}");
    };
    h.wait_until("the window named after the session alone", |core, _| {
        (core.focused_pane == Some(right) && core.window_title == "iskra [main]").then_some(())
    });
    h.key("alt+left");
    h.wait_until("the focus back on the left pane", |core, _| {
        (core.focused_pane == Some(left)).then_some(())
    });
    assert!(
        h.core().window_title.starts_with("editor"),
        "{}",
        h.core().window_title
    );
    h.key("a");
    h.wait_screen("the release of a key", |screen| screen.contains(":3u"));
}

#[test]
fn a_program_gets_the_mouse_only_on_its_live_screen() {
    let mut h = Harness::start("a_program_gets_the_mouse_only_on_its_live_screen");
    h.type_text("seq 1 300; printf '\\033[?1000h\\033[?1006h'; echo ready; cat -v\n");
    h.wait_line("ready");
    h.scroll(3, 3, 1);
    h.wait_screen("the wheel in the program", |screen| {
        screen.contains("^[[<65;")
    });

    let scrolled = |core: &crate::app::AppCore| {
        let sb = core.pane_scrollbars[&core.focused_pane?];
        Some(sb.total - sb.len - sb.offset)
    };
    h.key("shift+page_up");
    let back = h.wait_until("the view scrolled back", |core, _| {
        scrolled(core).filter(|lines| *lines > 0)
    });
    h.click(3, 3, 1, InputMods::default());
    h.scroll(3, 3, 1);
    h.wait_until("the wheel to scroll the view", |core, _| {
        scrolled(core).filter(|lines| *lines < back)
    });
    h.key("shift+end");
    h.wait_until("the live screen", |core, _| {
        scrolled(core).filter(|l| *l == 0)
    });
    h.type_text("end\n");
    h.wait_screen("what was typed", |screen| screen.contains("end"));
    assert!(!h.screen().contains("^[[<0;"), "{}", h.screen());
}

#[test]
fn a_button_held_when_the_pointer_leaves_is_let_go() {
    let mut h = Harness::start("a_button_held_when_the_pointer_leaves_is_let_go");
    let press = PointerKind::Press(PointerButton::Left);
    h.wait_prompt();
    // The window's own selection ends where it was.
    h.pointer(3, 3, PointerKind::Motion);
    h.pointer(3, 3, press);
    h.pointer(3, 6, PointerKind::Motion);
    assert!(h.core().mouse_drag.is_some());
    h.pointer(3, 6, PointerKind::Leave);
    assert!(h.core().mouse_drag.is_none());
    h.type_in_program("q");
    h.wait_until("copy mode to close", |core, _| {
        core.copy_mode.is_none().then_some(())
    });

    h.type_text("printf '\\033[?1002h\\033[?1006h'; echo ready; cat -v\n");
    h.wait_line("ready");
    h.pointer(3, 3, PointerKind::Motion);
    h.pointer(3, 3, press);
    h.pointer(3, 3, PointerKind::Leave);
    h.wait_screen("the release in the program", |screen| {
        screen.contains("^[[<0;4;4M") && screen.contains("^[[<0;4;4m")
    });
    h.pointer(5, 5, PointerKind::Motion);
    h.type_text("end\n");
    h.wait_screen("what was typed", |screen| screen.contains("end"));
    assert!(!h.screen().contains("^[[<32;"), "{}", h.screen());
}

#[test]
fn a_pane_under_the_inbox_gets_no_pointer_and_no_drops() {
    let mut h = Harness::start("a_pane_under_the_inbox_gets_no_pointer_and_no_drops");
    let pane = h.core().focused_pane.expect("attached");
    h.type_text("printf '\\033[?1003h\\033[?1006h'; echo ready; cat -v\n");
    h.wait_line("ready");
    let cursor = |h: &Harness| {
        h.effects().iter().rev().find_map(|e| match e {
            PlatformEffect::SetCursor(icon) => Some(*icon),
            _ => None,
        })
    };
    h.hover(3, 3, InputMods::default());
    assert_eq!(cursor(&h), Some(CursorIcon::Text));
    h.wait_screen("the motion in the program", |s| s.contains("^[[<35;4;4M"));

    h.key("ctrl+b");
    h.key("i");
    h.wait_until("the Inbox", |core, _| core.inbox.as_ref().map(|_| ()));
    h.hover(6, 6, InputMods::default());
    assert_eq!(cursor(&h), Some(CursorIcon::Default));
    h.drop_on(pane, Pasted::Text("dropped".to_string()));
    h.key("escape");
    assert!(h.core().inbox.is_none());
    h.type_text("end\n");
    h.wait_screen("what was typed", |screen| screen.contains("end"));
    let screen = h.screen();
    assert!(
        !screen.contains("^[[<35;7;7M") && !screen.contains("dropped"),
        "{screen}"
    );
}

#[test]
fn a_button_let_go_under_a_prompt_is_let_go_in_the_program() {
    let mut h = Harness::start("a_button_let_go_under_a_prompt_is_let_go_in_the_program");
    h.type_text("printf '\\033[?1002h\\033[?1006h'; echo ready; cat -v\n");
    h.wait_line("ready");
    h.pointer(3, 3, PointerKind::Motion);
    h.pointer(3, 3, PointerKind::Press(PointerButton::Left));
    let _cli = h.cli_send(&cli_input("From a script"));
    h.wait_until("the prompt", |core, _| core.modal.as_ref().map(|_| ()));
    h.pointer(3, 3, PointerKind::Release(PointerButton::Left));
    h.wait_screen("the release in the program", |screen| {
        screen.contains("^[[<0;4;4m")
    });
}

#[test]
fn a_held_focus_key_repeats_in_a_passthrough_program_only() {
    let mut h = Harness::start("a_held_focus_key_repeats_in_a_passthrough_program_only");
    let home = TestHome::with(&[("bin", "")]);
    let fakevim = iskra_server::testing::program_named(home.path(), "fakevim");
    h.edit_config("[keys]\npassthrough = [\"fakevim\"]\n");
    let mut panes = vec![h.core().focused_pane.expect("attached")];
    for _ in 0..2 {
        h.key("ctrl+b");
        h.key("%");
        let known = panes.clone();
        panes.push(h.wait_until("a new pane with focus", |core, _| {
            core.focused_pane.filter(|p| !known.contains(p))
        }));
    }
    // In shells: one step, however long it is held.
    h.hold_key("alt+left");
    h.wait_until("focus one pane to the left", |core, _| {
        (core.focused_pane == Some(panes[1])).then_some(())
    });
    h.wait_prompt();
    h.type_text(&format!(
        "{} -c 'echo ready; cat -v; :'\n",
        fakevim.display()
    ));
    h.wait_line("ready");
    h.hold_key("alt+left");
    h.wait_screen("Alt+Left pressed and repeated", |screen| {
        // The narrow pane wraps it.
        screen.replace('\n', "").matches("^[[1;3D").count() == 5
    });
    assert_eq!(h.core().focused_pane, Some(panes[1]));
}

#[test]
fn a_shown_host_that_comes_back_with_another_version_says_so() {
    let mut h = Harness::start_with_hosts(
        "a_shown_host_that_comes_back_with_another_version_says_so",
        &["box"],
    );
    let id = wait_host_up(&mut h, "box");
    let remote = h.host_server("box");
    new_session_on(&remote, "work");
    show_host_session(&mut h, "box", id, "work");
    h.make_protocol_mismatch("box", "box runs iskra protocol v1");
    h.drop_link("box");
    h.wait_until("the reason in place of the promise", |core, _| {
        (core.shown_notice.as_deref()? == "box: box runs iskra protocol v1").then_some(())
    });
}

#[test]
fn an_attention_jump_leaves_the_tab_under_a_popup_alone() {
    let mut h = Harness::start("an_attention_jump_leaves_the_tab_under_a_popup_alone");
    let agent_tab = become_agent(&mut h, "blocked");
    let agent = h.core().focused_pane.expect("attached");
    h.key("ctrl+b");
    h.key("c");
    let tab = h.wait_until("a second tab", |core, _| {
        core.layout
            .as_ref()
            .map(|l| l.active_tab)
            .filter(|t| *t != agent_tab)
    });
    h.key("ctrl+b");
    h.key("f");
    h.wait_until("the popup", |core, _| {
        core.has_floating_popup().then_some(())
    });
    h.key("ctrl+b");
    h.key("a");
    h.wait_until("the toast about the popup", |core, _| {
        (core.toast.as_ref()?.body == "Close the popup first").then_some(())
    });
    assert_eq!(h.core().layout.as_ref().expect("a layout").active_tab, tab);

    let popup = h.core().focused_pane;
    h.key("ctrl+b");
    h.key("f");
    h.wait_until("the popup closed", |core, _| {
        (core.focused_pane != popup && !core.has_floating_popup()).then_some(())
    });
    h.key("ctrl+b");
    h.key("a");
    h.wait_until("the jump to the agent", |core, _| {
        (core.focused_pane == Some(agent)).then_some(())
    });
}

#[test]
fn a_clicked_notification_shows_its_pane_without_the_inbox_over_it() {
    let mut h = Harness::start("a_clicked_notification_shows_its_pane_without_the_inbox_over_it");
    let agent = h.core().focused_pane.expect("attached");
    h.key("ctrl+b");
    h.key("c");
    h.wait_until("a second tab", |core, _| {
        core.focused_pane.filter(|p| *p != agent).map(|_| ())
    });
    h.key("ctrl+b");
    h.key("i");
    h.wait_until("the Inbox", |core, _| core.inbox.as_ref().map(|_| ()));
    h.core_mut().show_overlay = true;
    h.set_focus(false);
    let reply = h.cli_request(&ClientMsg::SetAgentStatus {
        pane: agent,
        id: None,
        state: Some(WireAgentState::Waiting),
        kind: Some(iskra_proto::WireBlockedKind::Question),
        progress: None,
        app: Some("claude-code".to_string()),
        title: None,
        message: "which one?".to_string(),
    });
    assert_eq!(reply, ServerMsg::Ok);
    h.wait_until("the notification", |_, effects| {
        effects
            .iter()
            .any(|e| matches!(e, PlatformEffect::Notify(n) if n.tag.is_some()))
            .then_some(())
    });
    h.notification_action(1, "default");
    h.wait_until("the agent's pane", |core, _| {
        (core.focused_pane == Some(agent)).then_some(())
    });
    assert!(h.core().inbox.is_none() && !h.core().show_overlay);
}

#[test]
fn neovim_sends_a_selection_to_the_agent_that_runs_now() {
    let mut h = Harness::start("neovim_sends_a_selection_to_the_agent_that_runs_now");
    let dir = h.server_dir().to_path_buf();
    std::fs::write(dir.join("lib.rs"), "one\ntwo\nthree\n").expect("write lib.rs");
    let agent = dir.join("fake-agent");
    let agent_does = "printf '\\033[?2004hhello\\n'; cat; :";
    write_script(&agent, &format!("#!/bin/sh\n{agent_does}\n"));
    // The one that runs already is found by its process's name, which a script does not have on
    // macOS.
    let bin = dir.join("bin");
    std::fs::create_dir(&bin).expect("create bin");
    iskra_server::testing::program_named(&bin, "fake-agent");
    let shim = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../contrib/nvim/claudecode-iskra.lua");
    let init_lua = dir.join("init-agent.lua");
    let setup = format!(
        "dofile({:?}).setup({{ agent = {:?}, iskra = {:?} }})\n",
        shim.to_string_lossy(),
        agent.to_string_lossy(),
        workspace_cli().to_string_lossy(),
    );
    std::fs::write(&init_lua, setup).expect("write init lua");

    // Before the agent's pane there is one with the status of a build.
    let build = h.core().focused_pane.expect("attached");
    h.type_text("printf '\\033]7501;state=working\\033\\\\'; exec cat\n");
    h.wait_until("the status of the build", |core, _| {
        let pane = core
            .layout
            .as_ref()?
            .panes
            .iter()
            .find(|p| p.pane == build)?;
        pane.agent.as_ref().map(|_| ())
    });
    let new_split = |h: &mut Harness| {
        let known = h.core().focused_pane;
        h.key("ctrl+b");
        h.key("%");
        h.wait_until("a new pane with focus", |core, _| {
            core.focused_pane.filter(|pane| Some(*pane) != known)
        })
    };
    let shell = new_split(&mut h);
    h.type_text(&format!(
        "cd {}; bin/fake-agent -c \"{agent_does}\"\n",
        dir.display()
    ));
    h.wait_pane(shell, "the agent", |screen| screen.contains("hello"));
    let editor = new_split(&mut h);
    let argv: Vec<String> = clean_nvim(&h)
        .iter()
        .chain(&["-S".to_string(), init_lua.display().to_string()])
        .map(|arg| iskra_proto::remote::shell_quote(arg).to_string())
        .collect();
    let (dir, argv) = (dir.display(), argv.join(" "));
    h.type_text(&format!("cd {dir}; {argv} lib.rs\n"));
    h.wait_screen("the file in Neovim", |screen| screen.contains("three"));
    h.type_in_program(":2IskraSendSelection\n");
    h.wait_pane(shell, "the selection", |screen| screen.contains("two"));
    // More than fits in one argument of a command.
    h.type_in_program(":call append(3, map(range(1, 3000), 'repeat(\"x\", 60) .. v:val'))\n");
    h.type_in_program(":1,$IskraSendSelection\n");
    h.wait_pane(shell, "all of a large selection", |screen| {
        screen.contains("xxx3000\n```")
    });

    // That agent ends, and its shell is no agent.
    h.cli_send(&ClientMsg::FocusPane { pane: shell });
    h.wait_until("focus on the agent", |core, _| {
        (core.focused_pane == Some(shell)).then_some(())
    });
    h.key("ctrl+c");
    h.wait_prompt();
    h.cli_send(&ClientMsg::FocusPane { pane: editor });
    h.wait_until("focus on Neovim", |core, _| {
        (core.focused_pane == Some(editor)).then_some(())
    });
    h.type_in_program(":3IskraSendSelection\n");
    let opened = h.wait_until("a pane for a new agent", |core, _| {
        core.focused_pane
            .filter(|p| ![build, shell, editor].contains(p))
    });
    h.wait_pane(opened, "the selection", |screen| screen.contains("three"));
}

/// `contrib/pi`'s stand-in for the `pi` command: the real extension, run as Pi runs it. Needs
/// Node.js 24, which the dev shell and the Nix build have.
fn pi_stand_in() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../contrib/pi/test")
        .canonicalize()
        .expect("contrib/pi/test")
}

/// What a shell needs to find `pi` and this build's `iskra`, with Pi's session files in `sessions`.
fn pi_exports(sessions: &std::path::Path) -> String {
    let cli = workspace_cli();
    format!(
        "export PATH='{}':'{}':\"$PATH\" ISKRA_BIN='{}' FAKE_PI_SESSIONS='{}'",
        pi_stand_in().display(),
        cli.parent().expect("a directory").display(),
        cli.display(),
        sessions.display()
    )
}

/// The conversation reported for `pane`.
fn conversation(server: &TestServer, pane: PaneId) -> Option<iskra_proto::WireAgentSession> {
    let mut ctl = server.connect();
    write_frame_blocking(&mut ctl, &ClientMsg::GetOverview).expect("ask");
    let ServerMsg::OverviewUpdate(sessions) = Harness::cli_reply(&mut ctl) else {
        panic!("expected OverviewUpdate");
    };
    let mut panes = sessions
        .into_iter()
        .flat_map(|s| s.tabs)
        .flat_map(|t| t.panes);
    panes.find(|p| p.id == pane)?.agent_session
}

/// Wait until `pane` runs a conversation of Pi that is not `other`.
fn wait_pi_conversation(server: &TestServer, pane: PaneId, other: &str) -> String {
    iskra_server::testing::wait_until("Pi's conversation", || {
        let session = conversation(server, pane)?;
        (session.app == "pi" && session.id != other).then_some(session.id)
    })
}

fn wait_agent_state(h: &mut Harness, pane: PaneId, state: WireAgentState) {
    h.wait_until(&format!("the agent {state:?}"), |core, _| {
        let panes = &core.layout.as_ref()?.panes;
        let agent = panes.iter().find(|p| p.pane == pane)?.agent.as_ref()?;
        (agent.state == state && agent.app.as_deref() == Some("pi")).then_some(())
    });
}

#[test]
fn pi_reports_its_status_conversation_and_turns() {
    let mut h = Harness::start("pi_reports_its_status_conversation_and_turns");
    let server = Rc::clone(h.home_server());
    let run = |args: &[&str]| {
        let (code, out) = run_cli(&server, None, args);
        assert_eq!(code, Some(0), "{args:?}: {out}");
        out
    };
    let pane = h.core().focused_pane.expect("attached");
    let target = pane.0.to_string();
    let dir = server.dir().canonicalize().expect("a real path");
    std::fs::create_dir(dir.join("work")).expect("create work");
    // The shells of new panes find `pi` too.
    let exports = pi_exports(&dir.join("sessions"));
    let start = format!("{exports}; cd '{}'; clear", dir.join("work").display());
    h.run_line(&start);

    // It asks the terminal whether it wants status reports, as Pi does, and then sends them.
    h.type_text("pi\n");
    h.wait_line("pi [] in work");
    wait_agent_state(&mut h, pane, WireAgentState::Idle);
    let id = wait_pi_conversation(&server, pane, "");

    // A question while the user looks at another tab: the attention key leads to it.
    h.type_in_program("ask\n");
    wait_agent_state(&mut h, pane, WireAgentState::Waiting);
    h.key("ctrl+b");
    h.key("c");
    let other_pane = h.wait_until("a second tab with focus", |core, _| {
        let layout = core.layout.as_ref()?;
        (layout.tabs.len() == 2 && layout.focused_pane != pane).then_some(layout.focused_pane)
    });
    assert!(run(&["attention", "--json"]).contains(r#""app":"pi""#));
    let waiting = h
        .core()
        .agent_seen
        .get(&(ServerId::HOME, pane))
        .map(|s| s.0);
    assert_eq!(waiting, Some(WireAgentState::Waiting));
    h.key("ctrl+shift+a");
    h.wait_until("focus on Pi", |core, _| {
        (core.focused_pane == Some(pane)).then_some(())
    });
    h.key("enter");
    wait_agent_state(&mut h, pane, WireAgentState::Done);

    // The reply is copied as Pi wrote it, not as it drew it.
    h.type_in_program("edit notes.txt\n");
    h.wait_line("• to edit notes.txt");
    let reply = "## Reply\n\n- to **edit notes.txt**";
    iskra_server::testing::wait_until("the turn", || {
        (run_cli(&server, None, &["capture", &target, "--last-turn"])
            .1
            .trim_end()
            == reply)
            .then_some(())
    });
    run_from_palette(
        &mut h,
        "output history",
        "Prompt: Command Output / Agent Reply History",
    );
    let detail = h.wait_until("the newest reply in the list", |core, _| {
        match &core.modal.as_ref()?.kind {
            ModalKind::Pick(pick) => {
                let newest = pick.options.first()?;
                (newest.label == "edit notes.txt").then(|| newest.detail.clone())
            }
            _ => None,
        }
    });
    assert!(
        detail.as_deref().is_some_and(|d| d.starts_with("pi reply")),
        "{detail:?}"
    );
    h.key("enter");
    h.wait_until("the reply on the clipboard", |_, effects| {
        clipboard_sets(effects).contains(&reply).then_some(())
    });

    // What Pi shows and offers on its pane.
    iskra_server::testing::wait_until("Pi's state", || {
        let state: serde_json::Value =
            serde_json::from_str(&run(&["pane", "state", &target, "--json"])).ok()?;
        let text = state.to_string();
        (text.contains("model-1") && text.contains(&id)).then_some(())
    });
    run(&["pane", "call", &target, "prompt", r#"{"text":"called"}"#]);
    h.wait_line("• to called");
    wait_agent_state(&mut h, pane, WireAgentState::Done);

    // Another conversation takes the place of the first, and quitting ends it.
    h.type_in_program("/new\n");
    let second = wait_pi_conversation(&server, pane, &id);
    h.wait_line(&format!("session {second}"));
    h.type_in_program("/quit\n");
    iskra_server::testing::wait_until("the conversation to end", || {
        conversation(&server, pane).is_none().then_some(())
    });

    // Even after Pi exits (leaving no live session or status app), handoff still uses its kept turns.
    let run_dir = dir.join("run");
    std::fs::create_dir(&run_dir).expect("create run dir");
    let env = vec![("XDG_RUNTIME_DIR", run_dir.display().to_string())];
    let other = other_pane.0.to_string();
    run(&["send", &other, &format!("{exports}; pi"), "--enter"]);
    wait_pi_conversation(&server, other_pane, "");
    let (code, out) = run_cli_in(
        &server,
        &dir,
        &env,
        &["handoff", &target, "--to-pane", &other, "--json"],
    );
    assert_eq!(code, Some(0), "{out}");
    let made: serde_json::Value = serde_json::from_str(&out).expect("JSON");
    let brief =
        std::fs::read_to_string(made["brief"].as_str().expect("brief path")).expect("read brief");
    assert!(brief.contains("## Reply"), "{brief}");
    assert!(!brief.contains("Last screen"), "{brief}");
}

#[test]
fn a_long_run_of_pi_is_not_stalled_once_it_uses_a_tool() {
    let mut h = Harness::start_with_server_config(
        "a_long_run_of_pi_is_not_stalled_once_it_uses_a_tool",
        "[agents]\nstall_after = \"1s\"\n",
    );
    let pane = h.core().focused_pane.expect("attached");
    let exports = pi_exports(&h.server_dir().join("sessions"));
    h.run_line(&format!("{exports}; clear"));
    h.type_text("pi work\n");
    h.wait_line("busy");
    let stalled = |core: &crate::app::AppCore| {
        let panes = &core.layout.as_ref()?.panes;
        let agent = panes.iter().find(|p| p.pane == pane)?.agent.as_ref()?;
        Some(agent.is_stalled())
    };
    h.wait_until("the quiet run marked stalled", |core, _| {
        stalled(core)?.then_some(())
    });
    // Pi itself says nothing new about its status here.
    h.key("enter");
    h.wait_until("the stall cleared by the tool", |core, _| {
        (!stalled(core)?).then_some(())
    });
    wait_agent_state(&mut h, pane, WireAgentState::Working);
    h.type_in_program("stop\n");
    wait_agent_state(&mut h, pane, WireAgentState::Done);
}

#[test]
fn a_conversation_of_pi_is_forked_handed_off_and_asked_to_merge() {
    let repo = WtRepo::new("");
    let sessions = repo.at("sessions");
    let env = [
        repo.env(),
        vec![("XDG_RUNTIME_DIR", repo.at("run").display().to_string())],
    ]
    .concat();
    std::fs::create_dir(repo.at("run")).expect("create the runtime directory");
    let run = |args: &[&str]| {
        let (code, out) = run_cli_in(&repo.server, &repo.at("repo"), &env, args);
        assert_eq!(code, Some(0), "{args:?}: {out}");
        out
    };
    // Every start of `pi` below finds the stand-in, by the adapter's own arguments.
    let pi = repo.at("bin/pi");
    std::fs::create_dir(repo.at("bin")).expect("create bin");
    let exec = pi_stand_in().join("pi");
    write_script(
        &pi,
        &format!(
            "#!/bin/sh\n{}\nexec '{}' \"$@\"\n",
            pi_exports(&sessions),
            exec.display()
        ),
    );
    let argv = |rest: &str| format!("[\"{}\", {rest}]", pi.display());
    std::fs::write(
        repo.server.config_path(),
        format!(
            "[agents.adapters.pi]\nbin = \"{}\"\nfork = {}\nprompt = {}\n",
            pi.display(),
            argv("\"--fork\", \"{id}\", \"{prompt?}\""),
            argv("\"{prompt}\""),
        ),
    )
    .expect("write the config");

    repo.ok("repo", &["add", "feat", "--headless"]);
    let feat = repo.at(&repo.wt("feat")).display().to_string();
    let start = pi.display().to_string();
    run(&["new-session", "work", "--cwd", &feat, "--", &start]);
    let newest = || {
        let tabs = panes_of(&repo.server, "work").0;
        tabs.iter().flatten().copied().max_by_key(|p| p.0)
    };
    let pane = newest().expect("the pane");
    let target = pane.0.to_string();
    repo.server.wait_capture_contains(pane, "pi [] in feat");
    let id = wait_pi_conversation(&repo.server, pane, "");
    for prompt in ["edit made", "why is that"] {
        run(&["send", &target, prompt, "--enter"]);
        repo.server
            .wait_capture_contains(pane, &format!("• to {prompt}"));
    }

    // The fork is a conversation of its own.
    run(&["fork", &target, "--tab", "-p", "try the other way"]);
    let forked = newest().filter(|p| *p != pane).expect("the fork's pane");
    repo.server
        .wait_capture_contains(forked, &format!("--fork {id}"));
    repo.server
        .wait_capture_contains(forked, "• to try the other way");
    wait_pi_conversation(&repo.server, forked, &id);

    // The brief has the turns of the session file, and without the file those Pi reported.
    let brief = || {
        let args = [
            "handoff",
            &target,
            "--to-agent",
            "pi",
            "--tab",
            "-p",
            "go on",
        ];
        let out = run(&[&args[..], &["--json"]].concat());
        let made: serde_json::Value = serde_json::from_str(&out).expect("JSON");
        let receiver = PaneId(made["pane"].as_u64().expect("the new pane"));
        repo.server
            .wait_capture_contains(receiver, "Handoff from pi");
        std::fs::read_to_string(made["brief"].as_str().expect("the brief's path"))
            .expect("the brief")
    };
    let from_file = brief();
    assert!(
        from_file.contains("**Prompt**: edit made\n\n**Actions**: edit"),
        "{from_file}"
    );
    std::fs::remove_file(sessions.join(format!("{id}.jsonl"))).expect("remove the session");
    let from_turns = brief();
    assert!(!from_turns.contains("**Actions**"), "{from_turns}");
    assert!(
        from_turns.contains("**Prompt**: why is that\n\n**Outcome**:\n\n## Reply"),
        "{from_turns}"
    );
    assert!(!from_turns.contains("Last screen"), "{from_turns}");

    // `/iskra:merge` is a command of the extension; the agent gets the skill.
    let out = repo.ok("repo", &["finish", "feat", "--pane", &target]);
    assert!(out.contains(&format!("asked pane %{target}")), "{out}");
    repo.server.wait_capture_contains(pane, "• to the skill");
}

#[test]
fn pi_is_back_in_its_conversation_after_a_restart() {
    let home = TestHome::with(&[("config.toml", ""), ("work/x", "")]);
    let zshrc = format!(
        "PS1='$ '\nexport ISKRA_CONFIG='{}/config.toml'\n{}\n",
        home.path().display(),
        pi_exports(&home.path().join("sessions")),
    );
    std::fs::write(home.path().join(".zshrc"), zshrc).expect("write .zshrc");
    let mut server = TestServer::start_with_zsh(&home, "");
    let dir = home.path().join("work").display().to_string();
    let (code, out) = run_cli(&server, None, &["new-session", "main", "--cwd", &dir]);
    assert_eq!(code, Some(0), "{out}");
    let pane = panes_of(&server, "main").0[0][0];
    let target = pane.0.to_string();
    server.wait_capture_contains(pane, "$");
    let send = |server: &TestServer, text: &str| {
        let (code, out) = run_cli(server, None, &["send", &target, text, "--enter"]);
        assert_eq!(code, Some(0), "{out}");
    };
    let pid_file = home.path().join("pi.pid");
    send(
        &server,
        &format!("sh -c 'echo $$ > \"{}\"; exec pi'", pid_file.display()),
    );
    let id = wait_pi_conversation(&server, pane, "");
    send(&server, "remember me");
    server.wait_capture_contains(pane, "• to remember me");

    // Simulate logout: SIGTERM hits Pi moments before the daemon stops. The extension must see the
    // signal before Pi's shutdown handler runs so it does not clear the conversation.
    let pid: u32 = std::fs::read_to_string(&pid_file)
        .expect("read pi pid")
        .trim()
        .parse()
        .expect("a pid");
    let status = std::process::Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .expect("send SIGTERM to pi");
    assert!(status.success(), "kill -TERM {pid}: {status}");
    iskra_server::testing::wait_until("pi to exit on SIGTERM", || {
        iskra_os::process_stat(pid).is_none().then_some(())
    });
    assert_eq!(
        conversation(&server, pane).map(|s| s.id),
        Some(id.clone()),
        "SIGTERM must not clear the conversation while the daemon is still running"
    );

    server.restart();
    let mut h =
        Harness::start_with_server("pi_is_back_in_its_conversation_after_a_restart", server);
    h.wait_screen("Pi in its conversation", |screen| {
        screen.contains("pi [--session") && screen.contains(&id)
    });
    h.type_in_program("/quit\n");
    let saved = h.home_server().saved_sessions_path();
    h.wait_until("the conversation to be forgotten", |_, _| {
        let saved = std::fs::read_to_string(&saved).ok()?;
        (saved.contains("work") && !saved.contains(&id)).then_some(())
    });
}

/// The hooks of `contrib/agy`, run by a stand-in for `agy` as the real one runs them. They need
/// `jq`, which the dev shell and the Nix build have.
#[test]
fn agy_reports_its_conversation_and_turns() {
    let mut h = Harness::start("agy_reports_its_conversation_and_turns");
    let server = Rc::clone(h.home_server());
    let pane = h.core().focused_pane.expect("attached");
    let target = pane.0.to_string();
    let dir = server.dir().canonicalize().expect("a real path");
    let stand_in = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../contrib/agy/test")
        .canonicalize()
        .expect("contrib/agy/test");
    std::fs::create_dir(dir.join("work")).expect("create work");
    h.run_line(&format!(
        "export PATH='{}':\"$PATH\" ISKRA_BIN='{}' FAKE_AGY_DIR='{}'; cd '{}'; clear",
        stand_in.display(),
        workspace_cli().display(),
        dir.display(),
        dir.join("work").display()
    ));
    let last_turn = || run_cli(&server, None, &["capture", &target, "--last-turn"]).1;

    // The reply is the last text of the model, as it wrote it. What a subagent does is not the
    // pane's, neither its conversation nor its turns.
    h.type_text("agy\n");
    h.wait_line("agy conv-1 in work");
    h.type_in_program("first\n");
    h.wait_line("answered first");
    assert_eq!(last_turn().trim_end(), "## Reply\n\n- to **first**");
    let reported = conversation(&server, pane).expect("a conversation");
    assert_eq!((&*reported.app, &*reported.id), ("antigravity", "conv-1"));

    // A run without a reply leaves none, and not the one before it either.
    h.type_in_program("fail\n");
    h.wait_line("answered fail");
    let (code, turns) = run_cli(&server, None, &["turns", &target]);
    assert_eq!(code, Some(0), "{turns}");
    assert_eq!(turns.lines().count(), 1, "{turns}");

    // An agy that another agent runs has no terminal, and is not what the pane runs.
    h.type_in_program("/quit\n");
    iskra_server::testing::wait_until("the conversation to end", || {
        conversation(&server, pane).is_none().then_some(())
    });
    h.run_line("echo nested | setsid -w agy --conversation conv-2 2>&1 | cat; echo over");
    h.wait_line("over");
    assert_eq!(conversation(&server, pane), None);
    assert_eq!(last_turn().trim_end(), "## Reply\n\n- to **first**");

    // Opened again, it is reported with the next prompt. What the first one said has to be gone
    // before, or it is taken for this one's, and the prompt is typed while the shell still reads.
    // Not `clear`, which the Nix sandbox does not have.
    h.type_text("printf '\\033[H\\033[2J'\n");
    h.wait_screen("a cleared screen", |s| !s.contains("agy conv-1 in work"));
    h.wait_prompt();
    h.type_text("agy --conversation conv-1\n");
    h.wait_line("agy conv-1 in work");
    h.type_in_program("second\n");
    h.wait_line("answered second");
    assert_eq!(
        conversation(&server, pane).map(|s| s.id).as_deref(),
        Some("conv-1")
    );
    assert_eq!(last_turn().trim_end(), "## Reply\n\n- to **second**");

    // A handoff has the turns, not the screen.
    let env = vec![("XDG_RUNTIME_DIR", dir.display().to_string())];
    std::fs::write(
        server.config_path(),
        "[agents.adapters.antigravity]\nbin = \"true\"\nprompt = [\"true\", \"{prompt}\"]\n",
    )
    .expect("write config");
    let handoff = ["handoff", &target, "--to-agent", "antigravity", "--json"];
    let (code, out) = run_cli_in(&server, &dir, &env, &handoff);
    assert_eq!(code, Some(0), "{out}");
    let made: serde_json::Value = serde_json::from_str(&out).expect("JSON");
    let brief =
        std::fs::read_to_string(made["brief"].as_str().expect("brief path")).expect("read brief");
    assert!(brief.contains("- to **second**"), "{brief}");
    assert!(!brief.contains("Last screen"), "{brief}");
}

/// An `iskra open` on the `PATH` of the focused pane's shell as `o`, run where the machine's own
/// config is `config`: what `iskra open` falls back to when no window routes for it.
fn open_command_with_config(h: &mut Harness, dir: &std::path::Path, config: &str) {
    let path = dir.join("machine.toml");
    std::fs::write(&path, config).expect("the machine's config");
    write_script(
        &dir.join("o"),
        &format!(
            "#!/bin/sh\nISKRA_CONFIG='{}' exec '{}' open \"$@\"\n",
            path.display(),
            workspace_cli().display()
        ),
    );
    h.type_text(&format!("cd {0}/nested && PATH=$PATH:{0}\n", dir.display()));
    h.wait_prompt();
}

/// A rule named `name` for tables: a viewer beside the pane that says `says` and the file's name.
fn csv_rule(name: &str, says: &str) -> String {
    format!(
        "[[open.rules]]\nname = \"{name}\"\next = \"csv\"\nin = \"split_horizontal\"\n\
         run = [\"sh\", \"-c\", 'echo \"{says} ${{1##*/}}\"; read _', \"sh\", \"{{path}}\"]\n"
    )
}

/// `iskra open` with `args`, as a program in `pane` of `server` runs it in `dir`, on a machine
/// whose own config is `config`.
fn open_from_pane(
    server: &iskra_server::testing::TestServer,
    pane: PaneId,
    dir: &std::path::Path,
    config: &std::path::Path,
    args: &[&str],
) -> std::process::Command {
    let mut open = std::process::Command::new(workspace_cli());
    open.arg("open")
        .args(args)
        .current_dir(dir)
        .env("ISKRA_CONFIG", config)
        .env("ISKRA_SOCKET", server.socket())
        .env("ISKRA_PANE", pane.0.to_string())
        .env_remove("ISKRA_SESSION")
        .env_remove("ISKRA_TAB");
    open
}

/// The panes `server` holds, in every session.
fn panes_on(server: &iskra_server::testing::TestServer) -> Vec<PaneId> {
    let mut ctl = server.connect();
    iskra_proto::framing::write_frame_blocking(&mut ctl, &ClientMsg::GetOverview)
        .expect("ask for the overview");
    match Harness::cli_reply(&mut ctl) {
        ServerMsg::OverviewUpdate(sessions) => sessions
            .iter()
            .flat_map(|s| s.tabs.iter().flat_map(|t| &t.panes).chain(&s.floating))
            .map(|p| p.id)
            .collect(),
        other => panic!("expected the overview, got {other:?}"),
    }
}

/// What a command in the focused pane wrote to `file` by the time it has written `lines` lines.
fn wait_lines_in(h: &mut Harness, file: &std::path::Path, lines: usize) -> Vec<String> {
    h.wait_until(&format!("{lines} lines in {}", file.display()), |_, _| {
        let text = std::fs::read_to_string(file).ok()?;
        let found: Vec<String> = text.lines().map(str::to_string).collect();
        (found.len() == lines && text.ends_with('\n')).then_some(found)
    })
}

#[test]
fn iskra_open_in_a_pane_of_another_host_follows_the_rules_of_the_window() {
    let mut h = Harness::start_with_hosts(
        "iskra_open_in_a_pane_of_another_host_follows_the_rules_of_the_window",
        &["box"],
    );
    let box_id = wait_host_up(&mut h, "box");
    let remote = h.host_server("box");
    let work = new_session_on(&remote, "work");
    let dir = dir_with_nested("open-on-host", "data.csv");
    let rule = csv_rule;
    // The window and the host each open a table their own way.
    h.edit_config(&format!(
        "[remote]\nhosts = [\"box\"]\n\n{}",
        rule("window-csv", "the window shows")
    ));
    show_host_session(&mut h, "box", box_id, "work");
    h.wait_prompt();
    open_command_with_config(&mut h, &dir, &rule("host-csv", "the host shows"));

    // A dry run says what the window would do.
    let report = dir.join("dry.json");
    h.type_text(&format!(
        "o data.csv:3 --dry-run --json > {}\n",
        report.display()
    ));
    let dry: serde_json::Value =
        serde_json::from_str(&wait_lines_in(&mut h, &report, 1)[0]).expect("a JSON report");
    assert_eq!(
        (
            &dry["rule"],
            &dry["action"],
            &dry["placement"],
            &dry["line"]
        ),
        (
            &serde_json::json!("window-csv"),
            &serde_json::json!("run"),
            &serde_json::json!("split_horizontal"),
            &serde_json::json!(3)
        ),
        "{dry}"
    );
    assert_eq!(h.core().layout.as_ref().map(|l| l.panes.len()), Some(1));

    // The table opens in the window's viewer, on the host, beside the shell that asked.
    h.type_text("o data.csv\n");
    let viewer = h.wait_until("a focused split beside the shell", |core, _| {
        core.focused_pane
            .filter(|p| *p != work && core.frames.contains_key(p))
    });
    h.wait_pane(viewer, "the window's viewer", |screen| {
        screen.contains("the window shows data.csv")
    });
    assert!(capture_on(&remote, viewer).contains("the window shows data.csv"));
    // The command says how it went: the window adds no toast of its own.
    let no_toast_about_it = |h: &Harness| {
        let about = |title: &str| title.contains("pened");
        !h.core().toast.as_ref().is_some_and(|t| about(&t.title))
    };
    assert!(no_toast_about_it(&h));
    h.key("enter");
    h.wait_until("the viewer to close", |core, _| {
        (core.focused_pane == Some(work)).then_some(())
    });

    // The host has no desktop: a page opens on the window's.
    h.wait_prompt();
    h.type_text("o https://example.org/report\n");
    h.wait_until("the page to open on this desktop", |_, effects| {
        effects
            .contains(&PlatformEffect::OpenUrl(
                "https://example.org/report".to_string(),
            ))
            .then_some(())
    });
    // What does not open says why where it was asked, not in a toast.
    h.type_text("o gopher://example.org/1\n");
    h.wait_screen("the refusal in the pane", |screen| {
        screen.contains("error:") && screen.contains("gopher")
    });
    assert!(no_toast_about_it(&h));

    // With the window on another session nobody looks at the host's: its own rules decide.
    select_sidebar_row(
        &mut h,
        "the home session",
        |r| matches!(r, SidebarRow::Session { server, host: None, .. } if *server == ServerId::HOME),
    );
    h.key("enter");
    h.wait_until("the window back home", |core, _| {
        (core.servers.shown == ServerId::HOME && core.focused_pane.is_some()).then_some(())
    });
    h.wait_until("box to count no window", |_, _| {
        (attached_on(&remote, "work") == 0).then_some(())
    });
    let (nested, machine) = (dir.join("nested"), dir.join("machine.toml"));
    let out = open_from_pane(&remote, work, &nested, &machine, &["data.csv", "--json"])
        .output()
        .expect("iskra open runs");
    assert!(out.status.success(), "{out:?}");
    let done: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("a JSON report from the host");
    assert_eq!(done["rule"], serde_json::json!("host-csv"), "{done}");
    let pane = PaneId(done["pane"].as_u64().expect("the pane it started"));
    remote.wait_capture_contains(pane, "the host shows data.csv");
    assert_eq!(h.core().servers.shown, ServerId::HOME);
}

#[test]
fn files_opened_by_one_iskra_open_go_to_the_editor_the_window_starts_for_the_first() {
    let mut h = Harness::start(
        "files_opened_by_one_iskra_open_go_to_the_editor_the_window_starts_for_the_first",
    );
    let shell = h.core().focused_pane.expect("attached");
    let dir = dir_with_nested("open-several", "one.txt");
    std::fs::write(dir.join("nested/two.txt"), "the second file\n").expect("write a file");
    let run: Vec<String> = clean_nvim(&h).iter().map(|a| toml_str(a)).collect();
    h.edit_config(&format!(
        "[editor]\nrun = [{}]\nin = \"split_horizontal\"\n",
        run.join(", ")
    ));
    // The machine's config names an editor that would say so, were it asked.
    open_command_with_config(
        &mut h,
        &dir,
        "[editor]\nrun = [\"sh\", \"-c\", \"echo the wrong editor; read _\"]\n",
    );

    let report = dir.join("opened.json");
    h.type_text(&format!(
        "o one.txt two.txt:1 --json > {}\n",
        report.display()
    ));
    let opened: Vec<serde_json::Value> = wait_lines_in(&mut h, &report, 2)
        .iter()
        .map(|line| serde_json::from_str(line).expect("a JSON report"))
        .collect();
    let editor = h.wait_until("Neovim with the focus", |core, _| {
        core.focused_pane.filter(|p| *p != shell)
    });
    h.wait_screen("the second file in Neovim", |screen| {
        screen.contains("the second file")
    });
    for (file, reused) in opened.iter().zip([false, true]) {
        assert_eq!(
            (&file["action"], &file["pane"], &file["reused"]),
            (
                &serde_json::json!("editor"),
                &serde_json::json!(editor.0),
                &serde_json::json!(reused)
            ),
            "{file}"
        );
    }
    let panes = h.core().layout.as_ref().map(|l| l.panes.len());
    assert_eq!(panes, Some(2), "one editor for both files");
}

/// A window that is attached but does not read, as one on a machine that sleeps or behind a
/// link that is down, keeps nobody waiting: the command opens the target by its own machine's
/// rules, and the window opens nothing when it reads the ask at last.
#[test]
fn iskra_open_does_not_wait_for_a_window_that_does_not_take_what_it_asks() {
    let mut h =
        Harness::start("iskra_open_does_not_wait_for_a_window_that_does_not_take_what_it_asks");
    let server = Rc::clone(h.home_server());
    let shell = h.core().focused_pane.expect("attached");
    let dir = dir_with_nested("open-unheard", "data.csv");
    h.edit_config(&csv_rule("window-csv", "the window shows"));
    let machine = dir.join("machine.toml");
    std::fs::write(&machine, csv_rule("machine-csv", "the machine shows"))
        .expect("the machine's config");

    // Nothing turns the window while the command runs: it is asked, and does not read.
    let nested = dir.join("nested");
    let out = open_from_pane(&server, shell, &nested, &machine, &["data.csv", "--json"])
        .output()
        .expect("iskra open runs");
    assert!(out.status.success(), "{out:?}");
    let done: serde_json::Value = serde_json::from_slice(&out.stdout).expect("a JSON report");
    assert_eq!(done["rule"], serde_json::json!("machine-csv"), "{done}");
    let viewer = PaneId(done["pane"].as_u64().expect("the pane it started"));

    // The ask was sent before the viewer was there: a window that shows the viewer has read it.
    h.wait_until("the window to be done with what it was asked", |core, _| {
        let layout = core.layout.as_ref()?;
        let shown = layout.panes.iter().any(|p| p.pane == viewer);
        (shown && core.open_flows.is_empty()).then_some(())
    });
    h.wait_pane(viewer, "the machine's viewer", |screen| {
        screen.contains("the machine shows data.csv")
    });
    let mut panes = panes_on(&server);
    panes.sort_by_key(|p| p.0);
    assert_eq!(panes, [shell, viewer], "the window opened it as well");
}

/// A Lua opener that passes its target on with `iskra.open` opens it from the pane the first
/// was opened from, not from the pane that happens to have the focus.
#[test]
fn an_opener_that_opens_something_else_opens_it_from_the_pane_that_asked() {
    let name = "an_opener_that_opens_something_else_opens_it_from_the_pane_that_asked";
    let dir = dir_with_nested("open-passed-on", "data.csv");
    std::fs::write(dir.join("nested/data.idx"), "").expect("write a file");
    let config = r#"
local iskra = require("iskra")
return {
  open = {
    rules = {
      {
        ext = { "idx" },
        run = function(t)
          return iskra.open(t.dir .. "/" .. t.stem .. ".csv").pane
        end,
      },
      {
        name = "tables",
        ext = { "csv" },
        run = { "sh", "-c", 'echo "VIEW ${0##*/} src=$ISKRA_SOURCE_PANE"; exec cat', "{path}" },
        ["in"] = "split_vertical",
      },
    },
  },
}
"#;
    let mut h = Harness::start_with_lua_config(name, config, &[]);
    let server = Rc::clone(h.home_server());
    let asker = h.core().focused_pane.expect("attached");
    // The user works in another pane while a program in the first opens something.
    let (code, out) = run_cli(&server, None, &["split", "-h"]);
    assert_eq!(code, Some(0), "{out}");
    let users = PaneId(out.trim().parse().expect("the new pane"));
    h.wait_until("the focus on the new pane", |core, _| {
        (core.focused_pane == Some(users)).then_some(())
    });

    let (nested, machine) = (dir.join("nested"), dir.join("machine.toml"));
    std::fs::write(&machine, "").expect("the machine's config");
    let mut open = open_from_pane(
        &server,
        asker,
        &nested,
        &machine,
        &["data.idx", "-b", "--json"],
    );
    let out = run_beside_window(&mut h, &mut open);
    assert!(out.status.success(), "{out:?}");
    let done: serde_json::Value = serde_json::from_slice(&out.stdout).expect("a JSON report");
    assert_eq!(done["action"], serde_json::json!("lua"), "{done}");
    let viewer = PaneId(done["pane"].as_u64().expect("the pane the opener started"));
    h.wait_pane(viewer, "the viewer the opener asked for", |screen| {
        screen.contains("VIEW data.csv")
    });
    let said = h.pane_screen(viewer);
    assert!(said.contains(&format!("src={}", asker.0)), "{said}");
    // It split the pane that asked: the two share its column, beside the user's pane.
    let layout = h.core().layout.as_ref().expect("a layout");
    let column = |pane: PaneId| {
        let p = layout.panes.iter().find(|p| p.pane == pane);
        p.map(|p| p.area.x).expect("the pane is shown")
    };
    assert_eq!(column(viewer), column(asker));
    assert_ne!(column(viewer), column(users));
}

/// What a program asks for reaches the user's desktop only while its session is on screen, also
/// when the rule got to the desktop late: here after the pane it called first did not want it.
#[test]
fn a_page_asked_for_does_not_open_once_the_window_shows_another_session() {
    let mut h =
        Harness::start("a_page_asked_for_does_not_open_once_the_window_shows_another_session");
    let server = Rc::clone(h.home_server());
    let shell = h.core().focused_pane.expect("attached");
    let elsewhere = new_session_on(&server, "elsewhere");
    let dir = dir_with_nested("open-left", "unused");
    h.edit_config(
        "[[open.rules]]\nname = \"pages\"\nscheme = [\"https\"]\n\
         rpc = { method = \"show\", fallback = { use = \"desktop\" } }\n",
    );
    // A pane that takes pages, and refuses this one when the scenario says so.
    let (called, refuse) = (dir.join("called"), dir.join("refuse"));
    let handler = dir.join("show.sh");
    write_script(
        &handler,
        &format!(
            "#!/bin/sh\n: > '{}'\nwhile [ ! -e '{}' ]; do sleep 0.05; done\nexit 1\n",
            called.display(),
            refuse.display()
        ),
    );
    let shell_arg = shell.0.to_string();
    let mut serving = std::process::Command::new(workspace_cli())
        .args(["pane", "serve", "--pane", &shell_arg, "--method", "show"])
        .arg("--exec")
        .arg(&handler)
        .env("ISKRA_SOCKET", server.socket())
        .stdin(std::process::Stdio::null())
        .spawn()
        .expect("serve `show`");
    h.wait_until("the method", |_, _| {
        let (_, out) = run_cli(&server, None, &["pane", "caps", &shell_arg, "--json"]);
        out.contains(r#""name":"show""#).then_some(())
    });

    let machine = dir.join("machine.toml");
    std::fs::write(&machine, "").expect("the machine's config");
    let page = "https://example.org/report";
    let mut open = open_from_pane(&server, shell, &dir, &machine, &[page])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("run `iskra open`");
    h.wait_until("the pane to be called", |_, _| {
        called.exists().then_some(())
    });
    // The user leaves for another session while the pane makes up its mind.
    h.core_mut().focus_pane_in("elsewhere", elsewhere);
    h.wait_until("the window on the other session", |core, _| {
        (core.session_name == "elsewhere" && core.focused_pane == Some(elsewhere)).then_some(())
    });
    std::fs::write(&refuse, "").expect("have the pane refuse");
    h.wait_until("the command to end", |_, _| {
        open.try_wait().expect("wait for the command")
    });
    let out = open.wait_with_output().expect("what the command printed");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{out:?}");
    assert!(said.contains("another session"), "{said}");
    let opened = |e: &PlatformEffect| matches!(e, PlatformEffect::OpenUrl(_));
    assert!(!h.effects().iter().any(opened), "{:?}", h.effects());
    let _ = serving.kill();
    let _ = serving.wait();
}

/// A rule can say which hosts it is for (`source.host`), and a rule's function is told the host:
/// a program only this machine has is not started on another one.
#[test]
fn a_rule_takes_only_what_is_opened_on_the_hosts_its_source_names() {
    let name = "a_rule_takes_only_what_is_opened_on_the_hosts_its_source_names";
    let config = r#"
return {
  remote = { hosts = { "box" } },
  open = {
    rules = {
      {
        name = "notes",
        ext = "md",
        run = function(target, ctx)
          local says = 'echo "a note opened on ' .. ctx.host .. ': ${0##*/}"; exec cat'
          return { run = { "sh", "-c", says, target.path }, ["in"] = "split_vertical" }
        end,
      },
      {
        name = "here",
        ext = "csv",
        source = { host = "local" },
        run = { "sh", "-c", 'echo "this machine shows ${0##*/}"; exec cat', "{path}" },
        ["in"] = "split_vertical",
      },
      {
        name = "there",
        ext = "csv",
        source = { host = { "b*", "other" } },
        run = { "sh", "-c", 'echo "a host shows ${0##*/}"; exec cat', "{path}" },
        ["in"] = "split_vertical",
      },
    },
  },
}
"#;
    let mut h = Harness::start_with_lua_config_on_hosts(name, config, &[], &["box"]);
    let server = Rc::clone(h.home_server());
    let shell = h.core().focused_pane.expect("attached");
    let box_id = wait_host_up(&mut h, "box");
    let remote = h.host_server("box");
    let work = new_session_on(&remote, "work");
    let dir = dir_with_nested("open-by-host", "data.csv");
    std::fs::write(dir.join("nested/notes.md"), "").expect("write a file");
    let (nested, machine) = (dir.join("nested"), dir.join("machine.toml"));
    std::fs::write(&machine, "").expect("the machine's config");
    // Open `file` from `pane` of `on`: the rule that took it, and what its pane shows.
    let opened = |h: &mut Harness,
                  on: &iskra_server::testing::TestServer,
                  pane: PaneId,
                  file: &str,
                  shows: &str| {
        let mut open = open_from_pane(on, pane, &nested, &machine, &[file, "-b", "--json"]);
        let out = run_beside_window(h, &mut open);
        assert!(out.status.success(), "{out:?}");
        let done: serde_json::Value = serde_json::from_slice(&out.stdout).expect("a JSON report");
        let started = PaneId(done["pane"].as_u64().expect("the pane it started"));
        h.wait_pane(started, shows, |screen| screen.contains(shows));
        done["rule"].as_str().map(str::to_string)
    };

    let rule = opened(
        &mut h,
        &server,
        shell,
        "data.csv",
        "this machine shows data.csv",
    );
    assert_eq!(rule.as_deref(), Some("here"));
    let rule = opened(
        &mut h,
        &server,
        shell,
        "notes.md",
        "a note opened on local: notes.md",
    );
    assert_eq!(rule.as_deref(), Some("notes"));

    // The same files, opened from a pane of the other host.
    show_host_session(&mut h, "box", box_id, "work");
    let rule = opened(&mut h, &remote, work, "data.csv", "a host shows data.csv");
    assert_eq!(rule.as_deref(), Some("there"));
    let rule = opened(
        &mut h,
        &remote,
        work,
        "notes.md",
        "a note opened on box: notes.md",
    );
    assert_eq!(rule.as_deref(), Some("notes"));
}

/// What goes wrong in a rule's function that `iskra open` waits for is told to the command, and
/// what such a function opens in turn is the program's as well: no page for a session not on
/// screen.
#[test]
fn an_opener_run_for_iskra_open_ends_the_command_and_opens_no_page_for_a_session_left() {
    let name = "an_opener_run_for_iskra_open_ends_the_command_and_opens_no_page_for_a_session_left";
    let config = r#"
local iskra = require("iskra")
return { open = { rules = {
  {
    ext = "job",
    run = function(target, ctx)
      iskra.wait({ panes = ctx.pane, states = "done" })
    end,
  },
  {
    ext = "ask",
    run = function()
      local page = iskra.ui.input({ prompt = "Which page", required = true })
      return iskra.open("https://example.org/" .. page).pane
    end,
  },
} } }
"#;
    let mut h = Harness::start_with_lua_config(name, config, &[]);
    let server = Rc::clone(h.home_server());
    let shell = h.core().focused_pane.expect("attached");
    let elsewhere = new_session_on(&server, "elsewhere");
    let dir = dir_with_nested("open-opener-ends", "x.job");
    std::fs::write(dir.join("nested/x.ask"), "").expect("write a file");
    let (nested, machine) = (dir.join("nested"), dir.join("machine.toml"));
    std::fs::write(&machine, "").expect("the machine's config");

    // The window cannot wait for agents: the opener is stopped, and the command says why.
    let mut open = open_from_pane(&server, shell, &nested, &machine, &["x.job"]);
    let out = run_beside_window(&mut h, &mut open);
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{out:?}");
    assert!(said.contains("iskra do"), "{said}");

    // The user leaves for another session while the opener waits for an answer.
    let mut open = open_from_pane(&server, shell, &nested, &machine, &["x.ask"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("run `iskra open`");
    let asks = |core: &super::AppCore| {
        matches!(
            core.modal.as_ref().map(|m| &m.origin),
            Some(ModalOrigin::Lua(_))
        )
    };
    h.wait_until("the opener's question", |core, _| asks(core).then_some(()));
    h.core_mut().focus_pane_in("elsewhere", elsewhere);
    h.wait_until("the window on the other session", |core, _| {
        (core.session_name == "elsewhere" && core.focused_pane == Some(elsewhere)).then_some(())
    });
    assert!(asks(h.core()), "the question is still asked");
    h.type_text("report\n");
    h.wait_until("the command to end", |_, _| {
        open.try_wait().expect("wait for the command")
    });
    let out = open.wait_with_output().expect("what the command printed");
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{out:?}");
    assert!(said.contains("another session"), "{said}");
    let opened = |e: &PlatformEffect| matches!(e, PlatformEffect::OpenUrl(_));
    assert!(!h.effects().iter().any(opened), "{:?}", h.effects());
}
