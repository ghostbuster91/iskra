//! `[open]`: where a path or address someone asked to open goes (ADR-0031).
//!
//! One router serves `iskra open <target>`, the GUI's clicks and hints, and `iskra.open(...)` in
//! Lua. A target is classified ([`parse_open_target`]), resolved by the host into a
//! [`ResolvedTarget`] (the CLI with a `stat`, the GUI through the server's `LocatePath`), then
//! matched against `[[open.rules]]` in order ([`OpenConfig::route`]). The first rule that
//! matches says what to do ([`OpenAction`]); when none does, `default_file`, `default_dir` or
//! `default_uri` does. Everything here is pure: no filesystem, no sockets, so the daemon never
//! evaluates a rule and every host matches the same way.

use std::collections::BTreeMap;

use iskra_proto::{
    PaneId, SessionOverview, SplitAxis, WireOpenAsk, WireOpenPlace, WireRequest, check_pane_env,
};

use crate::value::Value;
use crate::{CommandTarget, parse_command_line, parse_command_target};

/// What an opened target is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetKind {
    File,
    Dir,
    Uri,
}

impl TargetKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Dir => "dir",
            Self::Uri => "uri",
        }
    }
}

/// What a target text names before anything about it is looked up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedTarget {
    /// `iskra://pane/<id>`: a pane of the server showing it.
    PaneLink(u64),
    /// An address with a scheme other than `file:`.
    Uri { uri: String, scheme: String },
    /// A filesystem path, as written (relative, `~/`, or absolute), and the 1-based position a
    /// `:line[:col]` suffix gave (0 where none did).
    Path { path: String, line: u32, col: u32 },
}

/// What a pane link starts with.
pub const PANE_LINK_PREFIX: &str = "iskra://pane/";

/// Longest target text accepted.
pub const MAX_TARGET_BYTES: usize = 4096;

/// Classify `raw`: a pane link, an address, or a path with an optional `:line[:col]`.
pub fn parse_open_target(raw: &str) -> Result<ParsedTarget, String> {
    if raw.is_empty() {
        return Err("nothing to open".to_string());
    }
    if raw.len() > MAX_TARGET_BYTES {
        return Err(format!("target is longer than {MAX_TARGET_BYTES} bytes"));
    }
    if raw.chars().any(char::is_control) {
        return Err("target has control characters in it".to_string());
    }
    if let Some(id) = raw.strip_prefix(PANE_LINK_PREFIX) {
        // `u64::from_str` takes a leading `+`.
        if id.bytes().all(|b| b.is_ascii_digit())
            && let Ok(id) = id.parse::<u64>()
        {
            return Ok(ParsedTarget::PaneLink(id));
        }
        return Err(format!("`{raw}` is not a pane link (iskra://pane/<id>)"));
    }
    if let Some((_, path)) = split_file_uri(raw) {
        if path.chars().any(char::is_control) {
            return Err("target has control characters in it".to_string());
        }
        return Ok(ParsedTarget::Path {
            path,
            line: 0,
            col: 0,
        });
    }
    if let Some(scheme) = uri_scheme(raw) {
        if raw.chars().any(char::is_whitespace) {
            return Err("an address has no blanks in it".to_string());
        }
        return Ok(ParsedTarget::Uri {
            uri: raw.to_string(),
            scheme,
        });
    }
    let (path, line, col) = split_location(raw);
    Ok(ParsedTarget::Path {
        path: path.to_string(),
        line,
        col,
    })
}

/// The lowercase scheme of an address: `<scheme>://...`, or `mailto:`/`tel:`-style
/// `<scheme>:<rest>` for the few schemes that have no `//`. `None` for anything else, a path
/// like `src/a.rs:12` or `C:` included.
fn uri_scheme(raw: &str) -> Option<String> {
    let (scheme, rest) = raw.split_once(':')?;
    let mut chars = scheme.chars();
    let valid = chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
        && scheme.len() >= 2;
    if !valid {
        return None;
    }
    let scheme = scheme.to_ascii_lowercase();
    let opaque = matches!(scheme.as_str(), "mailto" | "tel" | "sms" | "magnet" | "urn");
    let has_rest = rest
        .strip_prefix("//")
        .map_or(opaque && !rest.is_empty(), |r| !r.is_empty());
    has_rest.then_some(scheme)
}

/// Split `path:line[:col]` into the path and its 1-based position (0 when not given).
pub fn split_location(hint: &str) -> (&str, u32, u32) {
    let mut path = hint;
    let mut nums: Vec<u32> = Vec::new();
    while nums.len() < 2 {
        match path.rsplit_once(':') {
            Some((head, tail)) if !head.is_empty() => match tail.parse::<u32>() {
                Ok(n) => {
                    nums.push(n);
                    path = head;
                }
                Err(_) => break,
            },
            _ => break,
        }
    }
    match nums.as_slice() {
        [line] => (path, *line, 0),
        [col, line] => (path, *line, *col),
        _ => (path, 0, 0),
    }
}

/// The host, empty when it names none, and the percent-decoded path of a `file:` URI. `None` for a
/// path that is not UTF-8: with its bytes replaced it would name another file.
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
    let path = String::from_utf8(percent_decode(path)).ok()?;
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

/// `file://` + `path`, percent-encoding what a URI path cannot hold as it is.
pub fn file_uri(path: &str) -> String {
    let mut out = String::with_capacity(path.len() + 7);
    out.push_str("file://");
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"/-._~!$&'()*+,;=:@".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// A target with everything a rule matches on and an argv can name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTarget {
    /// The text that was asked to be opened.
    pub raw: String,
    pub kind: TargetKind,
    /// The absolute path of a file or directory, or the whole address.
    pub path: String,
    /// The address, `file://<path>` for a file or directory.
    pub uri: String,
    /// The last path segment (empty for an address with none).
    pub name: String,
    /// [`Self::name`] without its extension.
    pub stem: String,
    /// The extension, lowercase, without the `.`.
    pub ext: String,
    /// The directory a file is in, a directory itself; empty for an address.
    pub dir: String,
    /// Lowercase scheme: `file` for a file or directory.
    pub scheme: String,
    /// 1-based, 0 when not given.
    pub line: u32,
    pub col: u32,
}

impl ResolvedTarget {
    /// A file (`is_dir == false`) or directory at the absolute `path`.
    pub fn path(raw: &str, path: &str, is_dir: bool, line: u32, col: u32) -> Self {
        let trimmed = path.trim_end_matches('/');
        let trimmed = if trimmed.is_empty() { "/" } else { trimmed };
        let name = trimmed.rsplit('/').next().unwrap_or_default().to_string();
        let (stem, ext) = if is_dir {
            (name.clone(), String::new())
        } else {
            split_ext(&name)
        };
        let dir = if is_dir {
            trimmed.to_string()
        } else {
            match trimmed.rsplit_once('/') {
                Some(("", _)) => "/".to_string(),
                Some((parent, _)) => parent.to_string(),
                None => String::new(),
            }
        };
        Self {
            raw: raw.to_string(),
            kind: if is_dir {
                TargetKind::Dir
            } else {
                TargetKind::File
            },
            path: trimmed.to_string(),
            uri: file_uri(trimmed),
            name,
            stem,
            ext,
            dir,
            scheme: "file".to_string(),
            line,
            col,
        }
    }

    /// An address with the lowercase `scheme`.
    pub fn uri(uri: &str, scheme: &str) -> Self {
        let after = uri
            .split_once("://")
            .map_or("", |(_, rest)| rest)
            .split(['?', '#'])
            .next()
            .unwrap_or_default();
        let name = match after.split_once('/') {
            Some((_, path)) => path
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .to_string(),
            None => String::new(),
        };
        let (stem, ext) = split_ext(&name);
        Self {
            raw: uri.to_string(),
            kind: TargetKind::Uri,
            path: uri.to_string(),
            uri: uri.to_string(),
            name,
            stem,
            ext,
            dir: String::new(),
            scheme: scheme.to_ascii_lowercase(),
            line: 0,
            col: 0,
        }
    }

    /// `path[:line[:col]]`, the location an editor opens.
    pub fn location(&self) -> String {
        match (self.line, self.col) {
            (0, _) => self.path.clone(),
            (line, 0) => format!("{}:{line}", self.path),
            (line, col) => format!("{}:{line}:{col}", self.path),
        }
    }
}

fn split_ext(name: &str) -> (String, String) {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => {
            (stem.to_string(), ext.to_ascii_lowercase())
        }
        _ => (name.to_string(), String::new()),
    }
}

/// Which kind of target a rule takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KindFilter {
    File,
    Dir,
    Uri,
    Any,
}

impl KindFilter {
    fn takes(self, kind: TargetKind) -> bool {
        matches!(
            (self, kind),
            (Self::Any, _)
                | (Self::File, TargetKind::File)
                | (Self::Dir, TargetKind::Dir)
                | (Self::Uri, TargetKind::Uri)
        )
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Dir => "dir",
            Self::Uri => "uri",
            Self::Any => "any",
        }
    }
}

