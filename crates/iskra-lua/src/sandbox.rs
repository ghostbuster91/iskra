//! The Lua state a config runs in: a fresh one per evaluation, with a memory cap, an instruction
//! budget, no way to run programs or write files, and `require` confined to the config's
//! directory. A state whose config loaded lives on for the config's actions (`runtime.rs`).

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use iskra_config::theme_file::{resolve_theme, theme_catalog};
use iskra_config::{NamedLuaAction, ThemePalette, format_hex_rgb, value};
use mlua::chunk::ChunkMode;
use mlua::{
    Error, FromLua, Function, HookTriggers, Lua, LuaOptions, LuaString, MultiValue, StdLib, Table,
    Value, VmState,
};

use crate::runtime::{self, EventHandlerSpec, WindowCommand};
use crate::{INSTRUCTION_BUDGET, MEMORY_LIMIT_BYTES, STEP_BUDGET, convert};

/// What runs in the state, for the instruction budget and its message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Running {
    /// The config file and the modules it requires.
    Config,
    /// One step of an action or event handler: from its start or a resume to its next wait or end.
    Action,
    /// One step of an `iskra do` script.
    Script,
}

/// The instruction budget of what runs now, counted by the state's hook.
pub(crate) struct Budget {
    used: Cell<u64>,
    running: Cell<Running>,
    exhausted: Cell<bool>,
}

impl Budget {
    fn new() -> Self {
        Self {
            used: Cell::new(0),
            running: Cell::new(Running::Config),
            exhausted: Cell::new(false),
        }
    }

    /// Give `running` a full budget.
    pub(crate) fn start(&self, running: Running) {
        self.used.set(0);
        self.running.set(running);
        self.exhausted.set(false);
    }

    fn limit(&self) -> u64 {
        match self.running.get() {
            Running::Config | Running::Script => INSTRUCTION_BUDGET,
            Running::Action => STEP_BUDGET,
        }
    }
}

/// What the state's Rust functions share with whoever runs it.
pub(crate) struct Shared {
    pub budget: Budget,
    /// The config is being evaluated: actions are registered then, and only then.
    pub loading: Cell<bool>,
    /// An action or event handler is running: the window can be changed then, and only then.
    pub in_action: Cell<bool>,
    /// Running as a standalone `iskra do` CLI script rather than `config.lua` inside `iskra-gui`.
    pub script_mode: bool,
    /// Default session inherited from `$ISKRA_SESSION` in `iskra do`.
    pub default_session: Option<String>,
    /// The GUI window's currently attached session `(id, name)` for `iskra.window.session_id()`.
    pub window_session: RefCell<Option<(u64, String)>>,
    /// The actions registered, in order.
    pub actions: RefCell<Vec<NamedLuaAction>>,
    /// The openers registered with `iskra.opener`, in order.
    pub openers: RefCell<Vec<String>>,
    /// The rules of openers registered with match fields (`iskra.opener(name, { ext = ... })`),
    /// each with `lua = <name>`, in order: they go before `open.rules`.
    pub opener_rules: RefCell<Vec<value::Table>>,
    /// Event handlers registered with `iskra.on`, in registration order.
    pub handlers: RefCell<Vec<EventHandlerSpec>>,
    pub next_handler_id: Cell<u64>,
    pub handlers_changed: Cell<bool>,
    /// What actions asked of the window, for the GUI to carry out after the step.
    pub commands: RefCell<Vec<WindowCommand>>,
}

impl Shared {
    pub(crate) fn new() -> Self {
        Self {
            budget: Budget::new(),
            loading: Cell::new(true),
            in_action: Cell::new(false),
            script_mode: false,
            default_session: None,
            window_session: RefCell::new(None),
            actions: RefCell::new(Vec::new()),
            openers: RefCell::new(Vec::new()),
            opener_rules: RefCell::new(Vec::new()),
            handlers: RefCell::new(Vec::new()),
            next_handler_id: Cell::new(1),
            handlers_changed: Cell::new(false),
            commands: RefCell::new(Vec::new()),
        }
    }

