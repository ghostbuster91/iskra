//! `[agents]` config and the "send command output to an agent" payload (Slice 7A.1), shared by
//! `iskra-gui` (Copy Mode `a`, palette, hint `SEND`) and `iskra send --from-last-output`.
//!
//! Output up to `send_inline_max_bytes` is pasted inline under a header line. Larger output is
//! written to a `0600` file in `context_dir` and the paste references it as `@<path>`.

use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::agent_adapters::{AgentAdapterOverride, canonical_app, parse_adapters_table};
use crate::toml;

/// A single key that one-key approval or denial sends to a waiting agent prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalKey {
    Char(char),
    Enter,
    Escape,
}

impl ApprovalKey {
    /// Parse a single non-control character or named key (`"enter"`, `"esc"`).
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("enter") || trimmed.eq_ignore_ascii_case("return") {
            return Some(Self::Enter);
        }
        if trimmed.eq_ignore_ascii_case("esc") || trimmed.eq_ignore_ascii_case("escape") {
            return Some(Self::Escape);
        }
        let mut chars = trimmed.chars();
        let ch = chars.next()?;
        if chars.next().is_some() || ch.is_control() {
            return None;
        }
        Some(Self::Char(ch))
    }

    pub fn display_label(self) -> String {
        match self {
            Self::Char(c) => c.to_string(),
            Self::Enter => "Enter".to_string(),
            Self::Escape => "Esc".to_string(),
        }
    }
}

/// Configured one-key approval / denial keys for one agent `app=` (`[agents.approvals]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ApprovalKeys {
    pub approve: Option<ApprovalKey>,
    pub deny: Option<ApprovalKey>,
}

/// Built-in approval/denial defaults for well-known coding agent CLIs.
pub fn builtin_approval_keys(app: &str) -> Option<ApprovalKeys> {
    match canonical_app(app) {
        "claude-code" => Some(ApprovalKeys {
            approve: Some(ApprovalKey::Char('1')),
            deny: Some(ApprovalKey::Char('3')),
        }),
        "codex" => Some(ApprovalKeys {
            approve: Some(ApprovalKey::Char('y')),
            deny: Some(ApprovalKey::Char('n')),
        }),
        "opencode" => Some(ApprovalKeys {
            approve: Some(ApprovalKey::Char('a')),
            deny: Some(ApprovalKey::Char('d')),
        }),
        "kilo" => Some(ApprovalKeys {
            approve: Some(ApprovalKey::Char('y')),
            deny: Some(ApprovalKey::Char('n')),
        }),
        "qwen-code" => Some(ApprovalKeys {
            approve: Some(ApprovalKey::Char('1')),
            deny: Some(ApprovalKey::Char('3')),
        }),
        // Not `pi`: it asks for no permission of its own. The questions come from extensions, as
        // lists where Enter takes whatever row is highlighted, and any row can be the first one.
        _ => None,
    }
}

pub const DEFAULT_SEND_INLINE_MAX_BYTES: usize = 16 * 1024;
pub const DEFAULT_HANDOFF_TURNS: usize = 6;
pub const DEFAULT_HANDOFF_MAX_BYTES: usize = 8 * 1024;
/// Default `[agents] stall_after`.
pub const DEFAULT_STALL_AFTER: Duration = Duration::from_secs(10 * 60);
/// Context files older than this are removed the next time one is written to the same dir.
const CONTEXT_FILE_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
const CONTEXT_FILE_PREFIX: &str = "iskra-ctx-";

/// `[agents]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentsConfig {
    /// Payloads (header + output) above this many bytes go to a file; `0` always uses a file.
    pub send_inline_max_bytes: usize,
    /// Directory for context files. `~` and `$VAR`/`${VAR}` are expanded; a relative path is
    /// resolved against the receiving agent pane's cwd (e.g. `.iskra/context` for an agent that
    /// is sandboxed to its worktree). `None` → `$XDG_RUNTIME_DIR/iskra/context`.
    pub context_dir: Option<String>,
    /// `[agents.adapters.<app>]` overrides of the built-in agent adapters (Slice 8A).
    pub adapters: BTreeMap<String, AgentAdapterOverride>,
    /// Preferred reviewer app for `iskra review` (`None` → first installed agent that differs
    /// from the author).
    pub reviewer: Option<String>,
    /// `iskra review` prompt template; `{diff_cmd}`, `{source_app}`, `{branch}` are substituted.
    pub review_prompt: Option<String>,
    /// Recent turns included in an `iskra handoff` brief.
    pub handoff_turns: usize,
    /// Size cap of an `iskra handoff` brief.
    pub handoff_max_bytes: usize,
    /// A `working` agent with no status report for this long is marked stalled (`None` = off).
    pub stall_after: Option<Duration>,
    /// `[agents.approvals]`: explicit per-app (or `"*"` fallback) one-key approve/deny keys,
    /// shared by the Inbox modal and desktop notifications.
    pub approvals: BTreeMap<String, ApprovalKeys>,
}

