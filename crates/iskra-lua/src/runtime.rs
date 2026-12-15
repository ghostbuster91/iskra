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

use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use iskra_config::theme_file::resolve_theme;
use iskra_config::{
    ChromeOverrides, Config, ConfigAction, NamedLuaAction, ThemePalette, parse_action,
    split_shell_words, value,
};
use iskra_proto::{
    PaneId, PaneOverview, SessionOverview, SplitAxis, TabId, WireAgentStatus, WirePickOption,
    WireReply, WireRequest, WireUiPromptKind, WireUiPromptResult, check_pane_env,
};
use mlua::chunk::ChunkMode;
use mlua::thread::ThreadStatus;
use mlua::{Function, IntoLuaMulti, Lua, MultiValue, Table, Thread, UserData, Value};

use crate::convert;
use crate::sandbox::{Running, Shared, describe, located};

/// Registry keys of the Lua state.
const ACTIONS_KEY: &str = "iskra.actions";
const PANE_KEY: &str = "iskra.Pane";
const TAB_KEY: &str = "iskra.Tab";

/// Size of a session `iskra.new_session` starts; a window showing it resizes it.
const NEW_SESSION_GRID: (u16, u16) = (80, 24);
/// Most items `iskra.ui.pick` reads from `items`, so a metamethod table cannot grow Rust memory
/// without bound.
const MAX_PICK_ITEMS: usize = 10_000;
/// Most arguments a `cmd` option may carry.
const MAX_COMMAND_ARGS: usize = 1_024;

/// One run of an action. The GUI numbers them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TaskId(pub u64);

/// Where an action was started: the window's session, tab and focused pane, when it has them.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ActionContext {
    pub session: Option<(u64, String)>,
    /// `(id, slot, name)`.
    pub tab: Option<(u64, usize, String)>,
    pub pane: Option<PaneInfo>,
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

/// What a waiting action asks of the GUI.
#[derive(Debug, Clone, PartialEq)]
pub enum HostRequest {
    /// Send this to the daemon as a `ClientMsg::Request`; resume with [`Resume::Reply`].
    Server(WireRequest),
    /// Show this prompt; resume with [`Resume::Prompt`].
    Prompt(WireUiPromptKind),
}

/// The answer an action waited for.
#[derive(Debug, Clone, PartialEq)]
pub enum Resume {
    Reply(WireReply),
    Prompt(WireUiPromptResult),
}

