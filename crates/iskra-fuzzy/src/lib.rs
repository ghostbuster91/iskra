//! The fuzzy matcher of the command palette and of the history of shell commands (ADR-0038), so
//! that both rank alike. No dependencies.

// Linked by the daemon, where a panic ends every session (ADR-0017).
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable
)]

/// What the user typed: words that all have to match, in any order. The letters of a word can have
/// others between them, but not those of a word written `'so`.
#[derive(Debug, Clone)]
pub struct Pattern(Vec<Word>);

#[derive(Debug, Clone)]
struct Word {
    /// In lower case, and never empty.
    chars: Vec<char>,
    exact: bool,
}

impl Pattern {
    pub fn new(typed: &str) -> Self {
        let words = typed.split_whitespace().map(|word| {
            let (chars, exact) = match word.strip_prefix('\'') {
                Some(rest) if !rest.is_empty() => (rest, true),
                _ => (word, false),
            };
            Word {
                chars: lowercase(chars),
                exact,
            }
        });
        Self(words.collect())
    }

    /// Whether nothing was typed, which matches everything.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// How well `label` matches, or `None`. Letters that are together or start a word count for
    /// more. A word that is only in `detail` matches too, for less.
    pub fn score(&self, label: &str, detail: Option<&str>) -> Option<i32> {
        if self.is_empty() {
            return Some(0);
        }
        let label = lowercase(label);
        let mut with_detail: Option<Vec<char>> = None;
        let mut total = 0;
        for word in &self.0 {
            total += match (word.score(&label), detail) {
                (Some(score), _) => score + 20,
                (None, Some(detail)) => word.score(with_detail.get_or_insert_with(|| {
                    let mut both = label.clone();
                    both.push(' ');
                    both.extend(lowercase(detail));
                    both
                }))?,
                (None, None) => return None,
            };
        }
        // Of two that match equally well, the shorter one.
        Some(total - (label.len() as i32).min(60) / 3)
    }
}

fn lowercase(text: &str) -> Vec<char> {
    text.chars().map(|c| c.to_ascii_lowercase()).collect()
}

impl Word {
    fn score(&self, text: &[char]) -> Option<i32> {
        let first = self.chars.first()?;
        // The earliest first letter may belong to another word ("new" in "Agent: New …"), so try
        // each.
        (0..text.len())
            .filter(|&start| text[start] == *first)
            .filter(|&start| !self.exact || text[start..].starts_with(&self.chars))
            .filter_map(|start| score_from(&self.chars, text, start))
            .max()
    }
}

/// How many other letters there can be between those of a word, for each of its own. In a text that
/// is long enough, any letters come one after the other somewhere.
const MAX_BETWEEN: usize = 10;

/// Score `word`, its letters taken as early as they come from `start` on.
fn score_from(word: &[char], text: &[char], start: usize) -> Option<i32> {
    let mut score = 0;
    let mut left = word.iter().peekable();
    let mut last = start;
    for (i, c) in text.iter().enumerate().skip(start) {
        if left.next_if_eq(&c).is_none() {
            continue;
        }
        score += 10;
        if i == 0 {
            score += 35;
        } else if matches!(text[i - 1], ' ' | ':' | '/' | '-' | '_' | '.' | '(' | '[') {
            score += 28;
        }
        if i > start && last == i - 1 {
            score += 22;
        }
        last = i;
        if left.peek().is_none() {
            break;
        }
    }
    if left.peek().is_some() {
        return None;
    }
    let between = last + 1 - start - word.len();
    if between > MAX_BETWEEN * word.len() {
        return None;
    }
    if between == 0 {
        score += 45;
    }
    Some(score - (start as i32).min(25) - (between as i32 * 2).min(40))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn score(typed: &str, label: &str) -> Option<i32> {
        Pattern::new(typed).score(label, None)
    }

    #[test]
    fn letters_together_and_at_the_start_of_words_rank_higher() {
        for (typed, better, worse) in [
            // A whole word beats letters scattered from an earlier word into the next ones.
            (
                "new worktree",
                "Agent: New Worktree…",
                "Agent: Merge Worktree",
            ),
            (
                "split h",
                "Pane: Split Horizontal (Left / Right)",
                "Some place in the hall",
            ),
            ("gco main", "git checkout main", "go run ./cmd/main.go"),
            ("test", "cargo test", "cargo test --workspace"),
        ] {
            let (b, w) = (score(typed, better), score(typed, worse));
            assert!(b > w && w.is_some(), "{typed}: {b:?} {w:?}");
        }
    }

    #[test]
    fn every_word_has_to_match_and_a_quoted_one_as_it_is() {
        for (typed, label, want) in [
            ("main gco", "git checkout main", true),
            ("gco dev", "git checkout main", false),
            ("'gco", "git checkout main", false),
            ("'CHECK 'main", "git checkout main", true),
            ("'", "it's", true),
            ("'", "its", false),
            ("  ", "anything", true),
            ("ż", "zażółć", true),
            ("dcu", "docker compose -p site up", true),
            (
                "zq",
                "curl -H 'Accept: gzip' https://example.org/search?q=1",
                false,
            ),
        ] {
            assert_eq!(score(typed, label).is_some(), want, "{typed:?} {label:?}");
        }
        let found = |detail| Pattern::new("search ctrl+f").score("Search: Scrollback", detail);
        assert!(found(Some("Ctrl+F")).is_some());
        assert!(found(None).is_none());
    }
}
