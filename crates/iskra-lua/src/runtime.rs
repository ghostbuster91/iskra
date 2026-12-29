//! Actions: functions a `config.lua` registers with `iskra.action`, which the GUI runs on a key
//! or from the command palette (ADR-0023).
//!
//! The config's Lua state stays alive for them. Each run of an action is a coroutine of that
//! state. When the action needs the daemon (`iskra.new_tab`, `pane:split`, ...) or the user
//! (`iskra.ui.input`), it yields a request; [`LuaRuntime`] hands it to the GUI as
//! [`Step::Waiting`], and the GUI resumes the run with the answer when it comes, by request id
//! for the daemon (ADR-0018). The GUI's loop never blocks on Lua, the daemon or the user, and
//! one step of an action runs under an instruction budget, so a loop in one ends in an error.
//!
//! What only changes the window (`iskra.window.*`) never waits: it is queued as a
//! [`WindowCommand`] for the GUI to carry out after the step.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;

use iskra_config::open::{LOCAL_HOST, OpenAction, ResolvedTarget};
use iskra_config::theme_file::resolve_theme;
use iskra_config::{
    ChromeOverrides, CommandTarget, Config, ConfigAction, NamedLuaAction, ThemePalette,
    parse_action, split_shell_words, value,
};
use iskra_proto::{
    PaneId, PaneOverview, SessionOverview, SplitAxis, TabId, WireAgentState, WireAgentStatus,
    WireEvent, WireEventKind, WirePaneCaps, WirePaneRpcResult, WirePickOption, WireReply,
    WireRequest, WireSessionCwd, WireTheme, WireUiPromptKind, WireUiPromptResult, check_pane_env,
};
use mlua::chunk::ChunkMode;
use mlua::thread::ThreadStatus;
use mlua::{Function, IntoLuaMulti, Lua, MultiValue, Table, Thread, UserData, Value};

use crate::convert;
use crate::sandbox::{Running, Shared, describe, located};

/// Registry keys of the Lua state.
const ACTIONS_KEY: &str = "iskra.actions";
const HANDLERS_KEY: &str = "iskra.handlers";
const OPENERS_KEY: &str = "iskra.openers";
const PANE_KEY: &str = "iskra.Pane";
const TAB_KEY: &str = "iskra.Tab";

/// Size of a session `iskra.new_session` starts; a window showing it resizes it.
const NEW_SESSION_GRID: (u16, u16) = (80, 24);
/// Most items `iskra.ui.pick` reads from `items`, so a metamethod table cannot grow Rust memory
/// without bound.
const MAX_PICK_ITEMS: usize = 10_000;
/// Most arguments a `cmd` option may carry.
const MAX_COMMAND_ARGS: usize = 1_024;
/// Most concurrent `iskra.on` handlers in one Lua state.
const MAX_EVENT_HANDLERS: usize = 128;
/// Most filters in a single `iskra.on` or `iskra.events` list.
const MAX_EVENT_FILTERS: usize = 64;
/// Most target panes in a single `iskra.wait` call.
const MAX_WAIT_PANES: usize = 256;
/// How long `pane:call` waits when it is not told: as long as `iskra pane call`.
const PANE_CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Upper bound on `timeout` seconds passed to `iskra.wait` / `iskra.events`.
const MAX_TIMEOUT_SECS: f64 = 86_400.0;

/// One run of an action. The GUI numbers them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TaskId(pub u64);

/// Where an action was started: the window's session, tab and focused pane, when it has them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ActionContext {
    pub session: Option<(u64, String)>,
    pub session_cwd: Option<String>,
    /// `(id, slot, name)`.
    pub tab: Option<(u64, usize, String)>,
    pub pane: Option<PaneInfo>,
}

impl ActionContext {
    /// The context of `pane`, as the `sessions` of its server describe it: its session, its tab
    /// (none for the floating popup) and what runs in it.
    pub fn of_pane(sessions: &[SessionOverview], pane: PaneId) -> Self {
        for s in sessions {
            let found = s.tabs.iter().find_map(|t| {
                let p = t.panes.iter().find(|p| p.id == pane)?;
                Some((Some((t.id.0, t.index, t.name.clone())), p))
            });
            let found = found.or_else(|| {
                s.floating
                    .as_ref()
                    .filter(|p| p.id == pane)
                    .map(|p| (None, p))
            });
            if let Some((tab, p)) = found {
                return Self {
                    session: Some((s.id.0, s.name.clone())),
                    session_cwd: s.cwd.clone(),
                    tab,
                    pane: Some(PaneInfo {
                        id: pane.0,
                        title: p.title.clone(),
                        cwd: p.cwd.clone(),
                        foreground: p.process.clone(),
                        agent: p.agent.clone(),
                    }),
                };
            }
        }
        Self {
            pane: Some(PaneInfo {
                id: pane.0,
                ..PaneInfo::default()
            }),
            ..Self::default()
        }
    }
}

/// What is known about a pane, given to an action as its `Pane` handle's fields.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PaneInfo {
    pub id: u64,
    pub title: String,
    pub cwd: Option<String>,
    /// The program in the foreground.
    pub foreground: Option<String>,
    pub agent: Option<WireAgentStatus>,
}

/// Whether `iskra.window.set_theme` updates the daemon globally or only the attached session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeScope {
    #[default]
    Global,
    Session,
}

/// A client-local UI event emitted by `iskra-gui` (no daemon event subscription needed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalEvent {
    SessionAttached {
        session: Option<u64>,
        session_name: String,
        cwd: Option<String>,
    },
    WindowFocused {
        session: Option<u64>,
        session_name: String,
    },
    WindowUnfocused {
        session: Option<u64>,
        session_name: String,
    },
    /// The config was loaded again, which took back what handlers had set in the window. Has the
    /// fields of [`Self::SessionAttached`], so that one handler can serve both.
    WindowReloaded {
        session: Option<u64>,
        session_name: String,
        cwd: Option<String>,
    },
}

impl LocalEvent {
    pub const fn event_name(&self) -> &'static str {
        match self {
            Self::SessionAttached { .. } => "session.attached",
            Self::WindowFocused { .. } => "window.focused",
            Self::WindowUnfocused { .. } => "window.unfocused",
            Self::WindowReloaded { .. } => "window.reloaded",
        }
    }
}

/// Normalized event filter registered by `iskra.on(filter, fn)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EventFilter {
    /// Server-side filter validated by `WireEventKind::normalize_filter`.
    Server(String),
    /// Client-local UI event filter (`"session.attached"`, `"window.focused"`, `"window.unfocused"`,
    /// `"window.reloaded"`, or `"window"`).
    Local(String),
}

impl EventFilter {
    fn parse(raw: &str) -> Option<Self> {
        let norm = raw.trim().to_ascii_lowercase();
        match norm.as_str() {
            "session.attached" | "window.focused" | "window.unfocused" | "window.reloaded" => {
                Some(Self::Local(norm))
            }
            "window" | "window.*" | "window." => Some(Self::Local("window".to_string())),
            _ => WireEventKind::normalize_filter(&norm).map(Self::Server),
        }
    }

    fn matches_server(&self, event_name: &str) -> bool {
        match self {
            Self::Server(f) => WireEventKind::matches_filter(event_name, f),
            Self::Local(_) => false,
        }
    }

    fn matches_local(&self, event_name: &str) -> bool {
        match self {
            Self::Local(f) => WireEventKind::matches_filter(event_name, f),
            Self::Server(f) => f == "*" || (f == "session" && event_name == "session.attached"),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct EventHandlerSpec {
    pub id: u64,
    pub filters: Vec<EventFilter>,
}

/// Request from `iskra.wait(...)` in `iskra do` scripts.
#[derive(Debug, Clone, PartialEq)]
pub struct WaitRequest {
    pub targets: Vec<PaneId>,
    pub states: Vec<WireAgentState>,
    pub stalled: bool,
    pub any: bool,
    pub timeout: Option<Duration>,
}

/// Answer to [`WaitRequest`].
#[derive(Debug, Clone, PartialEq)]
pub enum WaitOutcome {
    Matched {
        matched: Vec<(PaneId, WireAgentStatus)>,
        gone: Vec<PaneId>,
    },
    TimedOut,
}

/// Subscription opened by `iskra.events(...)` in `iskra do` scripts.
#[derive(Debug, Clone, PartialEq)]
pub struct EventSub {
    pub session: Option<String>,
    pub filters: Vec<String>,
    pub timeout: Option<Duration>,
}

/// `iskra.open(target, opts)`: route `target` through `[open]` as `iskra open` would.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OpenRequest {
    pub target: String,
    /// The pane it is opened from: relative paths resolve against its directory, and a split
    /// splits it. The host's own when `None`.
    pub pane: Option<PaneId>,
    pub line: Option<u32>,
    pub col: Option<u32>,
    /// Where a pane the route starts goes, over what the rule says.
    pub placement: Option<CommandTarget>,
    pub focus: Option<bool>,
    /// Use the rule of this name, matched or not.
    pub rule: Option<String>,
}

/// What became of an [`OpenRequest`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OpenReport {
    /// The rule that took it; `None` for a default.
    pub rule: Option<String>,
    /// `"run"`, `"editor"`, `"rpc"`, `"desktop"`, `"cd"`, `"yank"`, `"focus"` or `"lua"`.
    pub action: String,
    /// The pane that opened it, started or reused, when one did.
    pub pane: Option<PaneId>,
}

/// What a Lua opener (`iskra.opener`) decided.
#[derive(Debug, Clone, PartialEq)]
pub enum OpenerOutcome {
    /// It declined (`return false`): the rules after its own are tried.
    Pass,
    /// It opened the target itself, optionally returning the `Pane` it opened or reused.
    Handled(Option<PaneId>),
    /// It answered with what to do (`return { run = ..., ["in"] = "popup" }`).
    Route(OpenAction),
}

/// What an opener gets as its second argument, besides the target.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OpenerContext {
    /// The session, tab and pane it was opened from.
    pub action: ActionContext,
    /// Whether what it opens should take the focus.
    pub focus: bool,
    /// The host of the pane it was opened from, as the window names it; `None` on the machine
    /// that runs the opener.
    pub host: Option<String>,
    /// Whether a window runs it: `false` under an `iskra open` that no window routes
    /// (ADR-0039), where `iskra.window.*` has no window to change.
    pub has_window: bool,
}

/// What a waiting action or script asks of the host.
#[derive(Debug, Clone, PartialEq)]
pub enum HostRequest {
    /// Send this to the daemon as a `ClientMsg::Request`; resume with [`Resume::Reply`].
    Server(WireRequest),
    /// Show this prompt; resume with [`Resume::Prompt`].
    Prompt(WireUiPromptKind),
    /// Event-driven wait on agent status (`iskra do` only); resume with [`Resume::Wait`].
    Wait(WaitRequest),
    /// Open a filtered event stream (`iskra do` only); resume with [`Resume::EventSub`].
    OpenEvents(EventSub),
    /// Read the next event from an open stream (`iskra do` only); resume with [`Resume::Event`].
    NextEvent {
        sub_id: u64,
    },
    CloseEvents {
        sub_id: u64,
    },
    /// Open a target through `[open]`; resume with [`Resume::Opened`].
    Open(OpenRequest),
}

/// The answer an action or script waited for.
#[derive(Debug, Clone, PartialEq)]
pub enum Resume {
    Reply(WireReply),
    Prompt(WireUiPromptResult),
    Wait(WaitOutcome),
    EventSub(u64),
    Event(Option<WireEvent>),
    Opened(OpenReport),
}

/// Where a run of an action got to.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// Waiting for this; resume it with the answer ([`LuaRuntime::resume`]).
    Waiting(HostRequest),
    Finished,
    /// A Lua opener ([`LuaRuntime::start_opener`]) ended with this decision.
    Opened(OpenerOutcome),
    /// It raised an error: the message, with the file and line.
    Failed(String),
}

/// A change to the window an action asked for, carried out by the GUI.
#[derive(Debug, Clone, PartialEq)]
pub enum WindowCommand {
    Toast {
        title: String,
        body: String,
        duration: Duration,
    },
    /// Show this theme, in the window and on the daemon (`Global` or `Session`).
    SetTheme {
        palette: ThemePalette,
        scope: ThemeScope,
    },
    /// Back to the config's theme.
    ResetTheme,
    /// Lay these chrome colors over the config's.
    SetChrome(ChromeOverrides),
    /// Back to the config's chrome colors.
    ResetChrome,
    /// Use this `[shader]` file (`None`: no shader), resolved as the config's `shader.path`.
    SetShader(Option<String>),
    /// Back to the config's shader.
    ResetShader,
    /// Switch this window to another session (optionally creating it with a root `cwd`).
    SwitchSession {
        session: String,
        create: bool,
        cwd: Option<String>,
    },
    /// Run a built-in action, as a key bound to it would.
    Run(ConfigAction),
}

