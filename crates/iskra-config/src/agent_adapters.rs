//! Agent adapters (Slice 8A): how to fork, prompt, review or resume with a given coding agent's own
//! CLI.
//!
//! iskra never hard-codes agent behavior in the daemon (ADR-0011). The CLI looks up the adapter
//! for a pane's agent `app` (the OSC 7501 / `iskra set-agent-session` vocabulary) and runs the
//! resulting argv. Built-in defaults cover Claude Code, Codex and Pi; `[agents.adapters.<app>]`
//! overrides any field or adds a new agent:
//!
//! ```toml
//! [agents.adapters.claude-code]
//! fork = ["claude", "--resume", "{id}", "--fork-session", "{prompt?}"]
//! ```
//!
//! Placeholders are substituted per argv element, never through a shell: `{id}` (the agent's
//! session id) and `{prompt}` anywhere inside an element, and an element that is exactly
//! `{prompt?}` is the prompt when there is one and is dropped otherwise.

use std::collections::BTreeMap;

use crate::toml;

/// One agent's command templates. `None` means the agent can't do that action.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AgentAdapter {
    /// Executable checked on `$PATH` when picking a reviewer or handoff target.
    pub bin: String,
    /// Start a forked copy of session `{id}` (optionally with a first prompt).
    pub fork: Option<Vec<String>>,
    /// Start a fresh session with `{prompt}` as the first message.
    pub prompt: Option<Vec<String>>,
    /// Start a fresh, read-only (as far as the agent can enforce it) review session.
    pub review: Option<Vec<String>>,
    /// Go on with session `{id}`, after a restart of the daemon (ADR-0037). Empty: the user does
    /// not want that.
    pub resume: Option<Vec<String>>,
}

/// `[agents.adapters.<app>]` as written: every field optional, merged over the built-in.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AgentAdapterOverride {
    pub bin: Option<String>,
    pub fork: Option<Vec<String>>,
    pub prompt: Option<Vec<String>>,
    pub review: Option<Vec<String>>,
    pub resume: Option<Vec<String>>,
}

fn argv(parts: &[&str]) -> Option<Vec<String>> {
    Some(parts.iter().map(|s| s.to_string()).collect())
}

/// Canonical app name: the status-hook names (`claude-code`) plus the obvious binary aliases.
pub fn canonical_app(app: &str) -> &str {
    match app {
        "claude" => "claude-code",
        "qwen" => "qwen-code",
        "kilo-code" => "kilo",
        other => other,
    }
}

/// Built-in adapters, in reviewer/handoff preference order.
pub fn builtin_adapters() -> Vec<(&'static str, AgentAdapter)> {
    vec![
        (
            "claude-code",
            AgentAdapter {
                bin: "claude".to_string(),
                fork: argv(&["claude", "--resume", "{id}", "--fork-session", "{prompt?}"]),
                prompt: argv(&["claude", "{prompt}"]),
                review: argv(&["claude", "--permission-mode", "plan", "{prompt}"]),
                resume: argv(&["claude", "--resume", "{id}"]),
            },
        ),
        (
            "codex",
            AgentAdapter {
                bin: "codex".to_string(),
                fork: argv(&["codex", "fork", "{id}", "{prompt?}"]),
                prompt: argv(&["codex", "{prompt}"]),
                review: argv(&["codex", "--sandbox", "read-only", "{prompt}"]),
                resume: None,
            },
        ),
        // Checked against Pi 1.12. `--fork` finds an id in every project and writes the copy into
        // the project it is started in, which a fork into a worktree needs. `--session` asks
        // before it takes a session of another project; `iskra resume` starts it in the session's
        // own directory, so it never does.
        //
        // Pi has no sandbox and no plan mode: `--tools` only leaves the tools out that write files,
        // those of extensions among them. `bash` stays, because a reviewer reads the change with
        // `git diff`, so nothing but its instructions keeps it from writing through that.
        (
            "pi",
            AgentAdapter {
                bin: "pi".to_string(),
                fork: argv(&["pi", "--fork", "{id}", "{prompt?}"]),
                prompt: argv(&["pi", "{prompt}"]),
                review: argv(&["pi", "--tools", "read,bash,grep,find,ls", "{prompt}"]),
                resume: argv(&["pi", "--session", "{id}"]),
            },
        ),
    ]
}