impl Default for AgentsConfig {
    fn default() -> Self {
        Self {
            send_inline_max_bytes: DEFAULT_SEND_INLINE_MAX_BYTES,
            context_dir: None,
            adapters: BTreeMap::new(),
            reviewer: None,
            review_prompt: None,
            handoff_turns: DEFAULT_HANDOFF_TURNS,
            handoff_max_bytes: DEFAULT_HANDOFF_MAX_BYTES,
            stall_after: Some(DEFAULT_STALL_AFTER),
            approvals: BTreeMap::new(),
        }
    }
}

/// A duration setting that can be turned off: a string `"<n><unit>"` (`ms`, `s`, `m`, `h`; no
/// unit = seconds) or `"off"`, or an integer number of seconds. Zero means off. `None` when the
/// value is invalid.
pub(crate) fn parse_duration_or_off(v: &toml::Value) -> Option<Option<Duration>> {
    if let Some(n) = v.as_i64() {
        let secs = u64::try_from(n).ok()?;
        return Some((secs > 0).then(|| Duration::from_secs(secs)));
    }
    let raw = v.as_str()?.trim().to_ascii_lowercase();
    if matches!(raw.as_str(), "off" | "false" | "never" | "0") {
        return Some(None);
    }
    let split = raw.find(|c: char| !c.is_ascii_digit()).unwrap_or(raw.len());
    let (num, unit) = raw.split_at(split);
    let n: u64 = num.parse().ok()?;
    let d = match unit.trim() {
        "ms" => Duration::from_millis(n),
        "" | "s" => Duration::from_secs(n),
        "m" | "min" => Duration::from_secs(n.checked_mul(60)?),
        "h" => Duration::from_secs(n.checked_mul(3600)?),
        _ => return None,
    };
    Some((!d.is_zero()).then_some(d))
}

pub(crate) fn parse_agents_section(
    tbl: &BTreeMap<String, toml::Value>,
    out: &mut AgentsConfig,
    warnings: &mut Vec<String>,
) {
    for (k, v) in tbl {
        match k.as_str() {
            "send_inline_max_bytes" => match v.as_i64().and_then(|n| usize::try_from(n).ok()) {
                Some(n) => out.send_inline_max_bytes = n,
                None => warnings.push(
                    "`agents.send_inline_max_bytes` must be a non-negative integer".to_string(),
                ),
            },
            "context_dir" => match v.as_str() {
                Some(s) if !s.trim().is_empty() => out.context_dir = Some(s.to_string()),
                _ => warnings.push("`agents.context_dir` must be a non-empty string".to_string()),
            },
            "adapters" => match v.as_table() {
                Some(t) => parse_adapters_table(t, &mut out.adapters, warnings),
                None => warnings.push("`agents.adapters` must be a table".to_string()),
            },
            "reviewer" | "review_prompt" => match v.as_str() {
                Some(s) if !s.trim().is_empty() => {
                    let slot = if k == "reviewer" {
                        &mut out.reviewer
                    } else {
                        &mut out.review_prompt
                    };
                    *slot = Some(s.to_string());
                }
                _ => warnings.push(format!("`agents.{k}` must be a non-empty string")),
            },
            "handoff_turns" => match v.as_i64().and_then(|n| usize::try_from(n).ok()) {
                Some(n @ 1..=50) => out.handoff_turns = n,
                _ => warnings.push("`agents.handoff_turns` must be an integer 1..=50".to_string()),
            },
            "handoff_max_bytes" => match v.as_i64().and_then(|n| usize::try_from(n).ok()) {
                Some(n @ 512..=262_144) => out.handoff_max_bytes = n,
                _ => warnings
                    .push("`agents.handoff_max_bytes` must be an integer 512..=262144".to_string()),
            },
            "stall_after" => match parse_duration_or_off(v) {
                Some(d) => out.stall_after = d,
                None => warnings.push(
                    "`agents.stall_after` must be a duration like \"10m\", \"90s\", \"1h\", \"500ms\", or \"off\""
                        .to_string(),
                ),
            },
            "approvals" => match v.as_table() {
                Some(t) => parse_approvals_table(t, &mut out.approvals, warnings),
                None => warnings.push("`agents.approvals` must be a table".to_string()),
            },
            other => warnings.push(format!("unknown key `agents.{other}`")),
        }
    }
}