/// How the answer to a request becomes what the Lua function returns.
#[derive(Debug, Clone, PartialEq)]
enum Answer {
    /// Nothing (`Ok`).
    Nothing,
    /// `true`, or `false, reason` when the pane refused it.
    Sent,
    /// The new pane.
    Pane,
    /// The new tab, with its pane.
    Tab,
    /// The new session, with its tab and pane.
    Session {
        name: String,
    },
    Text,
    Overview,
    /// Structured pane capabilities (`{ pane, state, methods }`).
    PaneCaps,
    /// Structured pane state (whole table, or one key's value when `single_key` is set).
    PaneState {
        single_key: Option<String>,
    },
    /// Decoded JSON result of a proxied pane RPC method.
    PaneRpc,
    /// The text typed, or `nil`.
    Input,
    /// `value, index` (both lists with `multi`), or `nil`.
    Pick {
        multi: bool,
    },
    Wait,
    EventSub,
    Event,
    /// `{ rule, action, pane }`.
    Opened,
}

/// A request an action yields: what to ask, and how to read the answer.
struct Pending {
    request: HostRequest,
    answer: Answer,
}

impl UserData for Pending {}

/// The Lua state of a `config.lua` that loaded, running its actions for the GUI.
pub struct LuaRuntime {
    lua: Lua,
    shared: Rc<Shared>,
    /// The runs waiting for an answer, with how to read it.
    waiting: HashMap<TaskId, (Thread, Answer)>,
    /// The runs that are openers: what they return is their decision.
    opener_tasks: HashSet<TaskId>,
}

impl std::fmt::Debug for LuaRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LuaRuntime")
            .field("waiting", &self.waiting.len())
            .finish_non_exhaustive()
    }
}

impl LuaRuntime {
    pub(crate) fn new(lua: Lua, shared: Rc<Shared>) -> Self {
        Self {
            lua,
            shared,
            waiting: HashMap::new(),
            opener_tasks: HashSet::new(),
        }
    }

    /// The names of the openers registered with `iskra.opener`, in order.
    pub fn openers(&self) -> Vec<String> {
        self.shared.openers.borrow().clone()
    }

    /// Whether `iskra.opener` registered any opener.
    pub fn has_openers(&self) -> bool {
        !self.shared.openers.borrow().is_empty()
    }

    /// The rules of openers registered with match fields, each naming its opener (`lua`).
    pub(crate) fn opener_rules(&self) -> Vec<value::Table> {
        self.shared.opener_rules.borrow().clone()
    }

    /// Start a run of the opener `name` as `task` for `target`, up to its first wait. It ends
    /// in [`Step::Opened`] with what it decided.
    pub fn start_opener(
        &mut self,
        task: TaskId,
        name: &str,
        target: &ResolvedTarget,
        ctx: &OpenerContext,
    ) -> Step {
        let started = (|| {
            let openers: Table = self.lua.named_registry_value(OPENERS_KEY)?;
            let Some(run) = openers.get::<Option<Function>>(name)? else {
                return Ok(None);
            };
            let thread = self.lua.create_thread(run)?;
            let target = target_table(&self.lua, target)?;
            let ctx_table = context_table(&self.lua, &ctx.action)?;
            ctx_table.set("focus", ctx.focus)?;
            ctx_table.set("host", ctx.host.as_deref().unwrap_or(LOCAL_HOST))?;
            ctx_table.set("has_window", ctx.has_window)?;
            Ok::<_, mlua::Error>(Some((
                thread,
                (target, ctx_table).into_lua_multi(&self.lua)?,
            )))
        })();
        match started {
            Ok(Some((thread, args))) => {
                self.opener_tasks.insert(task);
                self.step(task, thread, args)
            }
            Ok(None) => Step::Failed(format!("no Lua opener is named `{name}`")),
            Err(e) => Step::Failed(describe(&e)),
        }
    }

    /// The registered actions, in order.
    pub fn actions(&self) -> Vec<NamedLuaAction> {
        self.shared.actions.borrow().clone()
    }

    /// Whether any `iskra.on(...)` event handler is registered.
    pub fn has_handlers(&self) -> bool {
        !self.shared.handlers.borrow().is_empty()
    }

    /// Normalized server-side event filters needed by registered `iskra.on(...)` handlers.
    /// Empty when no handler listens for server events (so the daemon stays at zero overhead).
    pub fn server_event_filters(&self) -> Vec<String> {
        let mut set = BTreeSet::new();
        for h in self.shared.handlers.borrow().iter() {
            for f in &h.filters {
                if let EventFilter::Server(filter) = f {
                    if filter == "*" {
                        return vec!["*".to_string()];
                    }
                    set.insert(filter.clone());
                }
            }
        }
        set.into_iter().collect()
    }

    /// Returns `true` if `iskra.on` / `iskra.off` changed the registered handlers since last check.
    pub fn take_handlers_changed(&self) -> bool {
        self.shared.handlers_changed.replace(false)
    }

    /// Update the GUI window's currently attached session for `iskra.window.session_id()` and
    /// `iskra.window.session_name()`.
    pub fn set_window_session(&self, session: Option<(u64, String)>) {
        *self.shared.window_session.borrow_mut() = session;
    }

    /// Current GUI window session `(id, name)`, if known.
    pub fn window_session(&self) -> Option<(u64, String)> {
        self.shared.window_session.borrow().clone()
    }

    /// Handler IDs (in registration order) matching a server event name such as `"status.changed"`.
    pub fn matching_server_handlers(&self, event_name: &str) -> Vec<u64> {
        self.shared
            .handlers
            .borrow()
            .iter()
            .filter(|h| h.filters.iter().any(|f| f.matches_server(event_name)))
            .map(|h| h.id)
            .collect()
    }

    /// Handler IDs (in registration order) matching a client-local event name such as
    /// `"session.attached"` or `"window.focused"`.
    pub fn matching_local_handlers(&self, event_name: &str) -> Vec<u64> {
        self.shared
            .handlers
            .borrow()
            .iter()
            .filter(|h| h.filters.iter().any(|f| f.matches_local(event_name)))
            .map(|h| h.id)
            .collect()
    }

    /// Runs waiting for an answer.
    pub fn waiting(&self) -> usize {
        self.waiting.len()
    }

    /// Start a run of the action `name` as `task`, with `ctx` as its argument, up to its first
    /// wait.
    pub fn start(&mut self, task: TaskId, name: &str, ctx: &ActionContext) -> Step {
        let started = (|| {
            let actions: Table = self.lua.named_registry_value(ACTIONS_KEY)?;
            let Some(run) = actions.get::<Option<Function>>(name)? else {
                return Ok(None);
            };
            let thread = self.lua.create_thread(run)?;
            let ctx = context_table(&self.lua, ctx)?;
            Ok::<_, mlua::Error>(Some((thread, ctx.into_lua_multi(&self.lua)?)))
        })();
        match started {
            Ok(Some((thread, args))) => self.step(task, thread, args),
            Ok(None) => Step::Failed(format!("no Lua action is named `{name}`")),
            Err(e) => Step::Failed(describe(&e)),
        }
    }

    /// Start one `iskra.on(...)` handler for a server event `ev`.
    pub fn start_server_event(&mut self, task: TaskId, handler_id: u64, ev: &WireEvent) -> Step {
        let started = (|| {
            let handlers: Table = self.lua.named_registry_value(HANDLERS_KEY)?;
            let Some(run) = handlers.get::<Option<Function>>(handler_id)? else {
                return Ok(None);
            };
            let thread = self.lua.create_thread(run)?;
            let table = server_event_table(&self.lua, ev)?;
            Ok::<_, mlua::Error>(Some((thread, table.into_lua_multi(&self.lua)?)))
        })();
        match started {
            Ok(Some((thread, args))) => self.step(task, thread, args),
            Ok(None) => Step::Finished,
            Err(e) => Step::Failed(describe(&e)),
        }
    }

    /// Start one `iskra.on(...)` handler for a client-local event `ev`.
    pub fn start_local_event(&mut self, task: TaskId, handler_id: u64, ev: &LocalEvent) -> Step {
        let started = (|| {
            let handlers: Table = self.lua.named_registry_value(HANDLERS_KEY)?;
            let Some(run) = handlers.get::<Option<Function>>(handler_id)? else {
                return Ok(None);
            };
            let thread = self.lua.create_thread(run)?;
            let table = local_event_table(&self.lua, ev)?;
            Ok::<_, mlua::Error>(Some((thread, table.into_lua_multi(&self.lua)?)))
        })();
        match started {
            Ok(Some((thread, args))) => self.step(task, thread, args),
            Ok(None) => Step::Finished,
            Err(e) => Step::Failed(describe(&e)),
        }
    }

    /// Start a standalone script chunk in `script_mode` (`iskra do`).
    pub(crate) fn start_script(&mut self, task: TaskId, source: &[u8], chunk_name: &str) -> Step {
        let started = (|| {
            let func = self
                .lua
                .load(source)
                .set_name(format!("@{chunk_name}"))
                .set_mode(ChunkMode::Text)
                .into_function()?;
            let thread = self.lua.create_thread(func)?;
            Ok::<_, mlua::Error>(thread)
        })();
        match started {
            Ok(thread) => self.step(task, thread, MultiValue::new()),
            Err(e) => Step::Failed(describe(&e)),
        }
    }

    /// Resume `task` with the answer it waited for, up to its next wait. A task that is not
    /// waiting (it was dropped with [`Self::cancel`], or is from an older config) is
    /// [`Step::Finished`].
    pub fn resume(&mut self, task: TaskId, resume: Resume) -> Step {
        let Some((thread, answer)) = self.waiting.remove(&task) else {
            return Step::Finished;
        };
        match answer_values(&self.lua, &answer, resume) {
            Ok(args) => self.step(task, thread, args),
            Err(e) => Step::Failed(describe(&e)),
        }
    }

    /// Give up on `task`: it never resumes.
    pub fn cancel(&mut self, task: TaskId) {
        self.waiting.remove(&task);
        self.opener_tasks.remove(&task);
    }

    /// What the steps run so far asked of the window, in order.
    pub fn take_commands(&mut self) -> Vec<WindowCommand> {
        self.shared.commands.take()
    }

    fn step(&mut self, task: TaskId, thread: Thread, args: MultiValue) -> Step {
        let mode = if self.shared.script_mode {
            Running::Script
        } else {
            Running::Action
        };
        self.shared.budget.start(mode);
        self.shared.in_action.set(true);
        let resumed = thread.resume::<MultiValue>(args);
        self.shared.in_action.set(false);
        let yielded = match resumed {
            Err(e) => {
                self.opener_tasks.remove(&task);
                return Step::Failed(describe(&e));
            }
            Ok(values) if thread.status() != ThreadStatus::Resumable => {
                if !self.opener_tasks.remove(&task) {
                    return Step::Finished;
                }
                return match opener_outcome(&self.shared, values) {
                    Ok(outcome) => Step::Opened(outcome),
                    Err(e) => Step::Failed(e),
                };
            }
            Ok(values) => values,
        };
        let pending = match yielded.into_iter().next() {
            Some(Value::UserData(ud)) => ud.take::<Pending>().ok(),
            _ => None,
        };
        match pending {
            Some(Pending { request, answer }) => {
                self.waiting.insert(task, (thread, answer));
                Step::Waiting(request)
            }
            None => {
                self.opener_tasks.remove(&task);
                Step::Failed("an action yielded something that is not an iskra request".into())
            }
        }
    }
}

/// Add the action API to `iskra`: what waits (`api.lua`, over the request builders here) and
/// what does not (`iskra.action`, `iskra.pane`, `iskra.action_run`, `iskra.window`).
pub(crate) fn install(
    lua: &Lua,
    iskra: &Table,
    shared: &Rc<Shared>,
    yield_fn: Function,
    isyieldable: Function,
) -> mlua::Result<()> {
    lua.set_named_registry_value(ACTIONS_KEY, lua.create_table()?)?;
    lua.set_named_registry_value(HANDLERS_KEY, lua.create_table()?)?;
    lua.set_named_registry_value(OPENERS_KEY, lua.create_table()?)?;
    let pane_meta = lua.create_table()?;
    let tab_meta = lua.create_table()?;
    lua.set_named_registry_value(PANE_KEY, &pane_meta)?;
    lua.set_named_registry_value(TAB_KEY, &tab_meta)?;

    let reg = Rc::clone(shared);
    iskra.set(
        "action",
        lua.create_function(move |lua, (name, spec): (Value, Value)| {
            register_action(lua, &reg, name, spec).map_err(|e| located(lua, e))
        })?,
    )?;
    let opener_shared = Rc::clone(shared);
    iskra.set(
        "opener",
        lua.create_function(move |lua, (name, spec): (Value, Value)| {
            register_opener(lua, &opener_shared, name, spec).map_err(|e| located(lua, e))
        })?,
    )?;
    let on_shared = Rc::clone(shared);
    iskra.set(
        "on",
        lua.create_function(move |lua, (filter, func): (Value, Value)| {
            register_handler(lua, &on_shared, filter, func).map_err(|e| located(lua, e))
        })?,
    )?;
    let off_shared = Rc::clone(shared);
    iskra.set(
        "off",
        lua.create_function(move |lua, id: Value| {
            unregister_handler(lua, &off_shared, id).map_err(|e| located(lua, e))
        })?,
    )?;
    iskra.set(
        "pane",
        lua.create_function(|lua, id: Value| {
            let id = positive_id(&id).ok_or_else(|| {
                located(lua, "iskra.pane: expected a pane id (a positive integer)")
            })?;
            pane_handle(lua, id)
        })?,
    )?;
    let run = Rc::clone(shared);
    iskra.set(
        "action_run",
        lua.create_function(move |lua, name: Value| {
            in_gui_action(lua, &run, "iskra.action_run")?;
            let action = match &name {
                Value::String(s) => parse_action(&s.to_string_lossy()),
                other => Err(format!(
                    "expected an action name, got {}",
                    other.type_name()
                )),
            }
            .map_err(|e| located(lua, format!("iskra.action_run: {e}")))?;
            run.commands.borrow_mut().push(WindowCommand::Run(action));
            Ok(())
        })?,
    )?;
    let sw = Rc::clone(shared);
    iskra.set(
        "switch_session",
        lua.create_function(move |lua, args: MultiValue| {
            in_gui_action(lua, &sw, "iskra.switch_session")?;
            let cmd = build_switch_session(args)
                .map_err(|e| located(lua, format!("iskra.switch_session: {e}")))?;
            sw.commands.borrow_mut().push(cmd);
            Ok(())
        })?,
    )?;
    iskra.set("window", window_module(lua, shared)?)?;

    let host = host_table(lua, shared)?;
    lua.load(include_str!("api.lua"))
        .set_name("=iskra")
        .set_mode(ChunkMode::Text)
        .call::<()>((
            host,
            iskra.clone(),
            pane_meta,
            tab_meta,
            yield_fn,
            isyieldable,
        ))
}