    pub(crate) fn new_script(default_session: Option<String>) -> Self {
        Self {
            script_mode: true,
            default_session,
            ..Self::new()
        }
    }
}

/// How often the budget hook runs, in VM instructions.
const HOOK_INTERVAL: u32 = 10_000;

/// Runs before the config, with the budget's "exhausted" flag as its argument. A `pcall`, or a
/// `load` that calls a function for its text, must not swallow the error that ends a config which
/// ran too long, or `while true do pcall(f) end` would never end; and `load` takes source text only, because crafted bytecode can crash Lua.
const PRELUDE: &str = r##"
local exhausted = ...
local raw_pcall, raw_xpcall, raw_load, error, select = pcall, xpcall, load, error, select
local function pass(ok, ...)
  if not ok and exhausted() then error((...), 0) end
  return ok, ...
end
pcall = function(...) return pass(raw_pcall(...)) end
xpcall = function(...) return pass(raw_xpcall(...)) end
load = function(chunk, name, _, ...)
  if select("#", ...) > 0 then return pass(raw_load(chunk, name, "t", ...)) end
  return pass(raw_load(chunk, name, "t"))
end
"##;

/// Files `require` read, and the ones it looked for in vain.
#[derive(Default)]
pub(crate) struct Tracked {
    modules: Vec<PathBuf>,
    missing: Vec<PathBuf>,
}

/// A config that ran: its state, kept for its actions, and the table it returned.
pub(crate) struct Ran {
    pub lua: Lua,
    pub shared: Rc<Shared>,
    /// The returned table as a config tree.
    pub tree: value::Table,
    /// Values that could not be settings.
    pub warnings: Vec<String>,
}

pub(crate) struct Evaluated {
    /// The config that ran, or why it did not.
    pub result: Result<Ran, String>,
    /// Every module `require`d, in the order they were read.
    pub modules: Vec<PathBuf>,
    pub missing: Vec<PathBuf>,
}

/// Run a config's source, named `chunk_name` in error messages, with `dir` as its directory.
pub(crate) fn evaluate(source: &[u8], chunk_name: &str, dir: &Path) -> Evaluated {
    let tracked = Rc::new(RefCell::new(Tracked::default()));
    let result = run(source, chunk_name, dir, &tracked);
    let Tracked { modules, missing } = tracked.take();
    Evaluated {
        result,
        modules,
        missing,
    }
}

fn run(
    source: &[u8],
    chunk_name: &str,
    dir: &Path,
    tracked: &Rc<RefCell<Tracked>>,
) -> Result<Ran, String> {
    let shared = Rc::new(Shared::new());
    let lua = new_state(dir, Some(tracked), &shared)
        .map_err(|e| format!("cannot start Lua: {}", describe(&e)))?;
    shared.budget.start(Running::Config);
    let returned: Value = lua
        .load(source)
        .set_name(format!("@{chunk_name}"))
        .set_mode(ChunkMode::Text)
        .call(())
        .map_err(|e| describe(&e))?;
    shared.loading.set(false);
    let Value::Table(table) = returned else {
        return Err(format!(
            "{chunk_name} must return a table of settings, like `return {{ font = {{ size = 13 }} }}` \
             (it returned {})",
            returned.type_name()
        ));
    };
    let mut warnings = Vec::new();
    let tree = convert::config_tree(&table, &mut warnings);
    Ok(Ran {
        lua,
        shared,
        tree,
        warnings,
    })
}