fn parse_approval_field(raw: &str) -> Result<Option<ApprovalKey>, ()> {
    if raw.trim().eq_ignore_ascii_case("none") {
        return Ok(None);
    }
    ApprovalKey::parse(raw).map(Some).ok_or(())
}

fn parse_approvals_table(
    tbl: &BTreeMap<String, toml::Value>,
    out: &mut BTreeMap<String, ApprovalKeys>,
    warnings: &mut Vec<String>,
) {
    for (app, val) in tbl {
        let canon = canonical_app(app).to_string();
        if let Some(s) = val.as_str() {
            match parse_approval_field(s) {
                Ok(key) => {
                    out.insert(
                        canon,
                        ApprovalKeys {
                            approve: key,
                            deny: None,
                        },
                    );
                }
                Err(()) => warnings.push(format!(
                    "`agents.approvals.{app}` must be a single character, \"enter\", \"esc\", or \"none\""
                )),
            }
        } else if let Some(sub) = val.as_table() {
            let mut keys = builtin_approval_keys(&canon).unwrap_or_default();
            for (field, fv) in sub {
                match field.as_str() {
                    "approve" => match fv.as_str().map(parse_approval_field) {
                        Some(Ok(k)) => keys.approve = k,
                        _ => warnings.push(format!(
                            "`agents.approvals.{app}.approve` must be a single character, \"enter\", \"esc\", or \"none\""
                        )),
                    },
                    "deny" => match fv.as_str().map(parse_approval_field) {
                        Some(Ok(k)) => keys.deny = k,
                        _ => warnings.push(format!(
                            "`agents.approvals.{app}.deny` must be a single character, \"enter\", \"esc\", or \"none\""
                        )),
                    },
                    other => {
                        warnings.push(format!("unknown key `agents.approvals.{app}.{other}`"))
                    }
                }
            }
            out.insert(canon, keys);
        } else {
            warnings.push(format!(
                "`agents.approvals.{app}` must be a string or a table `{{ approve = ..., deny = ... }}`"
            ));
        }
    }
}

/// Expand a leading `~` and `$VAR` / `${VAR}` references using `env`.
pub fn expand_path(raw: &str, env: &dyn Fn(&str) -> Option<String>) -> Result<String, String> {
    let home = || env("HOME").ok_or_else(|| "`~` used but $HOME is not set".to_string());
    let (prefix, tail) = match raw.strip_prefix('~') {
        Some("") => return home(),
        Some(r) if r.starts_with('/') => (home()?, r),
        _ => (String::new(), raw),
    };
    let mut out = String::with_capacity(prefix.len() + tail.len());
    out.push_str(&prefix);
    let mut chars = tail.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        let braced = chars.peek() == Some(&'{');
        if braced {
            chars.next();
        }
        let mut name = String::new();
        while let Some(&n) = chars.peek() {
            if n.is_ascii_alphanumeric() || n == '_' {
                name.push(n);
                chars.next();
            } else {
                break;
            }
        }
        if braced && chars.next() != Some('}') {
            return Err(format!("unterminated `${{` in `{raw}`"));
        }
        if name.is_empty() {
            if braced {
                return Err(format!("empty `${{}}` in `{raw}`"));
            }
            out.push('$');
            continue;
        }
        let val = env(&name).ok_or_else(|| format!("${name} is not set (in `{raw}`)"))?;
        out.push_str(&val);
    }
    Ok(out)
}

fn process_env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn current_uid() -> Result<u32, String> {
    std::fs::metadata("/proc/self")
        .map(|m| m.uid())
        .map_err(|e| format!("cannot determine current user id: {e}"))
}

enum ResolvedContextDir {
    Absolute(PathBuf),
    RelativeToCwd { base: PathBuf, dir: PathBuf },
}