/// `iskra.action(name, fn)` or `iskra.action(name, { title = ..., run = fn })`.
fn register_action(lua: &Lua, shared: &Shared, name: Value, spec: Value) -> Result<(), String> {
    if shared.script_mode {
        return Err("iskra.action: actions are for config.lua in iskra-gui, not `iskra do`".into());
    }
    if !shared.loading.get() {
        return Err("iskra.action: actions are registered while the config loads".into());
    }
    let Value::String(name) = name else {
        return Err("iskra.action: the first argument is the action's name".into());
    };
    let name = name.to_string_lossy();
    let plain = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'));
    if !plain {
        return Err(format!(
            "iskra.action: `{name}` is not a name of letters, digits, `_`, `-` and `.`"
        ));
    }
    let (run, title) = match spec {
        Value::Function(run) => (run, None),
        Value::Table(spec) => {
            let opts = Opts::new(Some(spec), &["run", "title"])
                .map_err(|e| format!("iskra.action(\"{name}\"): {e}"))?;
            let title = opts
                .string("title")
                .map_err(|e| format!("iskra.action(\"{name}\"): {e}"))?;
            match opts.get("run") {
                Some(Value::Function(run)) => (run, title),
                _ => {
                    return Err(format!(
                        "iskra.action(\"{name}\"): `run` must be the function the action runs"
                    ));
                }
            }
        }
        other => {
            return Err(format!(
                "iskra.action(\"{name}\"): expected a function or {{ title = ..., run = function }}, \
                 got {}",
                other.type_name()
            ));
        }
    };
    if shared.actions.borrow().iter().any(|a| a.name == name) {
        return Err(format!("iskra.action: `{name}` is registered twice"));
    }
    let actions: Table = lua
        .named_registry_value(ACTIONS_KEY)
        .map_err(|e| describe(&e))?;
    actions.set(name.as_str(), run).map_err(|e| describe(&e))?;
    shared
        .actions
        .borrow_mut()
        .push(NamedLuaAction { name, title });
    Ok(())
}

/// `iskra.opener(name, fn)`, used by rules that say `lua = "<name>"`; or
/// `iskra.opener(name, { ext = ..., match = ..., run = fn })`, a rule of its own tried before
/// `open.rules`.
fn register_opener(lua: &Lua, shared: &Shared, name: Value, spec: Value) -> Result<(), String> {
    if shared.script_mode {
        return Err("iskra.opener: openers are for config.lua, not `iskra do`".into());
    }
    if !shared.loading.get() {
        return Err("iskra.opener: openers are registered while the config loads".into());
    }
    let Value::String(name) = name else {
        return Err("iskra.opener: the first argument is the opener's name".into());
    };
    let name = name.to_string_lossy();
    if !iskra_config::open::valid_name(&name) {
        return Err(format!(
            "iskra.opener: `{name}` is not a name of letters, digits, `_`, `-` and `.`"
        ));
    }
    if shared.openers.borrow().contains(&name) {
        return Err(format!("iskra.opener: `{name}` is registered twice"));
    }
    let (run, rule) = match spec {
        Value::Function(run) => (run, None),
        Value::Table(spec) => {
            let matchers = lua.create_table().map_err(|e| describe(&e))?;
            let mut run = None;
            for pair in spec.pairs::<Value, Value>() {
                let (key, value) = pair.map_err(|e| describe(&e))?;
                let key = match &key {
                    Value::String(k) => k.to_string_lossy(),
                    other => {
                        return Err(format!(
                            "iskra.opener(\"{name}\"): fields are named, got a {} key",
                            other.type_name()
                        ));
                    }
                };
                match (key.as_str(), value) {
                    ("run", Value::Function(f)) => run = Some(f),
                    ("kind" | "match" | "ext" | "scheme" | "source", value) => {
                        matchers
                            .set(key.as_str(), value)
                            .map_err(|e| describe(&e))?;
                    }
                    (other, _) => {
                        return Err(format!(
                            "iskra.opener(\"{name}\"): unknown field `{other}` (known: kind, \
                             match, ext, scheme, source, run)"
                        ));
                    }
                }
            }
            let Some(run) = run else {
                return Err(format!(
                    "iskra.opener(\"{name}\"): `run` must be the function that opens"
                ));
            };
            let mut warnings = Vec::new();
            let mut rule = crate::convert::config_tree(&matchers, &mut warnings);
            rule.insert("name".into(), value::Value::String(name.clone()));
            rule.insert("lua".into(), value::Value::String(name.clone()));
            let key = format!("iskra.opener(\"{name}\")");
            if let Err(problems) =
                iskra_config::open::parse_rule(&key, &rule, std::slice::from_ref(&name))
            {
                warnings.extend(problems);
            }
            if !warnings.is_empty() {
                return Err(warnings.join("; "));
            }
            (run, Some(rule))
        }
        other => {
            return Err(format!(
                "iskra.opener(\"{name}\"): expected a function or {{ ext = ..., run = function }}, \
                 got {}",
                other.type_name()
            ));
        }
    };
    let openers: Table = lua
        .named_registry_value(OPENERS_KEY)
        .map_err(|e| describe(&e))?;
    openers.set(name.as_str(), run).map_err(|e| describe(&e))?;
    shared.openers.borrow_mut().push(name);
    if let Some(rule) = rule {
        shared.opener_rules.borrow_mut().push(rule);
    }
    Ok(())
}

/// What an opener's return values decide: `false` (or `{ pass = true }`) declines, a table with
/// `run`, `use`, `rpc` or `lua` is a route, a `Pane` handle means it opened the target into that
/// pane, and anything else (`nil`, `true`) means it opened the target itself.
fn opener_outcome(shared: &Shared, values: MultiValue) -> Result<OpenerOutcome, String> {
    match values.into_iter().next() {
        Some(Value::Boolean(false)) => Ok(OpenerOutcome::Pass),
        Some(Value::Table(t)) => {
            if matches!(t.get::<Value>("pass"), Ok(Value::Boolean(true))) {
                return Ok(OpenerOutcome::Pass);
            }
            let is_route = ["run", "use", "rpc", "lua"]
                .iter()
                .any(|k| !matches!(t.get::<Value>(*k), Ok(Value::Nil)));
            if !is_route {
                let pane = handle_id(Some(Value::Table(t))).map(PaneId);
                return Ok(OpenerOutcome::Handled(pane));
            }
            let mut problems = Vec::new();
            let tree = crate::convert::config_tree(&t, &mut problems);
            iskra_config::open::validate_action_table_keys(
                "the opener's answer",
                &tree,
                &mut problems,
            );
            let openers = shared.openers.borrow();
            let action = iskra_config::open::parse_action(
                "the opener's answer",
                &tree,
                &openers,
                &mut problems,
            );
            match action {
                Some(action) if problems.is_empty() => Ok(OpenerOutcome::Route(action)),
                _ => Err(problems.join("; ")),
            }
        }
        _ => Ok(OpenerOutcome::Handled(None)),
    }
}

/// `iskra.on(filter, fn)` -> handler id. `filter` is a string or a non-empty list of strings.
fn register_handler(lua: &Lua, shared: &Shared, filter: Value, func: Value) -> Result<u64, String> {
    if shared.script_mode {
        return Err(
            "iskra.on: event handlers are for config.lua in iskra-gui; in `iskra do`, use iskra.events(...)"
                .into(),
        );
    }
    if shared.handlers.borrow().len() >= MAX_EVENT_HANDLERS {
        return Err(format!(
            "iskra.on: cannot register more than {MAX_EVENT_HANDLERS} active event handlers"
        ));
    }
    let parse_one = |raw: &str| -> Result<EventFilter, String> {
        EventFilter::parse(raw).ok_or_else(|| {
            format!(
                "iskra.on: unknown event filter `{raw}` (use a server event/category like \
                 \"status.changed\", \"pane.*\", or a local event like \"session.attached\", \
                 \"window.focused\", \"window.unfocused\", \"window.reloaded\")"
            )
        })
    };
    let mut filters = Vec::new();
    match filter {
        Value::String(raw_filter) => {
            filters.push(parse_one(&raw_filter.to_string_lossy())?);
        }
        Value::Table(tbl) => {
            for item in tbl.sequence_values::<Value>() {
                if filters.len() >= MAX_EVENT_FILTERS {
                    return Err(format!(
                        "iskra.on: filter list has more than {MAX_EVENT_FILTERS} entries"
                    ));
                }
                let item = item.map_err(|e| describe(&e))?;
                let Value::String(s) = item else {
                    return Err("iskra.on: filter list entries must be strings".into());
                };
                let parsed = parse_one(&s.to_string_lossy())?;
                if !filters.contains(&parsed) {
                    filters.push(parsed);
                }
            }
            if filters.is_empty() {
                return Err("iskra.on: filter list must not be empty".into());
            }
        }
        _ => {
            return Err(
                "iskra.on: the first argument must be an event filter string or list of strings"
                    .into(),
            );
        }
    }
    let Value::Function(func) = func else {
        return Err(format!(
            "iskra.on: the second argument must be a function, got {}",
            func.type_name()
        ));
    };
    let id = shared.next_handler_id.get();
    shared.next_handler_id.set(id.saturating_add(1));
    let handlers: Table = lua
        .named_registry_value(HANDLERS_KEY)
        .map_err(|e| describe(&e))?;
    handlers.set(id, func).map_err(|e| describe(&e))?;
    shared
        .handlers
        .borrow_mut()
        .push(EventHandlerSpec { id, filters });
    shared.handlers_changed.set(true);
    Ok(id)
}

/// `iskra.off(id)` -> whether a handler was removed.
fn unregister_handler(lua: &Lua, shared: &Shared, id: Value) -> Result<bool, String> {
    if shared.script_mode {
        return Err("iskra.off: only available in config.lua inside iskra-gui".into());
    }
    let Some(id) = positive_id(&id) else {
        return Err("iskra.off: expected a handler id returned by iskra.on".into());
    };
    let mut list = shared.handlers.borrow_mut();
    let before = list.len();
    list.retain(|h| h.id != id);
    let removed = list.len() != before;
    drop(list);
    if removed {
        let handlers: Table = lua
            .named_registry_value(HANDLERS_KEY)
            .map_err(|e| describe(&e))?;
        handlers.set(id, Value::Nil).map_err(|e| describe(&e))?;
        shared.handlers_changed.set(true);
    }
    Ok(removed)
}

fn in_gui_action(lua: &Lua, shared: &Shared, what: &str) -> mlua::Result<()> {
    if shared.script_mode {
        return Err(located(
            lua,
            format!("{what} is only available inside iskra-gui, not in `iskra do`"),
        ));
    }
    if shared.in_action.get() {
        Ok(())
    } else {
        Err(located(
            lua,
            format!("{what} can only be called while an action runs"),
        ))
    }
}

/// Reads the arguments of an `iskra.window` function into what it asks of the window.
type WindowFn = fn(MultiValue) -> Result<WindowCommand, String>;

