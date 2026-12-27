//! Reading a command's arguments. Every command goes through [`Args`], so a flag or an extra
//! word it does not know stops it instead of being skipped.

use std::path::{Path, PathBuf};
use std::str::FromStr;

use crate::fail;

/// The arguments of one command, read from left to right.
pub(crate) struct Args<'a> {
    /// The command as typed after `iskra`, for messages.
    command: String,
    rest: std::slice::Iter<'a, String>,
}

impl<'a> Args<'a> {
    /// `args` starts with the command's name.
    pub fn new(args: &'a [String]) -> Self {
        Self::after(args, 1)
    }

    /// For a command whose name is the first `words` of `args` (`config init`).
    pub fn after(args: &'a [String], words: usize) -> Self {
        let (command, rest) = args.split_at(words.min(args.len()));
        Self {
            command: command.join(" "),
            rest: rest.iter(),
        }
    }

    pub fn next(&mut self) -> Option<&'a str> {
        self.rest.next().map(String::as_str)
    }

    /// Everything not read yet: the command after `--`.
    pub fn rest(&mut self) -> Vec<String> {
        self.rest.by_ref().cloned().collect()
    }

    /// The value of `flag`, which was just read.
    pub fn value(&mut self, flag: &str) -> String {
        self.next()
            .map(str::to_string)
            .unwrap_or_else(|| fail(format!("missing value after {flag}")))
    }

    /// The value of `flag` as a `T`; `what` names it in the message ("tab id").
    pub fn parsed<T: FromStr>(&mut self, flag: &str, what: &str) -> T {
        let raw = self.value(flag);
        raw.parse()
            .unwrap_or_else(|_| fail(format!("invalid {what} `{raw}` after {flag}")))
    }

    /// The directory given to `flag`, see [`absolute_dir`].
    pub fn dir(&mut self, flag: &str) -> String {
        let raw = self.value(flag);
        absolute_dir(&raw).unwrap_or_else(|e| fail(format!("{flag}: {e}")))
    }

    /// Stop because the command does not take `arg`.
    pub fn reject(&self, arg: &str) -> ! {
        fail(format!(
            "unknown argument `{arg}` for `iskra {}`",
            self.command
        ))
    }

    /// For a command that takes no flags: its first `N` words. A `--` before a word that starts
    /// with `-` lets it through.
    pub fn words<const N: usize>(mut self) -> [Option<&'a str>; N] {
        let mut words = [None; N];
        let mut found = 0;
        let mut flags = true;
        while let Some(arg) = self.next() {
            if flags && arg == "--" {
                flags = false;
                continue;
            }
            if found == N || (flags && is_flag(arg)) {
                self.reject(arg);
            }
            words[found] = Some(arg);
            found += 1;
        }
        words
    }

    /// For a command that takes nothing but `--json`: whether it was given.
    pub fn json_only(mut self) -> bool {
        let mut json = false;
        while let Some(arg) = self.next() {
            match arg {
                "--json" => json = true,
                other => self.reject(other),
            }
        }
        json
    }
}

/// `-x` and `--long`, but not a negative number.
fn is_flag(arg: &str) -> bool {
    arg.starts_with('-') && arg.parse::<f64>().is_err()
}

/// A directory named on the command line, relative to where the command runs. The daemon has a
/// working directory of its own, so it is never sent a relative one. A leading `~` or `$VAR` the
/// shell left alone is expanded; a `$` further on may be part of the name.
pub(crate) fn absolute_dir(raw: &str) -> Result<String, String> {
    let path = if raw.starts_with(['~', '$']) {
        let env = |k: &str| std::env::var(k).ok();
        PathBuf::from(iskra_config::agents::expand_path(raw, &env)?)
    } else {
        PathBuf::from(raw)
    };
    let path = if path.is_absolute() {
        path
    } else {
        current_dir()?.join(path)
    };
    Ok(path.to_string_lossy().into_owned())
}

pub(crate) fn current_dir() -> Result<PathBuf, String> {
    std::env::current_dir().map_err(|e| format!("cannot determine the current directory: {e}"))
}

/// [`absolute_dir`] with symlinks resolved when it exists.
pub(crate) fn canonical_dir(raw: &str) -> Result<String, String> {
    let dir = absolute_dir(raw)?;
    Ok(std::fs::canonicalize(Path::new(&dir))
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or(dir))
}

/// Commands with a longer help of their own.
const OWN_HELP: [&str; 11] = [
    "wt",
    "worktree",
    "projects",
    "ask-human",
    "inbox",
    "mail",
    "pane",
    "open",
    "editor",
    "do",
    "theme",
];

/// What `iskra <command> --help` prints: the command's lines in `usage`. `None` when that is not
/// what was typed.
pub(crate) fn command_help(args: &[String], usage: &str) -> Option<String> {
    let command = args.first()?.as_str();
    let asked = match args.get(1)?.as_str() {
        "--help" => true,
        // As in tmux, a horizontal split.
        "-h" => command != "split",
        _ => false,
    };
    if !asked || OWN_HELP.contains(&command) {
        return None;
    }
    let lines: Vec<&str> = usage
        .lines()
        .map(str::trim)
        .filter(|l| {
            let mut words = l.split_whitespace();
            words.next() == Some("iskra") && words.next() == Some(command)
        })
        .collect();
    (!lines.is_empty()).then(|| format!("Usage:\n  {}", lines.join("\n  ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| w.to_string()).collect()
    }

    #[test]
    fn help_is_asked_for_after_the_command_and_not_by_a_flag_that_means_something_else() {
        let help = |words: &[&str]| command_help(&argv(words), crate::USAGE);
        let close_popup = help(&["close-popup", "--help"]).unwrap();
        assert!(close_popup.contains("iskra close-popup"), "{close_popup}");
        assert_eq!(close_popup.lines().count(), 2, "{close_popup}");
        assert!(help(&["attach", "-h"]).is_some());
        assert!(help(&["split", "--help"]).is_some());

        for command in ["fork", "review", "handoff"] {
            let text = help(&[command, "-h"]).expect("its help");
            assert!(text.contains("--right|--down|--tab|--popup"), "{text}");
        }

        assert_eq!(help(&["split", "-h"]), None);
        assert_eq!(help(&["attach", "work"]), None);
        assert_eq!(help(&["popup", "--", "man", "--help"]), None);
        assert_eq!(help(&["no-such-command", "--help"]), None);
        // It prints its own.
        assert_eq!(help(&["wt", "--help"]), None);
    }

    #[test]
    fn a_negative_number_and_what_follows_a_double_dash_are_words() {
        let args = argv(&["resize", "left", "-0.05"]);
        assert_eq!(Args::new(&args).words(), [Some("left"), Some("-0.05")]);
        let args = argv(&["kill-session", "--", "--help"]);
        assert_eq!(Args::new(&args).words(), [Some("--help")]);
        let args = argv(&["config", "validate"]);
        assert_eq!(Args::after(&args, 2).words(), [None]);
    }
}