/// Where a run of an action got to.
#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// Waiting for this; resume it with the answer ([`LuaRuntime::resume`]).
    Waiting(HostRequest),
    Finished,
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
    /// Show this theme, in the window and on the daemon's panes.
    SetTheme(ThemePalette),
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
    /// The text typed, or `nil`.
    Input,
    /// `value, index` (both lists with `multi`), or `nil`.
    Pick {
        multi: bool,
    },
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
        }
    }

    /// The registered actions, in order.
    pub fn actions(&self) -> Vec<NamedLuaAction> {
        self.shared.actions.borrow().clone()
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
    }

    /// What the steps run so far asked of the window, in order.
    pub fn take_commands(&mut self) -> Vec<WindowCommand> {
        self.shared.commands.take()
    }

    fn step(&mut self, task: TaskId, thread: Thread, args: MultiValue) -> Step {
        self.shared.budget.start(Running::Action);
        self.shared.in_action.set(true);
        let resumed = thread.resume::<MultiValue>(args);
        self.shared.in_action.set(false);
        let yielded = match resumed {
            Err(e) => return Step::Failed(describe(&e)),
            Ok(_) if thread.status() != ThreadStatus::Resumable => return Step::Finished,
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
            None => Step::Failed("an action yielded something that is not an iskra request".into()),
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
            in_action(lua, &run, "iskra.action_run")?;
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
    iskra.set("window", window_module(lua, shared)?)?;

    let host = host_table(lua)?;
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

fn in_action(lua: &Lua, shared: &Shared, what: &str) -> mlua::Result<()> {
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

/// `iskra.window`: what an action changes about the window it runs for.
fn window_module(lua: &Lua, shared: &Rc<Shared>) -> mlua::Result<Table> {
    let window = lua.create_table()?;
    let add = |name: &'static str, f: WindowFn| -> mlua::Result<()> {
        let shared = Rc::clone(shared);
        let what = format!("iskra.window.{name}");
        window.set(
            name,
            lua.create_function(move |lua, args: MultiValue| {
                in_action(lua, &shared, &what)?;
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
    add("set_theme", |args| match args.into_iter().next() {
        Some(Value::String(name)) => {
            resolve_theme(&name.to_string_lossy()).map(WindowCommand::SetTheme)
        }
        Some(Value::Table(colors)) => theme_from_table(&colors).map(WindowCommand::SetTheme),
        _ => Err("expected a theme name or a table of colors".into()),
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
fn host_table(lua: &Lua) -> mlua::Result<Table> {
    let host = lua.create_table()?;
    let add = |name: &str, f: fn(MultiValue) -> Result<Pending, String>| -> mlua::Result<()> {
        host.set(
            name,
            lua.create_function(move |lua, args: MultiValue| match f(args) {
                Ok(pending) => Ok((Value::UserData(lua.create_userdata(pending)?), None)),
                Err(problem) => Ok((Value::Nil, Some(problem))),
            })?,
        )
    };
    add("split", build_split)?;
    add("send", build_send)?;
    add("capture", build_capture)?;
    add("focus", |args| {
        let pane = self_pane(&mut args.into_iter())?;
        Ok(server(WireRequest::FocusPane { pane }, Answer::Nothing))
    })?;
    add("close", |args| {
        let pane = self_pane(&mut args.into_iter())?;
        Ok(server(
            WireRequest::ClosePane {
                session: None,
                pane: Some(pane),
            },
            Answer::Nothing,
        ))
    })?;
    add("rename_tab", |args| {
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
    add("close_tab", |args| {
        let tab = self_tab(&mut args.into_iter())?;
        Ok(server(
            WireRequest::CloseTab {
                session: None,
                tab: Some(tab),
            },
            Answer::Nothing,
        ))
    })?;
    add("new_session", build_new_session)?;
    add("new_tab", build_new_tab)?;
    add("popup", build_popup)?;
    add("close_popup", |_| {
        Ok(server(
            WireRequest::ClosePopup { session: None },
            Answer::Nothing,
        ))
    })?;
    add("overview", |_| {
        Ok(server(WireRequest::GetOverview, Answer::Overview))
    })?;
    add("input", build_input)?;
    add("pick", build_pick)?;
    Ok(host)
}

fn server(request: WireRequest, answer: Answer) -> Pending {
    Pending {
        request: HostRequest::Server(request),
        answer,
    }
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
            command: opts.command("cmd")?.unwrap_or_default(),
            env: opts.env("env")?,
            pinned: false,
            hidden: false,
        },
        Answer::Session { name },
    ))
}

fn build_new_tab(args: MultiValue) -> Result<Pending, String> {
    let opts = Opts::new(
        table_arg(args.into_iter().next(), "options")?,
        &["name", "session", "cwd", "cmd", "env", "focus"],
    )?;
    Ok(server(
        WireRequest::NewTab {
            session: opts.string("session")?,
            name: opts.string("name")?,
            cwd: opts.string("cwd")?,
            command: opts.command("cmd")?,
            env: opts.env("env")?,
            focus: opts.bool("focus")?.unwrap_or(true),
        },
        Answer::Tab,
    ))
}

fn build_popup(args: MultiValue) -> Result<Pending, String> {
    let opts = Opts::new(
        table_arg(args.into_iter().next(), "options")?,
        &["width", "height", "cwd", "cmd", "env"],
    )?;
    let percent = |key: &str, default: u8| -> Result<u8, String> {
        match opts.integer(key)? {
            None => Ok(default),
            Some(n) if (1..=100).contains(&n) => Ok(n as u8),
            Some(_) => Err(format!("`{key}` is a percentage of the window, 1 to 100")),
        }
    };
    Ok(server(
        WireRequest::OpenPopup {
            session: None,
            width_pct: percent("width", 85)?,
            height_pct: percent("height", 80)?,
            cwd: opts.string("cwd")?,
            command: opts.command("cmd")?,
            env: opts.env("env")?,
        },
        Answer::Pane,
    ))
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
    Ok(pane)
}

/// `iskra.overview()`: every session, its tabs and their panes.
fn overview_table(lua: &Lua, sessions: &[SessionOverview]) -> mlua::Result<Table> {
    let list = lua.create_table()?;
    for s in sessions.iter().filter(|s| !s.hidden) {
        let session = lua.create_table()?;
        session.set("id", s.id.0)?;
        session.set("name", s.name.as_str())?;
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
