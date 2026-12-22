//! What the clipboard or a drag hands over: plain text, or a list of URIs. Files copied in a file
//! manager or dropped on the window arrive as `file:` URIs and are pasted as their paths, each
//! one shell word, so a program reading the line (a shell, an agent) gets the files themselves.

/// How the bytes of a MIME type are read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PastedKind {
    Text,
    /// `text/uri-list` (RFC 2483), and GNOME's list of copied files, which is one with a first
    /// line saying `copy` or `cut`.
    UriList,
}

/// Something pasted or dropped, as the windowing backend read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pasted {
    Text(String),
    UriList(String),
}

/// The text a [`Pasted`] puts into a pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasteText {
    pub text: String,
    /// Paths of files on this machine are in it, which mean nothing to a daemon on another one.
    pub local_files: bool,
}

/// The MIME type to ask an offer for, out of the ones it has: a list of files before text, which
/// a file manager offers too but as bare paths or URIs.
pub fn choose_mime(offered: &[String]) -> Option<(String, PastedKind)> {
    let find = |wanted: &str| offered.iter().find(|m| m.eq_ignore_ascii_case(wanted));
    for wanted in ["text/uri-list", "x-special/gnome-copied-files"] {
        if let Some(m) = find(wanted) {
            return Some((m.clone(), PastedKind::UriList));
        }
    }
    choose_text_mime(offered).map(|m| (m, PastedKind::Text))
}

/// The preferred plain-text MIME type out of `offered`, used directly or as a fallback when a
/// `text/uri-list` payload turns out to contain no URIs.
pub fn choose_text_mime(offered: &[String]) -> Option<String> {
    let find = |wanted: &str| offered.iter().find(|m| m.eq_ignore_ascii_case(wanted));
    ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"]
        .into_iter()
        .find_map(find)
        .or_else(|| {
            offered
                .iter()
                .find(|m| m.to_ascii_lowercase().starts_with("text/plain"))
        })
        .cloned()
}

impl Pasted {
    pub fn from_bytes(kind: PastedKind, bytes: &[u8]) -> Self {
        let text = String::from_utf8_lossy(bytes).into_owned();
        match kind {
            PastedKind::Text => Self::Text(text),
            PastedKind::UriList => Self::UriList(text),
        }
    }

    /// The text to paste: text as it is, a URI list as its entries separated by spaces, files
    /// as their paths and other URIs unchanged.
    pub fn into_text(self) -> PasteText {
        let list = match self {
            Self::Text(text) => {
                return PasteText {
                    text,
                    local_files: false,
                };
            }
            Self::UriList(list) => list,
        };
        let mut local_files = false;
        let words: Vec<String> = list
            .lines()
            .map(str::trim)
            // Comments, and whatever is not a URI (GNOME's leading `copy`).
            .filter(|line| !line.starts_with('#') && has_scheme(line))
            .map(|uri| match file_uri_path(uri) {
                Some(path) => {
                    local_files = true;
                    shell_word(&path)
                }
                None => uri.to_string(),
            })
            .collect();
        PasteText {
            text: words.join(" "),
            local_files,
        }
    }
}