/// `iskra.window`: what an action or event handler reads/changes about the window it runs for.
fn window_module(lua: &Lua, shared: &Rc<Shared>) -> mlua::Result<Table> {
    let window = lua.create_table()?;
    let sid_shared = Rc::clone(shared);
    window.set(
        "session_id",
        lua.create_function(move |lua, ()| {
            in_gui_action(lua, &sid_shared, "iskra.window.session_id")?;
            Ok(sid_shared
                .window_session
                .borrow()
                .as_ref()
                .map(|(id, _)| *id))
        })?,
    )?;
    let sname_shared = Rc::clone(shared);
    window.set(
        "session_name",
        lua.create_function(move |lua, ()| {
            in_gui_action(lua, &sname_shared, "iskra.window.session_name")?;
            Ok(sname_shared
                .window_session
                .borrow()
                .as_ref()
                .map(|(_, name)| name.clone()))
        })?,
    )?;
    let add = |name: &'static str, f: WindowFn| -> mlua::Result<()> {
        let shared = Rc::clone(shared);
        let what = format!("iskra.window.{name}");
        window.set(
            name,
            lua.create_function(move |lua, args: MultiValue| {
                in_gui_action(lua, &shared, &what)?;
                let command = f(args).map_err(|e| located(lua, format!("{what}: {e}")))?;
                shared.commands.borrow_mut().push(command);
                Ok(())
            })?,
        )
    };
    add("toast", |args| {
        let mut args = args.into_iter();
        let title = match args.next() {
            Some(Value::String(s)) => s.to_string_lossy(),
            _ => return Err("the first argument is the title".into()),
        };
        let body = match args.next() {
            None | Some(Value::Nil) => String::new(),
            Some(Value::String(s)) => s.to_string_lossy(),
            Some(other) => return Err(format!("the body is text, not {}", other.type_name())),
        };
        let opts = Opts::new(table_arg(args.next(), "options")?, &["seconds"])?;
        let seconds = opts.number("seconds")?.unwrap_or(3.0);
        if !(0.1..=60.0).contains(&seconds) {
            return Err("`seconds` is between 0.1 and 60".into());
        }
        Ok(WindowCommand::Toast {
            title,
            body,
            duration: Duration::from_secs_f64(seconds),
        })
    })?;
    add("set_theme", |args| {
        let mut args = args.into_iter();
        let palette = match args.next() {
            Some(Value::String(name)) => resolve_theme(&name.to_string_lossy())?,
            Some(Value::Table(colors)) => theme_from_table(&colors)?,
            _ => return Err("expected a theme name or a table of colors".into()),
        };
        let opts = Opts::new(table_arg(args.next(), "options")?, &["scope"])?;
        let scope = match opts.string("scope")?.as_deref() {
            None | Some("global") => ThemeScope::Global,
            Some("session") => ThemeScope::Session,
            Some(other) => {
                return Err(format!(
                    "`scope` must be \"global\" or \"session\", got `{other}`"
                ));
            }
        };
        Ok(WindowCommand::SetTheme { palette, scope })
    })?;
    add("reset_theme", |_| Ok(WindowCommand::ResetTheme))?;
    add("set_chrome", |args| match args.into_iter().next() {
        Some(Value::Table(colors)) => chrome_from_table(&colors).map(WindowCommand::SetChrome),
        _ => Err("expected a table of chrome colors, like { active_border = \"#e46876\" }".into()),
    })?;
    add("reset_chrome", |_| Ok(WindowCommand::ResetChrome))?;
    add("set_shader", |args| match args.into_iter().next() {
        None | Some(Value::Nil) => Ok(WindowCommand::SetShader(None)),
        Some(Value::String(path)) => {
            let path = path.to_string_lossy();
            Ok(WindowCommand::SetShader((!path.is_empty()).then_some(path)))
        }
        Some(other) => Err(format!(
            "expected the shader file's path, or nil for none; got {}",
            other.type_name()
        )),
    })?;
    add("reset_shader", |_| Ok(WindowCommand::ResetShader))?;
    Ok(window)
}

/// A table of theme settings, read as `[theme]` is: `name` picks the theme to start from.
fn theme_from_table(colors: &Table) -> Result<ThemePalette, String> {
    let tree = settings_tree(colors)?;
    if tree.contains_key("chrome") {
        return Err("chrome colors are set with iskra.window.set_chrome".into());
    }
    let mut root = value::Table::new();
    root.insert("theme".into(), value::Value::Table(tree));
    let (config, warnings) = Config::from_table(&root);
    match warnings.is_empty() {
        true => Ok(config.theme),
        false => Err(warnings.join("; ")),
    }
}

/// A table of chrome colors, read as `[theme.chrome]` is.
fn chrome_from_table(colors: &Table) -> Result<ChromeOverrides, String> {
    let tree = settings_tree(colors)?;
    let mut theme = value::Table::new();
    theme.insert("chrome".into(), value::Value::Table(tree));
    let mut root = value::Table::new();
    root.insert("theme".into(), value::Value::Table(theme));
    let (config, warnings) = Config::from_table(&root);
    match warnings.is_empty() {
        true => Ok(config.chrome_overrides),
        false => Err(warnings.join("; ")),
    }
}

fn settings_tree(table: &Table) -> Result<value::Table, String> {
    let mut warnings = Vec::new();
    let tree = convert::config_tree(table, &mut warnings);
    match warnings.is_empty() {
        true => Ok(tree),
        false => Err(warnings.join("; ")),
    }
}

/// The request builders `api.lua` waits on. Each returns the request, or `nil, message`.
fn host_table(lua: &Lua, shared: &Rc<Shared>) -> mlua::Result<Table> {
    let host = lua.create_table()?;
    let add =
        |name: &str, f: fn(&Shared, MultiValue) -> Result<Pending, String>| -> mlua::Result<()> {
            let shared = Rc::clone(shared);
            host.set(
                name,
                lua.create_function(move |lua, args: MultiValue| match f(&shared, args) {
                    Ok(pending) => Ok((Value::UserData(lua.create_userdata(pending)?), None)),
                    Err(problem) => Ok((Value::Nil, Some(problem))),
                })?,
            )
        };
    add("split", |_, args| build_split(args))?;
    add("send", |_, args| build_send(args))?;
    add("capture", |_, args| build_capture(args))?;
    add("caps", |_, args| build_pane_caps(args))?;
    add("state", |_, args| build_pane_state(args))?;
    add("set_state", |_, args| build_pane_set_state(args))?;
    add("clear_state", |_, args| build_pane_clear_state(args))?;
    add("call", |_, args| build_pane_call(args))?;
    add("focus", |_, args| {
        let pane = self_pane(&mut args.into_iter())?;
        Ok(server(WireRequest::FocusPane { pane }, Answer::Nothing))
    })?;
    add("close", |shared, args| {
        let pane = self_pane(&mut args.into_iter())?;
        Ok(server(
            WireRequest::ClosePane {
                session: shared.default_session.clone(),
                pane: Some(pane),
                if_idle: false,
            },
            Answer::Nothing,
        ))
    })?;
    add("rename_tab", |_, args| {
        let mut args = args.into_iter();
        let tab = self_tab(&mut args)?;
        let name = match args.next() {
            Some(Value::String(s)) => s.to_string_lossy(),
            _ => return Err("expected the tab's new name".into()),
        };
        Ok(server(
            WireRequest::RenameTab { tab, name },
            Answer::Nothing,
        ))
    })?;
    add("close_tab", |_, args| {
        let tab = self_tab(&mut args.into_iter())?;
        Ok(server(
            WireRequest::CloseTab {
                // The tab may be another session's.
                session: None,
                tab: Some(tab),
                if_idle: false,
            },
            Answer::Nothing,
        ))
    })?;
    add("new_session", |_, args| build_new_session(args))?;
    add("new_tab", build_new_tab)?;
    add("popup", build_popup)?;
    add("close_popup", |shared, _| {
        Ok(server(
            WireRequest::ClosePopup {
                session: shared.default_session.clone(),
            },
            Answer::Nothing,
        ))
    })?;
    add("overview", |_, _| {
        Ok(server(WireRequest::GetOverview, Answer::Overview))
    })?;
    add("set_theme", build_set_theme)?;
    add("set_session_cwd", build_set_session_cwd)?;
    add("wait", build_wait)?;
    add("open_events", build_open_events)?;
    add("next_event", build_next_event)?;
    add("close_events", build_close_events)?;
    add("input", |_, args| build_input(args))?;
    add("pick", |_, args| build_pick(args))?;
    add("open", |_, args| build_open(args))?;
    Ok(host)
}

fn server(request: WireRequest, answer: Answer) -> Pending {
    Pending {
        request: HostRequest::Server(request),
        answer,
    }
}

/// `iskra.open(target, { pane, line, col, ["in"], focus, rule })`.
fn build_open(args: MultiValue) -> Result<Pending, String> {
    let mut args = args.into_iter();
    let target = match args.next() {
        Some(Value::String(s)) => s
            .to_str()
            .map_err(|_| "the target is not UTF-8")?
            .to_string(),
        _ => return Err("expected the path or address to open".into()),
    };
    let opts = Opts::new(
        table_arg(args.next(), "options")?,
        &["pane", "line", "col", "in", "focus", "rule"],
    )?;
    let pane = match opts.get("pane") {
        None => None,
        Some(v @ Value::Table(_)) => {
            Some(handle_id(Some(v)).ok_or("`pane` is a Pane or a pane id")?)
        }
        Some(v) => Some(positive_id(&v).ok_or("`pane` is a Pane or a pane id")?),
    };
    let position = |key: &str| -> Result<Option<u32>, String> {
        match opts.integer(key)? {
            None => Ok(None),
            Some(n) => u32::try_from(n)
                .ok()
                .filter(|&n| n > 0)
                .map(Some)
                .ok_or_else(|| format!("`{key}` is a positive whole number")),
        }
    };
    let placement = match opts.string("in")?.as_deref() {
        None => None,
        Some("popup") => Some(CommandTarget::Popup),
        Some("tab") => Some(CommandTarget::Tab),
        Some("split_horizontal") => Some(CommandTarget::Split(SplitAxis::Horizontal)),
        Some("split_vertical") => Some(CommandTarget::Split(SplitAxis::Vertical)),
        Some(other) => {
            return Err(format!(
                "`in` is \"popup\", \"split_horizontal\", \"split_vertical\" or \"tab\", not `{other}`"
            ));
        }
    };
    Ok(Pending {
        request: HostRequest::Open(OpenRequest {
            target,
            pane: pane.map(PaneId),
            line: position("line")?,
            col: position("col")?,
            placement,
            focus: opts.bool("focus")?,
            rule: opts.string("rule")?,
        }),
        answer: Answer::Opened,
    })
}

fn build_split(args: MultiValue) -> Result<Pending, String> {
    let mut args = args.into_iter();
    let pane = self_pane(&mut args)?;
    let axis = match args.next() {
        Some(Value::String(s)) if s == "horizontal" => SplitAxis::Horizontal,
        Some(Value::String(s)) if s == "vertical" => SplitAxis::Vertical,
        _ => {
            return Err(
                "the axis is \"horizontal\" (side by side) or \"vertical\" (one above the other)"
                    .into(),
            );
        }
    };
    let opts = Opts::new(
        table_arg(args.next(), "options")?,
        &["ratio", "cwd", "cmd", "env", "focus"],
    )?;
    let ratio = opts.number("ratio")?.unwrap_or(0.5);
    if !(ratio > 0.0 && ratio < 1.0) {
        return Err("`ratio` is the share the existing pane keeps, between 0 and 1".into());
    }
    Ok(server(
        WireRequest::SplitPane {
            session: None,
            pane: Some(pane),
            axis,
            ratio: ratio as f32,
            cwd: opts.string("cwd")?,
            command: opts.command("cmd")?,
            env: opts.env("env")?,
            focus: opts.bool("focus")?.unwrap_or(false),
        },
        Answer::Pane,
    ))
}

fn build_send(args: MultiValue) -> Result<Pending, String> {
    let mut args = args.into_iter();
    let pane = self_pane(&mut args)?;
    let text = match args.next() {
        Some(Value::String(s)) => s.to_str().map_err(|_| "the text is not UTF-8")?.to_string(),
        _ => return Err("expected the text to send".into()),
    };
    let opts = Opts::new(
        table_arg(args.next(), "options")?,
        &["paste", "unless_waiting"],
    )?;
    Ok(server(
        WireRequest::SendText {
            pane,
            text,
            refuse_if_waiting: opts.bool("unless_waiting")?.unwrap_or(false),
            bracketed: opts.bool("paste")?.unwrap_or(false),
            require_bracketed: false,
            require_agent: false,
        },
        Answer::Sent,
    ))
}

fn build_capture(args: MultiValue) -> Result<Pending, String> {
    let mut args = args.into_iter();
    let pane = self_pane(&mut args)?;
    let opts = Opts::new(table_arg(args.next(), "options")?, &["lines"])?;
    let lines = match opts.integer("lines")? {
        None => None,
        Some(n) if n > 0 => usize::try_from(n).ok(),
        Some(_) => return Err("`lines` is a positive number".into()),
    };
    Ok(server(
        WireRequest::CapturePane { pane, lines },
        Answer::Text,
    ))
}

const MAX_JSON_DEPTH: usize = 64;