/// What iskra itself knows how to do with a target (`use = "..."`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Builtin {
    /// A pane of this tab that serves the `open` RPC method, else a Neovim running in this tab,
    /// else a new pane running `[editor]`.
    Editor,
    /// A new pane running `[editor]`.
    EditorSpawn,
    /// The desktop's opener (`xdg-open`), for addresses and local files.
    Desktop,
    /// `cd` at the shell prompt of the pane it was opened from, else a new shell there.
    Cd,
    /// The clipboard.
    Yank,
}

impl Builtin {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "editor" => Some(Self::Editor),
            "editor_spawn" => Some(Self::EditorSpawn),
            "desktop" => Some(Self::Desktop),
            "cd" => Some(Self::Cd),
            "yank" => Some(Self::Yank),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Editor => "editor",
            Self::EditorSpawn => "editor_spawn",
            Self::Desktop => "desktop",
            Self::Cd => "cd",
            Self::Yank => "yank",
        }
    }
}

/// Which panes a `rpc` rule looks in for one serving its method.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RpcScope {
    /// The tab of the pane it was opened from.
    #[default]
    Tab,
    /// Every tab of that pane's session.
    Session,
}

/// Where a new pane goes and how it starts. Every field is optional in the config; `None`
/// leaves the choice to the action (`[editor].in` for the editor, a side split for `run`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Placement {
    pub target: Option<CommandTarget>,
    /// The share the split pane keeps, 0.1 to 0.9.
    pub ratio: Option<f32>,
    /// A popup's size, in percent of the window.
    pub width: Option<u8>,
    pub height: Option<u8>,
    /// Focus the pane opened or reused; on unless said otherwise.
    pub focus: Option<bool>,
    /// The new pane's directory, with placeholders (`"{dir}"`). When `None` it is the source
    /// pane's, but a tab starts where `[terminal] new_tab_cwd` says.
    pub cwd: Option<String>,
    /// A new tab's name, with placeholders.
    pub tab_name: Option<String>,
    pub env: Vec<(String, String)>,
}

impl Placement {
    pub fn focus(&self) -> bool {
        self.focus.unwrap_or(true)
    }

    pub fn ratio(&self) -> f32 {
        self.ratio.unwrap_or(0.5)
    }

    pub fn width(&self) -> u8 {
        self.width.unwrap_or(85)
    }

    pub fn height(&self) -> u8 {
        self.height.unwrap_or(80)
    }
}

/// What a matched rule (or a default) does with a target.
#[derive(Debug, Clone, PartialEq)]
pub enum OpenAction {
    /// Start `argv` (placeholders expanded by [`expand_open_argv`]) in a new pane.
    Run {
        argv: Vec<String>,
        placement: Placement,
    },
    /// A built-in strategy; `placement` is where a pane it starts goes.
    Use {
        builtin: Builtin,
        placement: Placement,
    },
    /// Call `method` on the first pane in `scope` that serves it, with
    /// `{ path, line, col, uri, kind }` as its params; `fallback` when none does.
    Rpc {
        method: String,
        scope: RpcScope,
        focus: Option<bool>,
        fallback: Option<Box<OpenAction>>,
    },
    /// A function of `config.lua` (`run = function(target, ctx) ... end`), by the name its Lua
    /// state keeps it under: where it stands in the config. It may decline, and the rules after
    /// its rule are tried.
    Lua(String),
}

impl OpenAction {
    pub fn builtin(builtin: Builtin) -> Self {
        Self::Use {
            builtin,
            placement: Placement::default(),
        }
    }

    /// One line saying what it does, for `iskra open --list` and `--dry-run`.
    pub fn describe(&self) -> String {
        match self {
            Self::Run { argv, placement } => {
                format!("run {:?} in {}", argv, target_name(placement.target))
            }
            Self::Use { builtin, .. } => format!("use {}", builtin.as_str()),
            Self::Rpc {
                method, fallback, ..
            } => match fallback {
                Some(f) => format!("rpc {method}, else {}", f.describe()),
                None => format!("rpc {method}"),
            },
            Self::Lua(name) => format!("lua {name}"),
        }
    }

    /// The `"action"` word of `iskra open --json`.
    pub const fn kind_name(&self) -> &'static str {
        match self {
            Self::Run { .. } => "run",
            Self::Use { .. } => "use",
            Self::Rpc { .. } => "rpc",
            Self::Lua(_) => "lua",
        }
    }
}

/// The config name of where a pane goes (`None`: the action's own default).
pub fn target_name(target: Option<CommandTarget>) -> &'static str {
    match target {
        None => "default",
        Some(CommandTarget::Popup) => "popup",
        Some(CommandTarget::Tab) => "tab",
        Some(CommandTarget::Split(SplitAxis::Horizontal)) => "split_horizontal",
        Some(CommandTarget::Split(SplitAxis::Vertical)) => "split_vertical",
    }
}

/// One `[[open.rules]]` entry. Every matcher given must match (an empty one matches
/// everything); within one matcher, any of its values may.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenRule {
    pub name: Option<String>,
    pub kind: KindFilter,
    /// Globs: without a `/` against the name (of an address, also against all of it), with one
    /// against the whole path or address.
    pub globs: Vec<String>,
    /// Lowercase, without the `.`.
    pub exts: Vec<String>,
    /// Lowercase.
    pub schemes: Vec<String>,
    /// Where it must be opened from.
    pub source: SourceFilter,
    pub action: OpenAction,
}

/// The `source.host` of a rule, and the `host` a Lua opener is told, for the machine that routes.
pub const LOCAL_HOST: &str = "local";

/// Where a target is opened from: what a rule's `source` is matched against.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OpenSource<'a> {
    /// The directory of the pane it is opened from, when known.
    pub cwd: Option<&'a str>,
    /// The host that pane is on, as whoever routes names it (`[remote] hosts`, `iskra remote
    /// <host>`). `None` on the machine that routes.
    pub host: Option<&'a str>,
}

/// A rule's `source`. A list left empty takes every source.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SourceFilter {
    /// Globs against the source pane's directory.
    pub cwd: Vec<String>,
    /// [`LOCAL_HOST`] for the machine that routes, or globs against the name of another host.
    pub host: Vec<String>,
}

impl SourceFilter {
    fn takes(&self, from: OpenSource<'_>) -> bool {
        if !self.cwd.is_empty() {
            let Some(cwd) = from.cwd else {
                return false;
            };
            let cwd = cwd.trim_end_matches('/');
            if !self.cwd.iter().any(|g| glob_match(g, cwd)) {
                return false;
            }
        }
        self.host.is_empty()
            || self.host.iter().any(|g| match from.host {
                None => g == LOCAL_HOST,
                Some(host) => g != LOCAL_HOST && glob_match(g, host),
            })
    }
}

impl OpenRule {
    /// Whether this rule takes `t`, opened from `from`.
    pub fn matches(&self, t: &ResolvedTarget, from: OpenSource<'_>) -> bool {
        self.takes(t) && self.source.takes(from)
    }

    /// Whether this rule takes `t` from some source.
    fn takes(&self, t: &ResolvedTarget) -> bool {
        if !self.kind.takes(t.kind) {
            return false;
        }
        if !self.exts.is_empty() && !self.exts.contains(&t.ext) {
            return false;
        }
        if !self.schemes.is_empty() && !self.schemes.contains(&t.scheme) {
            return false;
        }
        if !self.globs.is_empty() {
            let hit = self.globs.iter().any(|g| {
                (!g.contains('/') && glob_match(g, &t.name))
                    || ((g.contains('/') || t.kind == TargetKind::Uri) && glob_match(g, &t.path))
            });
            if !hit {
                return false;
            }
        }
        true
    }

    /// The rule's name, or its place in the list for one without.
    pub fn label(&self, index: usize) -> String {
        self.name
            .clone()
            .unwrap_or_else(|| format!("#{}", index + 1))
    }
}

/// `[open]`.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenConfig {
    /// `[[open.rules]]`, in order.
    pub rules: Vec<OpenRule>,
    pub default_file: OpenAction,
    pub default_dir: OpenAction,
    pub default_uri: OpenAction,
    /// Whether a route that opens a popup may replace the one that is open, ending the program
    /// in it (maybe the file manager that asked). Off, such a route is refused instead.
    pub replace_popup: bool,
}

impl Default for OpenConfig {
    fn default() -> Self {
        Self {
            rules: Vec::new(),
            default_file: OpenAction::builtin(Builtin::Editor),
            default_dir: OpenAction::builtin(Builtin::Cd),
            default_uri: OpenAction::builtin(Builtin::Desktop),
            replace_popup: true,
        }
    }
}

/// What a target routes to: the rule (its index in [`OpenConfig::rules`]), or the default.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Route<'a> {
    pub rule: Option<usize>,
    pub action: &'a OpenAction,
}

