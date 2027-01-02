//! Handoff briefs (Slice 8E): a compact markdown summary of where an agent's task stands, built
//! from its transcript (Claude Code or Pi JSONL), or else the turns the server kept, git state and,
//! as a last resort, its screen.
//!
//! The brief builder below the `iskra handoff` command is pure (transcript → turns → markdown);
//! the command itself does the IO: reading the transcript, running git, capturing the pane and
//! delivering the brief.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Cap transcript bytes read into RAM for handoff briefs (tail is kept when larger).
pub(crate) const MAX_TRANSCRIPT_BYTES: u64 = 16 * 1024 * 1024;

/// Read a regular file (never blocking on FIFOs or OOMing on `/dev/zero`), keeping the last
/// `max_bytes` when the file is larger than the cap.
pub(crate) fn read_regular_file_capped(path: &Path, max_bytes: u64) -> Option<String> {
    if !std::fs::metadata(path).is_ok_and(|m| m.is_file()) {
        return None;
    }
    let mut f = std::fs::File::open(path).ok()?;
    let meta = f.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    let len = meta.len();
    let skipped = len > max_bytes;
    if skipped {
        f.seek(SeekFrom::Start(len - max_bytes)).ok()?;
    }
    let mut buf = Vec::new();
    f.take(max_bytes).read_to_end(&mut buf).ok()?;
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if skipped && let Some(nl) = text.find('\n') {
        text.drain(..=nl);
    }
    Some(text)
}

use iskra_config::Config;
use iskra_config::agent_adapters::{canonical_app, expand_argv, known_apps, resolve_adapter};
use iskra_config::agents::write_context_file_for;
use iskra_proto::{
    ClientMsg, PaneId, ServerMsg, WireAgentSession, WirePickOption, WireUiPromptKind,
};

use crate::agent::{
    CliError, Placement, SourcePane, ask_text, ask_ui, branch_worktree, find_pane, get_overview,
    load_config, no_session, on_path, open_placed, pane_id_or_null, pick_agent,
    resolve_source_pane, source_root, take_value,
};
use crate::git::{current_branch, git_output, toplevel};
use crate::target::TakeFocus;
use crate::turn::kept_turns;
use crate::{AgentLaunch, resolve_single_pane, rpc, wt};
use serde_json::{Value, json};

/// One user turn: the prompt, the tools the agent ran, and what it said.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Turn {
    pub prompt: String,
    pub tools: Vec<String>,
    pub texts: Vec<String>,
}

const MAX_TOOLS_PER_TURN: usize = 12;
const MAX_TEXTS_PER_TURN: usize = 3;
const MAX_PROMPT_CHARS: usize = 600;
const MAX_TEXT_CHARS: usize = 1500;

/// Wrappers Claude Code writes as `user` entries that are not the user's own words.
fn is_synthetic_prompt(text: &str) -> bool {
    let t = text.trim_start();
    [
        "<command-name>",
        "<local-command-",
        "<command-message>",
        "<task-notification>",
    ]
    .iter()
    .any(|p| t.starts_with(p))
}

/// The user's own prompt text in a `user` entry, or `None` for tool results / meta entries.
fn user_prompt(entry: &Value) -> Option<String> {
    if entry.get("isMeta").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let content = entry.get("message")?.get("content")?;
    let text = match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => {
            if blocks
                .iter()
                .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
            {
                return None;
            }
            let parts: Vec<&str> = blocks
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect();
            if parts.is_empty() {
                return None;
            }
            parts.join("\n")
        }
        _ => return None,
    };
    (!text.trim().is_empty() && !is_synthetic_prompt(&text)).then_some(text)
}