fn parse_state_keys_arg(val: Option<Value>) -> Result<(Vec<String>, Option<String>), String> {
    match val {
        None | Some(Value::Nil) => Ok((Vec::new(), None)),
        Some(Value::String(s)) => {
            let key = s
                .to_str()
                .map_err(|_| "state key is not UTF-8")?
                .to_string();
            iskra_proto::pane_caps::validate_cap_name("state key", &key)?;
            Ok((vec![key.clone()], Some(key)))
        }
        Some(Value::Table(t)) => {
            let mut keys = Vec::new();
            for item in t.sequence_values::<Value>() {
                let item = item.map_err(|e| describe(&e))?;
                let Value::String(s) = item else {
                    return Err("state keys must be strings".into());
                };
                let key = s
                    .to_str()
                    .map_err(|_| "state key is not UTF-8")?
                    .to_string();
                iskra_proto::pane_caps::validate_cap_name("state key", &key)?;
                keys.push(key);
            }
            Ok((keys, None))
        }
        Some(_) => Err("expected a state key string or a list of state keys".into()),
    }
}

fn lua_to_json(val: Value, depth: usize) -> Result<serde_json::Value, String> {
    if depth > MAX_JSON_DEPTH {
        return Err("value is nested too deeply for JSON".into());
    }
    match val {
        Value::Nil => Ok(serde_json::Value::Null),
        Value::Boolean(b) => Ok(serde_json::Value::Bool(b)),
        Value::Integer(n) => Ok(serde_json::Value::Number(n.into())),
        Value::Number(f) => serde_json::Number::from_f64(f)
            .map(serde_json::Value::Number)
            .ok_or_else(|| "JSON numbers must be finite".to_string()),
        Value::String(s) => Ok(serde_json::Value::String(
            s.to_str()
                .map_err(|_| "JSON strings must be valid UTF-8")?
                .to_string(),
        )),
        Value::Table(t) => {
            let mut count = 0usize;
            let mut max_idx = 0usize;
            let mut all_pos_int = true;
            for pair in t.pairs::<Value, Value>() {
                let (k, _) = pair.map_err(|e| describe(&e))?;
                count += 1;
                if all_pos_int {
                    match k {
                        Value::Integer(i) if i >= 1 => {
                            let idx = usize::try_from(i).unwrap_or(usize::MAX);
                            max_idx = max_idx.max(idx);
                        }
                        _ => all_pos_int = false,
                    }
                }
            }
            if count == 0 {
                return Ok(serde_json::Value::Object(serde_json::Map::new()));
            }
            if all_pos_int && max_idx == count {
                let mut arr = Vec::with_capacity(count);
                for idx in 1..=count {
                    let elem: Value = t.raw_get(idx).map_err(|e| describe(&e))?;
                    arr.push(lua_to_json(elem, depth + 1)?);
                }
                return Ok(serde_json::Value::Array(arr));
            }
            let mut map = serde_json::Map::with_capacity(count);
            for pair in t.pairs::<Value, Value>() {
                let (k, v) = pair.map_err(|e| describe(&e))?;
                let Value::String(ks) = k else {
                    return Err("JSON object tables must use string keys (or a 1..N array)".into());
                };
                let key = ks
                    .to_str()
                    .map_err(|_| "JSON object keys must be valid UTF-8")?
                    .to_string();
                map.insert(key, lua_to_json(v, depth + 1)?);
            }
            Ok(serde_json::Value::Object(map))
        }
        _ => Err("value cannot be encoded as JSON".into()),
    }
}

fn json_to_lua(lua: &Lua, val: &serde_json::Value) -> mlua::Result<Value> {
    match val {
        serde_json::Value::Null => Ok(Value::Nil),
        serde_json::Value::Bool(b) => Ok(Value::Boolean(*b)),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(Value::Integer(i))
            } else if let Some(u) = n.as_u64().and_then(|u| i64::try_from(u).ok()) {
                Ok(Value::Integer(u))
            } else if let Some(f) = n.as_f64() {
                Ok(Value::Number(f))
            } else {
                Ok(Value::Nil)
            }
        }
        serde_json::Value::String(s) => Ok(Value::String(lua.create_string(s)?)),
        serde_json::Value::Array(items) => {
            let t = lua.create_table_with_capacity(items.len(), 0)?;
            for (i, item) in items.iter().enumerate() {
                t.raw_set(i + 1, json_to_lua(lua, item)?)?;
            }
            Ok(Value::Table(t))
        }
        serde_json::Value::Object(map) => {
            let t = lua.create_table_with_capacity(0, map.len())?;
            for (k, v) in map {
                t.set(k.as_str(), json_to_lua(lua, v)?)?;
            }
            Ok(Value::Table(t))
        }
    }
}

fn build_pane_caps(args: MultiValue) -> Result<Pending, String> {
    let mut args = args.into_iter();
    let pane = self_pane(&mut args)?;
    let (state_keys, _) = parse_state_keys_arg(args.next())?;
    Ok(server(
        WireRequest::GetPaneCaps { pane, state_keys },
        Answer::PaneCaps,
    ))
}

fn build_pane_state(args: MultiValue) -> Result<Pending, String> {
    let mut args = args.into_iter();
    let pane = self_pane(&mut args)?;
    let (state_keys, single_key) = parse_state_keys_arg(args.next())?;
    Ok(server(
        WireRequest::GetPaneCaps { pane, state_keys },
        Answer::PaneState { single_key },
    ))
}

fn build_pane_set_state(args: MultiValue) -> Result<Pending, String> {
    let mut args = args.into_iter();
    let pane = self_pane(&mut args)?;
    let Some(Value::Table(table)) = args.next() else {
        return Err("expected a table of state key/value pairs".into());
    };
    let opts = Opts::new(table_arg(args.next(), "options")?, &["replace"])?;
    let replace = opts.bool("replace")?.unwrap_or(false);
    let mut entries = Vec::new();
    for pair in table.pairs::<Value, Value>() {
        let (k, v) = pair.map_err(|e| describe(&e))?;
        let Value::String(ks) = k else {
            return Err("state keys must be strings".into());
        };
        let key = ks
            .to_str()
            .map_err(|_| "state key is not UTF-8")?
            .to_string();
        iskra_proto::pane_caps::validate_cap_name("state key", &key)?;
        let json_val = lua_to_json(v, 0)?;
        let encoded = serde_json::to_string(&json_val).map_err(|e| e.to_string())?;
        entries.push((key, Some(encoded)));
    }
    Ok(server(
        WireRequest::SetPaneState {
            pane,
            entries,
            replace,
        },
        Answer::Nothing,
    ))
}

fn build_pane_clear_state(args: MultiValue) -> Result<Pending, String> {
    let mut args = args.into_iter();
    let pane = self_pane(&mut args)?;
    let keys = args.next();
    // All of it, unless there is a list, also one that came out empty.
    let replace = matches!(keys, None | Some(Value::Nil));
    let (keys, _) = parse_state_keys_arg(keys)?;
    Ok(server(
        WireRequest::SetPaneState {
            pane,
            entries: keys.into_iter().map(|k| (k, None)).collect(),
            replace,
        },
        Answer::Nothing,
    ))
}

fn build_pane_call(args: MultiValue) -> Result<Pending, String> {
    let mut args = args.into_iter();
    let pane = self_pane(&mut args)?;
    let method = match args.next() {
        Some(Value::String(s)) => s
            .to_str()
            .map_err(|_| "method name is not UTF-8")?
            .to_string(),
        _ => return Err("expected the RPC method name".into()),
    };
    iskra_proto::pane_caps::validate_cap_name("method name", &method)?;
    let params_json = match args.next() {
        None | Some(Value::Nil) => "{}".to_string(),
        Some(val) => {
            let json_val = lua_to_json(val, 0)?;
            serde_json::to_string(&json_val).map_err(|e| e.to_string())?
        }
    };
    let opts = Opts::new(table_arg(args.next(), "options")?, &["timeout"])?;
    let timeout = parse_timeout(&opts)?.unwrap_or(PANE_CALL_TIMEOUT);
    Ok(server(
        WireRequest::CallPaneMethod {
            pane,
            method,
            params_json,
            timeout_ms: Some(u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX)),
        },
        Answer::PaneRpc,
    ))
}

fn build_new_session(args: MultiValue) -> Result<Pending, String> {
    let opts = Opts::new(
        table_arg(args.into_iter().next(), "options")?,
        &["name", "cwd", "cmd", "env"],
    )?;
    let Some(name) = opts.string("name")? else {
        return Err("`name` is required".into());
    };
    let (cols, rows) = NEW_SESSION_GRID;
    Ok(server(
        WireRequest::NewSession {
            name: name.clone(),
            cols,
            rows,
            cwd: opts.string("cwd")?,
            start_cwd: None,
            command: opts.command("cmd")?.unwrap_or_default(),
            env: opts.env("env")?,
            pinned: false,
            hidden: false,
        },
        Answer::Session { name },
    ))
}

fn build_new_tab(shared: &Shared, args: MultiValue) -> Result<Pending, String> {
    let opts = Opts::new(
        table_arg(args.into_iter().next(), "options")?,
        &["name", "session", "cwd", "cmd", "env", "focus"],
    )?;
    let session = opts
        .string("session")?
        .or_else(|| shared.default_session.clone());
    Ok(server(
        WireRequest::NewTab {
            session,
            name: opts.string("name")?,
            cwd: opts.string("cwd")?,
            command: opts.command("cmd")?,
            env: opts.env("env")?,
            focus: opts.bool("focus")?.unwrap_or(true),
        },
        Answer::Tab,
    ))
}

fn build_popup(shared: &Shared, args: MultiValue) -> Result<Pending, String> {
    let opts = Opts::new(
        table_arg(args.into_iter().next(), "options")?,
        &["width", "height", "session", "cwd", "cmd", "env"],
    )?;
    let percent = |key: &str, default: u8| -> Result<u8, String> {
        match opts.integer(key)? {
            None => Ok(default),
            Some(n) if (1..=100).contains(&n) => Ok(n as u8),
            Some(_) => Err(format!("`{key}` is a percentage of the window, 1 to 100")),
        }
    };
    let session = opts
        .string("session")?
        .or_else(|| shared.default_session.clone());
    Ok(server(
        WireRequest::OpenPopup {
            session,
            width_pct: percent("width", 85)?,
            height_pct: percent("height", 80)?,
            cwd: opts.string("cwd")?,
            command: opts.command("cmd")?,
            env: opts.env("env")?,
        },
        Answer::Pane,
    ))
}

fn build_set_theme(_shared: &Shared, args: MultiValue) -> Result<Pending, String> {
    let mut args = args.into_iter();
    let theme = match args.next() {
        None | Some(Value::Nil) => None,
        Some(Value::String(name)) => {
            Some(palette_to_wire(&resolve_theme(&name.to_string_lossy())?))
        }
        Some(Value::Table(colors)) => Some(palette_to_wire(&theme_from_table(&colors)?)),
        Some(other) => {
            return Err(format!(
                "expected a theme name, color table, or nil to reset; got {}",
                other.type_name()
            ));
        }
    };
    let opts = Opts::new(table_arg(args.next(), "options")?, &["session"])?;
    let session = opts.string("session")?;
    Ok(server(
        WireRequest::SetTheme { session, theme },
        Answer::Nothing,
    ))
}

fn build_switch_session(args: MultiValue) -> Result<WindowCommand, String> {
    let mut args = args.into_iter();
    let session = match args.next() {
        Some(Value::String(s)) => {
            let name = s.to_string_lossy();
            if name.trim().is_empty() {
                return Err("session name cannot be empty".into());
            }
            name
        }
        _ => return Err("the first argument is the session name".into()),
    };
    let opts = Opts::new(table_arg(args.next(), "options")?, &["create", "cwd"])?;
    let create = opts.bool("create")?.unwrap_or(false);
    let cwd = opts.string("cwd")?;
    Ok(WindowCommand::SwitchSession {
        session,
        create,
        cwd,
    })
}

fn build_set_session_cwd(shared: &Shared, args: MultiValue) -> Result<Pending, String> {
    let mut args = args.into_iter();
    let cwd = match args.next() {
        None | Some(Value::Nil) => WireSessionCwd::Clear,
        Some(Value::String(s)) => {
            let text = s.to_str().map_err(|_| "cwd is not UTF-8")?.to_string();
            if text.trim().is_empty() {
                WireSessionCwd::Clear
            } else {
                WireSessionCwd::Set(text)
            }
        }
        Some(other) => {
            return Err(format!(
                "expected a directory path or nil to clear, got {}",
                other.type_name()
            ));
        }
    };
    let opts = Opts::new(table_arg(args.next(), "options")?, &["session"])?;
    let session = opts
        .string("session")?
        .or_else(|| shared.default_session.clone());
    Ok(server(
        WireRequest::SetSessionCwd { session, cwd },
        Answer::Nothing,
    ))
}

fn palette_to_wire(p: &ThemePalette) -> WireTheme {
    WireTheme {
        foreground: p.foreground,
        background: p.background,
        cursor: p.cursor,
        ansi_16: p.ansi_16,
    }
}

fn parse_timeout(opts: &Opts) -> Result<Option<Duration>, String> {
    match opts.number("timeout")? {
        None => Ok(None),
        Some(secs) if secs.is_finite() && secs > 0.0 && secs <= MAX_TIMEOUT_SECS => {
            Ok(Some(Duration::from_secs_f64(secs)))
        }
        Some(_) => Err(format!(
            "`timeout` must be a finite number of seconds between 0 and {MAX_TIMEOUT_SECS}"
        )),
    }
}