impl OpenConfig {
    /// The first rule from index `from` on that takes `t`, or the default for its kind. A Lua
    /// opener that declines is passed over by routing again from the index after its rule.
    pub fn route(&self, t: &ResolvedTarget, source: OpenSource<'_>, from: usize) -> Route<'_> {
        for (i, rule) in self.rules.iter().enumerate().skip(from) {
            if rule.matches(t, source) {
                return Route {
                    rule: Some(i),
                    action: &rule.action,
                };
            }
        }
        Route {
            rule: None,
            action: self.default_for(t.kind),
        }
    }

    /// Whether the rules or the default say what to do with `address`, other than handing it to the
    /// desktop, which takes only some schemes.
    pub fn takes_address(&self, address: &str) -> bool {
        let Some(scheme) = uri_scheme(address) else {
            return false;
        };
        let target = ResolvedTarget::uri(address, &scheme);
        let to_desktop = |action: &OpenAction| {
            matches!(
                action,
                OpenAction::Use {
                    builtin: Builtin::Desktop,
                    ..
                }
            )
        };
        !to_desktop(&self.default_uri)
            || self
                .rules
                .iter()
                .any(|r| !to_desktop(&r.action) && r.takes(&target))
    }

    pub fn default_for(&self, kind: TargetKind) -> &OpenAction {
        match kind {
            TargetKind::File => &self.default_file,
            TargetKind::Dir => &self.default_dir,
            TargetKind::Uri => &self.default_uri,
        }
    }

    /// The index of the rule called `name`.
    pub fn rule_named(&self, name: &str) -> Option<usize> {
        self.rules
            .iter()
            .position(|r| r.name.as_deref() == Some(name))
    }
}

/// Glob match: `*` and `?` stop at `/`, `**` does not; `[abc]`, `[a-z]` and `[!a]` are classes.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let tokens = glob_tokens(pattern);
    let text: Vec<char> = text.chars().collect();
    // `reach[j]`: the tokens so far can end right before `text[j]`.
    let mut reach = vec![false; text.len() + 1];
    reach[0] = true;
    for token in &tokens {
        let mut next = vec![false; text.len() + 1];
        match token {
            Glob::Star { cross } => {
                let mut on = false;
                for j in 0..=text.len() {
                    if reach[j] {
                        on = true;
                    }
                    next[j] = on;
                    if j < text.len() && !*cross && text[j] == '/' {
                        on = false;
                    }
                }
            }
            Glob::Dirs => {
                let mut seen = false;
                for j in 0..=text.len() {
                    next[j] = reach[j] || (seen && j > 0 && text[j - 1] == '/');
                    if reach[j] {
                        seen = true;
                    }
                }
            }
            one => {
                for j in 0..text.len() {
                    if reach[j] && one.takes(text[j]) {
                        next[j + 1] = true;
                    }
                }
            }
        }
        reach = next;
    }
    reach[text.len()]
}

enum Glob {
    Char(char),
    Any,
    Star {
        cross: bool,
    },
    /// `**/`: nothing, or anything that ends in `/`.
    Dirs,
    Class {
        ranges: Vec<(char, char)>,
        negated: bool,
    },
}

impl Glob {
    fn takes(&self, c: char) -> bool {
        match self {
            Self::Char(want) => *want == c,
            Self::Any => c != '/',
            Self::Class { ranges, negated } => {
                c != '/' && ranges.iter().any(|&(lo, hi)| lo <= c && c <= hi) != *negated
            }
            Self::Star { .. } | Self::Dirs => true,
        }
    }
}

fn glob_tokens(pattern: &str) -> Vec<Glob> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                let cross = chars.get(i + 1) == Some(&'*');
                i += if cross { 2 } else { 1 };
                // `**/` matches nothing too, so `**/*.rs` takes `main.rs` as well as `a/main.rs`.
                if cross && chars.get(i) == Some(&'/') {
                    i += 1;
                    out.push(Glob::Dirs);
                    continue;
                }
                out.push(Glob::Star { cross });
            }
            '?' => {
                out.push(Glob::Any);
                i += 1;
            }
            '[' => match class_end(&chars, i) {
                Some(end) => {
                    let mut j = i + 1;
                    let negated = matches!(chars.get(j), Some('!' | '^'));
                    if negated {
                        j += 1;
                    }
                    let mut ranges = Vec::new();
                    while j < end {
                        if j + 2 < end && chars[j + 1] == '-' {
                            ranges.push((chars[j], chars[j + 2]));
                            j += 3;
                        } else {
                            ranges.push((chars[j], chars[j]));
                            j += 1;
                        }
                    }
                    out.push(Glob::Class { ranges, negated });
                    i = end + 1;
                }
                None => {
                    out.push(Glob::Char('['));
                    i += 1;
                }
            },
            c => {
                out.push(Glob::Char(c));
                i += 1;
            }
        }
    }
    out
}

/// Index of the `]` closing a class opened at `open`; a `]` right after `[` or `[!` is a
/// member.
fn class_end(chars: &[char], open: usize) -> Option<usize> {
    let mut j = open + 1;
    if matches!(chars.get(j), Some('!' | '^')) {
        j += 1;
    }
    if chars.get(j) == Some(&']') {
        j += 1;
    }
    (j..chars.len()).find(|&k| chars[k] == ']')
}

/// Placeholders an argv, `cwd` or `tab_name` may name.
pub const PLACEHOLDERS: &[&str] = &[
    "path",
    "raw",
    "uri",
    "dir",
    "name",
    "stem",
    "ext",
    "line",
    "col",
    "scheme",
    "source_pane",
];

/// Replace `{path}`, `{line}`, ... in `text`, in one pass, so nothing a value holds is read as
/// a placeholder. An unknown `{word}` stays as it is.
pub fn expand_text(text: &str, t: &ResolvedTarget, source_pane: Option<u64>) -> String {
    expand_placeholders(text, |name| placeholder(name, t, source_pane))
}