fn resolve_context_dir_kind(
    cfg: &AgentsConfig,
    target_cwd: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<ResolvedContextDir, String> {
    let Some(raw) = cfg.context_dir.as_deref() else {
        let dir = match env("XDG_RUNTIME_DIR") {
            Some(rt) => Path::new(&rt).join("iskra").join("context"),
            None => std::env::temp_dir().join(format!(
                "iskra-context-{}",
                current_uid()
                    .ok()
                    .map(|u| u.to_string())
                    .or_else(|| env("USER"))
                    .unwrap_or_else(|| "user".to_string())
            )),
        };
        return Ok(ResolvedContextDir::Absolute(dir));
    };
    let expanded = PathBuf::from(expand_path(raw, env)?);
    if expanded.is_absolute() {
        return Ok(ResolvedContextDir::Absolute(expanded));
    }
    if expanded
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(format!(
            "agents.context_dir `{raw}` must not contain `..` segments"
        ));
    }
    if !expanded
        .components()
        .any(|c| matches!(c, Component::Normal(_)))
    {
        return Err(format!(
            "relative agents.context_dir `{raw}` must name a subdirectory"
        ));
    }
    let cwd = target_cwd.ok_or_else(|| {
        format!("agents.context_dir `{raw}` is relative but the agent pane's cwd is unknown")
    })?;
    let cwd_path = Path::new(cwd);
    if !cwd_path.is_absolute()
        || cwd.bytes().any(|b| b < 0x20 || b == 0x7f)
        || cwd_path
            .components()
            .any(|c| matches!(c, Component::ParentDir))
    {
        return Err("target pane cwd is not a clean absolute path".to_string());
    }
    Ok(ResolvedContextDir::RelativeToCwd {
        base: cwd_path.to_path_buf(),
        dir: cwd_path.join(expanded),
    })
}

/// Directory context files go to for an agent whose pane cwd is `target_cwd`.
pub fn resolve_context_dir(
    cfg: &AgentsConfig,
    target_cwd: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<PathBuf, String> {
    match resolve_context_dir_kind(cfg, target_cwd, env)? {
        ResolvedContextDir::Absolute(dir) | ResolvedContextDir::RelativeToCwd { dir, .. } => {
            Ok(dir)
        }
    }
}

fn sanitize_header_field(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// Remove C0 (`U+0000`–`U+001F`), `DEL` (`U+007F`), and C1 (`U+0080`–`U+009F`) control characters
/// other than `LF` (`\n`) and `HT` (`\t`), normalizing `CRLF` to `LF`, before pasting a turn or
/// output inline into a pane. Prevents `ESC`, UTF-8–encoded C1 `CSI` (`U+009B`), and
/// bracketed-paste breakout (`ESC [ 201 ~`).
pub fn sanitize_paste_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                    out.push('\n');
                }
            }
            '\n' | '\t' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// What is being sent: a command's output, an agent's reply (with the agent's `app`), or the
/// user's notes on a pane's text. `own_reply` notes go back to the agent whose reply they quote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextKind<'a> {
    Output,
    Reply { app: Option<&'a str> },
    Notes { own_reply: bool },
}

/// `Output of pane %12 (~/workspace/iskra)` or `Reply from pane %12 (claude-code, ~/wt/x)`, with
/// `$HOME` shortened to `~`. A reply always names its source: the Agent Turn Protocol has no
/// authentication, so the receiver must be able to tell where the text came from.
pub fn context_header(
    source_pane: u64,
    kind: ContextKind<'_>,
    source_cwd: Option<&str>,
    home: Option<&str>,
) -> String {
    let short = source_cwd.map(|cwd| {
        let s = match home.filter(|h| !h.is_empty()) {
            Some(h) if cwd == h => "~".to_string(),
            Some(h) => match cwd.strip_prefix(h).filter(|r| r.starts_with('/')) {
                Some(r) => format!("~{r}"),
                None => cwd.to_string(),
            },
            None => cwd.to_string(),
        };
        sanitize_header_field(&s)
    });
    match kind {
        ContextKind::Output => output_header(source_pane, short.as_deref()),
        ContextKind::Notes { own_reply: true } => "Notes on your reply".to_string(),
        ContextKind::Notes { own_reply: false } => match short {
            Some(short) => format!("Notes on pane %{source_pane} ({short})"),
            None => format!("Notes on pane %{source_pane}"),
        },
        ContextKind::Reply { app } => {
            let clean_app = app.map(sanitize_header_field);
            let detail: Vec<&str> = clean_app
                .as_deref()
                .into_iter()
                .chain(short.as_deref())
                .collect();
            if detail.is_empty() {
                format!("Reply from pane %{source_pane}")
            } else {
                format!("Reply from pane %{source_pane} ({})", detail.join(", "))
            }
        }
    }
}

fn output_header(source_pane: u64, short_cwd: Option<&str>) -> String {
    match short_cwd {
        Some(short) => format!("Output of pane %{source_pane} ({short})"),
        None => format!("Output of pane %{source_pane}"),
    }
}

/// Where a payload should go, decided before any IO.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PayloadPlan {
    Inline(String),
    /// Write `body` to a file; the paste is `"{lead}@{path} "`.
    File {
        lead: String,
        body: String,
    },
}

