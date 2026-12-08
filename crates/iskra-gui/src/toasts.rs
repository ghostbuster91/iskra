//! The toasts shown so far, kept so one that has gone from the screen can still be read.
//!
//! A toast lives for a few seconds, shows at most a line of its body, and is replaced by the
//! next one. [`ToastLog`] keeps the full text of the latest ones for the history picker.

use std::collections::VecDeque;
use std::time::Instant;

/// How many toasts are kept; the oldest is dropped first.
pub const TOAST_LOG_MAX: usize = 100;

/// One toast as it was shown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToastEntry {
    pub title: String,
    pub body: String,
    /// When it was shown (the last time, for a toast repeated in a row).
    pub at: Instant,
}

impl ToastEntry {
    /// The whole toast as text, the way it is copied to the clipboard.
    pub fn text(&self) -> String {
        match (self.title.is_empty(), self.body.is_empty()) {
            (false, false) => format!("{}: {}", self.title, self.body),
            (false, true) => self.title.clone(),
            (true, _) => self.body.clone(),
        }
    }

    /// The toast on one line, for a picker row.
    pub fn one_line(&self) -> String {
        self.text().split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// How long ago it was shown, e.g. `now`, `42s ago`, `5m ago`.
    pub fn age_label(&self, now: Instant) -> String {
        let secs = now.saturating_duration_since(self.at).as_secs();
        match secs {
            0..=4 => "now".to_string(),
            5..=59 => format!("{secs}s ago"),
            60..=3599 => format!("{}m ago", secs / 60),
            3600..=86_399 => format!("{}h ago", secs / 3600),
            _ => format!("{}d ago", secs / 86_400),
        }
    }
}

/// The latest [`TOAST_LOG_MAX`] toasts.
#[derive(Debug, Default)]
pub struct ToastLog {
    entries: VecDeque<ToastEntry>,
}

impl ToastLog {
    /// Record a toast shown at `now`. The same toast shown again right after itself (a config
    /// error on every save, say) only moves the entry's time.
    pub fn record(&mut self, title: &str, body: &str, now: Instant) {
        if title.is_empty() && body.is_empty() {
            return;
        }
        if let Some(last) = self.entries.back_mut()
            && last.title == title
            && last.body == body
        {
            last.at = now;
            return;
        }
        if self.entries.len() == TOAST_LOG_MAX {
            self.entries.pop_front();
        }
        self.entries.push_back(ToastEntry {
            title: title.to_string(),
            body: body.to_string(),
            at: now,
        });
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The toasts, newest first.
    pub fn newest_first(&self) -> impl Iterator<Item = &ToastEntry> {
        self.entries.iter().rev()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn texts(log: &ToastLog) -> Vec<String> {
        log.newest_first().map(ToastEntry::text).collect()
    }

    #[test]
    fn toasts_are_listed_newest_first_with_their_full_text() {
        let t0 = Instant::now();
        let mut log = ToastLog::default();
        assert!(log.is_empty());
        log.record("Config error", "line 3:\n  expected `=`", t0);
        log.record("", "build finished", t0);
        log.record("Copied", "", t0);
        log.record("", "", t0);
        assert_eq!(
            texts(&log),
            vec![
                "Copied",
                "build finished",
                "Config error: line 3:\n  expected `=`"
            ]
        );
        let oldest = log.newest_first().last().expect("three entries");
        assert_eq!(oldest.one_line(), "Config error: line 3: expected `=`");
    }

    #[test]
    fn a_toast_repeated_in_a_row_is_kept_once_with_its_latest_time() {
        let t0 = Instant::now();
        let later = t0 + Duration::from_secs(90);
        let mut log = ToastLog::default();
        log.record("Config error", "bad key", t0);
        log.record("Config error", "bad key", later);
        assert_eq!(texts(&log), vec!["Config error: bad key"]);
        let entry = log.newest_first().next().expect("one entry");
        assert_eq!(entry.age_label(later), "now");

        log.record("Font", "12.0pt", later);
        log.record("Config error", "bad key", later);
        assert_eq!(log.newest_first().count(), 3, "only repeats in a row merge");
    }

    #[test]
    fn the_oldest_toast_is_dropped_once_the_log_is_full() {
        let t0 = Instant::now();
        let mut log = ToastLog::default();
        for i in 0..TOAST_LOG_MAX + 5 {
            log.record("n", &i.to_string(), t0);
        }
        assert_eq!(log.newest_first().count(), TOAST_LOG_MAX);
        let newest = log.newest_first().next().map(|e| e.body.clone());
        assert_eq!(newest, Some((TOAST_LOG_MAX + 4).to_string()));
        let oldest = log.newest_first().last().map(|e| e.body.clone());
        assert_eq!(oldest.as_deref(), Some("5"));
    }

    #[test]
    fn ages_read_in_the_largest_whole_unit() {
        let t0 = Instant::now();
        let mut log = ToastLog::default();
        log.record("t", "b", t0);
        let entry = log.newest_first().next().expect("one entry");
        let age = |secs: u64| entry.age_label(t0 + Duration::from_secs(secs));
        assert_eq!(age(0), "now");
        assert_eq!(age(42), "42s ago");
        assert_eq!(age(125), "2m ago");
        assert_eq!(age(2 * 3600 + 10), "2h ago");
        assert_eq!(age(3 * 86_400), "3d ago");
    }
}