fn has_scheme(uri: &str) -> bool {
    uri.split_once(':').is_some_and(|(scheme, _)| {
        scheme.starts_with(|c: char| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    })
}

/// The path a `file:` URI names (`file:///a%20b`, `file://localhost/a`, `file:/a`). Another
/// scheme, or a file on a named host, has none.
fn file_uri_path(uri: &str) -> Option<String> {
    let (host, path) = split_file_uri(uri)?;
    (host.is_empty() || host.eq_ignore_ascii_case("localhost")).then_some(path)
}

/// The host, empty when it names none, and the path of a `file:` URI.
pub fn split_file_uri(uri: &str) -> Option<(&str, String)> {
    let (scheme, rest) = uri.split_once(':')?;
    if !scheme.eq_ignore_ascii_case("file") {
        return None;
    }
    let (host, path) = match rest.strip_prefix("//") {
        Some(with_host) => with_host.split_at(with_host.find('/')?),
        None => ("", rest),
    };
    let path = path
        .split_once(['?', '#'])
        .map_or(path, |(before, _)| before);
    if !path.starts_with('/') {
        return None;
    }
    let path = String::from_utf8_lossy(&percent_decode(path)).into_owned();
    Some((host, path))
}

fn percent_decode(s: &str) -> Vec<u8> {
    let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let (Some(hi), Some(lo)) = (
                bytes.get(i + 1).copied().and_then(hex),
                bytes.get(i + 2).copied().and_then(hex),
            )
        {
            out.push(hi << 4 | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

/// `path` as one word of a shell's command line: a backslash before each special character, as
/// terminals write a dropped file, which agents recognise as a path. A path with control
/// characters uses ANSI-C `$'...'` quoting so no raw control bytes reach unbracketed paste or
/// `libghostty-vt`'s paste sanitizer.
fn shell_word(path: &str) -> String {
    if path.chars().any(char::is_control) {
        let mut out = String::with_capacity(path.len() + 4);
        out.push_str("$'");
        for c in path.chars() {
            match c {
                '\\' => out.push_str(r"\\"),
                '\'' => out.push_str(r"\'"),
                '\n' => out.push_str(r"\n"),
                '\r' => out.push_str(r"\r"),
                '\t' => out.push_str(r"\t"),
                c if c.is_control() => {
                    let cp = c as u32;
                    if cp <= 0xff {
                        let _ = std::fmt::Write::write_fmt(&mut out, format_args!("\\x{cp:02x}"));
                    } else if cp <= 0xffff {
                        let _ = std::fmt::Write::write_fmt(&mut out, format_args!("\\u{cp:04x}"));
                    } else {
                        let _ = std::fmt::Write::write_fmt(&mut out, format_args!("\\U{cp:08x}"));
                    }
                }
                c => out.push(c),
            }
        }
        out.push('\'');
        return out;
    }
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        let plain = !c.is_ascii() || c.is_ascii_alphanumeric() || "/._-+,:@%=".contains(c);
        if !plain {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offered(mimes: &[&str]) -> Vec<String> {
        mimes.iter().map(|m| m.to_string()).collect()
    }

    fn pasted(list: &str) -> PasteText {
        Pasted::UriList(list.to_string()).into_text()
    }

    #[test]
    fn a_list_of_files_is_asked_for_before_text() {
        let dolphin = offered(&["text/plain", "text/uri-list", "text/plain;charset=utf-8"]);
        assert_eq!(
            choose_mime(&dolphin),
            Some(("text/uri-list".to_string(), PastedKind::UriList))
        );
        let nautilus = offered(&["x-special/gnome-copied-files", "text/plain;charset=utf-8"]);
        assert_eq!(
            choose_mime(&nautilus),
            Some((
                "x-special/gnome-copied-files".to_string(),
                PastedKind::UriList
            ))
        );
        let text = offered(&["text/html", "TEXT/PLAIN;CHARSET=UTF-8", "text/plain"]);
        assert_eq!(
            choose_mime(&text),
            Some(("TEXT/PLAIN;CHARSET=UTF-8".to_string(), PastedKind::Text))
        );
        let plain_first = offered(&["image/png", "text/plain", "text/plain;charset=utf-8"]);
        assert_eq!(
            choose_mime(&plain_first),
            Some(("text/plain;charset=utf-8".to_string(), PastedKind::Text))
        );
        assert_eq!(
            choose_mime(&offered(&["UTF8_STRING"])),
            Some(("UTF8_STRING".to_string(), PastedKind::Text))
        );
        let spaced = offered(&["text/html", "text/plain; charset=utf-8"]);
        assert_eq!(
            choose_mime(&spaced),
            Some(("text/plain; charset=utf-8".to_string(), PastedKind::Text))
        );
        assert_eq!(choose_mime(&offered(&["image/png"])), None);
    }

    #[test]
    fn files_are_pasted_as_paths_one_shell_word_each() {
        let got = pasted("file:///home/me/a-1.png\r\nfile:///home/me/My%20Shot%20(1).png\r\n");
        assert_eq!(got.text, r"/home/me/a-1.png /home/me/My\ Shot\ \(1\).png");
        assert!(got.local_files);

        // Characters a shell would act on, non-ASCII names, and a line break in a name.
        assert_eq!(
            pasted("file:///a/$(id)'%60;&.txt").text,
            r"/a/\$\(id\)\'\`\;\&.txt"
        );
        assert_eq!(
            pasted("file:///a/zrzut%20ekranu%20%C5%BC.png").text,
            r"/a/zrzut\ ekranu\ ż.png"
        );
        assert_eq!(pasted("file:///a/x%0Ay'.txt").text, r"$'/a/x\ny\'.txt'");
        assert_eq!(pasted("file:///a/b.txt?x=1#L10").text, "/a/b.txt");
        // A `%` that encodes nothing stays.
        assert_eq!(pasted("file:///a/100%.txt").text, "/a/100%.txt");
    }

    #[test]
    fn the_forms_of_a_file_uri_and_the_lines_that_are_not_uris() {
        let got = pasted(
            "# a comment\nfile://localhost/a/b\nFILE:/c/d\n\ncopy\nfile:///e\nrelative/path\n",
        );
        assert_eq!(got.text, "/a/b /c/d /e");

        // GNOME's copied files: a verb, then the URIs.
        assert_eq!(pasted("copy\nfile:///a/b c\nfile:///d").text, r"/a/b\ c /d");
    }

    #[test]
    fn other_uris_stay_as_they_are() {
        let got = pasted("https://example.org/a%20b?q=1\r\n");
        assert_eq!(got.text, "https://example.org/a%20b?q=1");
        assert!(!got.local_files);

        // A file on another host is not a path here.
        let remote = pasted("file://build-box/srv/log.txt\n");
        assert_eq!(remote.text, "file://build-box/srv/log.txt");
        assert!(!remote.local_files);

        let mixed = pasted("file:///a\nhttps://example.org/\n");
        assert_eq!(mixed.text, "/a https://example.org/");
        assert!(mixed.local_files);
    }

    #[test]
    fn text_is_pasted_as_it_is() {
        let got = Pasted::from_bytes(PastedKind::Text, b"file:///not a list\n").into_text();
        assert_eq!(got.text, "file:///not a list\n");
        assert!(!got.local_files);
        assert_eq!(
            Pasted::from_bytes(PastedKind::UriList, b"file:///a\n"),
            Pasted::UriList("file:///a\n".to_string())
        );
    }
}
