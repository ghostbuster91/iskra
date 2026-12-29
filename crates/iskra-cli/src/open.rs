//! `iskra open <target>`: route a path or address through `[open]` (ADR-0031), as Shift+click,
//! hint `OPEN` and `iskra.open(...)` do, for programs that only know how to run a command (`yazi`,
//! `fzf`, shell aliases, agents).
//!
//! This module resolves the target on this machine, then asks the window that shows the pane's
//! session to route it by that window's rules (ADR-0039): the person looking at the pane gets
//! their own viewers, also when this runs on another host. With no window on that session the
//! rules of this machine's config decide: matching is `iskra_config::open`'s, the action is
//! carried out against the daemon here, and a `config.lua`'s openers run synchronously (the same
//! Lua state and API the GUI runs them with).

use std::cell::RefCell;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

use iskra_config::open::{
    Builtin, OpenAction, OpenRule, OpenSource, ParsedTarget, Placement, RPC_TIMEOUT_MS,
    ResolvedTarget, RpcScope, SpawnSite, TargetKind, desktop_address, expand_open_argv,
    find_rpc_pane, pane_cwd, parse_open_target, popup_is_open, rpc_params_json, spawn_request,
    target_name,
};
use iskra_config::{CommandTarget, Config};
use iskra_lua::{
    ActionContext, EventSub, LuaRuntime, OpenReport, OpenRequest, OpenerContext, OpenerOutcome,
    ScriptHost, TaskId, WaitOutcome, WaitRequest, run_opener,
};
use iskra_proto::{
    PaneId, SessionOverview, SplitAxis, WireEvent, WireOpenAnswer, WireOpenAsk, WireOpenDone,
    WireOpenFile, WireOpenOutcome, WirePaneRpcResult, WireReply, WireRequest, WireUiPromptKind,
    WireUiPromptResult,
};
use serde_json::{Value, json};

use crate::lua_do::SocketScriptHost;
use crate::{env_pane, env_session, fail, fail_code, pane_option};

pub(crate) const OPEN_USAGE: &str = "usage: iskra open <target>... [--pane ID] [--cwd DIR] [--line N] [--col N] \
[--right|--down|--tab|--popup] [--ratio R] [--width W] [--height H] [-b] [--rule NAME] [--dry-run] [--json]\n       \
iskra open --list [--json]";

/// How deep `iskra.open` may call itself from openers it runs.
const MAX_OPEN_DEPTH: u32 = 4;

/// How long the second of several files waits for the editor started for the first to take it.
const EDITOR_START_TIMEOUT: Duration = Duration::from_secs(3);

/// What `iskra open` was asked, besides the config.
#[derive(Debug, Clone, Default)]
pub(crate) struct OpenArgs {
    pub target: String,
    /// The pane it is opened from; `$ISKRA_PANE` when not given.
    pub pane: Option<PaneId>,
    /// Given with `--pane`: relative paths resolve against that pane's directory.
    pub pane_given: bool,
    pub cwd: Option<String>,
    pub line: Option<u32>,
    pub col: Option<u32>,
    /// Flags over the rule's placement.
    pub over: Placement,
    pub rule: Option<String>,
    pub dry_run: bool,
}

/// `iskra open ...`
pub(crate) fn run(socket: &Path, args: &[String]) {
    let mut open = OpenArgs::default();
    let mut json = false;
    let mut list = false;
    let mut targets: Vec<String> = Vec::new();
    let mut i = 0;
    let value = |i: &mut usize, flag: &str| -> String {
        *i += 1;
        args.get(*i)
            .cloned()
            .unwrap_or_else(|| fail(format!("missing value after {flag}\n{OPEN_USAGE}")))
    };
    let number = |raw: String, flag: &str| -> u32 {
        raw.parse::<u32>()
            .ok()
            .filter(|&n| n > 0)
            .unwrap_or_else(|| fail(format!("{flag} takes a positive whole number")))
    };
    let set_target = |over: &mut Placement, t: CommandTarget| {
        if over.target.is_some_and(|old| old != t) {
            fail("give one of --right, --down, --tab and --popup");
        }
        over.target = Some(t);
    };
    while i < args.len() {
        let arg = args[i].as_str();
        match arg {
            "-h" | "--help" => {
                println!("{OPEN_USAGE}");
                return;
            }
            "--json" => json = true,
            "--list" => list = true,
            "--dry-run" | "-n" => open.dry_run = true,
            "-b" | "--background" => open.over.focus = Some(false),
            "--right" => set_target(&mut open.over, CommandTarget::Split(SplitAxis::Horizontal)),
            "--down" => set_target(&mut open.over, CommandTarget::Split(SplitAxis::Vertical)),
            "--tab" => set_target(&mut open.over, CommandTarget::Tab),
            "--popup" => set_target(&mut open.over, CommandTarget::Popup),
            "--pane" | "-p" => {
                let raw = value(&mut i, arg);
                let pane =
                    pane_option(socket, &raw).unwrap_or_else(|e| fail_code(e.code, e.message));
                open.pane = Some(pane);
                open.pane_given = true;
            }
            "--cwd" => open.cwd = Some(value(&mut i, arg)),
            "--line" => open.line = Some(number(value(&mut i, arg), arg)),
            "--col" => open.col = Some(number(value(&mut i, arg), arg)),
            "--rule" => open.rule = Some(value(&mut i, arg)),
            "--ratio" => {
                let r = value(&mut i, arg)
                    .parse::<f32>()
                    .ok()
                    .filter(|r| (0.1..=0.9).contains(r))
                    .unwrap_or_else(|| fail("--ratio takes a number from 0.1 to 0.9"));
                open.over.ratio = Some(r);
            }
            "--width" | "--height" => {
                let pct = value(&mut i, arg)
                    .parse::<u8>()
                    .ok()
                    .filter(|p| (10..=100).contains(p))
                    .unwrap_or_else(|| fail(format!("{arg} takes a percentage from 10 to 100")));
                if arg == "--width" {
                    open.over.width = Some(pct);
                } else {
                    open.over.height = Some(pct);
                }
            }
            "--" => {
                targets.extend_from_slice(&args[i + 1..]);
                break;
            }
            flag if flag.starts_with('-') && flag.len() > 1 => fail(format!(
                "unknown argument `{flag}` for `iskra open`\n{OPEN_USAGE}"
            )),
            _ => targets.push(args[i].clone()),
        }
        i += 1;
    }
    if targets.len() > 1 && (open.line.is_some() || open.col.is_some()) {
        fail("--line and --col go with one target; write `path:line:col` for several");
    }

    let (config, warnings, runtime) = load_config().unwrap_or_else(|e| fail(e));
    for w in &warnings {
        eprintln!("iskra: config: {w}");
    }
    if list {
        print_rules(&config, json);
        return;
    }
    if targets.is_empty() {
        fail(OPEN_USAGE);
    }
    if open.pane.is_none() {
        open.pane = env_pane();
    }
    let mut opener = Opener::new(socket, config, runtime);
    if let [target] = targets.as_slice() {
        open.target = target.clone();
        match opener.open_target(&open) {
            Ok(done) => print_done(&done, json),
            Err(e) => fail(e),
        }
        return;
    }
    let mut failed = false;
    opener.open_each(&targets, &open, |target, opened| match opened {
        Ok(done) => print_done(&done, json),
        Err(e) => {
            eprintln!("error: {target}: {e}");
            failed = true;
        }
    });
    if failed {
        std::process::exit(1);
    }
}