/// The adapter for `app` (built-in merged with its override, or an override-only agent).
pub fn resolve_adapter(
    app: &str,
    overrides: &BTreeMap<String, AgentAdapterOverride>,
) -> Option<AgentAdapter> {
    let app = canonical_app(app);
    let base = builtin_adapters()
        .into_iter()
        .find(|(name, _)| *name == app)
        .map(|(_, a)| a);
    let ov = overrides.get(app);
    let mut adapter = match (base, ov) {
        (None, None) => return None,
        (Some(a), _) => a,
        (None, Some(_)) => AgentAdapter {
            bin: app.to_string(),
            ..AgentAdapter::default()
        },
    };
    if let Some(ov) = ov {
        if let Some(bin) = &ov.bin {
            adapter.bin = bin.clone();
        }
        if ov.fork.is_some() {
            adapter.fork = ov.fork.clone();
        }
        if ov.prompt.is_some() {
            adapter.prompt = ov.prompt.clone();
        }
        if ov.review.is_some() {
            adapter.review = ov.review.clone();
        }
        if ov.resume.is_some() {
            adapter.resume = ov.resume.clone();
        }
    }
    Some(adapter)
}

/// Every known app name: built-ins in preference order, then override-only agents.
pub fn known_apps(overrides: &BTreeMap<String, AgentAdapterOverride>) -> Vec<String> {
    let mut out: Vec<String> = builtin_adapters()
        .into_iter()
        .map(|(n, _)| n.to_string())
        .collect();
    for name in overrides.keys() {
        if !out.iter().any(|n| n == name) {
            out.push(name.clone());
        }
    }
    out
}

/// Substitute `{id}`, `{prompt}` and `{prompt?}` in `template` (see module docs).
///
/// Substitutions happen in a single pass per element (no second-order expansion), `{id}` may not
/// start with `-`, and a standalone `{prompt}`/`{prompt?}` starting with `-` is preceded by `--`
/// so it cannot be parsed as a CLI flag.
pub fn expand_argv(
    template: &[String],
    id: Option<&str>,
    prompt: Option<&str>,
) -> Result<Vec<String>, String> {
    if let Some(id) = id
        && (id.is_empty() || id.starts_with('-'))
    {
        return Err(format!(
            "invalid session id `{id}`: must be non-empty and must not start with `-`"
        ));
    }
    let mut out = Vec::with_capacity(template.len() + 1);
    let mut saw_end_of_opts = false;
    for part in template {
        if part == "--" {
            saw_end_of_opts = true;
            out.push(part.clone());
            continue;
        }
        if part == "{prompt?}" {
            if let Some(p) = prompt {
                if p.starts_with('-') && !saw_end_of_opts {
                    out.push("--".to_string());
                    saw_end_of_opts = true;
                }
                out.push(p.to_string());
            }
            continue;
        }
        if part == "{prompt}" {
            let p = prompt.ok_or_else(|| format!("`{part}` needs a prompt"))?;
            if p.starts_with('-') && !saw_end_of_opts {
                out.push("--".to_string());
                saw_end_of_opts = true;
            }
            out.push(p.to_string());
            continue;
        }
        let expanded = replace_placeholders_once(part, id, prompt)?;
        if !part.starts_with('-') && expanded.starts_with('-') && !saw_end_of_opts {
            out.push("--".to_string());
            saw_end_of_opts = true;
        }
        out.push(expanded);
    }
    if out.first().is_none_or(|c| c.is_empty()) {
        return Err("adapter command is empty".to_string());
    }
    Ok(out)
}

