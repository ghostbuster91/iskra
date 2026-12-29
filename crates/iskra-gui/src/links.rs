//! What a link leads to: a pane of the server showing it (`iskra://pane/<id>`), or an address the
//! desktop opens.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use iskra_config::open::DESKTOP_SCHEMES;
use iskra_proto::PaneId;

/// What an address of a pane starts with.
pub const PANE_LINK_PREFIX: &str = "iskra://pane/";

/// The program that opens an address with the desktop's handler.
pub const URL_OPENER: &str = "xdg-open";

/// Whether `uri` has a scheme allowed to reach `xdg-open` (`[open]`'s `use = "desktop"`), and
/// nothing in it that is not part of an address. `mailto:` has no `//`; the others do.
pub fn is_openable_url(uri: &str) -> bool {
    DESKTOP_SCHEMES.iter().any(|scheme| {
        let rest = uri
            .strip_prefix(scheme)
            .and_then(|r| r.strip_prefix(':'))
            .and_then(|r| match *scheme {
                "mailto" => Some(r),
                _ => r.strip_prefix("//"),
            });
        rest.is_some_and(|r| !r.is_empty())
    }) && !has_hidden_chars(uri)
}

/// Whether `uri` has blanks or control characters, which an address never does.
pub fn has_hidden_chars(uri: &str) -> bool {
    uri.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// The pane `uri` links to, when it is `iskra://pane/<id>`, where `<id>` is the pane's
/// `$ISKRA_PANE`. Pane ids belong to a server, so it means a pane of the one showing the link.
pub fn linked_pane(uri: &str) -> Option<PaneId> {
    let id = uri.strip_prefix(PANE_LINK_PREFIX)?;
    // `u64::from_str` takes a leading `+`.
    if !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    id.parse().ok().map(PaneId)
}

/// What the hover label says a click on `uri` opens: the pane it links to, or the address itself.
/// Control characters and line breaks are escaped so the single-line bar stays readable.
pub fn describe(uri: &str) -> String {
    if let Some(pane) = linked_pane(uri) {
        return format!("go to pane {}", pane.0);
    }
    if !has_hidden_chars(uri) {
        return uri.to_string();
    }
    let mut out = String::with_capacity(uri.len());
    for c in uri.chars() {
        if c.is_control() || (c.is_whitespace() && c != ' ') {
            out.extend(c.escape_debug());
        } else {
            out.push(c);
        }
    }
    out
}

/// An opener that fails this soon did not open the link. One that ends later was the browser
/// itself, and how it ends says nothing about the link.
const OPEN_FAILS_WITHIN: Duration = Duration::from_secs(3);

/// Run `opener uri` in the background, with no shell. `failed` is called with the reason, maybe
/// from another thread, when it cannot start or fails within [`OPEN_FAILS_WITHIN`].
pub fn open(opener: &str, uri: &str, failed: impl FnOnce(String) + Send + 'static) {
    let started = Instant::now();
    let spawned = Command::new(opener)
        .arg(uri)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(e) => return failed(format!("cannot run {opener}: {e}")),
    };
    let opener = opener.to_string();
    let _ = std::thread::Builder::new()
        .name("iskra-open".to_string())
        .spawn(move || {
            if let Ok(status) = child.wait()
                && !status.success()
                && started.elapsed() < OPEN_FAILS_WITHIN
            {
                failed(format!("{opener} failed ({status})"));
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pane_link_is_a_pane_id_and_nothing_more() {
        assert_eq!(linked_pane("iskra://pane/42"), Some(PaneId(42)));
        for not_one in [
            "iskra://pane/",
            "iskra://pane/+4",
            "iskra://pane/%42",
            "iskra://pane/42/",
            "iskra://pane/42/close",
            "iskra://pane/99999999999999999999999",
            "iskra://tab/42",
            "https://pane/42",
        ] {
            assert_eq!(linked_pane(not_one), None, "{not_one}");
        }
    }

    /// What [`open`] reports about running `opener`, once its process is over.
    fn failure(opener: &str) -> Option<String> {
        let (tx, rx) = std::sync::mpsc::channel();
        open(opener, "https://example.org", move |reason| {
            let _ = tx.send(reason);
        });
        // The sender is dropped unsent when it did not fail.
        rx.recv().ok()
    }

    #[test]
    fn an_opener_that_fails_or_is_missing_says_so() {
        assert_eq!(failure("true"), None);
        let failed = failure("false").expect("a failure");
        assert!(failed.starts_with("false failed ("), "{failed}");
        let missing = failure("/nonexistent/opener").expect("a failure");
        assert!(
            missing.starts_with("cannot run /nonexistent/opener: "),
            "{missing}"
        );
    }

    #[test]
    fn only_clean_addresses_of_known_schemes_reach_the_opener() {
        for ok in [
            "https://example.org/a?b=c#d",
            "mailto:a@example.org",
            "ftps://example.org/f",
            "file:///tmp/%20x",
            "https://pl.wikipedia.org/wiki/Żółw",
        ] {
            assert!(is_openable_url(ok), "{ok}");
        }
        for bad in [
            "https://",
            "mailto:",
            "file://",
            "javascript:alert(1)",
            "data:text/html,x",
            "vscode://file/x",
            "iskra://pane/1",
            "https://example.org/a b",
            "https://example.org/\u{1b}[2J",
            "https://example.org/\n",
        ] {
            assert!(!is_openable_url(bad), "{bad:?}");
        }
    }

    #[test]
    fn describe_escapes_control_characters_and_names_panes() {
        assert_eq!(describe("iskra://pane/7"), "go to pane 7");
        assert_eq!(
            describe("https://pl.wikipedia.org/wiki/Żółw"),
            "https://pl.wikipedia.org/wiki/Żółw"
        );
        assert_eq!(
            describe("https://example.org/a\nb\t\u{1b}[2J"),
            r"https://example.org/a\nb\t\u{1b}[2J"
        );
    }
}