/// The user's config, and its Lua state when it registered openers.
fn load_config() -> Result<(Config, Vec<String>, Option<LuaRuntime>), String> {
    let path = iskra_config::default_config_path();
    let loaded = iskra_lua::load_config_file(&path)
        .map_err(|e| format!("{}: {}", path.display(), e.message))?;
    let runtime = loaded.runtime.filter(LuaRuntime::has_openers);
    Ok((loaded.config, loaded.warnings, runtime))
}

/// What an open did, for the output.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Done {
    pub target: ResolvedTarget,
    /// The rule that took it; `None` for a default or a pane link.
    pub rule: Option<String>,
    /// `run`, `editor`, `rpc`, `desktop`, `cd`, `yank`, `focus` or `lua`.
    pub action: &'static str,
    pub placement: Option<&'static str>,
    pub pane: Option<PaneId>,
    pub argv: Vec<String>,
    /// An existing pane took it (an `open` method, a Neovim, `cd` at a prompt).
    pub reused: bool,
    pub dry_run: bool,
    /// Printed to stdout in non-JSON mode when `use = "yank"` had no `/dev/tty`.
    yank_stdout: Option<String>,
}

impl Done {
    fn new(target: &ResolvedTarget, rule: Option<String>, action: &'static str) -> Self {
        Self {
            target: target.clone(),
            rule,
            action,
            placement: None,
            pane: None,
            argv: Vec::new(),
            reused: false,
            dry_run: false,
            yank_stdout: None,
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "target": self.target.path,
            "kind": self.target.kind.as_str(),
            "line": self.target.line,
            "col": self.target.col,
            "rule": self.rule,
            "action": self.action,
            "placement": self.placement,
            "pane": self.pane.map(|p| p.0),
            "argv": self.argv,
            "reused": self.reused,
            "dry_run": self.dry_run,
        })
    }
}

fn print_done(done: &Done, json: bool) {
    if json {
        println!("{}", done.to_json());
    } else if done.dry_run {
        let rule = done.rule.as_deref().unwrap_or("default");
        let mut line = format!(
            "{} {}: {} ({rule})",
            done.target.kind.as_str(),
            done.target.path,
            done.action
        );
        if let Some(p) = done.placement {
            line.push_str(&format!(" in {p}"));
        }
        if !done.argv.is_empty() {
            line.push_str(&format!(": {:?}", done.argv));
        }
        println!("{line}");
    } else if let Some(text) = &done.yank_stdout {
        println!("{text}");
    } else if let Some(pane) = done.pane.filter(|_| !done.reused) {
        println!("{}", pane.0);
    }
}

fn print_rules(config: &Config, json: bool) {
    let rules = &config.open.rules;
    if json {
        let rule_json = |i: usize, r: &OpenRule| {
            json!({
                "name": r.label(i),
                "kind": r.kind.as_str(),
                "match": r.globs,
                "ext": r.exts,
                "scheme": r.schemes,
                "source": { "cwd": r.source.cwd, "host": r.source.host },
                "action": r.action.kind_name(),
                "does": r.action.describe(),
            })
        };
        let out = json!({
            "rules": rules.iter().enumerate().map(|(i, r)| rule_json(i, r)).collect::<Vec<_>>(),
            "default_file": config.open.default_file.describe(),
            "default_dir": config.open.default_dir.describe(),
            "default_uri": config.open.default_uri.describe(),
        });
        println!("{out}");
        return;
    }
    for (i, r) in rules.iter().enumerate() {
        let mut matchers = vec![format!("kind={}", r.kind.as_str())];
        for (name, values) in [
            ("ext", &r.exts),
            ("match", &r.globs),
            ("scheme", &r.schemes),
            ("source.cwd", &r.source.cwd),
            ("source.host", &r.source.host),
        ] {
            if !values.is_empty() {
                matchers.push(format!("{name}={}", values.join(",")));
            }
        }
        println!(
            "{:<16} {:<40} {}",
            r.label(i),
            matchers.join(" "),
            r.action.describe()
        );
    }
    println!(
        "{:<16} {:<40} {}",
        "default_file",
        "",
        config.open.default_file.describe()
    );
    println!(
        "{:<16} {:<40} {}",
        "default_dir",
        "",
        config.open.default_dir.describe()
    );
    println!(
        "{:<16} {:<40} {}",
        "default_uri",
        "",
        config.open.default_uri.describe()
    );
}

/// Carries out opens against one daemon, with one config.
pub(crate) struct Opener {
    host: SocketScriptHost,
    config: Config,
    lua: Option<Rc<RefCell<LuaRuntime>>>,
    next_task: u64,
    depth: u32,
    /// Set while several targets are opened by one command.
    batch: Option<Batch>,
}

/// What a command with several targets started so far, so that a later target joins an earlier
/// one's pane or leaves it alone, and never closes it.
#[derive(Debug, Default)]
struct Batch {
    popup: Option<PaneId>,
    /// The `[editor]` started for an earlier file, until it proves not to take more files.
    editor: Option<PaneId>,
    /// An editor started by this command did not take a second file: each file gets its own.
    separate_editors: bool,
}

/// Where in the rules an open got to, for a Lua opener that declines.
struct Routing<'a> {
    target: &'a ResolvedTarget,
    args: &'a OpenArgs,
    sessions: &'a [SessionOverview],
    cwd: Option<String>,
}

impl Opener {
    pub(crate) fn new(socket: &Path, config: Config, lua: Option<LuaRuntime>) -> Self {
        Self {
            host: SocketScriptHost::new(socket.to_path_buf(), env_session()),
            config,
            lua: lua.map(|rt| Rc::new(RefCell::new(rt))),
            next_task: 1,
            depth: 0,
            batch: None,
        }
    }

    /// Open `targets` in order, each as `args` says, and `report` how each went. One that fails
    /// does not stop the rest.
    pub(crate) fn open_each(
        &mut self,
        targets: &[String],
        args: &OpenArgs,
        mut report: impl FnMut(&str, Result<Done, String>),
    ) {
        self.batch = Some(Batch::default());
        for target in targets {
            let args = OpenArgs {
                target: target.clone(),
                ..args.clone()
            };
            report(target, self.open_target(&args));
        }
        self.batch = None;
    }

    /// Whether opening a popup now is allowed: not over one this command opened for an earlier
    /// target, and not over any with `replace_popup = false`.
    fn check_popup(&self, sessions: &[SessionOverview], site: &SpawnSite) -> Result<(), String> {
        let earlier = self.batch.as_ref().and_then(|b| b.popup);
        if earlier.is_some()
            && sessions
                .iter()
                .any(|s| s.floating.as_ref().map(|p| p.id) == earlier)
        {
            return Err(
                "the popup shows an earlier one of these targets and opening another would close \
                 it; pick another placement (--right, --down, --tab)"
                    .to_string(),
            );
        }
        if self.config.open.replace_popup {
            return Ok(());
        }
        refuse_over_popup(sessions, site)
    }

    /// Remember a pane started for one of several targets.
    fn note_started(&mut self, pane: PaneId, where_to: CommandTarget, action: &str) {
        let Some(batch) = &mut self.batch else {
            return;
        };
        if where_to == CommandTarget::Popup {
            batch.popup = Some(pane);
        }
        if action == "editor" && !batch.separate_editors {
            batch.editor = Some(pane);
        }
    }