pub(crate) fn new_state(
    dir: &Path,
    tracked: Option<&Rc<RefCell<Tracked>>>,
    shared: &Rc<Shared>,
) -> mlua::Result<Lua> {
    let lua = Lua::new_with(
        StdLib::TABLE
            | StdLib::STRING
            | StdLib::MATH
            | StdLib::UTF8
            | StdLib::OS
            | StdLib::COROUTINE,
        LuaOptions::default(),
    )?;
    lua.set_memory_limit(MEMORY_LIMIT_BYTES)?;

    // Global, so the coroutines actions and scripts run in are counted too.
    let hook_shared = Rc::clone(shared);
    lua.set_global_hook(
        HookTriggers::new().every_nth_instruction(HOOK_INTERVAL),
        move |_, debug| {
            let budget = &hook_shared.budget;
            budget
                .used
                .set(budget.used.get().saturating_add(u64::from(HOOK_INTERVAL)));
            let limit = budget.limit();
            if budget.used.get() <= limit {
                return Ok(VmState::Continue);
            }
            budget.exhausted.set(true);
            let source = debug.source();
            let at = match (source.short_src.as_deref(), debug.current_line()) {
                (Some(src), Some(line)) => format!("{src}:{line}: "),
                _ => String::new(),
            };
            let message = match budget.running.get() {
                Running::Config => format!(
                    "{at}the config ran too long (more than {limit} Lua instructions); is there \
                     an endless loop?"
                ),
                Running::Action => format!(
                    "{at}the action ran too long (more than {limit} Lua instructions without \
                     waiting for iskra); is there an endless loop?"
                ),
                Running::Script => format!(
                    "{at}the script ran too long (more than {limit} Lua instructions without \
                     waiting for iskra); is there an endless loop?"
                ),
            };
            Err(Error::runtime(message))
        },
    )?;

    let globals = lua.globals();
    // Only the action API yields: an action's every yield is a request to the GUI.
    let coroutine: Table = globals.get("coroutine")?;
    let yield_fn: Function = coroutine.get("yield")?;
    let isyieldable: Function = coroutine.get("isyieldable")?;
    globals.set("coroutine", Value::Nil)?;
    // Of `os`, what cannot run programs, touch files or end the process.
    let os: Table = globals.get("os")?;
    let safe_os = lua.create_table()?;
    for name in ["getenv", "date", "time", "clock", "difftime"] {
        safe_os.set(name, os.get::<Value>(name)?)?;
    }
    globals.set("os", safe_os)?;
    // Files a config reads are `require`d, so that editing them reloads it.
    globals.set("dofile", Value::Nil)?;
    globals.set("loadfile", Value::Nil)?;
    let script_mode = shared.script_mode;
    globals.set(
        "print",
        lua.create_function(move |lua, args| print(lua, args, script_mode))?,
    )?;

    let exhausted_shared = Rc::clone(shared);
    let is_exhausted =
        lua.create_function(move |_, ()| Ok(exhausted_shared.budget.exhausted.get()))?;
    lua.load(PRELUDE)
        .set_name("=prelude")
        .set_mode(ChunkMode::Text)
        .call::<()>(is_exhausted)?;

    let iskra = iskra_module(&lua, dir)?;
    runtime::install(&lua, &iskra, shared, yield_fn, isyieldable)?;
    install_require(&lua, dir, iskra, tracked, shared)?;
    Ok(lua)
}

/// `print` writes to `stdout` in `iskra do`, and to `stderr` for `config.lua` (which has no
/// terminal of its own).
fn print(lua: &Lua, args: MultiValue, to_stdout: bool) -> mlua::Result<()> {
    let tostring: Function = lua.globals().get("tostring")?;
    let parts = args
        .into_iter()
        .map(|v| Ok(tostring.call::<LuaString>(v)?.to_string_lossy()))
        .collect::<mlua::Result<Vec<String>>>()?;
    if to_stdout {
        println!("{}", parts.join("\t"));
    } else {
        eprintln!("config.lua: {}", parts.join("\t"));
    }
    Ok(())
}