fn replace_placeholders_once(
    part: &str,
    id: Option<&str>,
    prompt: Option<&str>,
) -> Result<String, String> {
    let mut out = String::with_capacity(part.len());
    let mut rest = part;
    while !rest.is_empty() {
        let next_id = rest.find("{id}");
        let next_prompt = rest.find("{prompt}");
        match (next_id, next_prompt) {
            (Some(i), Some(p)) if i <= p => {
                let id = id.ok_or_else(|| format!("`{part}` needs a session id"))?;
                out.push_str(&rest[..i]);
                out.push_str(id);
                rest = &rest[i + "{id}".len()..];
            }
            (Some(_), Some(p)) | (None, Some(p)) => {
                let pr = prompt.ok_or_else(|| format!("`{part}` needs a prompt"))?;
                out.push_str(&rest[..p]);
                out.push_str(pr);
                rest = &rest[p + "{prompt}".len()..];
            }
            (Some(i), None) => {
                let id = id.ok_or_else(|| format!("`{part}` needs a session id"))?;
                out.push_str(&rest[..i]);
                out.push_str(id);
                rest = &rest[i + "{id}".len()..];
            }
            (None, None) => {
                out.push_str(rest);
                break;
            }
        }
    }
    Ok(out)
}

fn parse_argv_value(v: &toml::Value) -> Option<Vec<String>> {
    let arr = v.as_array()?;
    arr.iter().map(|x| x.as_str().map(str::to_string)).collect()
}