fn build_wait(shared: &Shared, args: MultiValue) -> Result<Pending, String> {
    if !shared.script_mode {
        return Err(
            "only available in `iskra do`; inside config.lua use iskra.on(\"status.changed\", ...)"
                .into(),
        );
    }
    let opts = Opts::new(
        table_arg(args.into_iter().next(), "options")?,
        &["panes", "states", "stalled", "any", "timeout"],
    )?;
    let mut targets = Vec::new();
    match opts.get("panes") {
        Some(Value::Table(t)) => {
            if let Some(id) = handle_id(Some(Value::Table(t.clone()))) {
                targets.push(PaneId(id));
            } else {
                for item in t.sequence_values::<Value>() {
                    if targets.len() >= MAX_WAIT_PANES {
                        return Err(format!("`panes` has more than {MAX_WAIT_PANES} entries"));
                    }
                    let item = item.map_err(|e| describe(&e))?;
                    let id = positive_id(&item)
                        .or_else(|| handle_id(Some(item)))
                        .ok_or_else(|| {
                            "`panes` entries must be pane handles or positive ids".to_string()
                        })?;
                    let pid = PaneId(id);
                    if !targets.contains(&pid) {
                        targets.push(pid);
                    }
                }
            }
        }
        Some(other) => {
            let id = positive_id(&other).ok_or_else(|| {
                "`panes` must be a pane handle, pane id, or list of panes".to_string()
            })?;
            targets.push(PaneId(id));
        }
        None => return Err("`panes` is required".into()),
    }
    if targets.is_empty() {
        return Err("`panes` must name at least one pane".into());
    }
    let stalled = opts.bool("stalled")?.unwrap_or(false);
    let mut states = Vec::new();
    match opts.get("states") {
        None => {
            if !stalled {
                states.extend([
                    WireAgentState::Waiting,
                    WireAgentState::Done,
                    WireAgentState::Error,
                ]);
            }
        }
        Some(Value::String(s)) => {
            let raw = s.to_string_lossy();
            let st = WireAgentState::parse(&raw)
                .ok_or_else(|| format!("unknown agent state `{raw}`"))?;
            states.push(st);
        }
        Some(Value::Table(t)) => {
            for (count, item) in t.sequence_values::<Value>().enumerate() {
                if count >= 32 {
                    return Err("`states` has too many entries".into());
                }
                let item = item.map_err(|e| describe(&e))?;
                let Value::String(s) = item else {
                    return Err("`states` entries must be state names".into());
                };
                let raw = s.to_string_lossy();
                let st = WireAgentState::parse(&raw)
                    .ok_or_else(|| format!("unknown agent state `{raw}`"))?;
                if !states.contains(&st) {
                    states.push(st);
                }
            }
        }
        Some(other) => {
            return Err(format!(
                "`states` must be a state name or list of names, got {}",
                other.type_name()
            ));
        }
    }
    if states.is_empty() && !stalled {
        return Err("`states` must name at least one state unless `stalled = true`".into());
    }
    let any = opts.bool("any")?.unwrap_or(true);
    let timeout = parse_timeout(&opts)?;
    Ok(Pending {
        request: HostRequest::Wait(WaitRequest {
            targets,
            states,
            stalled,
            any,
            timeout,
        }),
        answer: Answer::Wait,
    })
}

fn build_open_events(shared: &Shared, args: MultiValue) -> Result<Pending, String> {
    if !shared.script_mode {
        return Err("only available in `iskra do`; inside config.lua use iskra.on(...)".into());
    }
    let opts = Opts::new(
        table_arg(args.into_iter().next(), "options")?,
        &["filter", "filters", "session", "timeout"],
    )?;
    let mut filters = BTreeSet::new();
    let mut wildcard = false;
    for key in ["filter", "filters"] {
        match opts.get(key) {
            None => {}
            Some(Value::String(s)) => {
                let raw = s.to_string_lossy();
                let norm = WireEventKind::normalize_filter(&raw)
                    .ok_or_else(|| format!("unknown event filter `{raw}`"))?;
                if norm == "*" {
                    wildcard = true;
                } else {
                    filters.insert(norm);
                }
            }
            Some(Value::Table(t)) => {
                for (count, item) in t.sequence_values::<Value>().enumerate() {
                    if count >= MAX_EVENT_FILTERS {
                        return Err(format!("`{key}` has more than {MAX_EVENT_FILTERS} entries"));
                    }
                    let item = item.map_err(|e| describe(&e))?;
                    let Value::String(s) = item else {
                        return Err(format!("`{key}` entries must be strings"));
                    };
                    let raw = s.to_string_lossy();
                    let norm = WireEventKind::normalize_filter(&raw)
                        .ok_or_else(|| format!("unknown event filter `{raw}`"))?;
                    if norm == "*" {
                        wildcard = true;
                    } else {
                        filters.insert(norm);
                    }
                }
            }
            Some(other) => {
                return Err(format!(
                    "`{key}` must be a filter string or list of strings, got {}",
                    other.type_name()
                ));
            }
        }
    }
    let filters = if wildcard {
        vec!["*".to_string()]
    } else {
        filters.into_iter().collect()
    };
    let timeout = parse_timeout(&opts)?;
    Ok(Pending {
        request: HostRequest::OpenEvents(EventSub {
            session: opts.string("session")?,
            filters,
            timeout,
        }),
        answer: Answer::EventSub,
    })
}

fn build_next_event(shared: &Shared, args: MultiValue) -> Result<Pending, String> {
    if !shared.script_mode {
        return Err("only available in `iskra do`".into());
    }
    Ok(Pending {
        request: HostRequest::NextEvent {
            sub_id: event_subscription(args)?,
        },
        answer: Answer::Event,
    })
}

fn build_close_events(_: &Shared, args: MultiValue) -> Result<Pending, String> {
    Ok(Pending {
        request: HostRequest::CloseEvents {
            sub_id: event_subscription(args)?,
        },
        answer: Answer::Nothing,
    })
}

fn event_subscription(args: MultiValue) -> Result<u64, String> {
    let handle = args.into_iter().next().and_then(|v| positive_id(&v));
    handle.ok_or_else(|| "invalid event subscription handle".into())
}

fn build_input(args: MultiValue) -> Result<Pending, String> {
    let opts = Opts::new(
        table_arg(args.into_iter().next(), "options")?,
        &["prompt", "default", "placeholder", "password", "required"],
    )?;
    Ok(Pending {
        request: HostRequest::Prompt(WireUiPromptKind::Input {
            title: opts.string("prompt")?.unwrap_or_else(|| "Input".into()),
            placeholder: opts.string("placeholder")?,
            initial_value: opts.string("default")?.unwrap_or_default(),
            confirm_label: None,
            password: opts.bool("password")?.unwrap_or(false),
            required: opts.bool("required")?.unwrap_or(false),
        }),
        answer: Answer::Input,
    })
}

fn build_pick(args: MultiValue) -> Result<Pending, String> {
    let opts = Opts::new(
        table_arg(args.into_iter().next(), "options")?,
        &[
            "prompt",
            "items",
            "placeholder",
            "query",
            "multi",
            "allow_custom",
        ],
    )?;
    let Some(Value::Table(items)) = opts.get("items") else {
        return Err("`items` is the list to pick from".into());
    };
    let mut options = Vec::new();
    for (i, item) in items.sequence_values::<Value>().enumerate() {
        if i >= MAX_PICK_ITEMS {
            return Err(format!("`items` has more than {MAX_PICK_ITEMS} entries"));
        }
        let item = item.map_err(|e| describe(&e))?;
        let option = match item {
            Value::String(s) => {
                let s = s.to_string_lossy();
                WirePickOption {
                    value: s.clone(),
                    label: s,
                    detail: None,
                }
            }
            Value::Table(t) => {
                let item = Opts::new(Some(t), &["value", "label", "detail"])
                    .map_err(|e| format!("items[{}]: {e}", i + 1))?;
                let value = item.string("value")?;
                let label = item.string("label")?;
                let Some(value) = value.clone().or_else(|| label.clone()) else {
                    return Err(format!("items[{}] needs a `value` or a `label`", i + 1));
                };
                WirePickOption {
                    label: label.unwrap_or_else(|| value.clone()),
                    value,
                    detail: item.string("detail")?,
                }
            }
            other => {
                return Err(format!(
                    "items[{}] is text or {{ value, label, detail }}, not {}",
                    i + 1,
                    other.type_name()
                ));
            }
        };
        options.push(option);
    }
    let multi = opts.bool("multi")?.unwrap_or(false);
    Ok(Pending {
        request: HostRequest::Prompt(WireUiPromptKind::Pick {
            title: opts.string("prompt")?.unwrap_or_else(|| "Pick".into()),
            placeholder: opts.string("placeholder")?,
            initial_query: opts.string("query")?.unwrap_or_default(),
            options,
            allow_custom: opts.bool("allow_custom")?.unwrap_or(false),
            multi,
        }),
        answer: Answer::Pick { multi },
    })
}

/// The `self` of a `Pane` method.
fn self_pane(args: &mut impl Iterator<Item = Value>) -> Result<PaneId, String> {
    handle_id(args.next())
        .map(PaneId)
        .ok_or_else(|| "call it on a pane, with `:` (`pane:split(...)`)".into())
}

/// The `self` of a `Tab` method.
fn self_tab(args: &mut impl Iterator<Item = Value>) -> Result<TabId, String> {
    handle_id(args.next())
        .map(TabId)
        .ok_or_else(|| "call it on a tab, with `:` (`tab:rename(...)`)".into())
}

fn handle_id(value: Option<Value>) -> Option<u64> {
    match value {
        Some(Value::Table(t)) => positive_id(&t.get::<Value>("id").ok()?),
        _ => None,
    }
}

fn positive_id(value: &Value) -> Option<u64> {
    match value {
        Value::Integer(i) => u64::try_from(*i).ok().filter(|&i| i > 0),
        Value::Number(n) if n.fract() == 0.0 && *n >= 1.0 && *n < 9.0e15 => Some(*n as u64),
        _ => None,
    }
}

fn table_arg(value: Option<Value>, what: &str) -> Result<Option<Table>, String> {
    match value {
        None | Some(Value::Nil) => Ok(None),
        Some(Value::Table(t)) => Ok(Some(t)),
        Some(other) => Err(format!("the {what} are a table, not {}", other.type_name())),
    }
}

/// A table of named options, of which only `known` are allowed: a misspelled option is an
/// error, not silently ignored.
struct Opts(Option<Table>);

impl Opts {
    fn new(table: Option<Table>, known: &[&str]) -> Result<Self, String> {
        if let Some(t) = &table {
            for pair in t.pairs::<Value, Value>() {
                let (key, _) = pair.map_err(|e| describe(&e))?;
                let name = match &key {
                    Value::String(s) => s.to_string_lossy(),
                    other => {
                        return Err(format!(
                            "options are named, like {{ {} = ... }}; got a {} key",
                            known.first().copied().unwrap_or("name"),
                            other.type_name()
                        ));
                    }
                };
                if !known.contains(&name.as_str()) {
                    return Err(format!(
                        "unknown option `{name}` (known: {})",
                        known.join(", ")
                    ));
                }
            }
        }
        Ok(Self(table))
    }

    fn get(&self, key: &str) -> Option<Value> {
        let value = self.0.as_ref()?.get::<Value>(key).ok()?;
        (!value.is_nil()).then_some(value)
    }

    fn string(&self, key: &str) -> Result<Option<String>, String> {
        match self.get(key) {
            None => Ok(None),
            Some(Value::String(s)) => s
                .to_str()
                .map(|s| Some(s.to_string()))
                .map_err(|_| format!("`{key}` is not UTF-8 text")),
            Some(other) => Err(format!("`{key}` is text, not {}", other.type_name())),
        }
    }

    fn bool(&self, key: &str) -> Result<Option<bool>, String> {
        match self.get(key) {
            None => Ok(None),
            Some(Value::Boolean(b)) => Ok(Some(b)),
            Some(other) => Err(format!(
                "`{key}` is true or false, not {}",
                other.type_name()
            )),
        }
    }

    fn number(&self, key: &str) -> Result<Option<f64>, String> {
        match self.get(key) {
            None => Ok(None),
            Some(Value::Integer(i)) => Ok(Some(i as f64)),
            Some(Value::Number(n)) if n.is_finite() => Ok(Some(n)),
            Some(other) => Err(format!("`{key}` is a number, not {}", other.type_name())),
        }
    }

    fn integer(&self, key: &str) -> Result<Option<i64>, String> {
        match self.number(key)? {
            None => Ok(None),
            Some(n) if n.fract() == 0.0 && n.abs() < 9.0e15 => Ok(Some(n as i64)),
            Some(_) => Err(format!("`{key}` is a whole number")),
        }
    }

