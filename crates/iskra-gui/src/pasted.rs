//! What the clipboard or a drag hands over: plain text, or a list of URIs. Files copied in a file
//! manager or dropped on the window arrive as `file:` URIs and are pasted as their paths, each
//! one shell word, so a program reading the line (a shell, an agent) gets the files themselves.
//! An image (a screenshot, "copy image" in a browser) has no path yet: [`crate::staging`] makes
//! it a file.

use std::fmt;

use iskra_config::open::split_file_uri;

/// How the bytes of a MIME type are read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PastedKind {
    Text,
    /// `text/uri-list` (RFC 2483), and GNOME's list of copied files, which is one with a first
    /// line saying `copy` or `cut`.
    UriList,
    /// An image, with the extension of a file holding it.
    Image(&'static str),
}

/// Something pasted or dropped, as the windowing backend read it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pasted {
    Text(String),
    UriList(String),
    Image(PastedImage),
}

/// An encoded image, and the extension of a file holding it.
#[derive(Clone, PartialEq, Eq)]
pub struct PastedImage {
    pub ext: &'static str,
    pub bytes: Vec<u8>,
}

impl fmt::Debug for PastedImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PastedImage({}, {} bytes)", self.ext, self.bytes.len())
    }
}

/// One entry of a URI list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PastedWord {
    /// The path of a file on this machine.
    File(String),
    /// Any other URI, as it was.
    Uri(String),
}

/// The text a [`Pasted`] puts into a pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasteText {
    pub text: String,
    /// Paths of files on this machine are in it, which mean nothing to a daemon on another one.
    pub local_files: bool,
}

/// The MIME type to ask an offer for, out of the ones it has: a list of files before text, which
/// a file manager offers too but as bare paths or URIs, and an image when there is neither.
pub fn choose_mime(offered: &[String]) -> Option<(String, PastedKind)> {
    let find = |wanted: &str| offered.iter().find(|m| m.eq_ignore_ascii_case(wanted));
    for wanted in ["text/uri-list", "x-special/gnome-copied-files"] {
        if let Some(m) = find(wanted) {
            return Some((m.clone(), PastedKind::UriList));
        }
    }
    // Text before an image: a spreadsheet offers its cells as both.
    choose_text_mime(offered)
        .map(|m| (m, PastedKind::Text))
        .or_else(|| {
            IMAGE_TYPES
                .iter()
                .find_map(|(mime, ext)| find(mime).map(|m| (m.clone(), PastedKind::Image(ext))))
        })
}

/// The image types taken, best first. Agents read all of them.
const IMAGE_TYPES: [(&str, &str); 4] = [
    ("image/png", "png"),
    ("image/jpeg", "jpg"),
    ("image/webp", "webp"),
    ("image/gif", "gif"),
];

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
        let text = || String::from_utf8_lossy(bytes).into_owned();
        match kind {
            PastedKind::Text => Self::Text(text()),
            PastedKind::UriList => Self::UriList(text()),
            PastedKind::Image(ext) => Self::Image(PastedImage {
                ext,
                bytes: bytes.to_vec(),
            }),
        }
    }

    /// The text to paste: text as it is, a URI list as its entries separated by spaces, files
    /// as their paths and other URIs unchanged. An image has none.
    pub fn into_text(self) -> PasteText {
        match self {
            Self::Text(text) => PasteText {
                text,
                local_files: false,
            },
            Self::Image(_) => PasteText {
                text: String::new(),
                local_files: false,
            },
            Self::UriList(list) => {
                let words = uri_words(&list);
                PasteText {
                    text: join_words(&words),
                    local_files: words.iter().any(|w| matches!(w, PastedWord::File(_))),
                }
            }
        }
    }
}

/// Whether `list` names at least one local `file:` URI.
pub(crate) fn has_local_files(list: &str) -> bool {
    list.lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#') && has_scheme(line))
        .any(|uri| file_uri_path(uri).is_some())
}

/// The entries of a URI list.
pub(crate) fn uri_words(list: &str) -> Vec<PastedWord> {
    list.lines()
        .map(str::trim)
        // Comments, and whatever is not a URI (GNOME's leading `copy`).
        .filter(|line| !line.starts_with('#') && has_scheme(line))
        .map(|uri| match file_uri_path(uri) {
            Some(path) => PastedWord::File(path),
            None => PastedWord::Uri(uri.to_string()),
        })
        .collect()
}

/// `words` as text to paste, separated by spaces.
pub(crate) fn join_words(words: &[PastedWord]) -> String {
    let words: Vec<String> = words
        .iter()
        .map(|word| match word {
            PastedWord::File(path) => shell_word(path),
            PastedWord::Uri(uri) => uri.clone(),
        })
        .collect();
    words.join(" ")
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

/// `path` as one word of a shell's command line: a backslash before each special character, as
/// terminals write a dropped file, which agents recognise as a path. A path with control
/// characters uses ANSI-C `$'...'` quoting so no raw control bytes reach unbracketed paste or
/// `libghostty-vt`'s paste sanitizer.
pub(crate) fn shell_word(path: &str) -> String {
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
        // An image copied in a browser, and one no program here would know what to do with.
        assert_eq!(
            choose_mime(&offered(&["text/html", "image/webp", "image/png"])),
            Some(("image/png".to_string(), PastedKind::Image("png")))
        );
        assert_eq!(choose_mime(&offered(&["image/x-xcf"])), None);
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
        // Latin-1, which no path in the text could name.
        let latin1 = pasted("file:///a/caf%E9.txt");
        assert_eq!(latin1.text, "file:///a/caf%E9.txt");
        assert!(!latin1.local_files);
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
