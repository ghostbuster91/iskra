//! The agent-facing `iskra` skill.
//!
//! The source of truth is `contrib/claude-plugin/skills/iskra/SKILL.md`, which the Claude Code
//! plugin ships as-is. It is embedded here so `iskra skill print` can hand the same text to agents
//! without the plugin (e.g. pasted into a Codex `AGENTS.md`). The tests below keep it in sync with
//! the CLI: every `iskra <verb>` it shows must exist, with only flags that verb accepts.

use std::io::Write;

/// The skill, byte for byte as the plugin ships it.
pub(crate) const SKILL: &str = include_str!("../../../contrib/claude-plugin/skills/iskra/SKILL.md");

/// `iskra skill <subcommand>`.
pub(crate) fn run(args: &[String]) -> Result<(), String> {
    match args.first().map(String::as_str) {
        Some("print") => {
            // Ignore write errors so `iskra skill print | head` exits quietly on a closed pipe.
            let _ = std::io::stdout().lock().write_all(SKILL.as_bytes());
            Ok(())
        }
        _ => Err("usage: iskra skill print".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::SKILL;
    use crate::USAGE;
    use crate::inbox::MAIL_USAGE;
    use crate::pane::PANE_USAGE;
    use crate::wt::WT_USAGE;

    /// An `iskra` command line found in the skill: the verb path (`["wt", "add"]`) and its flags.
    #[derive(Debug)]
    struct Invocation {
        path: Vec<String>,
        flags: Vec<String>,
    }

    /// One documented command: its verb path and the full usage text for it.
    struct UsageEntry {
        path: Vec<String>,
        text: String,
    }

    /// Verbs whose first argument is a subcommand that has its own usage line.
    const NESTED: &[&str] = &["wt", "daemons", "mail", "pane"];

    fn is_word(s: &str) -> bool {
        s.starts_with(|c: char| c.is_ascii_lowercase())
            && s.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
    }

    /// Text that is code in a markdown document: fenced-block lines and inline code spans.
    fn code_segments(md: &str) -> Vec<&str> {
        let mut out = Vec::new();
        let mut fenced = false;
        for line in md.lines() {
            if line.trim_start().starts_with("```") {
                fenced = !fenced;
            } else if fenced {
                // Drop a trailing shell comment.
                out.push(line.split(" #").next().unwrap_or(line));
            } else {
                out.extend(line.split('`').skip(1).step_by(2));
            }
        }
        out
    }

    /// Remove quoted strings so text inside them is not mistaken for flags or commands.
    fn strip_quotes(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let mut quote = None;
        for c in s.chars() {
            match quote {
                Some(q) if c == q => quote = None,
                Some(_) => {}
                None if c == '"' || c == '\'' => quote = Some(c),
                None => out.push(c),
            }
        }
        out
    }

    /// Every `iskra ...` command in a code segment, split at shell pipes and separators.
    fn invocations(segment: &str) -> Vec<Invocation> {
        let unquoted = strip_quotes(segment);
        unquoted
            .split(['|', ';', '&', '(', ')'])
            .flat_map(|cmd| {
                let tokens: Vec<&str> = cmd.split_whitespace().collect();
                tokens
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| **t == "iskra")
                    .filter_map(|(i, _)| {
                        let rest = &tokens[i + 1..];
                        let verb = *rest.first().filter(|v| is_word(v))?;
                        let mut path = vec![verb.to_string()];
                        if NESTED.contains(&verb)
                            && let Some(sub) = rest.get(1).filter(|s| is_word(s))
                        {
                            path.push(sub.to_string());
                        }
                        let flags = rest
                            .iter()
                            .skip(path.len())
                            // Stop at the next command, or at `--` before a child command line.
                            .take_while(|t| **t != "iskra" && **t != "--")
                            .filter(|t| t.starts_with('-') && t.len() > 1)
                            .map(|t| t.split('=').next().unwrap_or("").to_string())
                            .collect();
                        Some(Invocation { path, flags })
                    })
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// Parse usage text into entries. Lines that don't start with `iskra` continue the previous one.
    fn usage_entries(usage: &str) -> Vec<UsageEntry> {
        let mut entries: Vec<UsageEntry> = Vec::new();
        for line in usage.lines().map(str::trim) {
            match line.strip_prefix("iskra ") {
                Some(rest) => {
                    let words: Vec<&str> = rest.split_whitespace().collect();
                    let depth = if words.first().is_some_and(|w| NESTED.contains(w)) {
                        2
                    } else {
                        1
                    };
                    entries.push(UsageEntry {
                        path: words.iter().take(depth).map(|w| w.to_string()).collect(),
                        text: line.to_string(),
                    });
                }
                None => {
                    if let Some(last) = entries.last_mut()
                        && line.starts_with('[')
                    {
                        last.text.push(' ');
                        last.text.push_str(line);
                    }
                }
            }
        }
        entries
    }

    /// Whether `flag` appears in `text` as a whole flag (not inside a longer one).
    fn mentions_flag(text: &str, flag: &str) -> bool {
        let is_flag_char = |c: char| c.is_ascii_alphanumeric() || c == '-';
        text.match_indices(flag).any(|(at, _)| {
            let before = text[..at].chars().next_back();
            let after = text[at + flag.len()..].chars().next();
            !before.is_some_and(is_flag_char) && !after.is_some_and(is_flag_char)
        })
    }

    /// Problems with the `iskra` commands in `md`, checked against `entries`.
    fn drift(md: &str, entries: &[UsageEntry]) -> Vec<String> {
        code_segments(md)
            .into_iter()
            .flat_map(invocations)
            .flat_map(|inv| {
                let matching: Vec<&UsageEntry> = entries
                    .iter()
                    .filter(|e| e.path.starts_with(&inv.path))
                    .collect();
                let cmd = format!("iskra {}", inv.path.join(" "));
                if matching.is_empty() {
                    return vec![format!("`{cmd}` is not a documented command")];
                }
                inv.flags
                    .iter()
                    .filter(|f| !matching.iter().any(|e| mentions_flag(&e.text, f)))
                    .map(|f| format!("`{cmd}` does not take `{f}`"))
                    .collect()
            })
            .collect()
    }

    fn all_entries() -> Vec<UsageEntry> {
        let mut entries = usage_entries(USAGE);
        entries.extend(usage_entries(WT_USAGE));
        entries.extend(usage_entries(MAIL_USAGE));
        entries.extend(usage_entries(PANE_USAGE));
        entries
    }

    #[test]
    fn skill_commands_match_cli_usage() {
        let problems = drift(SKILL, &all_entries());
        assert!(
            problems.is_empty(),
            "SKILL.md is out of sync with the CLI usage:\n  {}",
            problems.join("\n  ")
        );
    }

    /// The `/iskra:supervise` skill drives the worker through the same CLI.
    const SUPERVISE: &str =
        include_str!("../../../contrib/claude-plugin/skills/supervise/SKILL.md");

    #[test]
    fn supervise_skill_commands_match_cli_usage() {
        let problems = drift(SUPERVISE, &all_entries());
        assert!(
            problems.is_empty(),
            "skills/supervise/SKILL.md is out of sync with the CLI usage:\n  {}",
            problems.join("\n  ")
        );
        assert!(SUPERVISE.starts_with("---\nname: supervise\ndescription: "));
    }

    /// The `/iskra:merge` skill leaves the merge itself to `iskra wt merge`.
    const MERGE: &str = include_str!("../../../contrib/claude-plugin/skills/merge/SKILL.md");

    #[test]
    fn merge_skill_commands_match_cli_usage() {
        let problems = drift(MERGE, &all_entries());
        assert!(
            problems.is_empty(),
            "skills/merge/SKILL.md is out of sync with the CLI usage:\n  {}",
            problems.join("\n  ")
        );
        assert!(MERGE.starts_with("---\nname: merge\ndescription: "));
    }

    #[test]
    fn skill_shows_enough_commands_to_be_checked() {
        let count: usize = code_segments(SKILL)
            .into_iter()
            .map(|s| invocations(s).len())
            .sum();
        assert!(count >= 30, "only {count} iskra commands found in SKILL.md");
    }

    #[test]
    fn skill_frontmatter_names_the_skill() {
        assert!(SKILL.starts_with("---\nname: iskra\ndescription: "));
    }

    #[test]
    fn drift_catches_unknown_verbs_and_flags() {
        let md = "Run `iskra frobnicate`.\n\n```bash\n\
                  iskra send 42 --enter --bogus # --ignored\n\
                  iskra wt add x --headless --nope\n\
                  echo '--quoted' | iskra pick --multi \"--in-quotes\"\n\
                  ```\n";
        assert_eq!(
            drift(md, &all_entries()),
            [
                "`iskra frobnicate` is not a documented command",
                "`iskra send` does not take `--bogus`",
                "`iskra wt add` does not take `--nope`",
            ]
        );
    }

    const ZSH_COMPLETION: &str = include_str!("../../../contrib/shell/site-functions/_iskra");

    /// The lines of the zsh array `name=( ... )` in the completion function.
    fn zsh_array(name: &str) -> &'static str {
        ZSH_COMPLETION
            .split_once(&format!("local -a {name}=(\n"))
            .and_then(|(_, rest)| rest.split_once("\n      )"))
            .map(|(body, _)| body)
            .unwrap_or_else(|| panic!("no `{name}` array in _iskra"))
    }

    #[test]
    fn zsh_completion_offers_every_documented_command() {
        let documented = |usage, depth: usize| -> BTreeSet<String> {
            usage_entries(usage)
                .into_iter()
                .filter_map(|e| e.path.get(depth).cloned())
                .filter(|v| is_word(v))
                .collect()
        };
        let verbs: BTreeSet<String> = zsh_array("verbs")
            .split_whitespace()
            .map(str::to_string)
            .collect();
        assert_eq!(verbs, documented(USAGE, 0));

        let subcommands = |name| -> BTreeSet<String> {
            zsh_array(name)
                .lines()
                .filter_map(|l| l.trim().trim_start_matches(['\'', '"']).split_once(':'))
                .map(|(name, _)| name.to_string())
                .collect()
        };
        assert_eq!(subcommands("subcommands"), documented(WT_USAGE, 1));
        assert_eq!(subcommands("pane_subcommands"), documented(PANE_USAGE, 1));

        let daemons: BTreeSet<String> = usage_entries(USAGE)
            .into_iter()
            .filter(|e| e.path.first().is_some_and(|v| v == "daemons"))
            .filter_map(|e| e.path.get(1).cloned())
            .filter(|v| is_word(v))
            .collect();
        assert_eq!(subcommands("daemons_subcommands"), daemons);
    }

    #[test]
    fn short_flags_do_not_match_inside_long_ones() {
        assert!(mentions_flag("[--no-hooks] [-n LINES]", "-n"));
        assert!(!mentions_flag("[--no-hooks]", "-n"));
        assert!(mentions_flag("[--fork[=PANE]]", "--fork"));
        assert!(!mentions_flag("[--forked]", "--fork"));
    }

    #[test]
    fn usage_entries_join_continuation_lines() {
        let entries = usage_entries(WT_USAGE);
        let add = entries
            .iter()
            .find(|e| e.path == ["wt", "add"])
            .expect("wt add entry");
        assert!(mentions_flag(&add.text, "--headless"));
    }
}