pub fn plan_payload(header: &str, output: &str, max_inline: usize) -> PayloadPlan {
    let output = output.trim_end_matches(['\n', '\r', ' ']);
    let inline = format!("{header}:\n{output}\n");
    if max_inline > 0 && inline.len() <= max_inline {
        return PayloadPlan::Inline(inline);
    }
    let lines = output.lines().count();
    PayloadPlan::File {
        lead: format!("{header}, {lines} lines: "),
        body: format!("{header}:\n{output}\n"),
    }
}

fn ensure_private_dir(base: Option<&Path>, dir: &Path) -> Result<(), String> {
    let uid = current_uid()?;

    // Verify any existing target before creating anything so a pre-existing symlink is never
    // traversed by recursive creation.
    if let Ok(meta) = std::fs::symlink_metadata(dir)
        && !meta.file_type().is_dir()
    {
        return Err(format!(
            "refusing to write context files to non-directory or symlink {}",
            dir.display()
        ));
    }

    if let Some(base) = base {
        let base_meta = std::fs::metadata(base).map_err(|e| {
            format!(
                "refusing to create relative context_dir: target pane cwd {} is not accessible: {e}",
                base.display()
            )
        })?;
        if !base_meta.is_dir() || base_meta.uid() != uid {
            return Err(format!(
                "refusing to create relative context_dir inside {}: must be an existing directory owned by the current user",
                base.display()
            ));
        }
        let rel = dir.strip_prefix(base).map_err(|_| {
            format!(
                "context directory {} escaped target cwd {}",
                dir.display(),
                base.display()
            )
        })?;
        let mut cur = base.to_path_buf();
        for comp in rel.components() {
            match comp {
                Component::CurDir => continue,
                Component::Normal(part) => cur.push(part),
                _ => {
                    return Err(format!(
                        "invalid relative context directory component in {}",
                        dir.display()
                    ));
                }
            }
            match std::fs::symlink_metadata(&cur) {
                Ok(m) => {
                    if !m.file_type().is_dir() {
                        return Err(format!(
                            "refusing to traverse symlink or non-directory {} inside context path",
                            cur.display()
                        ));
                    }
                    if m.uid() != uid {
                        return Err(format!(
                            "refusing to write context files inside {} owned by another user",
                            cur.display()
                        ));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    std::fs::DirBuilder::new()
                        .mode(0o700)
                        .create(&cur)
                        .map_err(|e| format!("cannot create {}: {e}", cur.display()))?;
                }
                Err(e) => return Err(format!("cannot stat {}: {e}", cur.display())),
            }
        }
    } else {
        // Walk up to the deepest existing ancestor, then create missing components one by one
        // without following symlinks on newly checked components.
        let mut missing = Vec::new();
        let mut ancestor = dir;
        loop {
            match std::fs::symlink_metadata(ancestor) {
                Ok(m) => {
                    if missing.is_empty() && !m.file_type().is_dir() {
                        return Err(format!(
                            "refusing to write context files to non-directory or symlink {}",
                            ancestor.display()
                        ));
                    }
                    // Allow system mount symlinks (e.g. `/var/run -> /run`) on pre-existing
                    // ancestors, but verify the resolved ancestor is a directory.
                    let resolved = std::fs::metadata(ancestor)
                        .map_err(|e| format!("cannot stat {}: {e}", ancestor.display()))?;
                    if !resolved.is_dir() {
                        return Err(format!(
                            "refusing to write context files under non-directory {}",
                            ancestor.display()
                        ));
                    }
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    let Some(name) = ancestor.file_name() else {
                        return Err(format!("cannot create {}", dir.display()));
                    };
                    missing.push(name.to_os_string());
                    let Some(parent) = ancestor.parent() else {
                        return Err(format!("cannot create {}", dir.display()));
                    };
                    ancestor = parent;
                }
                Err(e) => return Err(format!("cannot stat {}: {e}", ancestor.display())),
            }
        }
        let mut cur = ancestor.to_path_buf();
        for part in missing.into_iter().rev() {
            cur.push(part);
            match std::fs::DirBuilder::new().mode(0o700).create(&cur) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let m = std::fs::symlink_metadata(&cur)
                        .map_err(|e| format!("cannot stat {}: {e}", cur.display()))?;
                    if !m.file_type().is_dir() {
                        return Err(format!(
                            "refusing to write context files to non-directory or symlink {}",
                            cur.display()
                        ));
                    }
                }
                Err(e) => return Err(format!("cannot create {}: {e}", cur.display())),
            }
        }
    }

    let meta = std::fs::symlink_metadata(dir)
        .map_err(|e| format!("cannot stat {}: {e}", dir.display()))?;
    if !meta.file_type().is_dir() {
        return Err(format!(
            "refusing to write context files to non-directory or symlink {}",
            dir.display()
        ));
    }
    if meta.uid() != uid {
        return Err(format!(
            "refusing to write context files to {} owned by another user",
            dir.display()
        ));
    }
    if (meta.mode() & 0o077) != 0 {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("cannot tighten permissions on {}: {e}", dir.display()))?;
        let recheck = std::fs::symlink_metadata(dir)
            .map_err(|e| format!("cannot stat {}: {e}", dir.display()))?;
        if !recheck.file_type().is_dir() || recheck.uid() != uid {
            return Err(format!(
                "context directory {} changed during verification",
                dir.display()
            ));
        }
    }
    Ok(())
}