    /// The Neovim near `source` that took `t`. When this command has just started an editor for
    /// an earlier target, wait until that one is up and takes this file too.
    fn open_in_running_editor(&mut self, source: PaneId, t: &ResolvedTarget) -> Option<PaneId> {
        let started = self.batch.as_ref().and_then(|b| b.editor);
        let deadline = Instant::now() + EDITOR_START_TIMEOUT;
        loop {
            let opened = self.request(WireRequest::OpenInEditor {
                pane: started.unwrap_or(source),
                path: t.path.clone(),
                line: t.line,
                col: t.col,
                cd_pane: source,
            });
            if let Ok(WireReply::OpenResult(WireOpenOutcome::Editor(pane))) = opened {
                return Some(pane);
            }
            started?;
            if opened.is_err() || Instant::now() >= deadline {
                if let Some(batch) = &mut self.batch {
                    batch.editor = None;
                    batch.separate_editors = true;
                }
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// The opener `iskra.open` uses in an `iskra do` script: the user's config.
    pub(crate) fn from_user_config(socket: &Path) -> Result<Self, String> {
        let (config, _, runtime) = load_config()?;
        Ok(Self::new(socket, config, runtime))
    }

    fn request(&mut self, request: WireRequest) -> Result<WireReply, String> {
        match self.host.request(request)? {
            WireReply::Error { message } => Err(message),
            reply => Ok(reply),
        }
    }

    fn overview(&mut self) -> Result<Vec<SessionOverview>, String> {
        match self.request(WireRequest::GetOverview)? {
            WireReply::Overview(sessions) => Ok(sessions),
            other => Err(format!("unexpected reply: {other:?}")),
        }
    }

    /// Open `args.target`.
    pub(crate) fn open_target(&mut self, args: &OpenArgs) -> Result<Done, String> {
        if self.depth >= MAX_OPEN_DEPTH {
            return Err(format!(
                "iskra.open is nested more than {MAX_OPEN_DEPTH} deep; does an opener open what \
                 routes back to it?"
            ));
        }
        // A dry run works without a daemon; it just cannot match `source.cwd` on a pane's cwd.
        let sessions = match self.overview() {
            Ok(s) => s,
            Err(_) if args.dry_run => Vec::new(),
            Err(e) => return Err(e),
        };
        let pane_dir = args.pane.and_then(|p| pane_cwd(&sessions, p));
        let target = match parse_open_target(&args.target)? {
            ParsedTarget::PaneLink(id) => return self.follow_pane_link(args, PaneId(id)),
            ParsedTarget::Uri { uri, scheme } => ResolvedTarget::uri(&uri, &scheme),
            ParsedTarget::Path { path, line, col } => {
                // When `--pane` was named explicitly without `--cwd`, ask the server first so
                // panes without OSC 7 (or on a remote host) still resolve relative paths.
                let located = if args.cwd.is_none()
                    && args.pane_given
                    && let Some(pane) = args.pane
                {
                    let location = match (line, col) {
                        (0, _) => path.clone(),
                        (l, 0) => format!("{path}:{l}"),
                        (l, c) => format!("{path}:{l}:{c}"),
                    };
                    match self.request(WireRequest::LocatePath { pane, location }) {
                        Ok(WireReply::Located {
                            path: abs,
                            line,
                            col,
                            is_dir,
                        }) => Some(ResolvedTarget::path(&args.target, &abs, is_dir, line, col)),
                        _ => None,
                    }
                } else {
                    None
                };
                match located {
                    Some(t) => t,
                    None => {
                        let base = match (&args.cwd, args.pane_given) {
                            (Some(cwd), _) => Some(PathBuf::from(cwd)),
                            (None, true) => pane_dir.clone().map(PathBuf::from),
                            (None, false) => std::env::current_dir().ok(),
                        };
                        resolve_path(&args.target, &path, line, col, base.as_deref())?
                    }
                }
            }
        };
        let target = ResolvedTarget {
            line: args.line.unwrap_or(target.line),
            col: args.col.unwrap_or(target.col),
            ..target
        };
        if let Some(pane) = args.pane
            && let Some(done) = self.open_in_window(&target, args, pane)?
        {
            return Ok(done);
        }
        let route = Routing {
            target: &target,
            args,
            cwd: pane_dir,
            sessions: &sessions,
        };
        match &args.rule {
            Some(name) => {
                let index = self
                    .config
                    .open
                    .rule_named(name)
                    .ok_or_else(|| format!("no `[[open.rules]]` entry is named `{name}`"))?;
                let action = self.config.open.rules[index].action.clone();
                self.carry_out(&route, Some(index), &action)
            }
            None => self.route_from(&route, 0),
        }
    }

    /// Have the window that shows `pane`'s session open `t` by its own rules (ADR-0039). `None`
    /// when no window shows it: the rules of this machine's config decide then. An open that
    /// failed in the window is not tried here as well.
    fn open_in_window(
        &mut self,
        t: &ResolvedTarget,
        args: &OpenArgs,
        pane: PaneId,
    ) -> Result<Option<Done>, String> {
        let file = (t.kind != TargetKind::Uri).then(|| WireOpenFile {
            path: t.path.clone(),
            is_dir: t.kind == TargetKind::Dir,
            line: t.line,
            col: t.col,
        });
        let mut ask = WireOpenAsk {
            pane,
            raw: t.raw.clone(),
            file,
            place: args.over.target.map(Into::into),
            ratio_permille: args.over.ratio.map(|r| (r * 1000.0).round() as u16),
            width: args.over.width,
            height: args.over.height,
            focus: args.over.focus,
            rule: args.rule.clone(),
            dry_run: args.dry_run,
            keep_popup: self.batch.as_ref().and_then(|b| b.popup),
            editor: self.batch.as_ref().and_then(|b| b.editor),
        };
        loop {
            let answer = match self.request(WireRequest::OpenInWindow(ask.clone())) {
                Ok(WireReply::Opened(answer)) => answer,
                Ok(other) => return Err(format!("unexpected reply: {other:?}")),
                // A dry run works without a daemon.
                Err(_) if args.dry_run => return Ok(None),
                Err(e) => return Err(e),
            };
            match answer {
                WireOpenAnswer::NoWindow => return Ok(None),
                WireOpenAnswer::Failed(e) => return Err(e),
                WireOpenAnswer::Done(done) => {
                    return Ok(Some(self.opened_by_window(t, done, args.dry_run)));
                }
                WireOpenAnswer::EditorStarting { rule, focus } if ask.editor.is_some() => {
                    // The editor this command started for an earlier file: wait until it is up.
                    if let Some(editor) = self.open_in_running_editor(pane, t) {
                        if focus {
                            self.request(WireRequest::FocusPane { pane: editor })?;
                        }
                        let mut done = Done::new(t, rule, "editor");
                        done.pane = Some(editor);
                        done.reused = true;
                        return Ok(Some(done));
                    }
                    // It takes no more files: the window decides again, without it.
                    ask.editor = None;
                }
                WireOpenAnswer::EditorStarting { .. } => {
                    return Err("the window waits for an editor that was not named".to_string());
                }
            }
        }
    }

    /// What the window did, as this command reports it. A pane it started is remembered for the
    /// targets that follow.
    fn opened_by_window(&mut self, t: &ResolvedTarget, done: WireOpenDone, dry_run: bool) -> Done {
        let where_to: Option<CommandTarget> = done.placement.map(Into::into);
        let action = done.action.as_str();
        if let (Some(pane), Some(where_to)) = (done.pane, where_to)
            && !done.reused
            && !dry_run
        {
            self.note_started(pane, where_to, action);
        }
        Done {
            target: t.clone(),
            rule: done.rule,
            action,
            placement: where_to.map(|w| target_name(Some(w))),
            pane: done.pane,
            argv: done.argv,
            reused: done.reused,
            dry_run,
            yank_stdout: None,
        }
    }

    /// Route `r.target` from rule `from` on and carry it out.
    fn route_from(&mut self, r: &Routing<'_>, from: usize) -> Result<Done, String> {
        // What the CLI routes is opened on the machine it runs on.
        let source = OpenSource {
            cwd: r.cwd.as_deref(),
            host: None,
        };
        let routed = self.config.open.route(r.target, source, from);
        let (rule, action) = (routed.rule, routed.action.clone());
        self.carry_out(r, rule, &action)
    }

    fn rule_name(&self, rule: Option<usize>) -> Option<String> {
        rule.map(|i| self.config.open.rules[i].label(i))
    }

    fn carry_out(
        &mut self,
        r: &Routing<'_>,
        rule: Option<usize>,
        action: &OpenAction,
    ) -> Result<Done, String> {
        let t = r.target;
        let name = self.rule_name(rule);
        let site = SpawnSite::of(r.sessions, r.args.pane);
        let focus = r.args.over.focus.unwrap_or(true);
        match action {
            OpenAction::Run { argv, placement } => {
                let argv = expand_open_argv(argv, t, r.args.pane.map(|p| p.0));
                let placement = placement.overlaid(&r.args.over);
                self.spawn(
                    r,
                    name,
                    "run",
                    argv,
                    &placement,
                    CommandTarget::Split(SplitAxis::Horizontal),
                    &site,
                )
            }
            OpenAction::Use { builtin, placement } => {
                let placement = placement.overlaid(&r.args.over);
                self.builtin(r, name, *builtin, &placement, &site)
            }
            OpenAction::Rpc {
                method,
                scope,
                focus: rule_focus,
                fallback,
            } => {
                let rpc_focus = r.args.over.focus.or(*rule_focus).unwrap_or(true);
                let found = r
                    .args
                    .pane
                    .and_then(|source| find_rpc_pane(r.sessions, source, method, *scope));
                if let Some(pane) = found {
                    if r.args.dry_run {
                        let mut done = Done::new(t, name, "rpc");
                        done.pane = Some(pane);
                        done.reused = true;
                        done.dry_run = true;
                        return Ok(done);
                    }
                    match self.call_rpc(pane, method, t, rpc_focus) {
                        Ok(()) => {
                            let mut done = Done::new(t, name, "rpc");
                            done.pane = Some(pane);
                            done.reused = true;
                            return Ok(done);
                        }
                        Err(e) if fallback.is_none() => return Err(e),
                        Err(_) => {}
                    }
                }
                match fallback {
                    Some(f) => {
                        let f = f.as_ref().clone();
                        self.carry_out(r, rule, &f)
                    }
                    None => Err(format!(
                        "no pane in this {} serves the `{method}` method",
                        match scope {
                            RpcScope::Tab => "tab",
                            RpcScope::Session => "session",
                        }
                    )),
                }
            }
            OpenAction::Lua(opener) => {
                if self.depth >= MAX_OPEN_DEPTH {
                    return Err(format!(
                        "iskra.open is nested more than {MAX_OPEN_DEPTH} deep; does an opener \
                         route back to itself?"
                    ));
                }
                if r.args.dry_run {
                    let mut done = Done::new(t, name, "lua");
                    done.argv = vec![opener.clone()];
                    done.dry_run = true;
                    return Ok(done);
                }
                let Some(lua) = self.lua.clone() else {
                    return Err(format!("no Lua opener is named `{opener}`"));
                };
                let ctx = OpenerContext {
                    action: r
                        .args
                        .pane
                        .map(|p| ActionContext::of_pane(r.sessions, p))
                        .unwrap_or_default(),
                    focus,
                    host: None,
                    has_window: false,
                };
                let task = TaskId(self.next_task);
                self.next_task += 1;
                let outcome = run_opener(&lua, task, opener, t, &ctx, self);
                match outcome.map_err(|e| format!("Lua opener `{opener}`: {e}"))? {
                    OpenerOutcome::Pass => match rule {
                        Some(i) => self.route_from(r, i + 1),
                        // An opener a default names has nothing after it.
                        None => Err(format!(
                            "Lua opener `{opener}` declined and no rule follows"
                        )),
                    },
                    OpenerOutcome::Handled(pane) => {
                        let mut done = Done::new(t, name, "lua");
                        done.pane = pane;
                        Ok(done)
                    }
                    OpenerOutcome::Route(route) => {
                        let hop = matches!(route, OpenAction::Lua(_));
                        if hop {
                            self.depth += 1;
                        }
                        let res = self.carry_out(r, rule, &route);
                        if hop {
                            self.depth -= 1;
                        }
                        res
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn(
        &mut self,
        r: &Routing<'_>,
        name: Option<String>,
        action: &'static str,
        argv: Vec<String>,
        placement: &Placement,
        fallback: CommandTarget,
        site: &SpawnSite,
    ) -> Result<Done, String> {
        let where_to = placement.target.unwrap_or(fallback);
        let mut done = Done::new(r.target, name, action);
        done.placement = Some(target_name(Some(where_to)));
        done.argv = argv.clone();
        if r.args.dry_run {
            done.dry_run = true;
            return Ok(done);
        }
        if where_to == CommandTarget::Popup {
            self.check_popup(r.sessions, site)?;
        }
        let request = spawn_request(argv, placement, fallback, r.target, site);
        match self.request(request)? {
            WireReply::PaneCreated { pane, .. } => {
                self.note_started(pane, where_to, done.action);
                done.pane = Some(pane);
                Ok(done)
            }
            other => Err(format!("unexpected reply: {other:?}")),
        }
    }

    fn builtin(
        &mut self,
        r: &Routing<'_>,
        name: Option<String>,
        builtin: Builtin,
        placement: &Placement,
        site: &SpawnSite,
    ) -> Result<Done, String> {
        let t = r.target;
        let focus = placement.focus();
        match builtin {
            Builtin::Editor => {
                // A placement asked for on the command line means a new pane.
                let started = self.batch.as_ref().and_then(|b| b.editor);
                if r.args.over.target.is_none()
                    && let Some(source) = r.args.pane.or(started)
                {
                    if let Some(pane) = find_rpc_pane(r.sessions, source, "open", RpcScope::Tab) {
                        let mut done = Done::new(t, name.clone(), "editor");
                        done.pane = Some(pane);
                        done.reused = true;
                        if r.args.dry_run {
                            done.dry_run = true;
                            return Ok(done);
                        }
                        if self.call_rpc(pane, "open", t, focus).is_ok() {
                            return Ok(done);
                        }
                    }
                    if t.kind == TargetKind::File
                        && !r.args.dry_run
                        && let Some(pane) = self.open_in_running_editor(source, t)
                    {
                        if focus {
                            self.request(WireRequest::FocusPane { pane })?;
                        }
                        let mut done = Done::new(t, name, "editor");
                        done.pane = Some(pane);
                        done.reused = true;
                        return Ok(done);
                    }
                }
                self.spawn_editor(r, name, placement, site)
            }
            Builtin::EditorSpawn => self.spawn_editor(r, name, placement, site),
            Builtin::Cd => {
                let dir = if t.kind == TargetKind::Uri {
                    return Err(format!("cannot cd to an address: {}", t.uri));
                } else {
                    t.dir.clone()
                };
                if let Some(source) = r.args.pane.filter(|_| !r.args.dry_run) {
                    let entered = self.request(WireRequest::OpenInEditor {
                        pane: source,
                        path: dir.clone(),
                        line: 0,
                        col: 0,
                        cd_pane: source,
                    })?;
                    if let WireReply::OpenResult(WireOpenOutcome::ChangedDir(pane)) = entered {
                        let mut done = Done::new(t, name, "cd");
                        done.pane = Some(pane);
                        done.reused = true;
                        return Ok(done);
                    }
                }
                // No prompt to type at: a new shell there.
                let placement = Placement {
                    cwd: Some(dir),
                    ..placement.clone()
                };
                let mut done = self.spawn_shell(r, name, &placement, site)?;
                done.action = "cd";
                Ok(done)
            }
            Builtin::Desktop => {
                let address = desktop_address(t)?;
                let mut done = Done::new(t, name, "desktop");
                done.argv = vec!["xdg-open".to_string(), address.clone()];
                if r.args.dry_run {
                    done.dry_run = true;
                    return Ok(done);
                }
                open_on_desktop(&address)?;
                Ok(done)
            }
            Builtin::Yank => {
                let text = match t.kind {
                    TargetKind::Uri => t.uri.clone(),
                    TargetKind::File | TargetKind::Dir => t.location(),
                };
                let mut done = Done::new(t, name, "yank");
                if r.args.dry_run {
                    done.dry_run = true;
                    return Ok(done);
                }
                if !yank_to_tty(&text)? {
                    done.yank_stdout = Some(text);
                }
                Ok(done)
            }
        }
    }

    fn spawn_editor(
        &mut self,
        r: &Routing<'_>,
        name: Option<String>,
        placement: &Placement,
        site: &SpawnSite,
    ) -> Result<Done, String> {
        let t = r.target;
        let argv = self.config.editor.command_for(&t.path, t.line, t.col);
        let fallback = self.config.editor.target;
        self.spawn(r, name, "editor", argv, placement, fallback, site)
    }

    /// A new pane with the default shell, where `placement` says.
    fn spawn_shell(
        &mut self,
        r: &Routing<'_>,
        name: Option<String>,
        placement: &Placement,
        site: &SpawnSite,
    ) -> Result<Done, String> {
        let fallback = CommandTarget::Split(SplitAxis::Horizontal);
        let where_to = placement.target.unwrap_or(fallback);
        let mut done = Done::new(r.target, name, "cd");
        done.placement = Some(target_name(Some(where_to)));
        if r.args.dry_run {
            done.dry_run = true;
            return Ok(done);
        }
        if where_to == CommandTarget::Popup {
            self.check_popup(r.sessions, site)?;
        }
        let mut request = spawn_request(Vec::new(), placement, fallback, r.target, site);
        match &mut request {
            WireRequest::OpenPopup { command, .. }
            | WireRequest::SplitPane { command, .. }
            | WireRequest::NewTab { command, .. } => *command = None,
            _ => {}
        }
        match self.request(request)? {
            WireReply::PaneCreated { pane, .. } => {
                self.note_started(pane, where_to, done.action);
                done.pane = Some(pane);
                Ok(done)
            }
            other => Err(format!("unexpected reply: {other:?}")),
        }
    }

    fn call_rpc(
        &mut self,
        pane: PaneId,
        method: &str,
        t: &ResolvedTarget,
        focus: bool,
    ) -> Result<(), String> {
        let reply = self.request(WireRequest::CallPaneMethod {
            pane,
            method: method.to_string(),
            params_json: rpc_params_json(t),
            timeout_ms: Some(RPC_TIMEOUT_MS),
        })?;
        match reply {
            WireReply::PaneRpcResult(WirePaneRpcResult::Ok { .. }) => {}
            WireReply::PaneRpcResult(WirePaneRpcResult::Error { code, message }) => {
                return Err(format!("pane {} `{method}`: {code}: {message}", pane.0));
            }
            other => return Err(format!("unexpected reply: {other:?}")),
        }
        if focus {
            self.request(WireRequest::FocusPane { pane })?;
        }
        Ok(())
    }

    fn follow_pane_link(&mut self, args: &OpenArgs, pane: PaneId) -> Result<Done, String> {
        let target = ResolvedTarget::uri(&args.target, "iskra");
        let mut done = Done::new(&target, None, "focus");
        done.pane = Some(pane);
        done.reused = true;
        if args.dry_run {
            done.dry_run = true;
            return Ok(done);
        }
        self.request(WireRequest::FocusPane { pane })?;
        Ok(done)
    }
}

impl ScriptHost for Opener {
    fn request(&mut self, request: WireRequest) -> Result<WireReply, String> {
        self.host.request(request)
    }

    fn prompt(&mut self, prompt: WireUiPromptKind) -> Result<WireUiPromptResult, String> {
        self.host.prompt(prompt)
    }

    fn wait(&mut self, wait: WaitRequest) -> Result<WaitOutcome, String> {
        self.host.wait(wait)
    }

    fn open_events(&mut self, sub: EventSub) -> Result<u64, String> {
        self.host.open_events(sub)
    }

    fn close_events(&mut self, sub_id: u64) {
        self.host.close_events(sub_id);
    }

    fn next_event(&mut self, sub_id: u64) -> Result<Option<WireEvent>, String> {
        self.host.next_event(sub_id)
    }

    fn open(&mut self, req: OpenRequest) -> Result<OpenReport, String> {
        let args = OpenArgs {
            target: req.target,
            pane: req.pane.or_else(env_pane),
            pane_given: req.pane.is_some(),
            cwd: None,
            line: req.line,
            col: req.col,
            over: Placement {
                target: req.placement,
                focus: req.focus,
                ..Placement::default()
            },
            rule: req.rule,
            dry_run: false,
        };
        self.depth += 1;
        let done = self.open_target(&args);
        self.depth -= 1;
        let done = done?;
        Ok(OpenReport {
            rule: done.rule,
            action: done.action.to_string(),
            pane: done.pane,
        })
    }
}

/// Opening a popup would end the program in the one that is open (maybe the program that ran
/// `iskra open`, like `yazi`).
fn refuse_over_popup(sessions: &[SessionOverview], site: &SpawnSite) -> Result<(), String> {
    if popup_is_open(sessions, site) {
        return Err(
            "a popup is open in this session and opening another would close it \
             (`[open] replace_popup = false`); pick another placement (--right, --down, --tab)"
                .to_string(),
        );
    }
    Ok(())
}

/// The file or directory `path` (as written in `raw`) names, against `base` when relative. A
/// path that does not exist is a file to be created; one that ends in `/` is an error. When `raw`
/// itself exists (a file called `notes:12`) the `:line` was part of its name.
fn resolve_path(
    raw: &str,
    path: &str,
    line: u32,
    col: u32,
    base: Option<&Path>,
) -> Result<ResolvedTarget, String> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let absolute = |p: &str| -> Result<PathBuf, String> {
        let pb = if let Some(rest) = p.strip_prefix("~/") {
            home.as_ref()
                .ok_or("$HOME is not set")?
                .join(rest.trim_start_matches('/'))
        } else if p == "~" {
            home.clone().ok_or("$HOME is not set")?
        } else if Path::new(p).is_absolute() {
            PathBuf::from(p)
        } else {
            base.ok_or("no directory to resolve a relative path against")?
                .join(p)
        };
        Ok(normalize(&pb))
    };
    let (abs, line, col) = if (line, col) != (0, 0) && raw != path {
        let literal = absolute(raw)?;
        if literal.exists() {
            (literal, 0, 0)
        } else {
            (absolute(path)?, line, col)
        }
    } else {
        (absolute(path)?, line, col)
    };
    if let Ok(meta) = std::fs::metadata(&abs)
        && !meta.is_file()
        && !meta.is_dir()
    {
        return Err(format!(
            "`{}` is a special file, not a regular file or directory",
            abs.display()
        ));
    }
    let is_dir = abs.is_dir();
    if path.ends_with('/') && !abs.exists() {
        return Err(format!("no such directory: {}", abs.display()));
    }
    let abs = abs
        .into_os_string()
        .into_string()
        .map_err(|_| "the path is not UTF-8".to_string())?;
    Ok(ResolvedTarget::path(raw, &abs, is_dir, line, col))
}

/// `a/./b/../c` is `a/c`, without asking the filesystem (symlinks are kept as written).
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// Hand `address` to `xdg-open`; an opener that fails at once did not open it.
fn open_on_desktop(address: &str) -> Result<(), String> {
    let has_display = ["WAYLAND_DISPLAY", "DISPLAY"]
        .iter()
        .any(|v| std::env::var_os(v).is_some_and(|d| !d.is_empty()));
    if !has_display {
        return Err(format!(
            "no desktop to open {address} on (neither $WAYLAND_DISPLAY nor $DISPLAY is set)"
        ));
    }
    let mut child = Command::new("xdg-open")
        .arg(address)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot run xdg-open: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => return Err(format!("xdg-open failed ({status})")),
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}

/// Put `text` on the clipboard of the window showing this terminal (OSC 52, which the daemon
/// passes to the window). Returns `Ok(false)` when there is no `/dev/tty`, so the caller prints it
/// only in plain-text mode (never corrupting `--json` stdout).
fn yank_to_tty(text: &str) -> Result<bool, String> {
    match std::fs::OpenOptions::new().write(true).open("/dev/tty") {
        Ok(mut tty) => {
            let seq = format!("\x1b]52;c;{}\x07", base64(text.as_bytes()));
            tty.write_all(seq.as_bytes()).map_err(|e| e.to_string())?;
            Ok(true)
        }
        Err(_) => Ok(false),
    }
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | (u32::from(b) << (16 - 8 * i)));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_pads_like_the_standard_alphabet() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"/tmp/a b.rs:3"), "L3RtcC9hIGIucnM6Mw==");
    }

    #[test]
    fn paths_resolve_against_the_base_and_keep_a_literal_colon_name() {
        let dir = std::env::temp_dir().join(format!("iskra-open-resolve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("notes:12"), "").unwrap();
        let base = Some(dir.as_path());
        let d = dir.to_string_lossy();

        let t = resolve_path(
            "./src/../src/main.rs:4:2",
            "./src/../src/main.rs",
            4,
            2,
            base,
        )
        .unwrap();
        assert_eq!(
            (t.path.as_str(), t.line, t.col),
            (format!("{d}/src/main.rs").as_str(), 4, 2)
        );
        assert_eq!(t.kind, TargetKind::File, "a file not yet there is a file");

        let t = resolve_path("notes:12", "notes", 12, 0, base).unwrap();
        assert_eq!(
            (t.path.as_str(), t.line),
            (format!("{d}/notes:12").as_str(), 0)
        );

        let t = resolve_path("src", "src", 0, 0, base).unwrap();
        assert_eq!(
            (t.kind, t.dir.as_str()),
            (TargetKind::Dir, format!("{d}/src").as_str())
        );
        assert!(resolve_path("x", "x", 0, 0, None).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    use iskra_proto::framing::{read_frame_blocking, write_frame_blocking};
    use iskra_proto::{ClientMsg, RequestId, ServerMsg, WirePaneMethod};
    use iskra_server::testing::{TestServer, wait_until};

    struct World {
        server: TestServer,
        dir: PathBuf,
        /// The shell pane of session `w`, started in `dir`.
        shell: PaneId,
    }

    impl World {
        fn new(tag: &str) -> Self {
            let server = TestServer::start();
            // Waits for the socket.
            drop(server.connect());
            let dir = server.dir().join(format!("open-{tag}"));
            std::fs::create_dir_all(dir.join("data")).unwrap();
            let dir = dir.canonicalize().unwrap();
            let shell = match crate::rpc(
                server.socket(),
                ClientMsg::NewSession {
                    name: "w".into(),
                    // Wide, so a path a split echoes stays on one line.
                    cols: 400,
                    rows: 40,
                    cwd: Some(dir.to_string_lossy().into_owned()),
                    command: Vec::new(),
                    pinned: false,
                    hidden: false,
                },
            ) {
                Ok(ServerMsg::PaneCreated { pane, .. }) => pane,
                other => panic!("expected PaneCreated, got {other:?}"),
            };
            Self { server, dir, shell }
        }

        fn opener(&self, toml: &str) -> Opener {
            let (config, warnings) = Config::parse_toml(toml).unwrap();
            assert!(warnings.is_empty(), "{warnings:?}");
            Opener::new(self.server.socket(), config, None)
        }

        fn lua_opener(&self, lua: &str) -> Opener {
            let path = self.dir.join("config.lua");
            std::fs::write(&path, lua).unwrap();
            let loaded = iskra_lua::load_config_file(&path).unwrap();
            assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
            Opener::new(self.server.socket(), loaded.config, loaded.runtime)
        }

        fn args(&self, target: &str, pane: PaneId) -> OpenArgs {
            OpenArgs {
                target: target.to_string(),
                pane: Some(pane),
                cwd: Some(self.dir.to_string_lossy().into_owned()),
                ..OpenArgs::default()
            }
        }

        fn sessions(&self) -> Vec<SessionOverview> {
            match crate::rpc(self.server.socket(), ClientMsg::GetOverview) {
                Ok(ServerMsg::OverviewUpdate(s)) => s,
                other => panic!("expected overview, got {other:?}"),
            }
        }

        fn path(&self, rel: &str) -> String {
            format!("{}/{rel}", self.dir.display())
        }
    }

    /// A client that serves `open` on `pane`, sending each call's params to the returned channel.
    fn serve_open(server: &TestServer, pane: PaneId) -> std::sync::mpsc::Receiver<String> {
        let mut stream = server.connect();
        write_frame_blocking(
            &mut stream,
            &ClientMsg::Request {
                id: RequestId(1),
                request: WireRequest::RegisterPaneMethods {
                    pane,
                    methods: vec![WirePaneMethod {
                        name: "open".into(),
                        description: None,
                        params_schema: None,
                    }],
                },
            },
        )
        .unwrap();
        match read_frame_blocking::<_, ServerMsg>(&mut stream).unwrap() {
            Some(ServerMsg::Reply {
                reply: WireReply::Ok,
                ..
            }) => {}
            other => panic!("expected Ok, got {other:?}"),
        }
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            while let Ok(Some(msg)) = read_frame_blocking::<_, ServerMsg>(&mut stream) {
                if let ServerMsg::PaneRpcRequest {
                    id, params_json, ..
                } = msg
                {
                    let _ = tx.send(params_json);
                    let result = WirePaneRpcResult::Ok {
                        result_json: "true".into(),
                    };
                    let _ = write_frame_blocking(
                        &mut stream,
                        &ClientMsg::RespondPaneRpc { id, result },
                    );
                }
            }
        });
        rx
    }

    const RULES: &str = r#"
[editor]
run = ["sh", "-c", "echo \"EDIT $*\"; exec cat", "sh"]
in = "split_vertical"

[[open.rules]]
name = "csv"
ext = ["csv", "tsv"]
run = ["sh", "-c", "echo \"VIEW src=$ISKRA_SOURCE_PANE $1\"; exec cat", "sh", "{path}"]
in = "split_horizontal"
ratio = 0.55

[[open.rules]]
name = "images"
ext = "png"
run = ["sh", "-c", "echo \"IMG $1\"; exec cat", "sh", "{path}"]
in = "popup"
width = 90
height = 70

[[open.rules]]
name = "code"
ext = "rs"
use = "editor"
"#;

    #[test]
    fn rules_start_viewers_where_they_say_and_pass_the_source_pane() {
        let w = World::new("viewers");
        let mut opener = w.opener(RULES);

        let csv = opener
            .open_target(&w.args("data/report.csv", w.shell))
            .unwrap();
        assert_eq!(
            (csv.rule.as_deref(), csv.action, csv.placement, csv.reused),
            (Some("csv"), "run", Some("split_horizontal"), false)
        );
        let viewer = csv.pane.unwrap();
        let expect = format!("VIEW src={} {}", w.shell.0, w.path("data/report.csv"));
        w.server.wait_capture_contains(viewer, &expect);
        let tab = &w.sessions()[0].tabs[0];
        assert!(
            tab.panes.iter().any(|p| p.id == viewer),
            "a split of the shell's tab"
        );

        let png = opener.open_target(&w.args("shot.png", w.shell)).unwrap();
        let popup = png.pane.unwrap();
        assert_eq!(png.placement, Some("popup"));
        assert_eq!(w.sessions()[0].floating.as_ref().map(|p| p.id), Some(popup));
        w.server
            .wait_capture_contains(popup, &format!("IMG {}", w.path("shot.png")));

        // With `replace_popup = false` another popup is refused: it would end the one open.
        let mut careful = w.opener(&format!("[open]\nreplace_popup = false\n{RULES}"));
        let err = careful
            .open_target(&w.args("other.png", w.shell))
            .unwrap_err();
        assert!(err.contains("a popup is open"), "{err}");

        // From inside the popup, a split splits the tab under it.
        let from_popup = opener.open_target(&w.args("data/b.tsv", popup)).unwrap();
        let split = from_popup.pane.unwrap();
        let tab = &w.sessions()[0].tabs[0];
        assert!(tab.panes.iter().any(|p| p.id == split), "{tab:?}");
        w.server.wait_capture_contains(
            split,
            &format!("VIEW src={} {}", popup.0, w.path("data/b.tsv")),
        );

        // By default a popup replaces the one that is open, even the one it was opened from.
        let next = opener.open_target(&w.args("next.png", popup)).unwrap();
        let replaced = next.pane.unwrap();
        assert_ne!(replaced, popup);
        assert_eq!(
            w.sessions()[0].floating.as_ref().map(|p| p.id),
            Some(replaced)
        );
    }

    #[test]
    fn a_popup_starts_in_the_directory_of_the_pane_it_was_opened_from() {
        let w = World::new("popup-dir");
        let mut opener = w.opener(
            r#"
[[open.rules]]
ext = "png"
run = ["sh", "-c", "echo \"DIR $PWD\"; exec cat"]
in = "popup"
"#,
        );
        // The focus is on a pane somewhere else.
        let split = ClientMsg::SplitPane {
            session: Some("w".into()),
            pane: Some(w.shell),
            axis: SplitAxis::Horizontal,
            ratio: 0.5,
            cwd: Some("/".into()),
            command: None,
            focus: true,
        };
        let split = crate::rpc(w.server.socket(), split);
        assert!(
            matches!(split, Ok(ServerMsg::PaneCreated { .. })),
            "{split:?}"
        );
        let done = opener.open_target(&w.args("shot.png", w.shell)).unwrap();
        let screen = w.server.wait_capture_contains(done.pane.unwrap(), "DIR /");
        assert!(
            screen.contains(&format!("DIR {}", w.dir.display())),
            "{screen}"
        );
    }

    #[test]
    fn several_targets_never_close_a_popup_opened_for_an_earlier_one() {
        let w = World::new("several");
        let mut opener = w.opener(RULES);
        let targets = ["a.png", "b.png", "c.csv"].map(str::to_string);
        let mut results = Vec::new();
        opener.open_each(&targets, &w.args("", w.shell), |target, opened| {
            results.push((target.to_string(), opened));
        });

        let popup = results[0].1.as_ref().unwrap().pane;
        let err = results[1].1.as_ref().unwrap_err();
        assert!(err.contains("an earlier one of these targets"), "{err}");
        assert_eq!(w.sessions()[0].floating.as_ref().map(|p| p.id), popup);
        assert_eq!(
            results[2].1.as_ref().unwrap().placement,
            Some("split_horizontal"),
            "one that fails does not stop the rest"
        );

        // The next command is free to replace it.
        let next = opener.open_target(&w.args("d.png", w.shell)).unwrap();
        assert_eq!(w.sessions()[0].floating.as_ref().map(|p| p.id), next.pane);
    }

    #[test]
    fn the_editor_is_a_pane_serving_open_else_a_new_one() {
        let w = World::new("editor");
        let mut opener = w.opener(RULES);

        // Nothing in the tab serves `open`: `[editor]` starts, in its own placement.
        let spawned = opener
            .open_target(&w.args("src/main.rs:42", w.shell))
            .unwrap();
        assert_eq!(
            (spawned.action, spawned.placement, spawned.reused),
            ("editor", Some("split_vertical"), false)
        );
        let editor = spawned.pane.unwrap();
        w.server
            .wait_capture_contains(editor, &format!("EDIT +42 {}", w.path("src/main.rs")));

        // Now that pane serves `open`: it gets the file, and the focus.
        let calls = serve_open(&w.server, editor);
        let reused = opener
            .open_target(&w.args("src/lib.rs:7:3", w.shell))
            .unwrap();
        assert_eq!(
            (reused.action, reused.pane, reused.reused),
            ("editor", Some(editor), true)
        );
        let params: Value = serde_json::from_str(&calls.recv().unwrap()).unwrap();
        assert_eq!(
            params,
            json!({ "path": w.path("src/lib.rs"), "line": 7, "col": 3, "uri": format!("file://{}", w.path("src/lib.rs")), "kind": "file" })
        );
        wait_until("the editor to have the focus", || {
            (w.sessions()[0].focused_pane == editor).then_some(())
        });

        // A placement on the command line asks for a new pane.
        let mut args = w.args("src/lib.rs", w.shell);
        args.over.target = Some(CommandTarget::Tab);
        let tab = opener.open_target(&args).unwrap();
        assert_eq!((tab.placement, tab.reused), (Some("tab"), false));
        assert_eq!(w.sessions()[0].tabs.len(), 2);
    }

    #[test]
    fn lua_openers_decline_route_or_open_on_their_own() {
        let w = World::new("lua");
        let mut opener = w.lua_opener(
            r#"
local iskra = require("iskra")
iskra.opener("csv-lua", {
  ext = "csv",
  run = function(target, ctx)
    assert(ctx.has_window == false)
    assert(ctx.host == "local", ctx.host)
    if target.name == "pass.csv" then return false end
    if target.name == "route.csv" then
      return { run = { "sh", "-c", "echo ROUTED $1; exec cat", "sh", target.path }, ["in"] = "split_vertical" }
    end
    return ctx.pane:split("horizontal", { cmd = { "sh", "-c", "echo SELF " .. target.name .. "; exec cat" } })
  end,
})
return { open = { rules = {
  { name = "csv", ext = "csv", run = { "sh", "-c", "echo DECLARED $1; exec cat", "sh", "{path}" } },
} } }
"#,
        );
        let passed = opener.open_target(&w.args("pass.csv", w.shell)).unwrap();
        assert_eq!(passed.rule.as_deref(), Some("csv"));
        w.server
            .wait_capture_contains(passed.pane.unwrap(), "DECLARED");

        let routed = opener.open_target(&w.args("route.csv", w.shell)).unwrap();
        assert_eq!(
            (routed.rule.as_deref(), routed.placement),
            (Some("csv-lua"), Some("split_vertical"))
        );
        w.server
            .wait_capture_contains(routed.pane.unwrap(), "ROUTED");

        let own = opener.open_target(&w.args("own.csv", w.shell)).unwrap();
        assert_eq!((own.rule.as_deref(), own.action), (Some("csv-lua"), "lua"));
        let own_pane = own.pane.expect("returned Pane handle is surfaced");
        w.server.wait_capture_contains(own_pane, "SELF own.csv");
        let panes = w.sessions()[0].tabs[0].panes.len();
        assert_eq!(
            panes, 4,
            "the shell, two routed panes and the opener's own split"
        );
    }

    #[test]
    fn resolve_path_handles_file_uris_without_base_and_rejects_special_files() {
        let dir = std::env::temp_dir().join(format!("iskra-open-special-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file_path = dir.join("a b.csv");
        std::fs::write(&file_path, "x\n").unwrap();

        // A `file://` URI resolves cleanly even with `base == None`.
        let raw = format!("file://{}/a%20b.csv", dir.display());
        let parsed = parse_open_target(&raw).unwrap();
        let ParsedTarget::Path { path, line, col } = parsed else {
            panic!("expected Path, got {parsed:?}");
        };
        let t = resolve_path(&raw, &path, line, col, None).unwrap();
        assert_eq!(t.path, file_path.to_string_lossy());

        // Special files (FIFOs) are rejected.
        let fifo = dir.join("pipe");
        let c_fifo = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        let fifo_str = fifo.to_string_lossy().into_owned();
        let err = resolve_path(&fifo_str, &fifo_str, 0, 0, None).unwrap_err();
        assert!(err.contains("special file"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lua_opener_cycles_stop_and_nested_open_reaches_full_depth() {
        let w = World::new("depth");
        // Returning `{ lua = "loop" }` must hit MAX_OPEN_DEPTH instead of overflowing the stack.
        let mut cyc = w.lua_opener(
            r#"
local iskra = require("iskra")
iskra.opener("loop", {
  ext = "csv",
  run = function()
    return { lua = "loop" }
  end,
})
return {}
"#,
        );
        let err = cyc.open_target(&w.args("a.csv", w.shell)).unwrap_err();
        assert!(err.contains("nested more than"), "{err}");

        // Three nested `iskra.open` calls succeed (depths 0 -> 1 -> 2 -> 3), fourth fails at 4.
        let mut chain = w.lua_opener(
            r#"
local iskra = require("iskra")
iskra.opener("chain", {
  ext = "step",
  run = function(t, ctx)
    local n = tonumber(t.stem)
    if n <= 0 then
      return { use = "yank" }
    end
    return iskra.open(tostring(n - 1) .. ".step", { pane = ctx.pane })
  end,
})
return {}
"#,
        );
        let ok = chain.open_target(&w.args("3.step", w.shell)).unwrap();
        assert_eq!(ok.action, "lua");
        let err = chain.open_target(&w.args("4.step", w.shell)).unwrap_err();
        assert!(err.contains("nested more than"), "{err}");
    }

    #[test]
    fn explicit_pane_resolves_relative_path_via_server_without_osc7() {
        let w = World::new("locate-pane");
        std::fs::write(w.dir.join("data/from-pane.csv"), "a,b\n").unwrap();
        let mut opener = w.opener(RULES);
        // `cwd: None` and `pane_given: true` with no OSC 7 emitted yet: server LocatePath resolves
        // against the shell process's `/proc/<pid>/cwd`.
        let args = OpenArgs {
            target: "data/from-pane.csv".to_string(),
            pane: Some(w.shell),
            pane_given: true,
            cwd: None,
            dry_run: true,
            ..OpenArgs::default()
        };
        let done = opener.open_target(&args).unwrap();
        assert_eq!(done.target.path, w.path("data/from-pane.csv"));
        assert_eq!(done.rule.as_deref(), Some("csv"));
    }

    #[test]
    fn rpc_rule_honors_focus_false() {
        let w = World::new("rpc-focus");
        let mut opener = w.opener(
            r#"
[[open.rules]]
name = "bg-rpc"
ext = "rs"
rpc = "open"
focus = false
"#,
        );
        // Create a sibling pane serving `open`, keep focus on `w.shell`.
        let sibling = match crate::rpc(
            w.server.socket(),
            ClientMsg::SplitPane {
                session: Some("w".into()),
                pane: Some(w.shell),
                axis: SplitAxis::Horizontal,
                ratio: 0.5,
                cwd: None,
                command: None,
                focus: false,
            },
        ) {
            Ok(ServerMsg::PaneCreated { pane, .. }) => pane,
            other => panic!("expected PaneCreated, got {other:?}"),
        };
        let calls = serve_open(&w.server, sibling);
        let done = opener.open_target(&w.args("src/a.rs", w.shell)).unwrap();
        assert_eq!(
            (done.action, done.pane, done.reused),
            ("rpc", Some(sibling), true)
        );
        assert!(calls.recv().unwrap().contains("src/a.rs"));
        assert_eq!(
            w.sessions()[0].focused_pane,
            w.shell,
            "focus stayed on source pane"
        );
    }

    #[test]
    fn a_directory_that_does_not_exist_is_not_opened() {
        let w = World::new("no-dir");
        let mut opener = w.opener("");
        let err = opener.open_target(&w.args("typo/", w.shell)).unwrap_err();
        assert_eq!(err, format!("no such directory: {}", w.path("typo")));
        assert_eq!(w.sessions()[0].tabs[0].panes.len(), 1, "nothing opened");
    }

    #[test]
    fn a_dry_run_of_an_rpc_rule_says_what_happens_when_no_pane_serves_it() {
        let w = World::new("dry-rpc");
        let mut opener = w.opener(
            r#"
[[open.rules]]
name = "falls-back"
ext = "rs"
rpc = { method = "open", fallback = { run = ["view", "{path}"] } }

[[open.rules]]
name = "fails"
ext = "py"
rpc = "open"
"#,
        );
        let mut dry = |target: &str| {
            let mut args = w.args(target, w.shell);
            args.dry_run = true;
            opener.open_target(&args)
        };
        let done = dry("a.rs").unwrap();
        assert_eq!((done.action, done.argv[0].as_str()), ("run", "view"));
        assert!(done.dry_run);
        let err = dry("a.py").unwrap_err();
        assert!(err.contains("serves the `open` method"), "{err}");

        let _calls = serve_open(&w.server, w.shell);
        for target in ["a.rs", "a.py"] {
            let done = dry(target).unwrap();
            assert_eq!((done.action, done.pane), ("rpc", Some(w.shell)));
        }
        assert_eq!(w.sessions()[0].tabs[0].panes.len(), 1, "nothing opened");
    }

    #[test]
    fn a_dry_run_says_where_it_would_go_without_opening() {
        let w = World::new("dry");
        let mut opener = w.opener(RULES);
        let mut args = w.args("data/x.csv:3", w.shell);
        args.dry_run = true;
        let done = opener.open_target(&args).unwrap();
        assert_eq!(
            done.to_json(),
            json!({
                "target": w.path("data/x.csv"),
                "kind": "file",
                "line": 3,
                "col": 0,
                "rule": "csv",
                "action": "run",
                "placement": "split_horizontal",
                "pane": null,
                "argv": ["sh", "-c", "echo \"VIEW src=$ISKRA_SOURCE_PANE $1\"; exec cat", "sh", w.path("data/x.csv")],
                "reused": false,
                "dry_run": true,
            })
        );
        assert_eq!(w.sessions()[0].tabs[0].panes.len(), 1, "nothing opened");
        let mut forced = w.args("data", w.shell);
        forced.dry_run = true;
        forced.rule = Some("images".into());
        assert_eq!(
            opener.open_target(&forced).unwrap().rule.as_deref(),
            Some("images")
        );
        forced.rule = Some("nope".into());
        assert!(opener.open_target(&forced).is_err());
    }
}