/// Replace each `{name}` in `text` that `value` knows, in one pass. The rest stays as it is.
pub fn expand_placeholders(text: &str, mut value: impl FnMut(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after
            .find('}')
            .and_then(|end| Some((value(&after[..end])?, end)))
        {
            Some((value, end)) => {
                out.push_str(&value);
                rest = &after[end + 1..];
            }
            None => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn placeholder(name: &str, t: &ResolvedTarget, source_pane: Option<u64>) -> Option<String> {
    Some(match name {
        "path" => t.path.clone(),
        "raw" => t.raw.clone(),
        "uri" => t.uri.clone(),
        "dir" => t.dir.clone(),
        "name" => t.name.clone(),
        "stem" => t.stem.clone(),
        "ext" => t.ext.clone(),
        "line" => t.line.max(1).to_string(),
        "col" => t.col.max(1).to_string(),
        "scheme" => t.scheme.clone(),
        "source_pane" => source_pane.map(|p| p.to_string()).unwrap_or_default(),
        _ => return None,
    })
}

/// The argv a `run` rule starts for `t`. Each argument is expanded with [`expand_text`]; an
/// argument that is exactly `{+line}` becomes `+<line>`, or is left out when no line was given.
/// When no argument names `{path}`, `{uri}` or `{raw}`, the path is added last. An
/// argument that the target makes start with `-` gets a `--` before it, so a program never reads
/// it as an option.
pub fn expand_open_argv(
    argv: &[String],
    t: &ResolvedTarget,
    source_pane: Option<u64>,
) -> Vec<String> {
    let names_target = argv
        .iter()
        .any(|a| a.contains("{path}") || a.contains("{uri}") || a.contains("{raw}"));
    let mut out = Vec::with_capacity(argv.len() + 2);
    let mut ended_options = false;
    let push_target = |out: &mut Vec<String>, value: String, ended: &mut bool| {
        if value.starts_with('-') && !*ended {
            out.push("--".to_string());
            *ended = true;
        }
        out.push(value);
    };
    for (i, arg) in argv.iter().enumerate() {
        if arg == "{+line}" {
            if t.line > 0 {
                out.push(format!("+{}", t.line));
            }
            continue;
        }
        if arg == "--" {
            ended_options = true;
        }
        let expanded = expand_text(arg, t, source_pane);
        // An option that the rule itself spells out starts with `-` before it is expanded.
        if i > 0 && !arg.starts_with('-') {
            push_target(&mut out, expanded, &mut ended_options);
        } else {
            out.push(expanded);
        }
    }
    if !names_target {
        push_target(&mut out, t.path.clone(), &mut ended_options);
    }
    out
}

impl Placement {
    /// `self` with every field `over` sets taken from `over` (command-line flags, `iskra.open`
    /// options).
    pub fn overlaid(&self, over: &Placement) -> Placement {
        Placement {
            target: over.target.or(self.target),
            ratio: over.ratio.or(self.ratio),
            width: over.width.or(self.width),
            height: over.height.or(self.height),
            focus: over.focus.or(self.focus),
            cwd: over.cwd.clone().or_else(|| self.cwd.clone()),
            tab_name: over.tab_name.clone().or_else(|| self.tab_name.clone()),
            env: if over.env.is_empty() {
                self.env.clone()
            } else {
                over.env.clone()
            },
        }
    }
}

impl From<CommandTarget> for WireOpenPlace {
    fn from(target: CommandTarget) -> Self {
        match target {
            CommandTarget::Split(axis) => Self::Split(axis),
            CommandTarget::Tab => Self::Tab,
            CommandTarget::Popup => Self::Popup,
        }
    }
}

impl From<WireOpenPlace> for CommandTarget {
    fn from(place: WireOpenPlace) -> Self {
        match place {
            WireOpenPlace::Split(axis) => Self::Split(axis),
            WireOpenPlace::Tab => Self::Tab,
            WireOpenPlace::Popup => Self::Popup,
        }
    }
}

impl Placement {
    /// What `ask` says over a rule's placement (ADR-0039). A size out of range is left to the
    /// rule: the ask comes from a program in a pane.
    pub fn of_ask(ask: &WireOpenAsk) -> Self {
        let size = |pct: Option<u8>| pct.filter(|p| (10..=100).contains(p));
        Self {
            target: ask.place.map(CommandTarget::from),
            ratio: ask
                .ratio_permille
                .filter(|r| (100..=900).contains(r))
                .map(|r| f32::from(r) / 1000.0),
            width: size(ask.width),
            height: size(ask.height),
            focus: ask.focus,
            ..Self::default()
        }
    }
}

/// Where a route's new pane goes, and the pane it was opened from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpawnSite {
    /// The session to open it in; the client's own when `None`.
    pub session: Option<String>,
    /// The pane a split splits: the source pane when it is tiled; `None` (the active tab's
    /// focused pane) when it is the floating popup, which cannot be split.
    pub split_pane: Option<PaneId>,
    /// Given to the new pane as `ISKRA_SOURCE_PANE`.
    pub source_pane: Option<PaneId>,
    /// The source pane's directory. The server knows it for a split, but not for a popup.
    pub source_cwd: Option<String>,
}

impl SpawnSite {
    /// The site for opening from `source` of a server whose sessions are `sessions`.
    pub fn of(sessions: &[SessionOverview], source: Option<PaneId>) -> Self {
        let Some(source) = source else {
            return Self::default();
        };
        let source_cwd = pane_cwd(sessions, source);
        for s in sessions {
            if s.tabs
                .iter()
                .any(|t| t.panes.iter().any(|p| p.id == source))
            {
                return Self {
                    session: Some(s.name.clone()),
                    split_pane: Some(source),
                    source_pane: Some(source),
                    source_cwd,
                };
            }
            if s.floating.as_ref().is_some_and(|p| p.id == source) {
                return Self {
                    session: Some(s.name.clone()),
                    split_pane: None,
                    source_pane: Some(source),
                    source_cwd,
                };
            }
        }
        Self {
            source_pane: Some(source),
            ..Self::default()
        }
    }
}

/// The request that starts `argv` for `t` as `placement` says, `fallback` saying where when it
/// does not.
pub fn spawn_request(
    argv: Vec<String>,
    placement: &Placement,
    fallback: CommandTarget,
    t: &ResolvedTarget,
    site: &SpawnSite,
) -> WireRequest {
    let source = site.source_pane.map(|p| p.0);
    let mut env = placement.env.clone();
    if let Some(pane) = site.source_pane {
        env.push(("ISKRA_SOURCE_PANE".to_string(), pane.0.to_string()));
    }
    let cwd = placement.cwd.as_deref().map(|c| expand_text(c, t, source));
    let command = Some(argv);
    match placement.target.unwrap_or(fallback) {
        CommandTarget::Popup => WireRequest::OpenPopup {
            session: site.session.clone(),
            width_pct: placement.width(),
            height_pct: placement.height(),
            cwd: cwd.or_else(|| site.source_cwd.clone()),
            command,
            env,
        },
        CommandTarget::Split(axis) => WireRequest::SplitPane {
            session: site.session.clone(),
            pane: site.split_pane,
            axis,
            ratio: placement.ratio(),
            cwd,
            command,
            env,
            focus: placement.focus(),
        },
        CommandTarget::Tab => WireRequest::NewTab {
            session: site.session.clone(),
            name: placement
                .tab_name
                .as_deref()
                .map(|n| expand_text(n, t, source)),
            cwd,
            command,
            env,
            focus: placement.focus(),
        },
    }
}

/// How long opening waits for the pane that serves the method, which may be stopped, before it goes
/// on with what comes next.
pub const RPC_TIMEOUT_MS: u32 = 5_000;

/// The params of an `open` RPC call: `{ "path", "line", "col", "uri", "kind" }`.
pub fn rpc_params_json(t: &ResolvedTarget) -> String {
    serde_json::json!({
        "path": t.path,
        "line": t.line,
        "col": t.col,
        "uri": t.uri,
        "kind": t.kind.as_str(),
    })
    .to_string()
}

/// The pane that serves `method` nearest to `source`: another pane of its tab first, then
/// `source` itself, then (with [`RpcScope::Session`]) the session's other tabs. A floating
/// `source` counts as being in its session's active tab.
pub fn find_rpc_pane(
    sessions: &[SessionOverview],
    source: PaneId,
    method: &str,
    scope: RpcScope,
) -> Option<PaneId> {
    let serves = |p: &&iskra_proto::PaneOverview| p.rpc_methods.iter().any(|m| m == method);
    for s in sessions {
        let floating = s.floating.as_ref().is_some_and(|p| p.id == source);
        let Some(home) = s.tabs.iter().position(|t| {
            t.panes.iter().any(|p| p.id == source) || (floating && t.id == s.active_tab)
        }) else {
            continue;
        };
        let tab = &s.tabs[home];
        // A popup is over the active tab; a method it serves itself comes first (matching
        // `same_tab_editor_candidates`). For a tiled source, sibling panes come before `source`.
        let near = s
            .floating
            .iter()
            .filter(|p| p.id == source)
            .chain(tab.panes.iter().filter(|p| p.id != source))
            .chain(tab.panes.iter().filter(|p| p.id == source));
        if let Some(p) = near.clone().find(serves) {
            return Some(p.id);
        }
        if scope == RpcScope::Session {
            return s
                .tabs
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != home)
                .flat_map(|(_, t)| &t.panes)
                .find(serves)
                .map(|p| p.id);
        }
        return None;
    }
    None
}

/// URI schemes `use = "desktop"` hands to the desktop's opener; anything else is refused, so a
/// link in a terminal cannot start an application by its own scheme.
pub const DESKTOP_SCHEMES: &[&str] = &["https", "http", "ftps", "ftp", "file", "mailto"];

/// What `use = "desktop"` gives the desktop's opener for `t`, or why it will not.
pub fn desktop_address(t: &ResolvedTarget) -> Result<String, String> {
    if !DESKTOP_SCHEMES.contains(&t.scheme.as_str()) {
        return Err(format!(
            "the desktop is not trusted with `{}:` addresses; a rule can `run` a program for them",
            t.scheme
        ));
    }
    // The scheme as the desktop's allowlist spells it (`HTTPS://` is `https://`).
    let rest = t.uri.get(t.scheme.len()..).unwrap_or_default();
    Ok(format!("{}{rest}", t.scheme))
}

/// Whether the session a [`SpawnSite`] opens in has a popup open, which a new popup would
/// replace (ending the program in it, maybe the one that asked to open something).
pub fn popup_is_open(sessions: &[SessionOverview], site: &SpawnSite) -> bool {
    sessions
        .iter()
        .find(|s| match &site.session {
            Some(name) => s.name == *name,
            None => s.last_used,
        })
        .is_some_and(|s| s.floating.is_some())
}

/// The name of the session `pane` is in.
pub fn session_of(sessions: &[SessionOverview], pane: PaneId) -> Option<&str> {
    sessions
        .iter()
        .find(|s| {
            s.tabs.iter().any(|t| t.panes.iter().any(|p| p.id == pane))
                || s.floating.as_ref().is_some_and(|p| p.id == pane)
        })
        .map(|s| s.name.as_str())
}

/// The directory `pane` was last seen in.
pub fn pane_cwd(sessions: &[SessionOverview], pane: PaneId) -> Option<String> {
    sessions
        .iter()
        .flat_map(|s| s.tabs.iter().flat_map(|t| &t.panes).chain(&s.floating))
        .find(|p| p.id == pane)
        .and_then(|p| p.cwd.clone())
}

/// Keys of a rule, and of an action table (`default_*`, a Lua opener's answer).
const MATCH_KEYS: &[&str] = &["name", "kind", "match", "ext", "scheme", "source"];
const SOURCE_KEYS: &[&str] = &["cwd", "host"];
const ACTION_KEYS: &[&str] = &["run", "use", "rpc"];
const PLACEMENT_KEYS: &[&str] = &[
    "in", "ratio", "width", "height", "focus", "cwd", "tab_name", "env",
];

/// Read `[open]` into `out`.
pub(crate) fn parse_open_section(
    tbl: &BTreeMap<String, Value>,
    out: &mut OpenConfig,
    warnings: &mut Vec<String>,
) {
    for (k, v) in tbl {
        match k.as_str() {
            "rules" => {
                let Some(items) = v.as_array() else {
                    warnings.push("`open.rules` must be an array of tables".to_string());
                    continue;
                };
                for (i, item) in items.iter().enumerate() {
                    let key = format!("open.rules[{}]", i + 1);
                    let Some(rule) = item.as_table() else {
                        warnings.push(format!("`{key}` must be a table"));
                        continue;
                    };
                    match parse_rule(&key, rule) {
                        Ok(rule) => {
                            if let Some(name) = &rule.name
                                && out.rules.iter().any(|r| r.name.as_ref() == Some(name))
                            {
                                warnings.push(format!(
                                    "`{key}`: a rule named `{name}` comes before it; names are unique"
                                ));
                                continue;
                            }
                            out.rules.push(rule);
                        }
                        Err(problems) => warnings.extend(problems),
                    }
                }
            }
            "default_file" | "default_dir" | "default_uri" => {
                let key = format!("open.{k}");
                let Some(t) = v.as_table() else {
                    warnings.push(format!(
                        "`{key}` must be a table like {{ use = \"editor\" }}"
                    ));
                    continue;
                };
                let mut problems = Vec::new();
                validate_action_table_keys(&key, t, &mut problems);
                match parse_action(&key, t, &mut problems) {
                    Some(action) if problems.is_empty() => match k.as_str() {
                        "default_file" => out.default_file = action,
                        "default_dir" => out.default_dir = action,
                        _ => out.default_uri = action,
                    },
                    _ => warnings.extend(problems),
                }
            }
            "replace_popup" => match v.as_bool() {
                Some(b) => out.replace_popup = b,
                None => warnings.push("`open.replace_popup` must be true or false".to_string()),
            },
            other => warnings.push(format!("unknown key `open.{other}`")),
        }
    }
}

/// One rule. Problems in it drop the whole rule: half a rule would open things somewhere the
/// user did not ask for.
pub fn parse_rule(key: &str, t: &BTreeMap<String, Value>) -> Result<OpenRule, Vec<String>> {
    let mut problems = Vec::new();
    let name = match t.get("name") {
        None => None,
        Some(Value::String(s)) if valid_name(s) => Some(s.clone()),
        Some(_) => {
            problems.push(format!(
                "`{key}.name` must be a name of letters, digits, `_`, `-` and `.`"
            ));
            None
        }
    };
    let key = match &name {
        Some(n) => format!("open.rules.{n}"),
        None => key.to_string(),
    };
    for k in t.keys() {
        let known = MATCH_KEYS.contains(&k.as_str())
            || ACTION_KEYS.contains(&k.as_str())
            || PLACEMENT_KEYS.contains(&k.as_str());
        if !known {
            problems.push(format!("unknown key `{key}.{k}`"));
        }
    }
    let globs = string_list(&format!("{key}.match"), t.get("match"), &mut problems);
    let exts: Vec<String> = string_list(&format!("{key}.ext"), t.get("ext"), &mut problems)
        .into_iter()
        .map(|e| e.trim_start_matches('.').to_ascii_lowercase())
        .collect();
    let schemes: Vec<String> =
        string_list(&format!("{key}.scheme"), t.get("scheme"), &mut problems)
            .into_iter()
            .map(|s| s.trim_end_matches(':').to_ascii_lowercase())
            .collect();
    let source = parse_source(&format!("{key}.source"), t.get("source"), &mut problems);
    let kind = match t.get("kind").map(|v| v.as_str()) {
        None if !schemes.is_empty() && schemes.iter().all(|s| s != "file") => KindFilter::Uri,
        None if !exts.is_empty() => KindFilter::File,
        None => KindFilter::Any,
        Some(Some("file")) => KindFilter::File,
        Some(Some("dir")) => KindFilter::Dir,
        Some(Some("uri")) => KindFilter::Uri,
        Some(Some("any")) => KindFilter::Any,
        Some(_) => {
            problems.push(format!(
                "`{key}.kind` must be \"file\", \"dir\", \"uri\" or \"any\""
            ));
            KindFilter::Any
        }
    };
    let action = parse_action(&key, t, &mut problems);
    match action {
        Some(action) if problems.is_empty() => Ok(OpenRule {
            name,
            kind,
            globs,
            exts,
            schemes,
            source,
            action,
        }),
        _ => Err(problems),
    }
}

/// A rule's `source = { cwd = ..., host = ... }`.
fn parse_source(key: &str, v: Option<&Value>, problems: &mut Vec<String>) -> SourceFilter {
    let Some(v) = v else {
        return SourceFilter::default();
    };
    let Some(t) = v.as_table() else {
        problems.push(format!(
            "`{key}` must be a table like {{ cwd = \"/work/**\", host = \"local\" }}"
        ));
        return SourceFilter::default();
    };
    for k in t.keys() {
        if !SOURCE_KEYS.contains(&k.as_str()) {
            problems.push(format!("unknown key `{key}.{k}`"));
        }
    }
    SourceFilter {
        cwd: string_list(&format!("{key}.cwd"), t.get("cwd"), problems),
        host: string_list(&format!("{key}.host"), t.get("host"), problems),
    }
}

/// Check that `t` has only keys valid on an action table (`run`/`use`/`rpc`/`lua` and
/// placement keys). Used for `default_*`, `rpc.fallback`, and Lua opener route returns.
pub fn validate_action_table_keys(
    key: &str,
    t: &BTreeMap<String, Value>,
    problems: &mut Vec<String>,
) {
    for other in t.keys() {
        if !ACTION_KEYS.contains(&other.as_str()) && !PLACEMENT_KEYS.contains(&other.as_str()) {
            problems.push(format!("unknown key `{key}.{other}`"));
        }
    }
}

/// The action of a rule or of a table naming one (`run`, `use` or `rpc`, with placement), or
/// `None` with the problems pushed.
pub fn parse_action(
    key: &str,
    t: &BTreeMap<String, Value>,
    problems: &mut Vec<String>,
) -> Option<OpenAction> {
    let given: Vec<&str> = ACTION_KEYS
        .iter()
        .copied()
        .filter(|k| t.contains_key(*k))
        .collect();
    let placement = parse_placement(key, t, problems);
    match given.as_slice() {
        [] => {
            problems.push(format!("`{key}` needs one of `run`, `use` or `rpc`"));
            None
        }
        [one] => {
            let value = t.get(*one)?;
            parse_action_value(key, one, value, placement, problems)
        }
        many => {
            problems.push(format!(
                "`{key}` has {}; a rule does one thing",
                many.iter()
                    .map(|k| format!("`{k}`"))
                    .collect::<Vec<_>>()
                    .join(" and ")
            ));
            None
        }
    }
}

/// `whose` is what the keys have nothing to place for: "to a `rpc` action".
fn reject_unused_placement(
    key: &str,
    whose: &str,
    placement: &Placement,
    allow_focus: bool,
    problems: &mut Vec<String>,
) {
    for (name, present) in [
        ("in", placement.target.is_some()),
        ("ratio", placement.ratio.is_some()),
        ("width", placement.width.is_some()),
        ("height", placement.height.is_some()),
        ("focus", !allow_focus && placement.focus.is_some()),
        ("cwd", placement.cwd.is_some()),
        ("tab_name", placement.tab_name.is_some()),
        ("env", !placement.env.is_empty()),
    ] {
        if present {
            problems.push(format!("`{key}.{name}` does not apply {whose}"));
        }
    }
}

fn parse_action_value(
    key: &str,
    which: &str,
    value: &Value,
    placement: Placement,
    problems: &mut Vec<String>,
) -> Option<OpenAction> {
    match which {
        // A function of `config.lua` decides when the target is opened, placement included.
        "run" if matches!(value, Value::Function(_)) => {
            let Value::Function(name) = value else {
                return None;
            };
            let whose = "when `run` is a function: the action it returns says where";
            reject_unused_placement(key, whose, &placement, false, problems);
            Some(OpenAction::Lua(name.clone()))
        }
        "run" => {
            let mut warnings = Vec::new();
            let argv = parse_command_line(&format!("{key}.run"), value, &mut warnings);
            problems.extend(warnings);
            if argv.first().is_none_or(|p| p.is_empty()) {
                problems.push(format!("`{key}.run` names no program"));
                return None;
            }
            Some(OpenAction::Run { argv, placement })
        }
        "use" => match value.as_str().and_then(Builtin::parse) {
            Some(builtin) => Some(OpenAction::Use { builtin, placement }),
            None => {
                problems.push(format!(
                    "`{key}.use` must be \"editor\", \"editor_spawn\", \"desktop\", \"cd\" or \"yank\""
                ));
                None
            }
        },
        "rpc" => {
            reject_unused_placement(key, "to a `rpc` action", &placement, true, problems);
            let rkey = format!("{key}.rpc");
            match value {
                Value::String(method) if valid_method(method) => Some(OpenAction::Rpc {
                    method: method.clone(),
                    scope: RpcScope::Tab,
                    focus: placement.focus,
                    fallback: None,
                }),
                Value::Table(spec) => {
                    for k in spec.keys() {
                        if !matches!(k.as_str(), "method" | "scope" | "fallback") {
                            problems.push(format!("unknown key `{rkey}.{k}`"));
                        }
                    }
                    let method = match spec.get("method").and_then(Value::as_str) {
                        Some(m) if valid_method(m) => m.to_string(),
                        _ => {
                            problems.push(format!("`{rkey}.method` must be a method name"));
                            return None;
                        }
                    };
                    let scope = match spec.get("scope").map(Value::as_str) {
                        None | Some(Some("tab")) => RpcScope::Tab,
                        Some(Some("session")) => RpcScope::Session,
                        Some(_) => {
                            problems.push(format!("`{rkey}.scope` must be \"tab\" or \"session\""));
                            return None;
                        }
                    };
                    let fallback = match spec.get("fallback") {
                        None => None,
                        Some(Value::Table(f)) => {
                            let fkey = format!("{rkey}.fallback");
                            if f.contains_key("rpc") {
                                problems.push(format!("`{fkey}` is a `run` or `use` action"));
                                return None;
                            }
                            validate_action_table_keys(&fkey, f, problems);
                            Some(Box::new(parse_action(&fkey, f, problems)?))
                        }
                        Some(_) => {
                            problems.push(format!(
                                "`{rkey}.fallback` must be a table like {{ use = \"editor\" }}"
                            ));
                            return None;
                        }
                    };
                    Some(OpenAction::Rpc {
                        method,
                        scope,
                        focus: placement.focus,
                        fallback,
                    })
                }
                _ => {
                    problems.push(format!(
                        "`{rkey}` must be a method name or {{ method = ..., scope = ..., fallback = ... }}"
                    ));
                    None
                }
            }
        }
        _ => None,
    }
}

fn parse_placement(
    key: &str,
    t: &BTreeMap<String, Value>,
    problems: &mut Vec<String>,
) -> Placement {
    let mut p = Placement::default();
    if let Some(v) = t.get("in") {
        let mut warnings = Vec::new();
        p.target = parse_command_target(&format!("{key}.in"), v, &mut warnings);
        problems.extend(warnings);
    }
    if let Some(v) = t.get("ratio") {
        match v.as_f64() {
            Some(r) if (0.1..=0.9).contains(&r) => p.ratio = Some(r as f32),
            _ => problems.push(format!("`{key}.ratio` must be a number from 0.1 to 0.9")),
        }
    }
    for (name, slot) in [("width", &mut p.width), ("height", &mut p.height)] {
        if let Some(v) = t.get(name) {
            match v.as_i64() {
                Some(n) if (10..=100).contains(&n) => *slot = Some(n as u8),
                _ => problems.push(format!(
                    "`{key}.{name}` must be a percentage from 10 to 100"
                )),
            }
        }
    }
    if let Some(v) = t.get("focus") {
        match v.as_bool() {
            Some(b) => p.focus = Some(b),
            None => problems.push(format!("`{key}.focus` must be true or false")),
        }
    }
    for (name, slot) in [("cwd", &mut p.cwd), ("tab_name", &mut p.tab_name)] {
        if let Some(v) = t.get(name) {
            match v.as_str() {
                Some(s) if !s.is_empty() => *slot = Some(s.to_string()),
                _ => problems.push(format!("`{key}.{name}` must be non-empty text")),
            }
        }
    }
    if let Some(v) = t.get("env") {
        match v.as_table() {
            Some(env) => {
                let mut pairs = Vec::new();
                for (name, value) in env {
                    match value.as_str() {
                        Some(s) => pairs.push((name.clone(), s.to_string())),
                        None => problems.push(format!("`{key}.env.{name}` must be text")),
                    }
                }
                match check_pane_env(&pairs) {
                    Ok(()) => p.env = pairs,
                    Err(e) => problems.push(format!("`{key}.env`: {e}")),
                }
            }
            None => problems.push(format!("`{key}.env` must be a table of NAME = \"value\"")),
        }
    }
    p
}

fn string_list(key: &str, v: Option<&Value>, problems: &mut Vec<String>) -> Vec<String> {
    match v {
        None => Vec::new(),
        Some(Value::String(s)) if !s.is_empty() => vec![s.clone()],
        Some(v) => match v.as_array() {
            Some(items) => {
                let list: Vec<String> = items
                    .iter()
                    .filter_map(|i| i.as_str().filter(|s| !s.is_empty()).map(str::to_string))
                    .collect();
                if list.len() != items.len() {
                    problems.push(format!("`{key}` must hold non-empty strings only"));
                }
                list
            }
            None => {
                problems.push(format!("`{key}` must be a string or an array of strings"));
                Vec::new()
            }
        },
    }
}

/// A rule's or opener's name: letters, digits, `_`, `-` and `.`.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

fn valid_method(name: &str) -> bool {
    iskra_proto::pane_caps::validate_cap_name("method", name).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ask_says_where_and_how_large_only_within_what_the_flags_allow() {
        let ask = |ratio, width, height| WireOpenAsk {
            pane: PaneId(1),
            raw: "a.csv".to_string(),
            file: None,
            place: Some(WireOpenPlace::Split(SplitAxis::Vertical)),
            ratio_permille: ratio,
            width,
            height,
            focus: Some(false),
            rule: None,
            dry_run: false,
            keep_popup: None,
            editor: None,
        };
        let said = Placement::of_ask(&ask(Some(550), Some(90), Some(10)));
        assert_eq!(
            said,
            Placement {
                target: Some(CommandTarget::Split(SplitAxis::Vertical)),
                ratio: Some(0.55),
                width: Some(90),
                height: Some(10),
                focus: Some(false),
                ..Placement::default()
            }
        );
        // What `iskra open` itself refuses is left to the rule.
        let odd = Placement::of_ask(&ask(Some(999), Some(101), Some(9)));
        assert_eq!((odd.ratio, odd.width, odd.height), (None, None, None));
        for place in [
            CommandTarget::Popup,
            CommandTarget::Tab,
            CommandTarget::Split(SplitAxis::Horizontal),
        ] {
            assert_eq!(CommandTarget::from(WireOpenPlace::from(place)), place);
        }
    }

    #[test]
    fn the_desktop_gets_trusted_schemes_only_spelled_as_its_allowlist_does() {
        let open = |raw: &str| match parse_open_target(raw).unwrap() {
            ParsedTarget::Uri { uri, scheme } => {
                desktop_address(&ResolvedTarget::uri(&uri, &scheme))
            }
            ParsedTarget::Path { path, .. } => {
                desktop_address(&ResolvedTarget::path(raw, &path, false, 0, 0))
            }
            ParsedTarget::PaneLink(_) => Err(String::new()),
        };
        assert_eq!(
            open("HTTPS://example.org/A").unwrap(),
            "https://example.org/A"
        );
        assert_eq!(
            open("mailto:me@example.org").unwrap(),
            "mailto:me@example.org"
        );
        assert_eq!(open("/tmp/a b.txt").unwrap(), "file:///tmp/a%20b.txt");
        assert!(open("vscode://file/x").unwrap_err().contains("`vscode:`"));
    }
    use crate::Config;

    fn rules(toml: &str) -> (OpenConfig, Vec<String>) {
        let (cfg, warnings) = Config::parse_toml(toml).unwrap();
        (cfg.open, warnings)
    }

    fn file(path: &str) -> ResolvedTarget {
        ResolvedTarget::path(path, path, false, 0, 0)
    }

    #[test]
    fn targets_are_pane_links_addresses_or_paths_with_positions() {
        assert_eq!(
            parse_open_target("iskra://pane/7"),
            Ok(ParsedTarget::PaneLink(7))
        );
        assert!(parse_open_target("iskra://pane/+7").is_err());
        assert_eq!(
            parse_open_target("HTTPS://example.org/a"),
            Ok(ParsedTarget::Uri {
                uri: "HTTPS://example.org/a".into(),
                scheme: "https".into()
            })
        );
        assert_eq!(
            parse_open_target("mailto:me@example.org"),
            Ok(ParsedTarget::Uri {
                uri: "mailto:me@example.org".into(),
                scheme: "mailto".into()
            })
        );
        assert_eq!(
            parse_open_target("src/main.rs:42:7"),
            Ok(ParsedTarget::Path {
                path: "src/main.rs".into(),
                line: 42,
                col: 7
            })
        );
        assert_eq!(
            parse_open_target("file://host/tmp/a%20b.csv"),
            Ok(ParsedTarget::Path {
                path: "/tmp/a b.csv".into(),
                line: 0,
                col: 0
            })
        );
        // Not addresses: a path with a colon, a drive-letter-like prefix.
        assert!(matches!(
            parse_open_target("notes:12"),
            Ok(ParsedTarget::Path { line: 12, .. })
        ));
        assert!(matches!(
            parse_open_target("c:/x"),
            Ok(ParsedTarget::Path { .. })
        ));
        assert!(parse_open_target("a\nb").is_err());
        assert!(parse_open_target("").is_err());
        // Percent-encoded control characters in file:// URIs must also be rejected.
        for bad_file_uri in [
            "file:///tmp/a%0Ab",
            "file:///tmp/a%00b",
            "file:///tmp/a%1Bb",
            "file://host/tmp/a%0Db",
        ] {
            assert!(
                parse_open_target(bad_file_uri).is_err(),
                "expected control-char error for {bad_file_uri}"
            );
        }
    }

    #[test]
    fn a_resolved_path_knows_its_name_extension_and_directory() {
        let t = ResolvedTarget::path("data/Report.CSV", "/srv/data/Report.CSV", false, 3, 0);
        assert_eq!(
            (
                t.name.as_str(),
                t.stem.as_str(),
                t.ext.as_str(),
                t.dir.as_str()
            ),
            ("Report.CSV", "Report", "csv", "/srv/data")
        );
        assert_eq!(t.uri, "file:///srv/data/Report.CSV");
        assert_eq!(t.location(), "/srv/data/Report.CSV:3");
        let d = ResolvedTarget::path("src/", "/srv/src/", true, 0, 0);
        assert_eq!(
            (d.kind, d.dir.as_str(), d.ext.as_str()),
            (TargetKind::Dir, "/srv/src", "")
        );
        let dot = file("/home/u/.bashrc");
        assert_eq!((dot.stem.as_str(), dot.ext.as_str()), (".bashrc", ""));
        let u = ResolvedTarget::uri("s3://bucket/a/b.parquet?x=1", "s3");
        assert_eq!((u.name.as_str(), u.ext.as_str()), ("b.parquet", "parquet"));
    }

    #[test]
    fn globs_keep_single_stars_inside_one_segment() {
        assert!(glob_match("*.rs", "main.rs"));
        assert!(!glob_match("*.rs", "src/main.rs"));
        assert!(glob_match("**/*.rs", "src/a/main.rs"));
        assert!(glob_match("**/*.rs", "main.rs"));
        assert!(glob_match("/srv/**", "/srv/a/b"));
        assert!(glob_match("report-??.[ct]sv", "report-01.tsv"));
        assert!(!glob_match("report-??.[!ct]sv", "report-01.tsv"));
        assert!(glob_match("[a-c]*", "beta"));
        assert!(glob_match("[]x]", "]"));
        assert!(glob_match("a[", "a["));
        assert!(!glob_match("a?c", "a/c"));
        assert!(glob_match("", ""));
        // A long run of stars stays linear: no backtracking blow-up.
        let pattern = "*a".repeat(40);
        assert!(!glob_match(&pattern, &"a".repeat(39)));
    }

    #[test]
    fn a_rule_takes_only_what_is_opened_from_the_hosts_its_source_names() {
        let (open, warnings) = rules(
            r#"
[[open.rules]]
name = "here"
ext = "csv"
source.host = "local"
run = "vd"

[[open.rules]]
name = "prod"
ext = "csv"
source = { host = ["prod-*", "me@db"], cwd = "/srv/**" }
run = "less"

[[open.rules]]
name = "elsewhere"
ext = "csv"
source.host = "*"
use = "editor"

[[open.rules]]
name = "anywhere"
ext = "csv"
use = "yank"
"#,
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        let csv = file("/srv/x/a.csv");
        let from = |host: Option<&str>, cwd: Option<&str>| {
            let r = open.route(&csv, OpenSource { cwd, host }, 0);
            r.rule.map(|i| open.rules[i].label(i))
        };
        assert_eq!(from(None, Some("/srv/x")).as_deref(), Some("here"));
        assert_eq!(from(None, None).as_deref(), Some("here"));
        // Every condition of a source must hold, and one of the values of each.
        assert_eq!(
            from(Some("prod-2"), Some("/srv/x")).as_deref(),
            Some("prod")
        );
        assert_eq!(from(Some("me@db"), Some("/srv/x")).as_deref(), Some("prod"));
        assert_eq!(
            from(Some("prod-2"), Some("/home/me")).as_deref(),
            Some("elsewhere")
        );
        assert_eq!(
            from(Some("box"), Some("/srv/x")).as_deref(),
            Some("elsewhere")
        );
        // The machine that routes has no name: only `local` takes it, and `local` no other host,
        // not even one of that name.
        assert_eq!(from(Some("local"), None).as_deref(), Some("elsewhere"));
        let rest = open.route(&csv, OpenSource::default(), 1);
        assert_eq!(
            rest.rule.map(|i| open.rules[i].label(i)).as_deref(),
            Some("anywhere")
        );

        let (open, warnings) = rules(
            r#"
[[open.rules]]
name = "old"
ext = "csv"
when_cwd = "/srv/**"
run = "vd"

[[open.rules]]
name = "typo"
ext = "csv"
source = { hosts = "local" }
run = "vd"

[[open.rules]]
name = "flat"
ext = "csv"
source = "local"
run = "vd"
"#,
        );
        assert!(open.rules.is_empty(), "{:?}", open.rules);
        assert_eq!(
            warnings,
            [
                "unknown key `open.rules.old.when_cwd`",
                "unknown key `open.rules.typo.source.hosts`",
                "`open.rules.flat.source` must be a table like { cwd = \"/work/**\", host = \"local\" }",
            ]
        );
    }

    #[test]
    fn rules_match_kind_extension_glob_scheme_and_cwd_together() {
        let (open, warnings) = rules(
            r#"
[[open.rules]]
name = "prod-csv"
ext = ["csv"]
source.cwd = "/srv/prod/**"
run = ["vd", "--readonly"]

[[open.rules]]
name = "csv"
ext = [".CSV", "tsv"]
run = "vd {path}"
in = "split_vertical"
ratio = 0.6

[[open.rules]]
name = "s3"
scheme = "s3"
run = ["aws", "s3", "ls", "{uri}"]

[[open.rules]]
name = "tests"
match = "**/tests/*.rs"
use = "editor"

[[open.rules]]
name = "dirs"
kind = "dir"
run = "yazi"
in = "popup"
width = 90
"#,
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        let route = |t: &ResolvedTarget, cwd: Option<&str>| {
            let r = open.route(t, OpenSource { cwd, host: None }, 0);
            r.rule.map(|i| open.rules[i].label(i))
        };
        let csv = file("/srv/prod/x/a.csv");
        assert_eq!(
            route(&csv, Some("/srv/prod/x")).as_deref(),
            Some("prod-csv")
        );
        assert_eq!(route(&csv, Some("/home/u")).as_deref(), Some("csv"));
        assert_eq!(route(&csv, None).as_deref(), Some("csv"));
        let uri = ResolvedTarget::uri("s3://b/k", "s3");
        assert_eq!(route(&uri, None).as_deref(), Some("s3"));
        assert_eq!(
            route(&file("/w/tests/a.rs"), None).as_deref(),
            Some("tests")
        );
        assert_eq!(route(&file("/w/src/a.rs"), None), None);
        let dir = ResolvedTarget::path("x", "/w/x", true, 0, 0);
        assert_eq!(route(&dir, None).as_deref(), Some("dirs"));
        // Unmatched targets fall to the defaults.
        assert_eq!(
            open.route(&file("/w/a.txt"), OpenSource::default(), 0)
                .action,
            &OpenAction::builtin(Builtin::Editor)
        );
        assert_eq!(
            open.route(
                &ResolvedTarget::uri("https://x.org", "https"),
                OpenSource::default(),
                0
            )
            .action,
            &OpenAction::builtin(Builtin::Desktop)
        );
        // Routing again after a rule skips it (a Lua opener that declined).
        let prod = OpenSource {
            cwd: Some("/srv/prod/x"),
            host: None,
        };
        assert_eq!(open.route(&csv, prod, 1).rule, Some(1));
        let Some(OpenRule {
            action: OpenAction::Run { argv, placement },
            ..
        }) = open.rules.get(1)
        else {
            panic!("csv is a run rule");
        };
        assert_eq!(argv, &["vd", "{path}"]);
        assert_eq!(
            placement.target,
            Some(CommandTarget::Split(SplitAxis::Vertical))
        );
        assert_eq!(placement.ratio(), 0.6);
    }

    #[test]
    fn a_glob_matches_an_address_by_its_name_or_as_a_whole() {
        let (open, warnings) = rules(
            r#"
[[open.rules]]
name = "pdf"
match = "*.pdf"
run = "zathura"

[[open.rules]]
name = "work"
match = "mailto:*@work.example"
use = "yank"

[[open.rules]]
name = "code"
scheme = "vscode"
use = "desktop"
"#,
        );
        assert!(warnings.is_empty(), "{warnings:?}");
        let route = |uri: &str| {
            let scheme = uri.split(':').next().unwrap();
            let rule = open
                .route(&ResolvedTarget::uri(uri, scheme), OpenSource::default(), 0)
                .rule;
            rule.map(|i| open.rules[i].label(i))
        };
        assert_eq!(
            route("https://x.org/a/report.pdf?dl=1#p2").as_deref(),
            Some("pdf")
        );
        assert_eq!(route("mailto:a@work.example").as_deref(), Some("work"));
        assert_eq!(route("mailto:a@b.example"), None);
        assert_eq!(route("https://x.org/pdf"), None);

        // What a click may offer: the desktop takes no scheme but its own.
        assert!(open.takes_address("mailto:a@work.example"));
        assert!(open.takes_address("s3://b/report.pdf"));
        assert!(!open.takes_address("s3://b/key"));
        assert!(!open.takes_address("vscode://file/x"));
        assert!(!open.takes_address("not an address"));
    }

    #[test]
    fn bad_rules_are_dropped_with_a_reason_and_defaults_can_change() {
        let (open, warnings) = rules(
            r#"
[open]
default_file = { use = "editor_spawn", in = "tab" }
default_uri = { use = "yank" }
default_dir = { use = "nowhere" }

[[open.rules]]
ext = "csv"

[[open.rules]]
ext = "csv"
run = "vd"
use = "editor"

[[open.rules]]
name = "x"
lua = "missing"

[[open.rules]]
name = "y"
run = "vd"
ratio = 2.0
env = { ISKRA_PANE = "1" }
colour = "red"

[[open.rules]]
name = "rpc"
rpc = { method = "open", scope = "session", fallback = { use = "editor_spawn" } }

[[open.rules]]
name = "rpc"
use = "yank"
"#,
        );
        assert_eq!(open.rules.len(), 1, "{warnings:?}");
        assert_eq!(
            open.rules[0].action,
            OpenAction::Rpc {
                method: "open".into(),
                scope: RpcScope::Session,
                focus: None,
                fallback: Some(Box::new(OpenAction::builtin(Builtin::EditorSpawn))),
            }
        );
        assert_eq!(
            open.default_file,
            OpenAction::Use {
                builtin: Builtin::EditorSpawn,
                placement: Placement {
                    target: Some(CommandTarget::Tab),
                    ..Placement::default()
                }
            }
        );
        assert_eq!(open.default_uri, OpenAction::builtin(Builtin::Yank));
        assert_eq!(open.default_dir, OpenAction::builtin(Builtin::Cd));
        let all = warnings.join("\n");
        for expected in [
            "default_dir.use",
            "needs one of",
            "a rule does one thing",
            "unknown key `open.rules.x.lua`",
            "open.rules.y.ratio",
            "ISKRA_PANE",
            "unknown key `open.rules.y.colour`",
            "names are unique",
        ] {
            assert!(all.contains(expected), "missing {expected:?} in:\n{all}");
        }
    }

    #[test]
    fn a_rule_may_run_a_function_which_then_says_where_it_opens() {
        let function = |name: &str| Value::Function(name.to_string());
        let rule = |pairs: Vec<(&str, Value)>| -> BTreeMap<String, Value> {
            pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
        };
        let csv = Value::String("csv".to_string());
        let parsed = parse_rule(
            "open.rules[1]",
            &rule(vec![
                ("ext", csv.clone()),
                ("run", function("open.rules[1]")),
            ]),
        )
        .expect("a rule");
        assert_eq!(parsed.action, OpenAction::Lua("open.rules[1]".into()));
        assert_eq!(parsed.exts, ["csv"]);
        // The rule's own placement would be ignored without a word.
        let placed = parse_rule(
            "open.rules[2]",
            &rule(vec![
                ("ext", csv),
                ("run", function("open.rules[2]")),
                ("in", Value::String("popup".to_string())),
            ]),
        );
        assert_eq!(
            placed,
            Err(vec![
                "`open.rules[2].in` does not apply when `run` is a function: the action it \
                 returns says where"
                    .to_string()
            ])
        );
        // A pane that takes the call first, and the function when none does.
        let fallback = rule(vec![("run", function("open.rules[3].rpc.fallback"))]);
        let rpc = rule(vec![
            ("method", Value::String("open".to_string())),
            ("fallback", Value::Table(fallback)),
        ]);
        let parsed = parse_rule("open.rules[3]", &rule(vec![("rpc", Value::Table(rpc))]));
        let Ok(OpenRule {
            action: OpenAction::Rpc { fallback, .. },
            ..
        }) = parsed
        else {
            panic!("an rpc rule: {parsed:?}");
        };
        assert_eq!(
            fallback.as_deref(),
            Some(&OpenAction::Lua("open.rules[3].rpc.fallback".into()))
        );
    }

    #[test]
    fn the_commented_example_rules_in_the_default_config_are_valid() {
        let doc = crate::default_config_toml();
        let start = doc.find("# [[open.rules]]").unwrap();
        let end = start + doc[start..].find("\n[").unwrap();
        let rules_toml: String = doc[start..end]
            .lines()
            .map(|l| l.strip_prefix("# ").unwrap_or(l.trim_start_matches('#')))
            .collect::<Vec<_>>()
            .join("\n");
        let (open, warnings) = rules(&rules_toml);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(open.rules.len(), 3);
    }

    #[test]
    fn argv_placeholders_expand_once_and_guard_leading_dashes() {
        let t = ResolvedTarget::path("-x.rs:4", "/w/{line}-x.rs", false, 4, 0);
        assert_eq!(
            expand_open_argv(
                &["nvim".into(), "{+line}".into(), "{path}".into()],
                &t,
                None
            ),
            ["nvim", "+4", "/w/{line}-x.rs"]
        );
        // `{+line}` is left out without a line; the path is appended when not named.
        let no_line = file("/w/a.csv");
        assert_eq!(
            expand_open_argv(&["vd".into(), "{+line}".into()], &no_line, Some(9)),
            ["vd", "/w/a.csv"]
        );
        assert_eq!(
            expand_open_argv(
                &[
                    "sh".into(),
                    "-c".into(),
                    "x \"$1\" {source_pane}".into(),
                    "{name}".into(),
                    "{uri}".into()
                ],
                &file("/w/-rf"),
                Some(9)
            ),
            ["sh", "-c", "x \"$1\" 9", "--", "-rf", "file:///w/-rf"]
        );
        for (arg, want) in [("{name}:{line}", "-x.md:1"), ("{stem}.pdf", "-x.pdf")] {
            assert_eq!(
                expand_open_argv(
                    &["sh".into(), "-{ext}".into(), arg.into(), "{path}".into()],
                    &file("/w/-x.md"),
                    None
                ),
                ["sh", "-md", "--", want, "/w/-x.md"]
            );
        }
        assert_eq!(
            expand_text("{dir}/{stem}.{nope}", &file("/w/a.csv"), None),
            "/w/a.{nope}"
        );
    }

    #[test]
    fn rpc_keeps_focus_and_unused_placement_or_fallback_typos_warn() {
        let (open, warnings) = rules(
            r#"
[[open.rules]]
name = "ok-rpc"
ext = "rs"
rpc = { method = "open", scope = "session", fallback = { use = "editor_spawn", in = "tab" } }
focus = false

[[open.rules]]
name = "bad-rpc-place"
ext = "py"
rpc = "open"
in = "popup"

[[open.rules]]
name = "bad-rpc-fallback"
ext = "go"
rpc = { method = "open", fallback = { use = "editor", target = "tab" } }
"#,
        );
        assert_eq!(open.rules.len(), 1);
        assert_eq!(
            open.rules[0].action,
            OpenAction::Rpc {
                method: "open".into(),
                scope: RpcScope::Session,
                focus: Some(false),
                fallback: Some(Box::new(OpenAction::Use {
                    builtin: Builtin::EditorSpawn,
                    placement: Placement {
                        target: Some(CommandTarget::Tab),
                        ..Placement::default()
                    },
                })),
            }
        );
        let all = warnings.join("\n");
        assert!(
            all.contains("`open.rules.bad-rpc-place.in` does not apply to a `rpc` action"),
            "{all}"
        );
        assert!(
            all.contains("unknown key `open.rules.bad-rpc-fallback.rpc.fallback.target`"),
            "{all}"
        );
    }

    #[test]
    fn find_rpc_pane_prefers_floating_popup_over_tab_when_source_is_floating() {
        let pane = |id: u64, floating: bool, methods: &[&str]| iskra_proto::PaneOverview {
            id: PaneId(id),
            floating,
            focused: false,
            title: String::new(),
            cwd: None,
            process: None,
            agent: None,
            agent_session: None,
            statuses: Vec::new(),
            state_keys: Vec::new(),
            rpc_methods: methods.iter().map(|m| (*m).to_string()).collect(),
        };
        let sessions = vec![SessionOverview {
            id: iskra_proto::SessionId(1),
            name: "s".into(),
            cwd: None,
            cols: 80,
            rows: 24,
            attached_clients: 1,
            last_used: true,
            hidden: false,
            active_tab: iskra_proto::TabId(1),
            tabs: vec![iskra_proto::TabOverview {
                id: iskra_proto::TabId(1),
                index: 1,
                name: "t".into(),
                active: true,
                zoomed: false,
                agent: None,
                active_pane: PaneId(1),
                panes: vec![pane(1, false, &["open"]), pane(2, false, &[])],
            }],
            focused_pane: PaneId(3),
            floating: Some(pane(3, true, &["open"])),
        }];
        // Source is the popup itself: its own `open` method comes first.
        assert_eq!(
            find_rpc_pane(&sessions, PaneId(3), "open", RpcScope::Tab),
            Some(PaneId(3))
        );
        // Source is a tiled pane: sibling pane serving `open` comes first.
        assert_eq!(
            find_rpc_pane(&sessions, PaneId(2), "open", RpcScope::Tab),
            Some(PaneId(1))
        );
    }
}