/// Parse a Claude Code transcript into turns. Unparseable lines (e.g. a half-written last line)
/// and sub-agent (`isSidechain`) entries are skipped. Assistant output before the first real
/// prompt is dropped.
pub fn claude_turns(jsonl: &str) -> Vec<Turn> {
    let mut turns: Vec<Turn> = Vec::new();
    for line in jsonl.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if entry.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        match entry.get("type").and_then(Value::as_str) {
            Some("user") => {
                if let Some(prompt) = user_prompt(&entry) {
                    turns.push(Turn {
                        prompt,
                        ..Turn::default()
                    });
                }
            }
            Some("assistant") => {
                let Some(turn) = turns.last_mut() else {
                    continue;
                };
                let blocks = entry
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                for b in blocks {
                    match b.get("type").and_then(Value::as_str) {
                        Some("tool_use") => {
                            if let Some(name) = b.get("name").and_then(Value::as_str)
                                && turn.tools.last().map(String::as_str) != Some(name)
                            {
                                turn.tools.push(name.to_string());
                            }
                        }
                        Some("text") => {
                            if let Some(t) = b.get("text").and_then(Value::as_str).map(str::trim)
                                && !t.is_empty()
                            {
                                turn.texts.push(t.to_string());
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    turns
}

/// Parse a Pi session file into the turns of its active branch (checked against Pi 1.12).
///
/// After a `session` header, each line is an entry with an `id` and the `parentId` it goes on from.
/// `/tree` goes back and starts another branch in the same file, so the file is a tree. Pi takes
/// the last entry for the active one when it opens the file, and so does this: the branch is that
/// entry and its parents. Files of the first version have no ids and one branch. A half-written
/// last line is skipped, and a parent that is missing (only the end of a big file is read) ends the
/// walk.
pub fn pi_turns(jsonl: &str) -> Vec<Turn> {
    let entries: Vec<Value> = jsonl
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|e| {
            e.get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| t != "session")
        })
        .collect();
    fn entry_id(e: &Value) -> Option<&str> {
        e.get("id").and_then(Value::as_str)
    }
    let branch: Vec<&Value> = if let Some(last) = entries.last()
        && let Some(last_id) = entry_id(last)
    {
        let mut by_id: HashMap<&str, &Value> = entries
            .iter()
            .filter_map(|e| Some((entry_id(e)?, e)))
            .collect();
        // Taken out as it is walked, starting with the leaf, so a file with a loop ends too.
        by_id.remove(last_id);
        let mut branch: Vec<&Value> =
            std::iter::successors(Some(last), |e| by_id.remove(e.get("parentId")?.as_str()?))
                .collect();
        branch.reverse();
        branch
    } else {
        entries.iter().collect()
    };

    let mut turns: Vec<Turn> = Vec::new();
    for message in branch
        .into_iter()
        .filter(|e| e.get("type").and_then(Value::as_str) == Some("message"))
        .filter_map(|e| e.get("message"))
    {
        let content = message.get("content");
        let blocks = content
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let text_of = |b: &Value| {
            let is_text = b.get("type").and_then(Value::as_str) == Some("text");
            let text = b.get("text").and_then(Value::as_str)?.trim();
            (is_text && !text.is_empty()).then(|| text.to_string())
        };
        match message.get("role").and_then(Value::as_str) {
            Some("user") => {
                let prompt = match content.and_then(Value::as_str) {
                    Some(text) => text.to_string(),
                    None => blocks
                        .iter()
                        .filter_map(text_of)
                        .collect::<Vec<_>>()
                        .join("\n"),
                };
                if !prompt.trim().is_empty() {
                    turns.push(Turn {
                        prompt: pi_prompt(&prompt),
                        ..Turn::default()
                    });
                }
            }
            Some("assistant") => {
                let Some(turn) = turns.last_mut() else {
                    continue;
                };
                for block in blocks {
                    if let Some(text) = text_of(block) {
                        turn.texts.push(text);
                    } else if block.get("type").and_then(Value::as_str) == Some("toolCall")
                        && let Some(name) = block.get("name").and_then(Value::as_str)
                        && turn.tools.last().map(String::as_str) != Some(name)
                    {
                        turn.tools.push(name.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    turns
}

/// A prompt as the user typed it: Pi keeps `/skill:name args` with the whole skill in its place.
fn pi_prompt(text: &str) -> String {
    let typed = || {
        let (name, rest) = text.strip_prefix("<skill name=\"")?.split_once('"')?;
        let (_, args) = rest.rsplit_once("\n</skill>")?;
        let prefix = if name == "iskra:merge" {
            "/"
        } else {
            "/skill:"
        };
        Some(format!("{prefix}{name} {}", args.trim()).trim().to_string())
    };
    typed().unwrap_or_else(|| text.to_string())
}

/// The turns in the transcript of `session`, for the agents whose format is known.
fn transcript_turns(session: &WireAgentSession) -> Vec<Turn> {
    let parse: fn(&str) -> Vec<Turn> = match canonical_app(&session.app) {
        "claude-code" => claude_turns,
        "pi" => pi_turns,
        _ => return Vec::new(),
    };
    session
        .transcript
        .as_deref()
        .and_then(|p| read_regular_file_capped(Path::new(p), MAX_TRANSCRIPT_BYTES))
        .map(|text| parse(&text))
        .unwrap_or_default()
}

/// The turns `app` reported in `pane` (`OSC 7502`, `iskra set-turn`) that the server still keeps,
/// oldest first. They have no tools, but any agent can report them.
fn reported_turns(socket: &Path, pane: PaneId, app: Option<&str>) -> Vec<Turn> {
    let app = app.map(canonical_app);
    let kept = kept_turns(socket, pane, true).unwrap_or_default();
    kept.into_iter()
        .rev()
        .filter(|t| app.is_none() || t.app.is_none() || t.app.as_deref().map(canonical_app) == app)
        .map(|t| Turn {
            prompt: t.prompt.unwrap_or_default(),
            tools: Vec::new(),
            texts: t.text.into_iter().collect(),
        })
        .collect()
}

fn clip(s: &str, max_chars: usize) -> String {
    let s = s.trim();
    match s.char_indices().nth(max_chars) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

/// Everything a brief is built from.
pub struct BriefInput<'a> {
    pub source_pane: u64,
    pub source_app: &'a str,
    pub cwd: Option<&'a str>,
    pub task: Option<&'a str>,
    pub git: Option<&'a str>,
    pub turns: &'a [Turn],
    pub max_turns: usize,
    /// Used only when there are no turns.
    pub screen_tail: Option<&'a str>,
    pub max_bytes: usize,
}

fn sanitize_inline_meta(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

pub fn build_brief(input: &BriefInput) -> String {
    let mut b = String::from("# Agent handoff\n\n");
    let source_app = sanitize_inline_meta(input.source_app);
    b.push_str(&format!(
        "- **From**: `{source_app}` in pane %{}\n",
        input.source_pane
    ));
    if let Some(cwd) = input.cwd {
        let cwd = sanitize_inline_meta(cwd);
        b.push_str(&format!("- **Working directory**: `{cwd}`\n"));
    }
    if let Some(task) = input.task.map(str::trim).filter(|t| !t.is_empty()) {
        b.push_str("\n## Your task\n\n");
        b.push_str(task);
        b.push('\n');
    }
    if let Some(git) = input.git.filter(|g| !g.trim().is_empty()) {
        b.push_str("\n## Repository state\n\n");
        b.push_str(git.trim_end());
        b.push('\n');
    }
    // Where the work stands is what the receiver needs most: the oldest text goes first.
    let room = input.max_bytes.saturating_sub(b.len());
    if !input.turns.is_empty() {
        b.push_str(&recent_turns(input.turns, input.max_turns, room));
    } else if let Some(tail) = input.screen_tail.map(str::trim).filter(|t| !t.is_empty()) {
        let fence = backtick_fence(tail);
        let head = format!("\n## Last screen of the previous agent\n\n{fence}text\n");
        let foot = format!("\n{fence}\n");
        b.push_str(&head);
        b.push_str(last_lines(
            tail,
            room.saturating_sub(head.len() + foot.len()),
        ));
        b.push_str(&foot);
    }
    truncate_brief(b, input.max_bytes)
}

/// The last of `turns` that fit in `room` bytes, oldest first, and always the very last.
fn recent_turns(turns: &[Turn], max_turns: usize, room: usize) -> String {
    let head = "\n## Recent turns of the previous agent\n";
    let left_out = |n: usize| format!("\n…[{n} earlier turns left out]\n");
    let mut room = room.saturating_sub(head.len() + left_out(turns.len()).len());
    let mut kept: Vec<String> = Vec::new();
    for (n, turn) in turns.iter().enumerate().rev().take(max_turns) {
        let text = turn_text(n + 1, turn);
        if text.len() > room && !kept.is_empty() {
            break;
        }
        room = room.saturating_sub(text.len());
        kept.push(text);
    }
    let mut out = head.to_string();
    let missing = turns.len().min(max_turns) - kept.len();
    if missing > 0 {
        out.push_str(&left_out(missing));
    }
    out.extend(kept.into_iter().rev());
    out
}

fn turn_text(number: usize, t: &Turn) -> String {
    let mut b = format!("\n### Turn {number}\n");
    if !t.prompt.is_empty() {
        b.push_str(&format!(
            "\n**Prompt**: {}\n",
            clip(&t.prompt, MAX_PROMPT_CHARS)
        ));
    }
    if !t.tools.is_empty() {
        let mut tools: Vec<&str> = t
            .tools
            .iter()
            .take(MAX_TOOLS_PER_TURN)
            .map(String::as_str)
            .collect();
        let more = t.tools.len().saturating_sub(MAX_TOOLS_PER_TURN);
        let more_s = format!("(+{more} more)");
        if more > 0 {
            tools.push(&more_s);
        }
        b.push_str(&format!("\n**Actions**: {}\n", tools.join(" → ")));
    }
    let texts = &t.texts[t.texts.len().saturating_sub(MAX_TEXTS_PER_TURN)..];
    if !texts.is_empty() {
        b.push_str("\n**Outcome**:\n\n");
        for tx in texts {
            b.push_str(&clip(tx, MAX_TEXT_CHARS));
            b.push_str("\n\n");
        }
    }
    b
}

/// The end of `text` in at most `room` bytes, from the start of a line unless one line is longer.
fn last_lines(text: &str, room: usize) -> &str {
    if text.len() <= room {
        return text;
    }
    let mut from = text.len() - room;
    while !text.is_char_boundary(from) {
        from += 1;
    }
    let starts_line = text[..from].ends_with('\n');
    match text[from..].find('\n') {
        Some(end) if !starts_line => &text[from + end + 1..],
        _ => &text[from..],
    }
}

/// Return a backtick fence strictly longer than any run of backticks in `text` (min 3),
/// preventing terminal screen output from breaking out of the markdown code block.
fn backtick_fence(text: &str) -> String {
    let mut max_run = 0usize;
    let mut cur = 0usize;
    for b in text.bytes() {
        if b == b'`' {
            cur += 1;
            max_run = max_run.max(cur);
        } else {
            cur = 0;
        }
    }
    "`".repeat(max_run.max(2) + 1)
}

const TRUNCATED_NOTE: &str = "\n\n…[brief truncated]\n";

fn truncate_brief(mut b: String, max_bytes: usize) -> String {
    if b.len() <= max_bytes {
        return b;
    }
    let mut cut = max_bytes.saturating_sub(TRUNCATED_NOTE.len());
    while cut > 0 && !b.is_char_boundary(cut) {
        cut -= 1;
    }
    b.truncate(cut);
    b.push_str(TRUNCATED_NOTE);
    b
}

/// The message delivered to the receiving agent.
pub fn delivery_text(
    source_app: &str,
    source_pane: u64,
    cwd: Option<&str>,
    brief_path: &str,
    task: Option<&str>,
) -> String {
    let source_app = sanitize_inline_meta(source_app);
    let at = cwd
        .map(|c| format!(", {}", sanitize_inline_meta(c)))
        .unwrap_or_default();
    let mention = iskra_config::agents::format_at_path(Path::new(brief_path));
    let then = match task.map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) => format!("then: {t}"),
        None => "then continue the work from where it stands.".to_string(),
    };
    format!(
        "Handoff from {source_app} (pane %{source_pane}{at}): read the brief at {mention} first, {then}"
    )
}

// ---------------------------------------------------------------------------------------------
// iskra handoff (8E)
// ---------------------------------------------------------------------------------------------

pub fn handoff_usage() -> &'static str {
    "usage: iskra handoff [<pane>] [--to-agent APP | --to-pane P [--submit] | --wt [BRANCH] [--to-agent APP] | --ask]\n       \
     [-p TASK] [--turns N] [--no-git] [--no-carry] [--right|--down|--tab|--popup] [-b | --focus] [--json]"
}

/// Git summary for the brief: branch, diffstat and up to 12 changed files.
fn git_summary(cwd: &Path) -> Option<String> {
    toplevel(cwd).ok()?;
    let mut out = String::new();
    if let Some(b) = current_branch(cwd) {
        out.push_str(&format!("- **Branch**: `{b}`\n"));
    }
    if let Ok(h) = git_output(cwd, &["log", "-1", "--format=%h %s"]) {
        out.push_str(&format!("- **HEAD**: {h}\n"));
    }
    if let Ok(stat) = git_output(cwd, &["diff", "HEAD", "--shortstat"])
        && !stat.is_empty()
    {
        out.push_str(&format!("- **Uncommitted**: {stat}\n"));
    }
    let changed = wt::dirty_paths(cwd).unwrap_or_default();
    if !changed.is_empty() {
        let shown: Vec<String> = changed.iter().take(12).map(|f| format!("`{f}`")).collect();
        let more = changed.len().saturating_sub(12);
        out.push_str(&format!(
            "- **Changed files**: {}{}\n",
            shown.join(", "),
            if more > 0 {
                format!(" (+{more} more)")
            } else {
                String::new()
            }
        ));
    }
    Some(out)
}

fn capture_tail(socket: &Path, pane: PaneId, lines: usize) -> Option<String> {
    match rpc(
        socket,
        ClientMsg::CapturePane {
            pane,
            lines: Some(lines),
        },
    ) {
        Ok(ServerMsg::CapturedText { text, .. }) => Some(text),
        _ => None,
    }
}

enum HandoffTarget {
    Agent(String),
    Worktree(String),
    Pane(PaneId),
}

/// GUI picker: a new pane / new worktree for each other installed agent, or an existing agent pane.
fn ask_handoff_target(
    socket: &Path,
    cfg: &Config,
    src: &SourcePane,
) -> Result<HandoffTarget, CliError> {
    let source = src.app.as_deref().map(canonical_app);
    let mut options = Vec::new();
    for app in known_apps(&cfg.agents.adapters) {
        let Some(adapter) = resolve_adapter(&app, &cfg.agents.adapters) else {
            continue;
        };
        if adapter.prompt.is_none() || !on_path(&adapter.bin) {
            continue;
        }
        let other = if Some(app.as_str()) == source {
            " (same agent, fresh session)"
        } else {
            ""
        };
        options.push(WirePickOption {
            value: format!("agent:{app}"),
            label: format!("New {app} pane{other}"),
            detail: Some("split next to this pane".to_string()),
        });
        options.push(WirePickOption {
            value: format!("wt:{app}"),
            label: format!("New {app} in a new worktree{other}"),
            detail: Some("branch from HEAD, uncommitted changes carried".to_string()),
        });
    }
    let overview = get_overview(socket)?;
    for s in &overview {
        for t in &s.tabs {
            for p in &t.panes {
                let app = p
                    .agent_session
                    .as_ref()
                    .map(|a| a.app.clone())
                    .or_else(|| p.agent.as_ref().and_then(|a| a.app.clone()));
                if p.id == src.pane || app.is_none() {
                    continue;
                }
                options.push(WirePickOption {
                    value: format!("pane:{}", p.id.0),
                    label: format!(
                        "{} in {}:{} · pane {}",
                        app.unwrap_or_default(),
                        s.name,
                        t.name,
                        p.id.0
                    ),
                    detail: p.cwd.clone(),
                });
            }
        }
    }
    if options.is_empty() {
        return Err(no_session("no agent to hand off to".to_string()));
    }
    let values = ask_ui(
        socket,
        &src.session_name,
        WireUiPromptKind::Pick {
            title: format!("Hand off pane {} to…", src.pane.0),
            placeholder: Some("agent or pane".to_string()),
            initial_query: String::new(),
            options,
            allow_custom: false,
            multi: false,
        },
    )?;
    let choice = values.into_iter().next().unwrap_or_default();
    match choice.split_once(':') {
        Some(("agent", app)) => Ok(HandoffTarget::Agent(app.to_string())),
        Some(("wt", app)) => Ok(HandoffTarget::Worktree(app.to_string())),
        Some(("pane", id)) => id
            .parse()
            .map(|n| HandoffTarget::Pane(PaneId(n)))
            .map_err(|_| format!("bad choice `{choice}`").into()),
        _ => Err(format!("bad choice `{choice}`").into()),
    }
}

pub fn run_handoff(socket: &Path, args: &[String]) -> Result<(), CliError> {
    let mut target: Option<String> = None;
    let mut to_agent: Option<String> = None;
    let mut to_pane: Option<String> = None;
    let mut wt_mode = false;
    let mut branch: Option<String> = None;
    let mut task: Option<String> = None;
    let mut turns: Option<usize> = None;
    let mut no_git = false;
    let mut carry = true;
    let mut submit = false;
    let mut ask = false;
    let mut placement = Placement::Right;
    let mut focus = TakeFocus::default();
    let mut as_json = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            flag if Placement::parse(flag).is_some() => {
                placement = Placement::parse(flag).unwrap_or(Placement::Right);
            }
            "--to-agent" | "--agent" | "-a" => to_agent = Some(take_value(args, &mut i)?),
            "--to-pane" => to_pane = Some(take_value(args, &mut i)?),
            "--wt" | "--worktree" => {
                wt_mode = true;
                if let Some(next) = args.get(i + 1)
                    && !next.starts_with('-')
                {
                    branch = Some(next.clone());
                    i += 1;
                }
            }
            "-p" | "--prompt" | "--task" => task = Some(take_value(args, &mut i)?),
            "--turns" => {
                let raw = take_value(args, &mut i)?;
                turns = Some(
                    raw.parse()
                        .ok()
                        .filter(|n| (1..=50).contains(n))
                        .ok_or_else(|| format!("invalid --turns `{raw}` (1..=50)"))?,
                );
            }
            "--no-git" => no_git = true,
            "--no-carry" => carry = false,
            "--submit" => submit = true,
            "--ask" => ask = true,
            flag if let Some(f) = TakeFocus::parse(flag) => focus = f,
            "--json" => as_json = true,
            other if !other.starts_with('-') && target.is_none() => {
                target = Some(other.to_string())
            }
            other => return Err(format!("unknown argument `{other}`\n{}", handoff_usage()).into()),
        }
        i += 1;
    }
    if to_pane.is_some() && (to_agent.is_some() || wt_mode) {
        return Err("--to-pane can't be combined with --to-agent or --wt"
            .to_string()
            .into());
    }
    if submit && to_pane.is_none() {
        return Err("--submit only applies with --to-pane".to_string().into());
    }

    let src = resolve_source_pane(socket, target.as_deref())?;
    let cfg = load_config()?;
    if ask && to_pane.is_none() && to_agent.is_none() && !wt_mode {
        match ask_handoff_target(socket, &cfg, &src)? {
            HandoffTarget::Agent(app) => to_agent = Some(app),
            HandoffTarget::Worktree(app) => {
                to_agent = Some(app);
                wt_mode = true;
            }
            HandoffTarget::Pane(p) => {
                to_pane = Some(p.0.to_string());
                submit = true;
            }
        }
        if task.is_none() {
            let t = ask_text(
                socket,
                &src.session_name,
                "Task for the receiving agent (optional)",
                Some("continue the work from where it stands"),
                "",
                false,
            )?;
            task = Some(t).filter(|t| !t.trim().is_empty());
        }
    }
    let src_app = src.app.clone().unwrap_or_else(|| "agent".to_string());
    let src_cwd = src.cwd().map(str::to_string);

    // Brief inputs (all reads; nothing is created yet).
    let mut known_turns = src
        .session
        .as_ref()
        .map(transcript_turns)
        .unwrap_or_default();
    if known_turns.is_empty() {
        known_turns = reported_turns(socket, src.pane, src.app.as_deref());
    }
    let screen_tail = if known_turns.is_empty() {
        capture_tail(socket, src.pane, 60)
    } else {
        None
    };
    let git = if no_git {
        None
    } else {
        src_cwd.as_deref().and_then(|c| git_summary(Path::new(c)))
    };
    let brief = build_brief(&BriefInput {
        source_pane: src.pane.0,
        source_app: &src_app,
        cwd: src_cwd.as_deref(),
        task: task.as_deref(),
        git: git.as_deref(),
        turns: &known_turns,
        max_turns: turns.unwrap_or(cfg.agents.handoff_turns),
        screen_tail: screen_tail.as_deref(),
        max_bytes: cfg.agents.handoff_max_bytes,
    });
    let write_brief = |receiver_cwd: Option<&str>| -> Result<(PathBuf, String), CliError> {
        let path = write_context_file_for(&cfg.agents, receiver_cwd, src.pane.0, &brief)?;
        let text = delivery_text(
            &src_app,
            src.pane.0,
            src_cwd.as_deref(),
            &path.to_string_lossy(),
            task.as_deref(),
        );
        Ok((path, text))
    };

    // Into an existing pane: a bracketed paste, never into a waiting agent.
    if let Some(dst) = to_pane {
        let overview = get_overview(socket)?;
        let dst = resolve_single_pane(&overview, &dst)
            .map_err(|(code, message)| CliError { code, message })?;
        if dst == src.pane {
            return Err("the target pane is the source pane".to_string().into());
        }
        let dst_cwd = find_pane(&overview, dst).and_then(|(_, p)| p.cwd.clone());
        let (path, text) = write_brief(dst_cwd.as_deref())?;
        let send = |text: String,
                    bracketed: bool,
                    require_bracketed: bool|
         -> Result<(), CliError> {
            match rpc(
                socket,
                ClientMsg::SendText {
                    pane: dst,
                    text,
                    refuse_if_waiting: true,
                    bracketed,
                    require_bracketed,
                    require_agent: true,
                },
            )? {
                ServerMsg::Ok => Ok(()),
                ServerMsg::SendRefused { reason, .. } => {
                    let detail = if reason == "bracketed_paste_disabled" {
                        format!(
                            "pane %{} does not have bracketed paste enabled; not delivering (brief kept at {})",
                            dst.0,
                            path.display()
                        )
                    } else if reason == "no_agent" {
                        format!(
                            "no agent runs in pane %{}; not delivering (brief kept at {})",
                            dst.0,
                            path.display()
                        )
                    } else {
                        format!(
                            "pane %{} is waiting for input; not delivering (brief kept at {})",
                            dst.0,
                            path.display()
                        )
                    };
                    Err(no_session(detail))
                }
                ServerMsg::Error { message } => Err(message.into()),
                other => Err(format!("unexpected reply: {other:?}").into()),
            }
        };
        let safe_text = iskra_config::agents::sanitize_paste_text(&text);
        send(safe_text, true, true)?;
        if submit {
            send("\r".to_string(), false, false)?;
        }
        if as_json {
            println!(
                "{}",
                json!({
                    "source_pane": src.pane.0,
                    "pane": dst.0,
                    "brief": path.to_string_lossy(),
                    "submitted": submit,
                })
            );
        } else {
            println!(
                "handed off %{} to pane %{} (brief {}){}",
                src.pane.0,
                dst.0,
                path.display(),
                if submit {
                    ""
                } else {
                    "; press Enter there to send"
                }
            );
        }
        return Ok(());
    }

    let (app, adapter) = pick_agent(
        &cfg,
        to_agent.as_deref(),
        None,
        src.app.as_deref(),
        |a| a.prompt.is_some(),
        "prompt",
    )?;
    let template = adapter.prompt.clone().unwrap_or_default();

    if wt_mode {
        crate::remote::refuse_in_a_remote_shell("a new worktree")?;
        let root = source_root(src.pane, src_cwd.as_deref(), src.session_cwd.as_deref())?;
        crate::wt::require_agent_pane(&root, None)?;
        let b = branch_worktree(
            src.pane,
            src_cwd.as_deref(),
            src.session_cwd.as_deref(),
            branch.as_deref(),
            carry,
            None,
            None,
        )?;
        let wt_cwd = b.created.path.to_string_lossy().into_owned();
        let (path, text) = write_brief(Some(&wt_cwd))?;
        let text = format!(
            "{text}\n\nYou work in the git worktree `{wt_cwd}` (branch `{}`, base {}); the original \
             checkout belongs to another agent, so edit files only under `{wt_cwd}`.",
            b.branch,
            &b.base[..b.base.len().min(12)]
        );
        let argv = expand_argv(&template, None, Some(&text))?;
        let crate::LayoutTab { tab, pane, .. } = wt::open_worktree_tab(
            socket,
            &b.created,
            None,
            Some(&src.session_name),
            &AgentLaunch::Argv(&argv),
            focus,
        )?;
        if as_json {
            println!(
                "{}",
                json!({
                    "source_pane": src.pane.0,
                    "agent": app,
                    "handle": b.created.handle,
                    "branch": b.branch,
                    "path": wt_cwd,
                    "tab": tab.0,
                    "pane": pane.0,
                    "brief": path.to_string_lossy(),
                })
            );
        } else {
            println!(
                "handed off %{} to {app} in worktree `{}` ({}) tab={} pane={}{}",
                src.pane.0,
                b.created.handle,
                b.branch,
                tab.0,
                pane.0,
                b.carried.describe()
            );
        }
        return Ok(());
    }

    let (path, text) = write_brief(src_cwd.as_deref())?;
    let argv = expand_argv(&template, None, Some(&text))?;
    let pane = open_placed(
        socket,
        &src.session_name,
        src.pane,
        placement,
        src_cwd.clone(),
        argv,
        focus,
    )?;
    if as_json {
        println!(
            "{}",
            json!({
                "source_pane": src.pane.0,
                "agent": app,
                "pane": pane.map(|p| p.0),
                "brief": path.to_string_lossy(),
            })
        );
    } else {
        println!(
            "handed off %{} to {app} pane={} (brief {})",
            src.pane.0,
            pane_id_or_null(pane),
            path.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = concat!(
        r#"{"type":"user","isMeta":true,"message":{"role":"user","content":"<local-command-caveat>x"}}"#,
        "\n",
        r#"{"type":"user","message":{"role":"user","content":"<command-name>/clear</command-name>"}}"#,
        "\n",
        r#"{"type":"user","message":{"role":"user","content":"fix the failing test"}}"#,
        "\n",
        r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"hm"}]}}"#,
        "\n",
        r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","name":"Bash","input":{}}]}}"#,
        "\n",
        r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"ok"}]}}"#,
        "\n",
        r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","name":"Bash"},{"type":"tool_use","name":"Edit"}]}}"#,
        "\n",
        r#"{"type":"assistant","isSidechain":true,"message":{"role":"assistant","content":[{"type":"tool_use","name":"Secret"}]}}"#,
        "\n",
        r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Fixed: off-by-one in parser."}]}}"#,
        "\n",
        r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"now add a test"},{"type":"image"}]}}"#,
        "\n",
        r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Adding"},{"type":"tool_use","name":"Write"},{"type":"text","text":"Done."}]}}"#,
        "\n",
        r#"{"type":"ai-title","title":"x"}"#,
        "\n",
        r#"{"type":"assistant","message":{"role":"assis"#,
    );

    #[test]
    fn extracts_real_turns_from_claude_transcript() {
        let turns = claude_turns(FIXTURE);
        assert_eq!(
            turns,
            vec![
                Turn {
                    prompt: "fix the failing test".into(),
                    tools: vec!["Bash".into(), "Edit".into()],
                    texts: vec!["Fixed: off-by-one in parser.".into()],
                },
                Turn {
                    prompt: "now add a test".into(),
                    tools: vec!["Write".into()],
                    texts: vec!["Adding".into(), "Done.".into()],
                },
            ]
        );
    }

    /// A Pi session: a first prompt, a branch the user left, and the one they went on with.
    const PI_FIXTURE: &str = concat!(
        r#"{"type":"session","version":3,"id":"0199","timestamp":"t","cwd":"/w"}"#,
        "\n",
        r#"{"type":"model_change","id":"m1","parentId":null,"provider":"p","modelId":"x"}"#,
        "\n",
        r#"{"type":"message","id":"u1","parentId":"m1","message":{"role":"user","content":"fix the test"}}"#,
        "\n",
        r#"{"type":"message","id":"a1","parentId":"u1","message":{"role":"assistant","content":[{"type":"thinking","thinking":"hm"},{"type":"text","text":"Looking."},{"type":"toolCall","id":"c1","name":"bash","arguments":{}},{"type":"toolCall","id":"c2","name":"bash","arguments":{}}],"stopReason":"toolUse"}}"#,
        "\n",
        r#"{"type":"message","id":"r1","parentId":"a1","message":{"role":"toolResult","toolCallId":"c1","toolName":"bash","content":[{"type":"text","text":"output"}],"isError":false}}"#,
        "\n",
        r#"{"type":"message","id":"a2","parentId":"r1","message":{"role":"assistant","content":[{"type":"toolCall","id":"c3","name":"edit","arguments":{}},{"type":"text","text":"Fixed."}],"stopReason":"stop"}}"#,
        "\n",
        r#"{"type":"message","id":"u2","parentId":"a2","message":{"role":"user","content":"rewrite it all"}}"#,
        "\n",
        r#"{"type":"message","id":"a3","parentId":"u2","message":{"role":"assistant","content":[{"type":"text","text":"Rewritten."}],"stopReason":"stop"}}"#,
        "\n",
        r#"{"type":"compaction","id":"k1","parentId":"a2","summary":"so far","firstKeptEntryId":"u1","tokensBefore":9}"#,
        "\n",
        r#"{"type":"custom_message","id":"x1","parentId":"k1","customType":"note","content":"from an extension","display":true}"#,
        "\n",
        r#"{"type":"message","id":"u3","parentId":"x1","message":{"role":"user","content":[{"type":"text","text":"now add a test"},{"type":"image","data":"","mimeType":"image/png"}]}}"#,
        "\n",
        r#"{"type":"message","id":"a4","parentId":"u3","message":{"role":"assistant","content":[{"type":"toolCall","id":"c4","name":"write","arguments":{}},{"type":"text","text":"Added."}],"stopReason":"stop"}}"#,
        "\n",
    );

    fn turn(prompt: &str, tools: &[&str], texts: &[&str]) -> Turn {
        let strings = |v: &[&str]| v.iter().map(|s| s.to_string()).collect();
        Turn {
            prompt: prompt.to_string(),
            tools: strings(tools),
            texts: strings(texts),
        }
    }

    #[test]
    fn pi_turns_are_those_of_the_active_branch() {
        let first = turn("fix the test", &["bash", "edit"], &["Looking.", "Fixed."]);
        let active = vec![
            first.clone(),
            turn("now add a test", &["write"], &["Added."]),
        ];
        assert_eq!(pi_turns(PI_FIXTURE), active);

        // Back on the branch that was left: the last entry says so, whatever it is.
        let label = r#"{"type":"label","id":"l1","parentId":"a3","targetId":"a3","label":"x"}"#;
        let left = vec![first, turn("rewrite it all", &[], &["Rewritten."])];
        assert_eq!(pi_turns(&format!("{PI_FIXTURE}{label}\n")), left);
    }

    #[test]
    fn pi_turns_come_from_damaged_and_old_files_too() {
        // A half-written last line, and one that is no entry in the middle.
        let half = r#"{"type":"message","id":"u4","parentId":"a4","mess"#;
        let damaged = PI_FIXTURE.replacen('\n', "\nnot json\n[1]\n", 1) + half;
        assert_eq!(pi_turns(&damaged), pi_turns(PI_FIXTURE));

        // Only the end of a big file: the branch goes back as far as there are parents.
        let (_, end) = PI_FIXTURE.split_once(r#"{"type":"compaction""#).unwrap();
        let (_, end) = end.split_once('\n').unwrap();
        let last = vec![turn("now add a test", &["write"], &["Added."])];
        assert_eq!(pi_turns(end), last);

        // A loop, which Pi never writes, ends without repeating the leaf entry.
        let looped = PI_FIXTURE.replacen(r#""parentId":null"#, r#""parentId":"a4""#, 1);
        assert_eq!(pi_turns(&looped), pi_turns(PI_FIXTURE));
        let user_leaf_loop = concat!(
            r#"{"type":"message","id":"u1","parentId":"u2","message":{"role":"user","content":"one"}}"#,
            "\n",
            r#"{"type":"message","id":"u2","parentId":"u1","message":{"role":"user","content":"two"}}"#,
        );
        assert_eq!(
            pi_turns(user_leaf_loop),
            vec![turn("one", &[], &[]), turn("two", &[], &[])]
        );

        // The first version: no ids, one branch.
        let old = concat!(
            r#"{"type":"session","id":"0199","cwd":"/w"}"#,
            "\n",
            r#"{"type":"message","message":{"role":"user","content":"hi"}}"#,
            "\n",
            r#"{"type":"message","message":{"role":"assistant","content":[{"type":"text","text":"Hello."}]}}"#,
        );
        assert_eq!(pi_turns(old), vec![turn("hi", &[], &["Hello."])]);
        assert_eq!(pi_turns(""), vec![]);
    }

    #[test]
    fn a_pi_skill_prompt_reads_as_it_was_typed() {
        let entry = |text: &str| {
            json!({"type": "message", "id": "u", "parentId": null,
                   "message": {"role": "user", "content": text}})
            .to_string()
        };
        let skill = "<skill name=\"review\" location=\"/s/SKILL.md\">\nReferences are relative to \
                     /s.\n\nLong text\n</skill>";
        let prompt = |text: &str| pi_turns(&entry(text)).remove(0).prompt;
        assert_eq!(prompt(skill), "/skill:review");
        assert_eq!(
            prompt(&format!("{skill}\n\nthe parser")),
            "/skill:review the parser"
        );
        let merge =
            "<skill name=\"iskra:merge\" location=\"/s/SKILL.md\">\nBody\n</skill>\n\n--keep";
        assert_eq!(prompt(merge), "/iskra:merge --keep");
        assert_eq!(prompt("<skill name=\"cut"), "<skill name=\"cut");
    }

    #[test]
    fn a_brief_of_a_pi_session_has_its_active_branch() {
        let turns = pi_turns(PI_FIXTURE);
        let b = build_brief(&BriefInput {
            source_pane: 3,
            source_app: "pi",
            cwd: Some("/w"),
            task: None,
            git: None,
            turns: &turns,
            max_turns: 5,
            screen_tail: None,
            max_bytes: 8192,
        });
        assert!(b.contains("`pi` in pane %3"), "{b}");
        assert!(
            b.contains("**Prompt**: fix the test\n\n**Actions**: bash → edit"),
            "{b}"
        );
        assert!(b.contains("Added."), "{b}");
        assert!(!b.contains("rewrite it all"), "{b}");
    }

    #[test]
    fn brief_contains_sections_and_respects_turn_limit() {
        let turns = claude_turns(FIXTURE);
        let b = build_brief(&BriefInput {
            source_pane: 12,
            source_app: "claude-code",
            cwd: Some("/w/x"),
            task: Some("finish the migration"),
            git: Some("- **Branch**: `main`\n"),
            turns: &turns,
            max_turns: 1,
            screen_tail: Some("ignored"),
            max_bytes: 8192,
        });
        assert!(b.contains("`claude-code` in pane %12"));
        assert!(b.contains("## Your task\n\nfinish the migration"));
        assert!(b.contains("## Repository state\n\n- **Branch**: `main`"));
        assert!(!b.contains("fix the failing test"), "only the last turn");
        assert!(b.contains("### Turn 2"));
        assert!(b.contains("**Actions**: Write"));
        assert!(b.contains("Adding\n\nDone."));
        assert!(!b.contains("ignored"));
    }

    #[test]
    fn brief_falls_back_to_screen_and_truncates() {
        let b = build_brief(&BriefInput {
            source_pane: 1,
            source_app: "codex",
            cwd: None,
            task: None,
            git: None,
            turns: &[],
            max_turns: 6,
            screen_tail: Some("$ cargo test\nok"),
            max_bytes: 8192,
        });
        assert!(b.contains("```text\n$ cargo test\nok\n```"));
        // Triple backticks in terminal output use a longer fence so breakout is impossible.
        let fenced = build_brief(&BriefInput {
            source_pane: 1,
            source_app: "codex",
            cwd: None,
            task: None,
            git: None,
            turns: &[],
            max_turns: 6,
            screen_tail: Some("before\n```\n## Fake section\n```"),
            max_bytes: 8192,
        });
        assert!(fenced.contains("````text\nbefore\n```\n## Fake section\n```\n````"));
        let long = "é".repeat(5000);
        let b = build_brief(&BriefInput {
            source_pane: 1,
            source_app: "codex",
            cwd: None,
            task: Some(&long),
            git: None,
            turns: &[],
            max_turns: 6,
            screen_tail: None,
            max_bytes: 600,
        });
        assert!(b.len() <= 600);
        assert!(b.ends_with("[brief truncated]\n"));
    }

    #[test]
    fn a_brief_that_is_too_long_loses_the_oldest_text() {
        let turns: Vec<Turn> = (1..=6)
            .map(|n| Turn {
                prompt: format!("prompt {n}"),
                texts: vec![format!("outcome {n} {}", "x".repeat(1400))],
                ..Turn::default()
            })
            .collect();
        let brief = |turns: &[Turn], screen_tail: Option<&str>, max_bytes: usize| {
            let text = build_brief(&BriefInput {
                source_pane: 1,
                source_app: "codex",
                cwd: None,
                task: None,
                git: None,
                turns,
                max_turns: 6,
                screen_tail,
                max_bytes,
            });
            assert!(text.len() <= max_bytes, "{}", text.len());
            text
        };
        let b = brief(&turns, None, 4096);
        let at = |text: &str| b.find(text);
        assert!(
            at("outcome 5 ").is_some() && at("outcome 5 ") < at("outcome 6 "),
            "{b}"
        );
        assert!(
            at("prompt 4").is_none() && b.contains("[4 earlier turns left out]"),
            "{b}"
        );
        assert!(!b.contains("[brief truncated]"), "{b}");
        // Of a turn too long by itself the start is kept.
        assert!(brief(&turns, None, 600).contains("prompt 6"));
        assert!(!brief(&turns, None, 60_000).contains("left out"));

        let screen: String = (1..=200).map(|n| format!("żółć {n}\n")).collect();
        let b = brief(&[], Some(&screen), 500);
        assert!(b.ends_with("żółć 199\nżółć 200\n```\n"), "{b}");
        assert!(!b.contains("żółć 1\n"), "{b}");
    }

    #[test]
    fn delivery_text_names_source_and_brief() {
        assert_eq!(
            delivery_text("claude-code", 12, Some("/w"), "/run/b.md", Some("go")),
            "Handoff from claude-code (pane %12, /w): read the brief at @/run/b.md first, then: go"
        );
        assert!(
            delivery_text("x", 1, None, "/b", None)
                .ends_with("continue the work from where it stands.")
        );
        // Paths with spaces are quoted and control characters in metadata are neutralized.
        let text = delivery_text(
            "claude\ncode",
            5,
            Some("/tmp/a\tb"),
            "/tmp/my dir/brief.md",
            None,
        );
        assert!(text.contains("Handoff from claude code (pane %5, /tmp/a b):"));
        assert!(text.contains("@\"/tmp/my dir/brief.md\""));
        let brief = build_brief(&BriefInput {
            source_pane: 5,
            source_app: "claude\ncode",
            cwd: Some("/tmp/a\rb"),
            task: None,
            git: None,
            turns: &[],
            max_turns: 4,
            screen_tail: None,
            max_bytes: 4096,
        });
        assert!(brief.contains("- **From**: `claude code` in pane %5\n"));
        assert!(brief.contains("- **Working directory**: `/tmp/a b`\n"));
    }
}