    /// A program to run: a list (`{ "docker", "compose", "logs" }`) is the argv as it is; text
    /// is split into words like a `[commands]` entry, with no shell in between.
    fn command(&self, key: &str) -> Result<Option<Vec<String>>, String> {
        let argv = match self.get(key) {
            None => return Ok(None),
            Some(Value::String(s)) => split_shell_words(&s.to_string_lossy()),
            Some(Value::Table(t)) => {
                let mut argv = Vec::new();
                for v in t.sequence_values::<Value>() {
                    if argv.len() >= MAX_COMMAND_ARGS {
                        return Err(format!(
                            "`{key}` has more than {MAX_COMMAND_ARGS} arguments"
                        ));
                    }
                    match v {
                        Ok(Value::String(s)) => argv.push(s.to_string_lossy()),
                        _ => return Err(format!("`{key}` is a list of words")),
                    }
                }
                argv
            }
            Some(other) => {
                return Err(format!(
                    "`{key}` is text or a list of words, not {}",
                    other.type_name()
                ));
            }
        };
        if argv.len() > MAX_COMMAND_ARGS {
            return Err(format!(
                "`{key}` has more than {MAX_COMMAND_ARGS} arguments"
            ));
        }
        if argv.is_empty() {
            return Err(format!("`{key}` names no program"));
        }
        Ok(Some(argv))
    }

    /// Environment variables: `{ NAME = "value" }`; numbers are written out.
    fn env(&self, key: &str) -> Result<Vec<(String, String)>, String> {
        let Some(value) = self.get(key) else {
            return Ok(Vec::new());
        };
        let Value::Table(t) = value else {
            return Err(format!("`{key}` is a table like {{ NAME = \"value\" }}"));
        };
        let mut env = Vec::new();
        for pair in t.pairs::<Value, Value>() {
            let (name, value) = pair.map_err(|e| describe(&e))?;
            let Value::String(name) = name else {
                return Err(format!("`{key}` names variables with text"));
            };
            let name = name.to_string_lossy();
            let value = match value {
                Value::String(s) => s.to_string_lossy(),
                Value::Integer(i) => i.to_string(),
                Value::Number(n) => n.to_string(),
                Value::Boolean(b) => b.to_string(),
                other => {
                    return Err(format!("`{key}.{name}` is text, not {}", other.type_name()));
                }
            };
            env.push((name, value));
        }
        env.sort();
        check_pane_env(&env).map_err(|e| format!("`{key}`: {e}"))?;
        Ok(env)
    }
}

/// The arguments a waiting action resumes with: `true` and what its function returns, or
/// `false` and why it failed.
fn answer_values(lua: &Lua, answer: &Answer, resume: Resume) -> mlua::Result<MultiValue> {
    let failed = |message: String| (false, message).into_lua_multi(lua);
    match resume {
        Resume::Reply(WireReply::Error { message }) => failed(message),
        Resume::Reply(reply) => match (answer, reply) {
            (Answer::Nothing, WireReply::Ok) => true.into_lua_multi(lua),
            (Answer::Sent, WireReply::Ok) => (true, true).into_lua_multi(lua),
            (Answer::Sent, WireReply::SendRefused { reason, .. }) => {
                (true, false, reason).into_lua_multi(lua)
            }
            (Answer::Pane, WireReply::PaneCreated { pane, .. }) => {
                (true, pane_handle(lua, pane.0)?).into_lua_multi(lua)
            }
            (Answer::Tab, WireReply::PaneCreated { session, tab, pane }) => {
                (true, tab_handle(lua, tab.0, session.0, pane.0)?).into_lua_multi(lua)
            }
            (Answer::Session { name }, WireReply::PaneCreated { session, tab, pane }) => {
                let s = lua.create_table()?;
                s.set("id", session.0)?;
                s.set("name", name.as_str())?;
                s.set("tab", tab_handle(lua, tab.0, session.0, pane.0)?)?;
                s.set("pane", pane_handle(lua, pane.0)?)?;
                (true, s).into_lua_multi(lua)
            }
            (Answer::Text, WireReply::CapturedText { text, .. }) => {
                (true, text).into_lua_multi(lua)
            }
            (Answer::Overview, WireReply::Overview(sessions)) => {
                (true, overview_table(lua, &sessions)?).into_lua_multi(lua)
            }
            (Answer::PaneCaps, WireReply::PaneCaps(caps)) => {
                (true, pane_caps_table(lua, &caps)?).into_lua_multi(lua)
            }
            (Answer::PaneState { single_key }, WireReply::PaneCaps(caps)) => {
                if let Some(key) = single_key {
                    let val = match caps.state.iter().find(|e| e.key == *key) {
                        Some(entry) => {
                            match serde_json::from_str::<serde_json::Value>(&entry.value_json) {
                                Ok(v) => json_to_lua(lua, &v)?,
                                Err(_) => Value::Nil,
                            }
                        }
                        None => Value::Nil,
                    };
                    (true, val).into_lua_multi(lua)
                } else {
                    (true, pane_state_table(lua, &caps)?).into_lua_multi(lua)
                }
            }
            (Answer::PaneRpc, WireReply::PaneRpcResult(res)) => match res {
                WirePaneRpcResult::Ok { result_json } => {
                    match serde_json::from_str::<serde_json::Value>(&result_json) {
                        Ok(v) => (true, json_to_lua(lua, &v)?).into_lua_multi(lua),
                        Err(e) => failed(format!("invalid RPC result JSON: {e}")),
                    }
                }
                WirePaneRpcResult::Error { code, message } => {
                    failed(format!("rpc error ({code}): {message}"))
                }
            },
            (answer, reply) => failed(format!(
                "iskra-server answered {reply:?} where {answer:?} was expected"
            )),
        },
        Resume::Prompt(WireUiPromptResult::Cancelled { .. }) => {
            (true, Value::Nil).into_lua_multi(lua)
        }
        Resume::Prompt(WireUiPromptResult::Submitted { values, indices }) => match answer {
            Answer::Input => (true, values.into_iter().next()).into_lua_multi(lua),
            Answer::Pick { multi: false } => {
                let index = indices.first().map(|i| i + 1);
                (true, values.into_iter().next(), index).into_lua_multi(lua)
            }
            Answer::Pick { multi: true } => {
                let indices: Vec<usize> = indices.into_iter().map(|i| i + 1).collect();
                (true, values, indices).into_lua_multi(lua)
            }
            other => failed(format!("a prompt answered where {other:?} was expected")),
        },
        Resume::Wait(outcome) => match answer {
            Answer::Wait => (true, wait_outcome_table(lua, outcome)?).into_lua_multi(lua),
            other => failed(format!("wait answered where {other:?} was expected")),
        },
        Resume::EventSub(sub_id) => match answer {
            Answer::EventSub => (true, sub_id).into_lua_multi(lua),
            other => failed(format!(
                "event subscription answered where {other:?} was expected"
            )),
        },
        Resume::Opened(report) => match answer {
            Answer::Opened => {
                let t = lua.create_table()?;
                t.set("rule", report.rule)?;
                t.set("action", report.action)?;
                if let Some(pane) = report.pane {
                    t.set("pane", pane_handle(lua, pane.0)?)?;
                }
                (true, t).into_lua_multi(lua)
            }
            other => failed(format!("an open answered where {other:?} was expected")),
        },
        Resume::Event(event) => match answer {
            Answer::Event => match event {
                Some(ev) => (true, server_event_table(lua, &ev)?).into_lua_multi(lua),
                None => (true, Value::Nil).into_lua_multi(lua),
            },
            other => failed(format!("an event answered where {other:?} was expected")),
        },
    }
}

fn handle(lua: &Lua, key: &str, id: u64) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("id", id)?;
    t.set_metatable(Some(lua.named_registry_value::<Table>(key)?))?;
    Ok(t)
}

/// A `Pane`: `{ id = 7 }` with the pane methods.
fn pane_handle(lua: &Lua, id: u64) -> mlua::Result<Table> {
    handle(lua, PANE_KEY, id)
}

/// A `Tab`: `{ id, session, pane }` with the tab methods.
fn tab_handle(lua: &Lua, id: u64, session: u64, pane: u64) -> mlua::Result<Table> {
    let t = handle(lua, TAB_KEY, id)?;
    t.set("session", session)?;
    t.set("pane", pane_handle(lua, pane)?)?;
    Ok(t)
}

/// A `Pane` with what is known about it.
fn pane_with_info(lua: &Lua, info: &PaneInfo) -> mlua::Result<Table> {
    let p = pane_handle(lua, info.id)?;
    p.set("title", info.title.as_str())?;
    p.set("cwd", info.cwd.as_deref())?;
    p.set("foreground", info.foreground.as_deref())?;
    if let Some(agent) = &info.agent {
        p.set("agent", agent_table(lua, agent)?)?;
    }
    Ok(p)
}

fn agent_table(lua: &Lua, status: &WireAgentStatus) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("state", status.state.as_str())?;
    t.set("app", status.app.as_deref())?;
    t.set("title", status.title.as_deref())?;
    t.set("message", status.message.as_str())?;
    Ok(t)
}

/// `ctx`: `{ session = { id, name }, tab = { id, slot, name }, pane = Pane, cwd }`.
fn context_table(lua: &Lua, ctx: &ActionContext) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    if let Some((id, name)) = &ctx.session {
        let s = lua.create_table()?;
        s.set("id", *id)?;
        s.set("name", name.as_str())?;
        if let Some(cwd) = &ctx.session_cwd {
            s.set("cwd", cwd.as_str())?;
        }
        t.set("session", s)?;
    }
    if let Some((id, slot, name)) = &ctx.tab {
        let tab = lua.create_table()?;
        tab.set("id", *id)?;
        tab.set("slot", *slot)?;
        tab.set("name", name.as_str())?;
        tab.set_metatable(Some(lua.named_registry_value::<Table>(TAB_KEY)?))?;
        t.set("tab", tab)?;
    }
    if let Some(pane) = &ctx.pane {
        t.set("pane", pane_with_info(lua, pane)?)?;
        t.set("cwd", pane.cwd.as_deref())?;
    }
    Ok(t)
}

/// An opener's `target`: `{ raw, kind, path, uri, name, stem, ext, dir, scheme, line, col }`.
fn target_table(lua: &Lua, t: &ResolvedTarget) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    table.set("raw", t.raw.as_str())?;
    table.set("kind", t.kind.as_str())?;
    table.set("path", t.path.as_str())?;
    table.set("uri", t.uri.as_str())?;
    table.set("name", t.name.as_str())?;
    table.set("stem", t.stem.as_str())?;
    table.set("ext", t.ext.as_str())?;
    table.set("dir", t.dir.as_str())?;
    table.set("scheme", t.scheme.as_str())?;
    table.set("line", t.line)?;
    table.set("col", t.col)?;
    Ok(table)
}

fn overview_pane(lua: &Lua, p: &PaneOverview) -> mlua::Result<Table> {
    let pane = pane_with_info(
        lua,
        &PaneInfo {
            id: p.id.0,
            title: p.title.clone(),
            cwd: p.cwd.clone(),
            foreground: p.process.clone(),
            agent: p.agent.clone(),
        },
    )?;
    pane.set("focused", p.focused)?;
    let state_keys = lua.create_table()?;
    for k in &p.state_keys {
        state_keys.push(k.as_str())?;
    }
    pane.set("state_keys", state_keys)?;
    let rpc_methods = lua.create_table()?;
    for m in &p.rpc_methods {
        rpc_methods.push(m.as_str())?;
    }
    pane.set("rpc_methods", rpc_methods)?;
    Ok(pane)
}

/// `iskra.overview()`: every session, its tabs and their panes.
fn overview_table(lua: &Lua, sessions: &[SessionOverview]) -> mlua::Result<Table> {
    let list = lua.create_table()?;
    for s in sessions.iter().filter(|s| !s.hidden) {
        let session = lua.create_table()?;
        session.set("id", s.id.0)?;
        session.set("name", s.name.as_str())?;
        if let Some(cwd) = &s.cwd {
            session.set("cwd", cwd.as_str())?;
        }
        session.set("attached", s.attached_clients)?;
        let tabs = lua.create_table()?;
        for t in &s.tabs {
            let tab = tab_handle(lua, t.id.0, s.id.0, t.active_pane.0)?;
            tab.set("slot", t.index)?;
            tab.set("name", t.name.as_str())?;
            tab.set("active", t.active)?;
            let panes = lua.create_table()?;
            for p in &t.panes {
                panes.push(overview_pane(lua, p)?)?;
            }
            tab.set("panes", panes)?;
            tabs.push(tab)?;
        }
        session.set("tabs", tabs)?;
        if let Some(popup) = &s.floating {
            session.set("popup", overview_pane(lua, popup)?)?;
        }
        list.push(session)?;
    }
    Ok(list)
}

fn pane_state_table(lua: &Lua, caps: &WirePaneCaps) -> mlua::Result<Table> {
    let state = lua.create_table_with_capacity(0, caps.state.len())?;
    for entry in &caps.state {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&entry.value_json) {
            state.set(entry.key.as_str(), json_to_lua(lua, &val)?)?;
        }
    }
    Ok(state)
}

