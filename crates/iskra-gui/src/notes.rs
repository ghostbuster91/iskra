//! Notes on agent replies: quote part of a pane's text in copy mode (`c`), write a note on it,
//! and send every note back to the agent in one paste (`C`). iskra's take on rex-annotate.

/// One note: the quoted text and what the user wrote about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyNote {
    /// Stable for the note's life, so a send or a review drops exactly the notes it showed, even
    /// when the list changed in between.
    pub id: u64,
    pub quote: String,
    pub note: String,
}

/// Typed shorthands for the common verdicts, so a note is one key and Enter.
pub const VERDICT_HINT: &str = "y yes · n no · ? explain this to me · ~ not sure — or type a note";

/// The note to store for what the user typed: a shorthand expands to its verdict, anything else
/// is kept as written. `None` when there is nothing to keep.
pub fn expand_verdict(input: &str) -> Option<String> {
    let input = input.trim();
    let note = match input {
        "" => return None,
        "y" => "yes",
        "n" => "no",
        "?" => "explain this to me",
        "~" => "not sure",
        other => other,
    };
    Some(note.to_string())
}

/// Selected terminal text as a quote: cell padding stripped from each line, blank lines removed
/// from both ends.
pub fn clean_quote(text: &str) -> String {
    let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    let first = lines.iter().position(|l| !l.trim().is_empty());
    let last = lines.iter().rposition(|l| !l.trim().is_empty());
    match (first, last) {
        (Some(a), Some(b)) => lines[a..=b].join("\n"),
        _ => String::new(),
    }
}

/// The body sent after the `Notes on your reply:` header. It opens with a blank line so the list
/// reads apart from the header, then numbers each note, quoting the text with `> `.
pub fn format_notes(notes: &[ReplyNote]) -> String {
    let mut out = String::new();
    for (i, n) in notes.iter().enumerate() {
        out.push('\n');
        let num = format!("{}. ", i + 1);
        let indent = " ".repeat(num.len());
        for (j, line) in n.quote.lines().enumerate() {
            out.push_str(if j == 0 { &num } else { &indent });
            out.push_str("> ");
            out.push_str(line);
            out.push('\n');
        }
        for line in n.note.lines() {
            out.push_str(&indent);
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// A one-line preview of a quote for titles and pickers.
pub fn preview(quote: &str, max_chars: usize) -> String {
    let first = quote.lines().next().unwrap_or("").trim();
    let more = quote.lines().nth(1).is_some();
    let mut out: String = first.chars().take(max_chars).collect();
    if more || first.chars().count() > max_chars {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(quote: &str, note: &str) -> ReplyNote {
        ReplyNote {
            id: 0,
            quote: quote.to_string(),
            note: note.to_string(),
        }
    }

    #[test]
    fn shorthands_expand_and_free_text_is_kept() {
        assert_eq!(expand_verdict(" y ").as_deref(), Some("yes"));
        assert_eq!(expand_verdict("n").as_deref(), Some("no"));
        assert_eq!(expand_verdict("?").as_deref(), Some("explain this to me"));
        assert_eq!(expand_verdict("~").as_deref(), Some("not sure"));
        assert_eq!(
            expand_verdict("yes, but keep the old name").as_deref(),
            Some("yes, but keep the old name")
        );
        assert_eq!(expand_verdict("   "), None);
    }

    #[test]
    fn quotes_drop_cell_padding_and_blank_edges() {
        assert_eq!(
            clean_quote("\n  first line    \nsecond   \n\n"),
            "  first line\nsecond"
        );
        assert_eq!(clean_quote(" \n \n"), "");
    }

    #[test]
    fn notes_are_numbered_with_quoted_lines_and_indented_notes() {
        let body = format_notes(&[
            note("Rename foo to bar?", "yes"),
            note("Step one\nStep two", "skip step two\nit is done"),
        ]);
        assert_eq!(
            body,
            "\n1. > Rename foo to bar?\n   yes\n\n2. > Step one\n   > Step two\n   skip step two\n   it is done\n"
        );
    }

    #[test]
    fn previews_cut_long_and_multi_line_quotes() {
        assert_eq!(preview("short", 10), "short");
        assert_eq!(preview("a long line here", 6), "a long…");
        assert_eq!(preview("one\ntwo", 10), "one…");
    }
}