/// Write `body` to a new `0600` file in `dir` (created `0700` if missing) and prune context
/// files older than a day. Returns the file path.
pub fn write_context_file(dir: &Path, source_pane: u64, body: &str) -> Result<PathBuf, String> {
    write_context_file_in(None, dir, source_pane, body)
}

/// Resolve `cfg.context_dir` for `target_cwd` and write a private `0600` context file, enforcing
/// base-directory ownership and symlink checks when `context_dir` is relative to `target_cwd`.
pub fn write_context_file_for(
    cfg: &AgentsConfig,
    target_cwd: Option<&str>,
    source_pane: u64,
    body: &str,
) -> Result<PathBuf, String> {
    match resolve_context_dir_kind(cfg, target_cwd, &process_env)? {
        ResolvedContextDir::Absolute(dir) => write_context_file_in(None, &dir, source_pane, body),
        ResolvedContextDir::RelativeToCwd { base, dir } => {
            write_context_file_in(Some(&base), &dir, source_pane, body)
        }
    }
}

fn write_context_file_in(
    base: Option<&Path>,
    dir: &Path,
    source_pane: u64,
    body: &str,
) -> Result<PathBuf, String> {
    ensure_private_dir(base, dir)?;
    prune_context_files(dir);
    let stamp = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut n = 0u32;
    loop {
        let suffix = if n == 0 {
            String::new()
        } else {
            format!("-{n}")
        };
        let path = dir.join(format!(
            "{CONTEXT_FILE_PREFIX}pane{source_pane}-{stamp}{suffix}.txt"
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(mut f) => {
                f.write_all(body.as_bytes())
                    .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 100 => n += 1,
            Err(e) => return Err(format!("cannot create {}: {e}", path.display())),
        }
    }
}

fn prune_context_files(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with(CONTEXT_FILE_PREFIX) || !name.ends_with(".txt") {
            continue;
        }
        if !entry.file_type().is_ok_and(|ft| ft.is_file()) {
            continue;
        }
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age > CONTEXT_FILE_MAX_AGE);
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Format a file path as an `@path` mention for coding agents, stripping control characters and
/// quoting with `@"..."` when the path contains whitespace or quotes.
pub fn format_at_path(path: &Path) -> String {
    let clean: String = path
        .to_string_lossy()
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    if clean
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '"' | '\''))
    {
        let escaped = clean.replace('\\', "\\\\").replace('"', "\\\"");
        format!("@\"{escaped}\"")
    } else {
        format!("@{clean}")
    }
}