fn install_require(
    lua: &Lua,
    dir: &Path,
    iskra: Table,
    tracked: Option<&Rc<RefCell<Tracked>>>,
    shared: &Rc<Shared>,
) -> mlua::Result<()> {
    let globals = lua.globals();
    let loaded = lua.create_table()?;
    loaded.set("iskra", iskra)?;
    for lib in ["string", "table", "math", "utf8", "os"] {
        loaded.set(lib, globals.get::<Value>(lib)?)?;
    }
    let loading: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    let dir = dir.to_path_buf();
    let tracked = tracked.map(Rc::clone);
    let shared = Rc::clone(shared);
    let require = lua.create_function(move |lua, name: Value| {
        let name = string_arg(lua, name, "require")?;
        let cached: Value = loaded.raw_get(name.as_str())?;
        if !cached.is_nil() {
            return Ok(cached);
        }
        if !shared.loading.get() {
            return Err(located(
                lua,
                format!(
                    "module `{name}` must be required while the config loads, not while an action runs"
                ),
            ));
        }
        let file = module_file(&name).map_err(|e| located(lua, e))?;
        if loading.borrow().contains(&name) {
            return Err(located(
                lua,
                format!("module `{name}` requires itself (through the modules it requires)"),
            ));
        }
        let candidates = [
            file.with_extension("lua"),
            file.join("init.lua"),
            Path::new("lua").join(&file).with_extension("lua"),
            Path::new("lua").join(&file).join("init.lua"),
        ];
        let Some(rel) = candidates.iter().find(|rel| dir.join(rel).is_file()) else {
            if let Some(tracked) = &tracked {
                tracked
                    .borrow_mut()
                    .missing
                    .extend(candidates.iter().map(|rel| dir.join(rel)));
            }
            let tried: Vec<String> = candidates.iter().map(|c| c.display().to_string()).collect();
            return Err(located(
                lua,
                format!(
                    "module `{name}` not found in {} (tried {})",
                    dir.display(),
                    tried.join(", ")
                ),
            ));
        };
        let path = dir.join(rel);
        if let Some(tracked) = &tracked {
            tracked.borrow_mut().modules.push(path.clone());
        }
        let source = std::fs::read(&path)
            .map_err(|e| located(lua, format!("cannot read {}: {e}", path.display())))?;
        loading.borrow_mut().insert(name.clone());
        let result = lua
            .load(source)
            .set_name(format!("@{}", rel.display()))
            .set_mode(ChunkMode::Text)
            .call::<Value>(name.as_str());
        loading.borrow_mut().remove(&name);
        let value = match result? {
            Value::Nil => Value::Boolean(true),
            value => value,
        };
        loaded.raw_set(name, value.clone())?;
        Ok(value)
    })?;
    globals.set("require", require)
}

/// The path a module name stands for, relative to a search directory: `"theme.local"` is
/// `theme/local`. Only plain names are allowed, so a module can never be outside the config's
/// directory.
fn module_file(name: &str) -> Result<PathBuf, String> {
    let plain = |segment: &str| {
        !segment.is_empty()
            && segment
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    };
    if !name.split('.').all(plain) {
        return Err(format!(
            "module name `{name}` must be names of letters, digits, `_` and `-` separated by \
             dots; modules load only from the config's directory"
        ));
    }
    Ok(name.split('.').collect())
}

/// An error raised by a Rust function, located at the Lua line that called it (as Lua's own
/// `luaL_error` does).
pub(crate) fn located(lua: &Lua, message: impl Display) -> Error {
    let at = lua.inspect_stack(1, |debug| {
        let src = debug.source().short_src.map(|s| s.into_owned());
        (src, debug.current_line())
    });
    match at {
        Some((Some(src), Some(line))) => Error::runtime(format!("{src}:{line}: {message}")),
        _ => Error::runtime(message),
    }
}

/// The name `function` was called with. mlua's own conversion fails before the function runs,
/// too early for [`located`].
fn string_arg(lua: &Lua, value: Value, function: &str) -> mlua::Result<String> {
    let got = value.type_name();
    String::from_lua(value, lua).map_err(|_| {
        located(
            lua,
            format!("{function}: expected a name (text), got {got}"),
        )
    })
}