pub(crate) fn parse_adapters_table(
    tbl: &toml::Table,
    out: &mut BTreeMap<String, AgentAdapterOverride>,
    warnings: &mut Vec<String>,
) {
    for (app, v) in tbl {
        let Some(fields) = v.as_table() else {
            warnings.push(format!("`agents.adapters.{app}` must be a table"));
            continue;
        };
        let mut ov = AgentAdapterOverride::default();
        for (k, fv) in fields {
            let key = format!("agents.adapters.{app}.{k}");
            match k.as_str() {
                "bin" => match fv.as_str() {
                    Some(s) if !s.trim().is_empty() => ov.bin = Some(s.to_string()),
                    _ => warnings.push(format!("`{key}` must be a non-empty string")),
                },
                "fork" | "prompt" | "review" => {
                    match parse_argv_value(fv).filter(|a| !a.is_empty()) {
                        Some(a) => match k.as_str() {
                            "fork" => ov.fork = Some(a),
                            "prompt" => ov.prompt = Some(a),
                            _ => ov.review = Some(a),
                        },
                        None => {
                            warnings.push(format!("`{key}` must be a non-empty array of strings"))
                        }
                    }
                }
                "resume" => match parse_argv_value(fv) {
                    Some(a) => ov.resume = Some(a),
                    None => warnings.push(format!("`{key}` must be an array of strings")),
                },
                _ => warnings.push(format!("unknown key `{key}`")),
            }
        }
        out.insert(canonical_app(app).to_string(), ov);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn expands_placeholders_per_element() {
        let t = s(&["claude", "--resume", "{id}", "--fork-session", "{prompt?}"]);
        assert_eq!(
            expand_argv(&t, Some("ab-1.c"), None).unwrap(),
            s(&["claude", "--resume", "ab-1.c", "--fork-session"])
        );
        assert_eq!(
            expand_argv(&t, Some("x"), Some("hi $(rm -rf ~) 'q'")).unwrap(),
            s(&[
                "claude",
                "--resume",
                "x",
                "--fork-session",
                "hi $(rm -rf ~) 'q'"
            ])
        );
        assert!(expand_argv(&t, None, None).is_err());
        let p = s(&["agy", "-i", "task: {prompt}"]);
        assert_eq!(
            expand_argv(&p, None, Some("go")).unwrap(),
            s(&["agy", "-i", "task: go"])
        );
        assert!(expand_argv(&p, None, None).is_err());
        assert!(expand_argv(&s(&["{prompt?}"]), None, None).is_err());

        // Leading `-` in `{id}` is rejected; leading `-` in standalone `{prompt}` inserts `--`.
        assert!(expand_argv(&t, Some("-flag"), None).is_err());
        assert_eq!(
            expand_argv(&t, Some("abc"), Some("--dangerously-skip-permissions")).unwrap(),
            s(&[
                "claude",
                "--resume",
                "abc",
                "--fork-session",
                "--",
                "--dangerously-skip-permissions",
            ])
        );
        // Single-pass substitution prevents `{prompt}` inside `{id}` from being expanded.
        assert_eq!(
            expand_argv(&s(&["tool", "{id}"]), Some("x{prompt}"), None).unwrap(),
            s(&["tool", "x{prompt}"])
        );
    }

    #[test]
    fn resume_can_be_changed_and_turned_off() {
        let resume = |toml: &str| {
            let cfg = crate::Config::parse_toml(toml).unwrap().0;
            resolve_adapter("claude-code", &cfg.agents.adapters)
                .unwrap()
                .resume
        };
        assert_eq!(resume(""), Some(s(&["claude", "--resume", "{id}"])));
        assert_eq!(
            resume("[agents.adapters.claude-code]\nresume = []\n"),
            Some(Vec::new())
        );
        let mine = "[agents.adapters.claude]\nresume = [\"claude\", \"-r\", \"{id}\"]\n";
        assert_eq!(resume(mine), Some(s(&["claude", "-r", "{id}"])));
    }

    #[test]
    fn pi_is_built_in_and_can_be_changed() {
        let pi = |toml: &str| {
            let cfg = crate::Config::parse_toml(toml).unwrap().0;
            resolve_adapter("pi", &cfg.agents.adapters).unwrap()
        };
        let id = Some("0199c5f2-7a1e-7000-8000-000000000001");
        let expand = |template: &Option<Vec<String>>, id, prompt| {
            expand_argv(template.as_ref().unwrap(), id, prompt)
                .unwrap()
                .join(" ")
        };
        let builtin = pi("");
        assert_eq!(builtin.bin, "pi");
        assert_eq!(
            expand(&builtin.fork, id, None),
            "pi --fork 0199c5f2-7a1e-7000-8000-000000000001"
        );
        assert_eq!(
            expand(&builtin.fork, id, Some("go on")),
            "pi --fork 0199c5f2-7a1e-7000-8000-000000000001 go on"
        );
        assert_eq!(expand(&builtin.prompt, None, Some("-v?")), "pi -- -v?");
        assert_eq!(
            expand(&builtin.review, None, Some("look")),
            "pi --tools read,bash,grep,find,ls look"
        );
        assert_eq!(
            expand(&builtin.resume, id, None),
            "pi --session 0199c5f2-7a1e-7000-8000-000000000001"
        );

        let mine = pi("[agents.adapters.pi]\nreview = [\"pi\", \"-t\", \"read\", \"{prompt}\"]\n");
        assert_eq!(mine.review, Some(s(&["pi", "-t", "read", "{prompt}"])));
        assert_eq!(mine.fork, builtin.fork);
    }

    #[test]
    fn overrides_merge_over_builtins_and_add_agents() {
        let cfg = crate::Config::parse_toml(
            r#"
[agents.adapters.claude]
review = ["claude", "{prompt}"]

[agents.adapters.agy]
fork = ["agy", "--fork", "{id}"]
prompt = ["agy", "{prompt}"]
bogus = 1
"#,
        )
        .unwrap();
        let (cfg, warnings) = cfg;
        assert_eq!(warnings, vec!["unknown key `agents.adapters.agy.bogus`"]);
        let ov = &cfg.agents.adapters;
        let claude = resolve_adapter("claude-code", ov).unwrap();
        assert_eq!(claude.review, Some(s(&["claude", "{prompt}"])));
        assert_eq!(claude.bin, "claude");
        assert!(claude.fork.is_some());
        let agy = resolve_adapter("agy", ov).unwrap();
        assert_eq!(agy.bin, "agy");
        assert_eq!(agy.review, None);
        assert!(resolve_adapter("nope", ov).is_none());
        assert_eq!(known_apps(ov), s(&["claude-code", "codex", "pi", "agy"]));
    }
}