/// Text to paste into the agent for `output` from `source_pane`, writing a context file when it
/// exceeds `cfg.send_inline_max_bytes`. No trailing Enter: the user types the instruction.
pub fn build_context_payload(
    cfg: &AgentsConfig,
    source_pane: u64,
    kind: ContextKind<'_>,
    source_cwd: Option<&str>,
    target_cwd: Option<&str>,
    output: &str,
) -> Result<String, String> {
    let header = context_header(
        source_pane,
        kind,
        source_cwd,
        process_env("HOME").as_deref(),
    );
    match plan_payload(&header, output, cfg.send_inline_max_bytes) {
        PayloadPlan::Inline(text) => Ok(sanitize_paste_text(&text)),
        PayloadPlan::File { lead, body } => {
            let path = write_context_file_for(cfg, target_cwd, source_pane, &body)?;
            Ok(format!("{lead}{} ", format_at_path(&path)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn env_of(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn expands_home_and_env_vars() {
        let env = env_of(&[("HOME", "/home/u"), ("XDG_RUNTIME_DIR", "/run/user/1000")]);
        assert_eq!(expand_path("~", &env).unwrap(), "/home/u");
        assert_eq!(expand_path("~/ctx", &env).unwrap(), "/home/u/ctx");
        assert_eq!(
            expand_path("$XDG_RUNTIME_DIR/iskra", &env).unwrap(),
            "/run/user/1000/iskra"
        );
        assert_eq!(
            expand_path("${HOME}/a$", &env).unwrap(),
            "/home/u/a$".to_string()
        );
        assert_eq!(expand_path("~user/x", &env).unwrap(), "~user/x");
        assert!(expand_path("$NOPE/x", &env).is_err());
        assert!(expand_path("${HOME", &env).is_err());
    }

    #[test]
    fn parses_stall_after_durations_and_off() {
        let parse = |v: &str| {
            let (cfg, warnings) =
                crate::Config::parse_toml(&format!("[agents]\nstall_after = {v}\n")).unwrap();
            (cfg.agents.stall_after, warnings.len())
        };
        assert_eq!(
            crate::Config::default().agents.stall_after,
            Some(Duration::from_secs(600))
        );
        assert_eq!(parse("\"10m\""), (Some(Duration::from_secs(600)), 0));
        assert_eq!(parse("\"90s\""), (Some(Duration::from_secs(90)), 0));
        assert_eq!(parse("\"1h\""), (Some(Duration::from_secs(3600)), 0));
        assert_eq!(parse("\"250ms\""), (Some(Duration::from_millis(250)), 0));
        assert_eq!(parse("\"45\""), (Some(Duration::from_secs(45)), 0));
        assert_eq!(parse("120"), (Some(Duration::from_secs(120)), 0));
        assert_eq!(parse("\"off\""), (None, 0));
        assert_eq!(parse("0"), (None, 0));
        assert_eq!(parse("\"0s\""), (None, 0));
        // Invalid values warn and keep the default.
        for bad in ["\"10 parsecs\"", "\"m\"", "-5", "true"] {
            assert_eq!(parse(bad), (Some(DEFAULT_STALL_AFTER), 1), "{bad}");
        }
    }

    #[test]
    fn resolves_context_dir_default_absolute_and_relative() {
        let env = env_of(&[("HOME", "/home/u"), ("XDG_RUNTIME_DIR", "/run/user/1000")]);
        let mut cfg = AgentsConfig::default();
        assert_eq!(
            resolve_context_dir(&cfg, None, &env).unwrap(),
            PathBuf::from("/run/user/1000/iskra/context")
        );
        cfg.context_dir = Some("~/.cache/iskra/context".into());
        assert_eq!(
            resolve_context_dir(&cfg, None, &env).unwrap(),
            PathBuf::from("/home/u/.cache/iskra/context")
        );
        cfg.context_dir = Some(".iskra/context".into());
        assert_eq!(
            resolve_context_dir(&cfg, Some("/home/u/wt/feat"), &env).unwrap(),
            PathBuf::from("/home/u/wt/feat/.iskra/context")
        );
        assert!(resolve_context_dir(&cfg, None, &env).is_err());
    }

    #[test]
    fn header_shortens_home() {
        assert_eq!(
            context_header(
                12,
                ContextKind::Output,
                Some("/home/u/workspace/iskra"),
                Some("/home/u")
            ),
            "Output of pane %12 (~/workspace/iskra)"
        );
        assert_eq!(
            context_header(3, ContextKind::Output, Some("/home/u"), Some("/home/u")),
            "Output of pane %3 (~)"
        );
        assert_eq!(
            context_header(
                3,
                ContextKind::Output,
                Some("/home/user2/x"),
                Some("/home/u")
            ),
            "Output of pane %3 (/home/user2/x)"
        );
        assert_eq!(
            context_header(3, ContextKind::Output, None, None),
            "Output of pane %3"
        );
        let reply = ContextKind::Reply {
            app: Some("claude-code"),
        };
        assert_eq!(
            context_header(12, reply, Some("/home/u/wt/x"), Some("/home/u")),
            "Reply from pane %12 (claude-code, ~/wt/x)"
        );
        assert_eq!(
            context_header(4, ContextKind::Reply { app: None }, None, None),
            "Reply from pane %4"
        );
        let own = ContextKind::Notes { own_reply: true };
        assert_eq!(
            context_header(5, own, Some("/home/u/x"), Some("/home/u")),
            "Notes on your reply"
        );
        let other = ContextKind::Notes { own_reply: false };
        assert_eq!(
            context_header(5, other, Some("/home/u/x"), Some("/home/u")),
            "Notes on pane %5 (~/x)"
        );
    }

    #[test]
    fn plans_inline_below_threshold_and_file_above() {
        assert_eq!(
            plan_payload("H", "a\nb\n\n", 100),
            PayloadPlan::Inline("H:\na\nb\n".to_string())
        );
        // Paste sanitization removes C0, DEL, and UTF-8 C1 controls (except LF and HT) and
        // normalizes CRLF, defeating bracketed-paste breakout and C1 CSI injection.
        assert_eq!(
            sanitize_paste_text("ok\r\n\t\x1b[201~evil\x03\x7f\u{009b}31mred\rnext"),
            "ok\n\t[201~evil31mrednext"
        );
        assert_eq!(
            plan_payload("H", "a\nb", 5),
            PayloadPlan::File {
                lead: "H, 2 lines: ".to_string(),
                body: "H:\na\nb\n".to_string(),
            }
        );
        // 0 = always a file.
        assert!(matches!(
            plan_payload("H", "x", 0),
            PayloadPlan::File { .. }
        ));
    }

    #[test]
    fn writes_private_context_file_and_prunes_old_ones() {
        let n = std::process::id();
        let dir = std::env::temp_dir().join(format!("iskra-ctx-test-{n}/nested"));
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
        let stale = {
            std::fs::create_dir_all(&dir).unwrap();
            let p = dir.join(format!("{CONTEXT_FILE_PREFIX}pane1-1.txt"));
            std::fs::write(&p, "old").unwrap();
            let f = std::fs::File::options().write(true).open(&p).unwrap();
            f.set_modified(SystemTime::now() - Duration::from_secs(2 * 24 * 3600))
                .unwrap();
            p
        };
        let keep = dir.join("notes.txt");
        std::fs::write(&keep, "mine").unwrap();

        let a = write_context_file(&dir, 7, "body").unwrap();
        let b = write_context_file(&dir, 7, "body2").unwrap();
        assert_ne!(a, b);
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "body");
        let mode = std::fs::metadata(&a).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(!stale.exists(), "stale context file should be pruned");
        assert!(keep.exists(), "unrelated files are left alone");

        // Symlinks are refused as context directories.
        let link = dir.parent().unwrap().join("link");
        std::os::unix::fs::symlink(&dir, &link).unwrap();
        assert!(write_context_file(&link, 7, "nope").is_err());

        // Pre-existing group/world-accessible dir is tightened to 0700.
        let loose = dir.parent().unwrap().join("loose");
        std::fs::create_dir(&loose).unwrap();
        std::fs::set_permissions(&loose, std::fs::Permissions::from_mode(0o755)).unwrap();
        write_context_file(&loose, 7, "body").unwrap();
        let loose_mode = std::fs::symlink_metadata(&loose).unwrap().mode() & 0o777;
        assert_eq!(loose_mode, 0o700);

        // Relative context_dir rejects symlinked intermediate segments and missing base cwd.
        let base = dir.parent().unwrap().join("worktree");
        std::fs::create_dir(&base).unwrap();
        std::os::unix::fs::symlink(&loose, base.join(".iskra")).unwrap();
        let rel_cfg = AgentsConfig {
            context_dir: Some(".iskra/ctx".into()),
            ..Default::default()
        };
        assert!(write_context_file_for(&rel_cfg, base.to_str(), 7, "nope").is_err());
        let missing = dir.parent().unwrap().join("does-not-exist");
        assert!(write_context_file_for(&rel_cfg, missing.to_str(), 7, "nope").is_err());

        std::fs::remove_dir_all(dir.parent().unwrap()).unwrap();
    }

    #[test]
    fn expand_path_does_not_reexpand_home_and_rejects_relative_traversal() {
        let env = env_of(&[("HOME", "/home/$USER"), ("USER", "evil")]);
        assert_eq!(expand_path("~/ctx", &env).unwrap(), "/home/$USER/ctx");

        let mut cfg = AgentsConfig {
            context_dir: Some("../escape".into()),
            ..Default::default()
        };
        assert!(resolve_context_dir(&cfg, Some("/home/u/wt"), &env).is_err());
        cfg.context_dir = Some(".".into());
        assert!(resolve_context_dir(&cfg, Some("/home/u/wt"), &env).is_err());
        cfg.context_dir = Some(".iskra/ctx".into());
        assert!(resolve_context_dir(&cfg, Some("relative/cwd"), &env).is_err());
        assert!(resolve_context_dir(&cfg, Some("/home/u\n/wt"), &env).is_err());
    }

    #[test]
    fn format_at_path_quotes_whitespace_and_strips_controls() {
        assert_eq!(format_at_path(Path::new("/run/ctx.txt")), "@/run/ctx.txt");
        assert_eq!(
            format_at_path(Path::new("/home/u/my proj/ctx.txt")),
            "@\"/home/u/my proj/ctx.txt\""
        );
        assert_eq!(
            format_at_path(Path::new("/tmp/a\"b\nc.txt")),
            "@\"/tmp/a\\\"bc.txt\""
        );
    }
}