/// `require("iskra")`: what a config can ask about where it runs.
fn iskra_module(lua: &Lua, dir: &Path) -> mlua::Result<Table> {
    let iskra = lua.create_table()?;
    iskra.set("config_dir", dir.to_string_lossy().as_ref())?;
    iskra.set("hostname", hostname())?;
    iskra.set(
        "env",
        lua.create_function(|lua, name: Value| {
            let name = string_arg(lua, name, "iskra.env")?;
            Ok(std::env::var(name).ok())
        })?,
    )?;
    iskra.set(
        "config",
        lua.create_function(|lua, ()| config_skeleton(lua))?,
    )?;

    let themes = lua.create_table()?;
    themes.set(
        "list",
        lua.create_function(|_, ()| {
            Ok(theme_catalog()
                .into_iter()
                .map(|entry| entry.name)
                .collect::<Vec<String>>())
        })?,
    )?;
    themes.set(
        "resolve",
        lua.create_function(|lua, name: Value| {
            let name = string_arg(lua, name, "iskra.themes.resolve")?;
            let theme = resolve_theme(&name).map_err(|e| located(lua, e))?;
            theme_table(lua, &theme)
        })?,
    )?;
    iskra.set("themes", themes)?;
    Ok(iskra)
}

/// The machine's host name, for configs that differ between machines.
fn hostname() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|h| h.trim().to_string())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .filter(|h| !h.is_empty())
}

/// `iskra.config()`: every section as an empty table, so `cfg.font.size = 13` needs no
/// `cfg.font = {}` first.
fn config_skeleton(lua: &Lua) -> mlua::Result<Table> {
    let cfg = lua.create_table()?;
    for section in [
        "font",
        "window",
        "terminal",
        "sidebar",
        "copy_mode",
        "mouse",
        "editor",
        "open",
        "flash",
        "graphics",
        "shader",
        "worktree",
        "projects",
        "history",
        "remote",
        "layouts",
        "commands",
    ] {
        cfg.set(section, lua.create_table()?)?;
    }
    let history: mlua::Table = cfg.get("history")?;
    history.set("keys", lua.create_table()?)?;
    let theme = lua.create_table()?;
    theme.set("chrome", lua.create_table()?)?;
    cfg.set("theme", theme)?;
    let keys = lua.create_table()?;
    keys.set("direct", lua.create_table()?)?;
    keys.set("leader_bindings", lua.create_table()?)?;
    cfg.set("keys", keys)?;
    let notifications = lua.create_table()?;
    notifications.set("approve_keys", lua.create_table()?)?;
    cfg.set("notifications", notifications)?;
    let agents = lua.create_table()?;
    agents.set("adapters", lua.create_table()?)?;
    cfg.set("agents", agents)?;
    Ok(cfg)
}

/// A theme as Lua sees it: `#rrggbb` strings, `palette` holding the 16 ANSI colors.
pub(crate) fn theme_table(lua: &Lua, theme: &ThemePalette) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("name", theme.name.as_str())?;
    t.set("foreground", format_hex_rgb(theme.foreground))?;
    t.set("background", format_hex_rgb(theme.background))?;
    t.set("cursor", format_hex_rgb(theme.cursor))?;
    let palette: Vec<String> = theme.ansi_16.iter().copied().map(format_hex_rgb).collect();
    t.set("palette", palette)?;
    Ok(t)
}

/// A Lua error as one line for a toast: the message with its file and line, without mlua's
/// wrapping and Rust tracebacks.
pub(crate) fn describe(err: &Error) -> String {
    match err {
        Error::CallbackError { cause, .. } => describe(cause),
        Error::WithContext { context, cause } => format!("{context}: {}", describe(cause)),
        // An error in a coroutine (an action) comes with Lua's traceback; the message has the
        // file and line already.
        Error::RuntimeError(message) => message
            .split_once("\nstack traceback:")
            .map_or(message.as_str(), |(head, _)| head)
            .to_string(),
        Error::SyntaxError { message, .. } => message.clone(),
        Error::MemoryError(_) => format!(
            "Lua ran out of memory: a config and its actions may hold {} MiB of memory",
            MEMORY_LIMIT_BYTES >> 20
        ),
        other => other.to_string(),
    }
}