fn pane_caps_table(lua: &Lua, caps: &WirePaneCaps) -> mlua::Result<Table> {
    let out = lua.create_table()?;
    out.set("pane", caps.pane.0)?;
    out.set("state", pane_state_table(lua, caps)?)?;
    let methods = lua.create_table_with_capacity(caps.methods.len(), 0)?;
    for m in &caps.methods {
        let entry = lua.create_table()?;
        entry.set("name", m.name.as_str())?;
        if let Some(desc) = &m.description {
            entry.set("description", desc.as_str())?;
        }
        if let Some(schema_str) = &m.params_schema
            && let Ok(val) = serde_json::from_str::<serde_json::Value>(schema_str)
        {
            entry.set("params_schema", json_to_lua(lua, &val)?)?;
        }
        methods.push(entry)?;
    }
    out.set("methods", methods)?;
    Ok(out)
}

fn wait_outcome_table(lua: &Lua, outcome: WaitOutcome) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    match outcome {
        WaitOutcome::TimedOut => {
            t.set("timed_out", true)?;
            t.set("matched", lua.create_table()?)?;
            t.set("gone", lua.create_table()?)?;
        }
        WaitOutcome::Matched { matched, gone } => {
            t.set("timed_out", false)?;
            let matched_tbl = lua.create_table()?;
            for (pid, st) in matched {
                let row = agent_table(lua, &st)?;
                row.set("pane", pid.0)?;
                row.set("stalled", st.quiet_since_ms.is_some())?;
                if let Some(q) = st.quiet_since_ms {
                    row.set("quiet_since_ms", q)?;
                }
                matched_tbl.push(row)?;
            }
            let gone_tbl = lua.create_table()?;
            for pid in gone {
                gone_tbl.push(pid.0)?;
            }
            t.set("matched", matched_tbl)?;
            t.set("gone", gone_tbl)?;
        }
    }
    Ok(t)
}

fn detailed_agent_table(lua: &Lua, status: &WireAgentStatus) -> mlua::Result<Table> {
    let t = agent_table(lua, status)?;
    if let Some(kind) = status.kind {
        t.set("kind", kind.as_str())?;
    }
    if let Some(progress) = status.progress {
        t.set("progress", progress)?;
    }
    if let Some(id) = &status.id {
        t.set("id", id.as_str())?;
    }
    t.set("updated_at_ms", status.updated_at_ms)?;
    t.set("state_since_ms", status.state_since_ms)?;
    if let Some(q) = status.quiet_since_ms {
        t.set("quiet_since_ms", q)?;
        t.set("stalled", true)?;
    } else {
        t.set("stalled", false)?;
    }
    Ok(t)
}

fn local_event_table(lua: &Lua, ev: &LocalEvent) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("type", ev.event_name())?;
    let (session, session_name, cwd) = match ev {
        LocalEvent::SessionAttached {
            session,
            session_name,
            cwd,
        }
        | LocalEvent::WindowReloaded {
            session,
            session_name,
            cwd,
        } => (*session, session_name.as_str(), cwd.as_deref()),
        LocalEvent::WindowFocused {
            session,
            session_name,
        }
        | LocalEvent::WindowUnfocused {
            session,
            session_name,
        } => (*session, session_name.as_str(), None),
    };
    if let Some(sid) = session {
        t.set("session", sid)?;
    }
    t.set("session_name", session_name)?;
    if let Some(cwd) = cwd {
        t.set("cwd", cwd)?;
    }
    Ok(t)
}

fn server_event_table(lua: &Lua, ev: &WireEvent) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("type", ev.kind.event_name())?;
    t.set("seq", ev.seq)?;
    t.set("timestamp_ms", ev.timestamp_ms)?;
    if let Some(sid) = ev.session {
        t.set("session", sid.0)?;
    }
    if let Some(name) = &ev.session_name {
        t.set("session_name", name.as_str())?;
    }
    t.set("session_hidden", ev.session_hidden)?;

    match &ev.kind {
        WireEventKind::SessionCreated { cwd } => {
            if let Some(dir) = cwd {
                t.set("cwd", dir.as_str())?;
            }
        }
        WireEventKind::SessionClosed | WireEventKind::ConfigReloaded => {}
        WireEventKind::ClientAttached { attached_clients }
        | WireEventKind::ClientDetached { attached_clients } => {
            t.set("attached_clients", *attached_clients)?;
        }
        WireEventKind::TabCreated {
            tab,
            slot,
            name,
            pane,
        } => {
            t.set("tab", tab.0)?;
            t.set("slot", *slot)?;
            t.set("name", name.as_str())?;
            t.set("pane", pane.0)?;
        }
        WireEventKind::TabClosed { tab, slot, name }
        | WireEventKind::TabSelected { tab, slot, name } => {
            t.set("tab", tab.0)?;
            t.set("slot", *slot)?;
            t.set("name", name.as_str())?;
        }
        WireEventKind::TabRenamed {
            tab,
            slot,
            name,
            custom,
        } => {
            t.set("tab", tab.0)?;
            t.set("slot", *slot)?;
            t.set("name", name.as_str())?;
            t.set("custom", *custom)?;
        }
        WireEventKind::TabMoved {
            tab,
            old_slot,
            new_slot,
        } => {
            t.set("tab", tab.0)?;
            t.set("old_slot", *old_slot)?;
            t.set("new_slot", *new_slot)?;
        }
        WireEventKind::PaneCreated {
            tab,
            pane,
            floating,
            cwd,
        } => {
            if let Some(tid) = tab {
                t.set("tab", tid.0)?;
            }
            t.set("pane", pane.0)?;
            t.set("floating", *floating)?;
            t.set("cwd", cwd.as_deref())?;
        }
        WireEventKind::PaneExited {
            tab,
            pane,
            floating,
            exit_code,
            signal,
        } => {
            if let Some(tid) = tab {
                t.set("tab", tid.0)?;
            }
            t.set("pane", pane.0)?;
            t.set("floating", *floating)?;
            if let Some(code) = exit_code {
                t.set("exit_code", *code)?;
            }
            if let Some(sig) = signal {
                t.set("signal", *sig)?;
            }
        }
        WireEventKind::PaneFocused {
            tab,
            pane,
            previous_pane,
            floating,
        } => {
            if let Some(tid) = tab {
                t.set("tab", tid.0)?;
            }
            t.set("pane", pane.0)?;
            if let Some(prev) = previous_pane {
                t.set("previous_pane", prev.0)?;
            }
            t.set("floating", *floating)?;
        }
        WireEventKind::LayoutChanged {
            tab,
            zoomed,
            pane_count,
        } => {
            t.set("tab", tab.0)?;
            t.set("zoomed", *zoomed)?;
            t.set("pane_count", *pane_count)?;
        }
        WireEventKind::PaneTitleChanged { tab, pane, title } => {
            if let Some(tid) = tab {
                t.set("tab", tid.0)?;
            }
            t.set("pane", pane.0)?;
            t.set("title", title.as_str())?;
        }
        WireEventKind::PanePwdChanged { tab, pane, cwd } => {
            if let Some(tid) = tab {
                t.set("tab", tid.0)?;
            }
            t.set("pane", pane.0)?;
            t.set("cwd", cwd.as_deref())?;
        }
        WireEventKind::PaneBell { tab, pane } => {
            if let Some(tid) = tab {
                t.set("tab", tid.0)?;
            }
            t.set("pane", pane.0)?;
        }
        WireEventKind::PaneNotification {
            tab,
            pane,
            title,
            body,
        } => {
            if let Some(tid) = tab {
                t.set("tab", tid.0)?;
            }
            t.set("pane", pane.0)?;
            t.set("title", title.as_str())?;
            t.set("body", body.as_str())?;
        }
        WireEventKind::PaneProgress {
            tab,
            pane,
            state,
            progress,
        } => {
            if let Some(tid) = tab {
                t.set("tab", tid.0)?;
            }
            t.set("pane", pane.0)?;
            t.set("state", state.as_str())?;
            if let Some(p) = progress {
                t.set("progress", *p)?;
            }
        }
        WireEventKind::PaneCommandFinished {
            tab,
            pane,
            exit_code,
            duration_ms,
        } => {
            if let Some(tid) = tab {
                t.set("tab", tid.0)?;
            }
            t.set("pane", pane.0)?;
            if let Some(code) = exit_code {
                t.set("exit_code", *code)?;
            }
            if let Some(ms) = duration_ms {
                t.set("duration_ms", *ms)?;
            }
        }
        WireEventKind::ProgramStatusChanged {
            tab,
            pane,
            record_id,
            cleared,
            status,
            effective,
        } => {
            if let Some(tid) = tab {
                t.set("tab", tid.0)?;
            }
            t.set("pane", pane.0)?;
            t.set("cleared", *cleared)?;
            if let Some(id) = record_id {
                t.set("record_id", id.as_str())?;
            }
            if let Some(st) = status {
                t.set("status", detailed_agent_table(lua, st)?)?;
            }
            if let Some(eff) = effective {
                t.set("effective", detailed_agent_table(lua, eff)?)?;
            }
            // Convenience top-level fields from `effective` (or `status` when cleared).
            if let Some(primary) = effective.as_deref().or(status.as_deref()) {
                t.set("state", primary.state.as_str())?;
                t.set("app", primary.app.as_deref())?;
                t.set("title", primary.title.as_deref())?;
                t.set("message", primary.message.as_str())?;
                if let Some(kind) = primary.kind {
                    t.set("kind", kind.as_str())?;
                }
                if let Some(progress) = primary.progress {
                    t.set("progress", progress)?;
                }
                t.set("stalled", primary.quiet_since_ms.is_some())?;
            }
        }
        WireEventKind::ProgramStatusStalled { tab, pane, status } => {
            if let Some(tid) = tab {
                t.set("tab", tid.0)?;
            }
            t.set("pane", pane.0)?;
            t.set("state", status.state.as_str())?;
            t.set("app", status.app.as_deref())?;
            t.set("title", status.title.as_deref())?;
            t.set("message", status.message.as_str())?;
            t.set("stalled", true)?;
            if let Some(q) = status.quiet_since_ms {
                t.set("quiet_since_ms", q)?;
            }
            t.set("status", detailed_agent_table(lua, status)?)?;
        }
        WireEventKind::AgentSessionChanged { tab, pane, session } => {
            if let Some(tid) = tab {
                t.set("tab", tid.0)?;
            }
            t.set("pane", pane.0)?;
            if let Some(s) = session {
                let st = lua.create_table()?;
                st.set("app", s.app.as_str())?;
                st.set("id", s.id.as_str())?;
                st.set("transcript", s.transcript.as_deref())?;
                st.set("cwd", s.cwd.as_deref())?;
                t.set("agent_session", st)?;
            }
        }
        WireEventKind::AgentTurnFinished { tab, pane, turn } => {
            if let Some(tid) = tab {
                t.set("tab", tid.0)?;
            }
            t.set("pane", pane.0)?;
            let tt = lua.create_table()?;
            tt.set("app", turn.app.as_deref())?;
            tt.set("prompt", turn.prompt.as_deref())?;
            tt.set("bytes", turn.bytes)?;
            tt.set("truncated", turn.truncated)?;
            t.set("turn", tt)?;
        }
        WireEventKind::HumanQuestionAdded {
            pane,
            id,
            title,
            question,
        } => {
            if let Some(pid) = pane {
                t.set("pane", pid.0)?;
            }
            t.set("id", id.0)?;
            t.set("title", title.as_deref())?;
            t.set("question", question.as_str())?;
        }
        WireEventKind::HumanQuestionResolved {
            pane,
            id,
            answered,
            verified,
        } => {
            if let Some(pid) = pane {
                t.set("pane", pid.0)?;
            }
            t.set("id", id.0)?;
            t.set("answered", *answered)?;
            t.set("verified", *verified)?;
        }
        WireEventKind::MailSent {
            id,
            kind,
            from_pane,
            to_pane,
            from_human,
            delivery,
        } => {
            t.set("id", id.0)?;
            t.set("kind", kind.as_str())?;
            if let Some(pid) = from_pane {
                t.set("from_pane", pid.0)?;
            }
            if let Some(pid) = to_pane {
                t.set("to_pane", pid.0)?;
            }
            t.set("from_human", *from_human)?;
            t.set("delivery", delivery.as_str())?;
        }
        WireEventKind::MailDelivered { id, to_pane } => {
            t.set("id", id.0)?;
            t.set("to_pane", to_pane.0)?;
        }
        WireEventKind::MailUpdated {
            id,
            read,
            dismissed,
        } => {
            t.set("id", id.0)?;
            t.set("read", *read)?;
            t.set("dismissed", *dismissed)?;
        }
        WireEventKind::PaneStateChanged {
            tab,
            pane,
            changed,
            removed,
        } => {
            if let Some(tid) = tab {
                t.set("tab", tid.0)?;
            }
            t.set("pane", pane.0)?;
            let ch = lua.create_table()?;
            for k in changed {
                ch.push(k.as_str())?;
            }
            t.set("changed", ch)?;
            let rm = lua.create_table()?;
            for k in removed {
                rm.push(k.as_str())?;
            }
            t.set("removed", rm)?;
        }
        WireEventKind::PaneCapabilitiesChanged { tab, pane, methods } => {
            if let Some(tid) = tab {
                t.set("tab", tid.0)?;
            }
            t.set("pane", pane.0)?;
            let ms = lua.create_table()?;
            for m in methods {
                ms.push(m.as_str())?;
            }
            t.set("methods", ms)?;
        }
    }
    Ok(t)
}
