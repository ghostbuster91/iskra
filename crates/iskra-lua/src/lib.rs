//! `config.lua`: the user's config written in Lua, a drop-in for `config.toml` (ADR-0022).
//!
//! The file returns a table shaped like `config.toml` (`return { font = { size = 13 } }`). It
//! runs in a fresh, sandboxed Lua 5.4 state with a memory cap and an instruction budget, can
//! `require` modules from its own directory, and gets read-only helpers from
//! `require("iskra")`. The table it returns is read into the same tree TOML is read into and
//! validated by [`Config::from_table`], so both formats share every default and warning.
//!
//! Only `iskra-gui` and `iskra` link this crate. The daemon never runs Lua: a client that
//! evaluated a config sends the daemon its part with `ClientMsg::ApplyServerConfig`.
//!
//! A config can also register actions (`iskra.action`): the state it ran in then lives on as a
//! [`LuaRuntime`], which the GUI uses to run them (ADR-0023).

// A Lua error in a user's config must end as a message, never as a panic in the GUI.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable
)]

mod convert;
mod runtime;
mod sandbox;
mod script;

use std::fmt;
use std::path::{Path, PathBuf};

use iskra_config::{Config, ConfigFormat, shadowed_config_warning};

pub use runtime::{
    ActionContext, EventSub, HostRequest, LocalEvent, LuaRuntime, OpenReport, OpenRequest,
    OpenerContext, OpenerOutcome, PaneInfo, Resume, Step, TaskId, ThemeScope, WaitOutcome,
    WaitRequest, WindowCommand,
};
pub use script::{ScriptEnv, ScriptHost, drive, run_opener, run_script};

/// Most memory a config and its actions may hold.
pub const MEMORY_LIMIT_BYTES: usize = 16 * 1024 * 1024;
/// Most Lua VM instructions one evaluation of a config may run: well under a second, and far
/// more than any config needs.
pub const INSTRUCTION_BUDGET: u64 = 10_000_000;
/// Most Lua VM instructions an action may run between two waits (its start, each answer from
/// the daemon or the user): a few milliseconds of the GUI's loop.
pub const STEP_BUDGET: u64 = 1_000_000;
/// Most runs of actions that may wait for an answer at once.
pub const MAX_WAITING_ACTIONS: usize = 16;

/// A config that loaded, possibly with warnings about settings that were left at defaults.
#[derive(Debug)]
pub struct LoadedConfig {
    pub config: Config,
    pub warnings: Vec<String>,
    /// The files the config was read from, to watch for changes: the config file first, then
    /// every module it `require`d, then where it looked for the ones there are not.
    pub files: Vec<PathBuf>,
    /// The Lua state of a `config.lua` that registered actions, event handlers or openers, to
    /// run them; `None` for a `config.toml` or a `config.lua` that registered none.
    pub runtime: Option<LuaRuntime>,
}

/// A config that could not be loaded at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    /// What went wrong, with the file and line when Lua knows them.
    pub message: String,
    /// The files read or looked for before it failed, to watch so that fixing any of them
    /// loads the config again.
    pub files: Vec<PathBuf>,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ConfigError {}

/// Load a config file in either format, told by its extension ([`ConfigFormat`]). A file that
/// does not exist gives the defaults.
pub fn load_config_file(path: &Path) -> Result<LoadedConfig, ConfigError> {
    let mut loaded = match ConfigFormat::of(path) {
        ConfigFormat::Toml => match Config::load_from_path(path) {
            Ok((config, warnings)) => LoadedConfig {
                config,
                warnings,
                files: vec![path.to_path_buf()],
                runtime: None,
            },
            Err(message) => {
                return Err(ConfigError {
                    message,
                    files: vec![path.to_path_buf()],
                });
            }
        },
        ConfigFormat::Lua => load_lua_config(path)?,
    };
    if let Some(warning) = shadowed_config_warning(path) {
        loaded.warnings.insert(0, warning);
    }
    Ok(loaded)
}

/// Evaluate a `config.lua`. Modules it `require`s are looked for in its directory and in a
/// `lua/` directory beside it.
pub fn load_lua_config(path: &Path) -> Result<LoadedConfig, ConfigError> {
    let source = match std::fs::read(path) {
        Ok(source) => source,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(LoadedConfig {
                config: Config::default(),
                warnings: Vec::new(),
                files: vec![path.to_path_buf()],
                runtime: None,
            });
        }
        Err(e) => {
            return Err(ConfigError {
                message: format!("failed to read {}: {e}", path.display()),
                files: vec![path.to_path_buf()],
            });
        }
    };
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    let chunk_name = path
        .file_name()
        .map_or_else(|| "config.lua".into(), |n| n.to_string_lossy());
    let evaluated = sandbox::evaluate(&source, &chunk_name, dir);
    let mut files = vec![path.to_path_buf()];
    files.extend(evaluated.modules);
    // Also when the config did without them (`pcall(require, "local")`).
    files.extend(evaluated.missing);
    match evaluated.result {
        Ok(sandbox::Ran {
            lua,
            shared,
            mut tree,
            mut warnings,
        }) => {
            let runtime = LuaRuntime::new(lua, shared);
            let actions = runtime.actions();
            let openers = runtime.openers();
            let keep_runtime =
                !actions.is_empty() || runtime.has_handlers() || runtime.has_openers();
            if let Err(w) = prepend_opener_rules(&mut tree, runtime.opener_rules()) {
                warnings.push(w);
            }
            let (config, schema_warnings) =
                Config::from_table_in(&tree, Some(dir), actions, &openers);
            warnings.extend(schema_warnings);
            Ok(LoadedConfig {
                runtime: keep_runtime.then_some(runtime),
                config,
                warnings,
                files,
            })
        }
        Err(message) => Err(ConfigError { message, files }),
    }
}

/// Put the rules of openers registered with match fields ahead of `open.rules`: they are
/// tried first, in the order they were registered.
fn prepend_opener_rules(
    tree: &mut iskra_config::value::Table,
    rules: Vec<iskra_config::value::Table>,
) -> Result<(), String> {
    use iskra_config::value::{Table, Value};
    if rules.is_empty() {
        return Ok(());
    }
    let open = tree
        .entry("open".to_string())
        .or_insert_with(|| Value::Table(Table::new()));
    let Value::Table(open) = open else {
        return Err("`open` must be a table; the matched openers are left out".to_string());
    };
    let mut all: Vec<Value> = rules.into_iter().map(Value::Table).collect();
    match open.remove("rules") {
        None => {}
        Some(Value::Array(items)) => all.extend(items),
        Some(Value::Table(t)) if t.is_empty() => {}
        Some(other) => {
            open.insert("rules".to_string(), other);
            return Err(
                "`open.rules` must be a list of rules; the matched openers are left out"
                    .to_string(),
            );
        }
    }
    open.insert("rules".to_string(), Value::Array(all));
    Ok(())
}

/// The well-commented starter `config.lua` written by `iskra config init --lua`.
pub fn default_config_lua() -> &'static str {
    include_str!("../config.default.lua")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_type_file_lists_every_event() {
        let types = include_str!("../../../contrib/lua/iskra.meta.lua");
        for name in iskra_proto::WireEventKind::ALL_NAMES {
            assert!(types.contains(&format!("---| \"{name}\"\n")), "{name}");
        }
    }
    use iskra_config::{CommandTarget, ThemePalette, default_config_toml, format_hex_rgb};

    /// A config directory of its own, removed afterwards.
    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let dir =
                std::env::temp_dir().join(format!("iskra-lua-test-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn write(&self, rel: &str, contents: &str) -> PathBuf {
            let path = self.0.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, contents).unwrap();
            path
        }

        fn load(&self, lua: &str) -> Result<LoadedConfig, ConfigError> {
            load_config_file(&self.write("config.lua", lua))
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_lua_config_reads_exactly_like_the_same_toml() {
        let toml = r##"
[font]
family = "Fira Code"
size = 14.5

[window]
width = 1000
padding = 4

[theme]
name = "tokyo-night"
color1 = "#ff0000"
palette = ["#000000", "#111111"]

[theme.chrome]
active_border = "#00ff00"
inactive_dim_alpha = 0.15

[keys]
leader = "ctrl+a"
passthrough = []

[keys.direct]
"ctrl+shift+g" = "run:lazygit"
"alt+1" = "none"

[keys.leader_bindings]
r = "reload_config"
"[" = "enter_copy_mode"

[commands.lazygit]
run = "lazygit"

[commands.log]
run = ["sh", "-c", "git log | less"]
in = "split_vertical"

[worktree]
copy_files = []
post_create = ["direnv allow"]

[agents]
stall_after = "90s"

[agents.adapters.claude-code]
fork = ["claude", "--resume", "{id}"]

[layouts.dev]
panes = [
  { command = "nvim", focus = true },
  { split = "horizontal", ratio = 0.6, command = "<agent>" },
]
"##;
        let lua = r##"
local accent = "#00ff00"
local function seconds(n) return n .. "s" end
return {
  font = { family = "Fira Code", size = 14.5 },
  -- Lua arithmetic gives floats; whole ones fit integer settings.
  window = { width = 2000 / 2, padding = 4 },
  theme = {
    name = "tokyo-night",
    color1 = "#ff0000",
    palette = { "#000000", "#111111" },
    chrome = { active_border = accent, inactive_dim_alpha = 0.15 },
  },
  keys = {
    leader = "ctrl+a",
    passthrough = {},
    direct = { ["ctrl+shift+g"] = "run:lazygit", ["alt+1"] = "none" },
    leader_bindings = { r = "reload_config", ["["] = "enter_copy_mode" },
  },
  commands = {
    lazygit = { run = "lazygit" },
    log = { run = { "sh", "-c", "git log | less" }, ["in"] = "split_vertical" },
  },
  worktree = { copy_files = {}, post_create = { "direnv allow" } },
  agents = {
    stall_after = seconds(90),
    adapters = { ["claude-code"] = { fork = { "claude", "--resume", "{id}" } } },
  },
  layouts = {
    dev = {
      panes = {
        { command = "nvim", focus = true },
        { split = "horizontal", ratio = 0.6, command = "<agent>" },
      },
    },
  },
}
"##;
        let (from_toml, toml_warnings) = Config::parse_toml(toml).unwrap();
        assert!(toml_warnings.is_empty(), "{toml_warnings:?}");
        let dir = Dir::new("parity");
        let loaded = dir.load(lua).unwrap();
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        assert_eq!(loaded.config, from_toml);
        assert_eq!(loaded.config.window.width, 1000);
        assert_ne!(loaded.config.commands[1].target, CommandTarget::Popup);
        assert_eq!(loaded.files, vec![dir.0.join("config.lua")]);
    }

    #[test]
    fn the_starter_config_lua_is_the_starter_config_toml() {
        let dir = Dir::new("starter");
        let loaded = dir.load(default_config_lua()).unwrap();
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        let (from_toml, _) = Config::parse_toml(&default_config_toml()).unwrap();
        assert_eq!(loaded.config, from_toml);
    }

    #[test]
    fn modules_load_from_the_config_directory_and_are_watched() {
        let dir = Dir::new("require");
        let theme = dir.write("theme_local.lua", "return { name = 'nord' }\n");
        let keys = dir.write("lua/keys.lua", "return { leader = 'ctrl+a' }\n");
        let font = dir.write("parts/font/init.lua", "return { size = 15 }\n");
        let loaded = dir
            .load(
                "local theme = require('theme_local')\n\
                 assert(require('theme_local') == theme, 'a module loads once')\n\
                 return { theme = theme, keys = require('keys'), font = require('parts.font') }\n",
            )
            .unwrap();
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        assert_eq!(loaded.config.theme.name, "nord");
        assert_eq!(loaded.config.keys.leader.as_ref().unwrap().key, "a");
        assert_eq!(loaded.config.font.size, 15.0);
        assert_eq!(
            loaded.files,
            vec![dir.0.join("config.lua"), theme, keys, font],
            "the config, then each module once, in the order required"
        );
    }

    #[test]
    fn require_never_reaches_outside_the_config_directory() {
        let dir = Dir::new("escape");
        for name in ["../secret", "/etc/passwd", "a..b", ".hidden", "a/b"] {
            let err = dir.load(&format!("return require({name:?})")).unwrap_err();
            assert!(
                err.message.contains("must be names of letters"),
                "{name}: {}",
                err.message
            );
        }
    }

    #[test]
    fn a_missing_module_names_where_it_was_looked_for_so_creating_it_reloads() {
        let dir = Dir::new("missing");
        let err = dir.load("return require('later')").unwrap_err();
        assert!(
            err.message
                .starts_with("config.lua:1: module `later` not found"),
            "{}",
            err.message
        );
        assert!(err.files.contains(&dir.0.join("config.lua")));
        assert!(err.files.contains(&dir.0.join("later.lua")));
        assert!(err.files.contains(&dir.0.join("lua/later.lua")));
    }

    #[test]
    fn an_optional_module_is_watched_before_it_exists() {
        let dir = Dir::new("optional");
        let config = "local ok, font = pcall(require, 'local')\n\
                      return { font = ok and font or { size = 14 } }";
        let loaded = dir.load(config).unwrap();
        assert_eq!(loaded.config.font.size, 14.0);
        assert!(loaded.files.contains(&dir.0.join("local.lua")));
        assert!(loaded.files.contains(&dir.0.join("lua/local.lua")));
        let module = dir.write("lua/local.lua", "return { size = 15 }\n");
        let loaded = dir.load(config).unwrap();
        assert_eq!(loaded.config.font.size, 15.0);
        assert_eq!(loaded.files, [dir.0.join("config.lua"), module]);
    }

    #[test]
    fn a_relative_theme_file_is_looked_for_beside_the_config() {
        let dir = Dir::new("theme-file");
        dir.write("themes/mine", "background = #123456\n");
        let toml = dir.write("config.toml", "[theme]\nfile = \"themes/mine\"\n");
        let from_toml = load_config_file(&toml).unwrap();
        let from_lua = dir
            .load("return { theme = { file = 'themes/mine' } }")
            .unwrap();
        for loaded in [from_toml, from_lua] {
            assert!(!loaded.warnings.iter().any(|w| w.contains("theme.file")));
            let background = loaded.config.theme.background;
            assert_eq!((background.r, background.g), (0x12, 0x34));
        }
    }

    #[test]
    fn errors_name_the_file_and_line() {
        let dir = Dir::new("errors");
        let err = dir.load("return {\n  font = { size = }\n}\n").unwrap_err();
        assert!(err.message.starts_with("config.lua:2:"), "{}", err.message);

        dir.write("lua/broken.lua", "local x = nil\nreturn x.field\n");
        let err = dir.load("return { font = require('broken') }").unwrap_err();
        assert!(
            err.message
                .starts_with("lua/broken.lua:2: attempt to index"),
            "{}",
            err.message
        );

        let err = dir
            .load("local iskra = require('iskra')\nreturn { theme = iskra.themes.resolve('no-such-theme') }")
            .unwrap_err();
        assert!(
            err.message
                .starts_with("config.lua:2: unknown theme `no-such-theme`"),
            "{}",
            err.message
        );

        for (call, function) in [
            ("require(nil)", "require"),
            ("iskra.env({})", "iskra.env"),
            ("iskra.themes.resolve()", "iskra.themes.resolve"),
        ] {
            let err = dir
                .load(&format!(
                    "local iskra = require('iskra')\nreturn {{ {call} }}"
                ))
                .unwrap_err();
            let expected = format!("config.lua:2: {function}: expected a name");
            assert!(err.message.starts_with(&expected), "{}", err.message);
        }

        let err = dir.load("return 42").unwrap_err();
        assert!(
            err.message.contains("must return a table"),
            "{}",
            err.message
        );
    }

    #[test]
    fn an_endless_loop_ends_in_an_error_even_inside_pcall() {
        let dir = Dir::new("loop");
        let err = dir.load("while true do end").unwrap_err();
        assert!(
            err.message
                .starts_with("config.lua:1: the config ran too long"),
            "{}",
            err.message
        );
        let err = dir
            .load("while true do pcall(function() while true do end end) end")
            .unwrap_err();
        assert!(err.message.contains("ran too long"), "{}", err.message);
        let err = dir
            .load("while true do xpcall(function() while true do end end, tostring) end")
            .unwrap_err();
        assert!(err.message.contains("ran too long"), "{}", err.message);
        // Bounded, so that the test fails instead of hanging when `load` swallows the error.
        for args in ["", ", 'name', 't', {}"] {
            let reader = "function() while true do end end";
            let err = dir
                .load(&format!(
                    "for _ = 1, 3 do load({reader}{args}) end return {{}}"
                ))
                .unwrap_err();
            assert!(err.message.contains("ran too long"), "{}", err.message);
        }
        // Text that is wrong is still an answer, not an error.
        dir.load("local f, e = load('x =')\nassert(not f and e)\nreturn {}")
            .expect("a syntax error to handle");
    }

    #[test]
    fn a_config_that_eats_memory_ends_in_an_error() {
        let dir = Dir::new("memory");
        let err = dir
            .load("local t = {}\nwhile true do t[#t + 1] = string.rep('a', 1024 * 1024) end")
            .unwrap_err();
        assert!(err.message.contains("MiB of memory"), "{}", err.message);
    }

    #[test]
    fn a_config_cannot_run_programs_touch_files_or_load_bytecode() {
        let dir = Dir::new("sandbox");
        let loaded = dir
            .load(
                "assert(io == nil and os.execute == nil and os.exit == nil and os.remove == nil)\n\
                 assert(dofile == nil and loadfile == nil and debug == nil and package == nil)\n\
                 assert(coroutine == nil, 'only the action API yields')\n\
                 assert(os.getenv('HOME') == require('iskra').env('HOME'))\n\
                 assert(load(string.dump(function() return 1 end)) == nil, 'bytecode is refused')\n\
                 assert(load('return 1 + 1')() == 2, 'text chunks load')\n\
                 return {}",
            )
            .unwrap();
        assert_eq!(loaded.config, Config::default());
    }

    #[test]
    fn values_that_cannot_be_settings_are_left_out_with_a_warning() {
        let dir = Dir::new("values");
        let loaded = dir
            .load(
                "local cyclic = { name = 'nord' }\ncyclic.chrome = cyclic\n\
                 return {\n\
                   font = { size = 14, family = function() end },\n\
                   theme = cyclic,\n\
                   keys = { passthrough = { 'nvim', [5] = 'vim' } },\n\
                 }",
            )
            .unwrap();
        assert_eq!(
            loaded.warnings,
            vec![
                "`font.family`: a function is not a setting (settings are strings, numbers, \
                 booleans and tables)",
                "`keys.passthrough`: is neither a list (`{ a, b }`) nor a table of named \
                 settings (`{ name = value }`)",
                "`theme.chrome`: contains itself",
            ]
        );
        assert_eq!(loaded.config.font.size, 14.0, "the rest still applies");
        assert_eq!(loaded.config.theme.name, "nord");
    }

    #[test]
    fn the_iskra_module_answers_about_the_config_and_themes() {
        let dir = Dir::new("module");
        let loaded = dir
            .load(
                "local iskra = require('iskra')\n\
                 local nord = iskra.themes.resolve('nord')\n\
                 local listed = false\n\
                 for _, name in ipairs(iskra.themes.list()) do listed = listed or name == 'kanagawa' end\n\
                 assert(listed, 'built-in themes are listed')\n\
                 local cfg = iskra.config()\n\
                 cfg.font.size = 15\n\
                 cfg.theme.chrome.active_border = nord.palette[5]\n\
                 cfg.notifications.approve_keys.claude = 'y'\n\
                 cfg.agents.adapters['claude-code'] = { bin = 'claude' }\n\
                 cfg.window.padding = #nord.palette\n\
                 cfg.shader.path = iskra.config_dir .. '/glow.glsl'\n\
                 return cfg",
            )
            .unwrap();
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        let nord = ThemePalette::nord();
        assert_eq!(
            loaded.config.chrome_overrides.active_border,
            Some(nord.ansi_16[4])
        );
        assert_eq!(format_hex_rgb(nord.ansi_16[4]).len(), 7);
        assert_eq!(loaded.config.window.padding, 16.0);
        assert_eq!(loaded.config.font.size, 15.0);
        assert_eq!(
            loaded.config.shader.path,
            Some(format!("{}/glow.glsl", dir.0.display()))
        );
    }

    #[test]
    fn the_config_a_script_starts_from_has_every_section() {
        let dir = Dir::new("sections");
        let documented = iskra_config::default_config_toml();
        let sections: Vec<&str> = documented
            .lines()
            .filter_map(|l| {
                l.trim_start_matches("# ")
                    .strip_prefix('[')?
                    .strip_suffix(']')
            })
            .filter_map(|name| name.trim_matches('[').split(['.', ']']).next())
            .collect();
        assert!(sections.contains(&"remote") && sections.contains(&"layouts"));
        let mut script = "local cfg = require('iskra').config()\n".to_string();
        for name in sections {
            script += &format!("assert(type(cfg.{name}) == 'table', '{name}')\n");
        }
        script += "cfg.remote.hosts = { 'box' }\nreturn cfg";
        let loaded = dir.load(&script).unwrap();
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        assert_eq!(loaded.config.remote.hosts, ["box"]);
    }

    #[test]
    fn a_shared_table_dag_stops_at_the_value_limit() {
        let dir = Dir::new("dag");
        let loaded = dir
            .load(
                "local t = { a = 1 }\n\
                 for i = 1, 30 do t = { l = t, r = t } end\n\
                 return { font = { size = 14 }, dag = t }\n",
            )
            .unwrap();
        assert!(
            loaded
                .warnings
                .iter()
                .any(|w| w.contains("remaining entries ignored")),
            "{:?}",
            loaded.warnings
        );
    }

    #[test]
    fn config_lua_beside_config_toml_warns_that_the_toml_is_ignored() {
        let dir = Dir::new("shadow");
        dir.write("config.toml", "[font]\nsize = 20\n");
        // Missing config.lua beside config.toml must not claim config.toml is shadowed.
        let missing = load_config_file(&dir.0.join("config.lua")).unwrap();
        assert!(missing.warnings.is_empty(), "{:?}", missing.warnings);
        let loaded = dir.load("return { font = { size = 13 } }").unwrap();
        assert_eq!(loaded.config.font.size, 13.0);
        assert_eq!(loaded.warnings.len(), 1, "{:?}", loaded.warnings);
        assert!(loaded.warnings[0].contains("config.toml is ignored"));
    }

    use iskra_config::{ConfigAction, NamedLuaAction};
    use iskra_proto::{
        PaneId, SessionId, SplitAxis, TabId, WireReply, WireRequest, WireUiPromptKind,
        WireUiPromptResult,
    };
    use std::time::Duration;

    /// A loaded config's runtime, and a run of one of its actions driven as the GUI drives it.
    struct Run {
        runtime: LuaRuntime,
        task: TaskId,
        step: Step,
    }

    impl Run {
        fn start(dir: &Dir, lua: &str, action: &str) -> Self {
            let loaded = dir.load(lua).unwrap();
            assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
            let mut runtime = loaded.runtime.expect("the config registered actions");
            let ctx = ActionContext {
                session: Some((1, "main".to_string())),
                session_cwd: Some("/work/repo".to_string()),
                tab: Some((2, 1, "src".to_string())),
                pane: Some(PaneInfo {
                    id: 3,
                    title: "zsh".to_string(),
                    cwd: Some("/work/repo".to_string()),
                    foreground: Some("zsh".to_string()),
                    agent: None,
                }),
            };
            let task = TaskId(1);
            let step = runtime.start(task, action, &ctx);
            Self {
                runtime,
                task,
                step,
            }
        }

        /// The request the action waits on now.
        fn request(&self) -> WireRequest {
            match &self.step {
                Step::Waiting(HostRequest::Server(request)) => request.clone(),
                other => panic!("expected a request to the server, got {other:?}"),
            }
        }

        fn reply(&mut self, reply: WireReply) {
            self.step = self.runtime.resume(self.task, Resume::Reply(reply));
        }

        fn created(&mut self, tab: u64, pane: u64) {
            self.reply(WireReply::PaneCreated {
                session: SessionId(1),
                tab: TabId(tab),
                pane: PaneId(pane),
            });
        }
    }

    fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn an_action_builds_a_workspace_one_answered_request_at_a_time() {
        let dir = Dir::new("workspace");
        let lua = r#"
local iskra = require("iskra")
iskra.action("agent-workspace", {
  title = "Workspace: agent + review",
  run = function(ctx)
    local tab = iskra.new_tab({ name = "work", cwd = ctx.cwd })
    local agent = tab.pane
    local review = agent:split("horizontal", {
      ratio = 0.6, cmd = "codex --full-auto", env = { AGENT_PANE = agent.id },
    })
    local logs = review:split("vertical", { cmd = { "docker", "compose", "logs", "-f" } })
    assert(agent:send("claude\n"))
    agent:focus()
    iskra.window.toast("Workspace ready", string.format("%d %d %d", agent.id, review.id, logs.id))
  end,
})
return { keys = { leader_bindings = { W = "lua:agent-workspace" } } }
"#;
        let mut run = Run::start(&dir, lua, "agent-workspace");
        assert_eq!(
            run.request(),
            WireRequest::NewTab {
                session: None,
                name: Some("work".to_string()),
                cwd: Some("/work/repo".to_string()),
                command: None,
                env: Vec::new(),
                focus: true,
            }
        );
        run.created(10, 11);
        assert_eq!(
            run.request(),
            WireRequest::SplitPane {
                session: None,
                pane: Some(PaneId(11)),
                axis: SplitAxis::Horizontal,
                ratio: 0.6,
                cwd: None,
                command: Some(vec!["codex".to_string(), "--full-auto".to_string()]),
                env: env(&[("AGENT_PANE", "11")]),
                focus: false,
            }
        );
        run.created(10, 12);
        let WireRequest::SplitPane {
            pane: Some(PaneId(12)),
            axis: SplitAxis::Vertical,
            command: Some(command),
            ..
        } = run.request()
        else {
            panic!("expected the review pane split: {:?}", run.request());
        };
        assert_eq!(command, ["docker", "compose", "logs", "-f"]);
        run.created(10, 13);
        assert!(matches!(
            run.request(),
            WireRequest::SendText { pane: PaneId(11), ref text, bracketed: false, .. }
                if text == "claude\n"
        ));
        run.reply(WireReply::Ok);
        assert_eq!(run.request(), WireRequest::FocusPane { pane: PaneId(11) });
        run.reply(WireReply::Ok);
        assert_eq!(run.step, Step::Finished);
        assert_eq!(
            run.runtime.take_commands(),
            vec![WindowCommand::Toast {
                title: "Workspace ready".to_string(),
                body: "11 12 13".to_string(),
                duration: Duration::from_secs(3),
            }]
        );
        assert_eq!(run.runtime.waiting(), 0);
    }

    #[test]
    fn a_config_registers_actions_that_keys_and_the_palette_name() {
        let dir = Dir::new("register");
        let loaded = dir
            .load(
                "local iskra = require('iskra')\n\
                 iskra.action('tint', function() end)\n\
                 iskra.action('ws', { title = 'Workspace', run = function() end })\n\
                 return { keys = { direct = { ['ctrl+shift+w'] = 'lua:ws' } } }",
            )
            .unwrap();
        assert_eq!(
            loaded.config.lua_actions,
            vec![
                NamedLuaAction {
                    name: "tint".to_string(),
                    title: None
                },
                NamedLuaAction {
                    name: "ws".to_string(),
                    title: Some("Workspace".to_string())
                },
            ]
        );
        assert_eq!(loaded.config.keys.direct[0].1, ConfigAction::LuaAction(1));
        assert!(loaded.runtime.is_some());

        // No actions, no state kept.
        assert!(dir.load("return {}").unwrap().runtime.is_none());

        let err = dir
            .load(
                "local iskra = require('iskra')\n\
                 iskra.action('a', function() end)\n\
                 iskra.action('a', function() end)\n\
                 return {}",
            )
            .unwrap_err();
        assert_eq!(
            err.message,
            "config.lua:3: iskra.action: `a` is registered twice"
        );
        let err = dir
            .load("require('iskra').action('a', { run = function() end, titel = 'x' })\nreturn {}")
            .unwrap_err();
        assert!(
            err.message.contains("unknown option `titel`"),
            "{}",
            err.message
        );
    }

    #[test]
    fn what_waits_or_changes_the_window_runs_only_in_an_action() {
        let dir = Dir::new("load-time");
        let err = dir
            .load("local iskra = require('iskra')\niskra.new_tab({})\nreturn {}")
            .unwrap_err();
        assert!(
            err.message
                .starts_with("config.lua:2: iskra.new_tab can only be called while an action runs"),
            "{}",
            err.message
        );
        let err = dir
            .load("local iskra = require('iskra')\niskra.window.set_chrome({})\nreturn {}")
            .unwrap_err();
        assert!(
            err.message.starts_with(
                "config.lua:2: iskra.window.set_chrome can only be called while an action runs"
            ),
            "{}",
            err.message
        );
        // A callback that cannot be suspended cannot wait either.
        let lua = "local iskra = require('iskra')\n\
                   iskra.action('a', function()\n\
                     table.sort({ 1, 2 }, function(x, y) iskra.overview() return x < y end)\n\
                   end)\nreturn {}";
        let run = Run::start(&dir, lua, "a");
        assert!(
            matches!(&run.step, Step::Failed(m) if m.contains("iskra.overview can only be called")),
            "{:?}",
            run.step
        );
    }

    #[test]
    fn a_failure_ends_the_run_with_the_line_that_caused_it() {
        let dir = Dir::new("failures");
        let lua = "local iskra = require('iskra')\n\
                   iskra.action('bad-axis', function(ctx)\n\
                     ctx.pane:split('sideways')\n\
                   end)\n\
                   iskra.action('typo', function(ctx)\n\
                     ctx.pane:split('vertical', { comand = 'htop' })\n\
                   end)\n\
                   iskra.action('refused', function(ctx)\n\
                     local ok, why = ctx.pane:send('y', { unless_waiting = true })\n\
                     assert(not ok and why == 'agent_waiting')\n\
                     ctx.pane:focus()\n\
                   end)\n\
                   iskra.action('reserved', function()\n\
                     iskra.new_tab({ env = { ISKRA_PANE = '1' } })\n\
                   end)\n\
                   return {}";
        let run = Run::start(&dir, lua, "bad-axis");
        assert!(
            matches!(&run.step, Step::Failed(m) if m.starts_with("config.lua:3: pane:split: the axis is")),
            "{:?}",
            run.step
        );
        let run = Run::start(&dir, lua, "typo");
        assert!(
            matches!(&run.step, Step::Failed(m) if m.starts_with("config.lua:6: pane:split: unknown option `comand`")),
            "{:?}",
            run.step
        );
        let run = Run::start(&dir, lua, "reserved");
        assert!(
            matches!(&run.step, Step::Failed(m) if m.contains("`ISKRA_PANE` is set by iskra")),
            "{:?}",
            run.step
        );
        let mut run = Run::start(&dir, lua, "refused");
        run.reply(WireReply::SendRefused {
            pane: PaneId(3),
            reason: "agent_waiting".to_string(),
        });
        assert_eq!(run.request(), WireRequest::FocusPane { pane: PaneId(3) });
        // The daemon's error is raised where the action waited.
        run.reply(WireReply::Error {
            message: "pane 3 not found".to_string(),
        });
        assert_eq!(
            run.step,
            Step::Failed("config.lua:11: pane:focus: pane 3 not found".to_string())
        );
    }

    #[test]
    fn an_endless_loop_in_an_action_ends_and_the_next_run_has_a_fresh_budget() {
        let dir = Dir::new("action-loop");
        let lua = "local iskra = require('iskra')\n\
                   iskra.action('spin', function()\n\
                     while true do pcall(function() while true do end end) end\n\
                   end)\n\
                   iskra.action('work', function(ctx)\n\
                     for _ = 1, 3 do\n\
                       local n = 0\n\
                       for i = 1, 50000 do n = n + i end\n\
                       ctx.pane:capture({ lines = 5 })\n\
                     end\n\
                   end)\n\
                   return {}";
        let mut run = Run::start(&dir, lua, "spin");
        assert!(
            matches!(&run.step, Step::Failed(m) if m.contains("the action ran too long")),
            "{:?}",
            run.step
        );
        // Each wait for the daemon starts a new budget: work spread over steps runs to its end.
        run.step = run.runtime.start(
            TaskId(2),
            "work",
            &ActionContext {
                pane: Some(PaneInfo {
                    id: 3,
                    ..PaneInfo::default()
                }),
                ..ActionContext::default()
            },
        );
        run.task = TaskId(2);
        for _ in 0..3 {
            assert_eq!(
                run.request(),
                WireRequest::CapturePane {
                    pane: PaneId(3),
                    lines: Some(5)
                }
            );
            run.reply(WireReply::CapturedText {
                pane: PaneId(3),
                text: String::new(),
            });
        }
        assert_eq!(run.step, Step::Finished);
    }

    #[test]
    fn an_action_asks_the_user_and_reads_nil_when_they_cancel() {
        let dir = Dir::new("prompt");
        let lua = r##"
local iskra = require("iskra")
iskra.action("name-tab", function(ctx)
  local name = iskra.ui.input({ prompt = "Tab name", default = ctx.tab.name, required = true })
  if not name then return end
  local branch, index = iskra.ui.pick({
    prompt = "Branch", items = { "main", { value = "dev", label = "Development", detail = "daily" } },
  })
  ctx.tab:rename(name .. "@" .. branch .. "#" .. index)
end)
return {}
"##;
        let mut run = Run::start(&dir, lua, "name-tab");
        assert_eq!(
            run.step,
            Step::Waiting(HostRequest::Prompt(WireUiPromptKind::Input {
                title: "Tab name".to_string(),
                placeholder: None,
                initial_value: "src".to_string(),
                confirm_label: None,
                password: false,
                required: true,
            }))
        );
        run.step = run.runtime.resume(
            run.task,
            Resume::Prompt(WireUiPromptResult::Cancelled {
                reason: "escape".to_string(),
            }),
        );
        assert_eq!(run.step, Step::Finished, "a cancelled prompt is nil");

        let mut run = Run::start(&dir, lua, "name-tab");
        run.step = run.runtime.resume(
            run.task,
            Resume::Prompt(WireUiPromptResult::Submitted {
                values: vec!["api".to_string()],
                indices: Vec::new(),
            }),
        );
        let Step::Waiting(HostRequest::Prompt(WireUiPromptKind::Pick { options, .. })) = &run.step
        else {
            panic!("expected the pick: {:?}", run.step);
        };
        assert_eq!(options[1].label, "Development");
        assert_eq!(options[1].value, "dev");
        run.step = run.runtime.resume(
            run.task,
            Resume::Prompt(WireUiPromptResult::Submitted {
                values: vec!["dev".to_string()],
                indices: vec![1],
            }),
        );
        assert_eq!(
            run.request(),
            WireRequest::RenameTab {
                tab: TabId(2),
                name: "api@dev#2".to_string()
            }
        );
    }

    #[test]
    fn window_colors_are_read_like_the_config_and_wrong_ones_fail() {
        let dir = Dir::new("window");
        let lua = r##"
local iskra = require("iskra")
iskra.action("alert", function()
  iskra.window.set_chrome({ active_border = "#ff0055", inactive_dim_alpha = 0.2 })
  iskra.window.set_theme("nord")
  iskra.window.set_theme({ name = "nord", background = "#000000" })
  iskra.window.set_shader("crt.glsl")
  iskra.action_run("toggle_sidebar")
  iskra.window.reset_chrome()
end)
iskra.action("typo", function() iskra.window.set_chrome({ active_bordr = "#ff0055" }) end)
iskra.action("not-a-color", function() iskra.window.set_chrome({ accent = "red" }) end)
return {}
"##;
        let mut run = Run::start(&dir, lua, "alert");
        assert_eq!(run.step, Step::Finished);
        let commands = run.runtime.take_commands();
        let WindowCommand::SetChrome(chrome) = &commands[0] else {
            panic!("{commands:?}");
        };
        assert_eq!(
            chrome
                .active_border
                .map(iskra_config::format_hex_rgb)
                .as_deref(),
            Some("#ff0055")
        );
        assert_eq!(chrome.inactive_dim_alpha, Some(0.2));
        assert_eq!(chrome.accent, None);
        let nord = ThemePalette::nord();
        assert_eq!(
            commands[1],
            WindowCommand::SetTheme {
                palette: nord.clone(),
                scope: ThemeScope::Global,
            }
        );
        let WindowCommand::SetTheme {
            palette: dark,
            scope: ThemeScope::Global,
        } = &commands[2]
        else {
            panic!("{commands:?}");
        };
        assert_eq!(dark.ansi_16, nord.ansi_16);
        assert_eq!(iskra_config::format_hex_rgb(dark.background), "#000000");
        assert_eq!(
            commands[3..],
            [
                WindowCommand::SetShader(Some("crt.glsl".to_string())),
                WindowCommand::Run(ConfigAction::ToggleSidebar),
                WindowCommand::ResetChrome,
            ]
        );

        for action in ["typo", "not-a-color"] {
            let run = Run::start(&dir, lua, action);
            assert!(
                matches!(&run.step, Step::Failed(m) if m.contains("iskra.window.set_chrome: ")),
                "{action}: {:?}",
                run.step
            );
        }
    }

    #[test]
    fn the_overview_hands_back_panes_an_action_can_address() {
        use iskra_proto::{PaneOverview, SessionOverview, TabOverview};
        let dir = Dir::new("overview");
        let lua = r#"
local iskra = require("iskra")
iskra.action("find-logs", function()
  for _, session in ipairs(iskra.overview()) do
    for _, tab in ipairs(session.tabs) do
      for _, pane in ipairs(tab.panes) do
        if pane.foreground == "docker" then pane:send("q") end
      end
    end
  end
end)
return {}
"#;
        let mut run = Run::start(&dir, lua, "find-logs");
        assert_eq!(run.request(), WireRequest::GetOverview);
        let pane = |id: u64, process: &str| PaneOverview {
            id: PaneId(id),
            title: String::new(),
            cwd: None,
            process: Some(process.to_string()),
            focused: false,
            floating: false,
            agent: None,
            statuses: Vec::new(),
            agent_session: None,
            state_keys: Vec::new(),
            rpc_methods: Vec::new(),
        };
        run.reply(WireReply::Overview(vec![SessionOverview {
            id: SessionId(1),
            name: "main".to_string(),
            cwd: Some("/work/repo".to_string()),
            active_tab: TabId(2),
            focused_pane: PaneId(3),
            cols: 80,
            rows: 24,
            attached_clients: 1,
            hidden: false,
            last_used: false,
            tabs: vec![TabOverview {
                id: TabId(2),
                index: 1,
                name: "src".to_string(),
                active: true,
                zoomed: false,
                active_pane: PaneId(3),
                agent: None,
                panes: vec![pane(3, "zsh"), pane(4, "docker")],
            }],
            floating: None,
        }]));
        assert!(matches!(
            run.request(),
            WireRequest::SendText {
                pane: PaneId(4),
                ..
            }
        ));
    }

    #[test]
    fn an_action_can_require_cached_modules_but_not_load_new_ones_from_disk() {
        let dir = Dir::new("lazy-require");
        dir.write("helper.lua", "return { msg = 'ok' }\n");
        dir.write("later.lua", "return { msg = 'late' }\n");
        let lua = r#"
local iskra = require("iskra")
local _ = require("helper")
iskra.action("cached", function()
  local h = require("helper")
  assert(require("iskra") == iskra)
  iskra.window.toast("cached", h.msg)
end)
iskra.action("uncached", function()
  require("later")
end)
return {}
"#;
        let mut run = Run::start(&dir, lua, "cached");
        assert_eq!(run.step, Step::Finished);
        assert!(matches!(
            run.runtime.take_commands().as_slice(),
            [WindowCommand::Toast { body, .. }] if body == "ok"
        ));

        let run = Run::start(&dir, lua, "uncached");
        assert!(
            matches!(&run.step, Step::Failed(m) if m.contains("must be required while the config loads")),
            "{:?}",
            run.step
        );
    }

    #[test]
    fn oversized_pick_items_and_command_args_fail_cleanly() {
        let dir = Dir::new("caps");
        let lua = r#"
local iskra = require("iskra")
local many_items = {}
for i = 1, 10001 do many_items[i] = "x" end
local many_args = {}
for i = 1, 1025 do many_args[i] = "x" end
iskra.action("huge-pick", function()
  iskra.ui.pick({ items = many_items })
end)
iskra.action("huge-cmd", function()
  iskra.new_tab({ cmd = many_args })
end)
return {}
"#;
        let pick = Run::start(&dir, lua, "huge-pick");
        assert!(
            matches!(&pick.step, Step::Failed(m) if m.contains("has more than")),
            "{:?}",
            pick.step
        );
        let cmd = Run::start(&dir, lua, "huge-cmd");
        assert!(
            matches!(&cmd.step, Step::Failed(m) if m.contains("has more than")),
            "{:?}",
            cmd.step
        );
    }

    #[test]
    fn event_handlers_filter_dispatch_and_unregister() {
        use iskra_proto::{WireAgentState, WireAgentStatus, WireEvent, WireEventKind};

        let dir = Dir::new("events");
        let lua = r##"
local iskra = require("iskra")
local id1 = iskra.on("status.changed", function(ev)
  if ev.session == iskra.window.session_id() and ev.state == "waiting" then
    iskra.window.set_chrome({ active_border = "#e0af68" })
  end
end)
local id2 = iskra.on("session.attached", function(ev)
  if ev.session_name == "prod" then
    iskra.window.set_theme("rose-pine", { scope = "session" })
  else
    iskra.window.reset_theme()
  end
end)
iskra.action("drop-status", function()
  assert(iskra.off(id1) == true)
  assert(iskra.off(id1) == false)
  assert(id2 > id1)
end)
return {}
"##;
        let loaded = dir.load(lua).unwrap();
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        let mut rt = loaded.runtime.expect("runtime kept for handlers");
        assert!(rt.has_handlers());
        assert_eq!(rt.server_event_filters(), vec!["status.changed"]);
        rt.set_window_session(Some((7, "prod".to_string())));

        // Local event: session.attached -> rose-pine with session scope.
        let local_ev = LocalEvent::SessionAttached {
            session: Some(7),
            session_name: "prod".to_string(),
            cwd: None,
        };
        let ids = rt.matching_local_handlers(local_ev.event_name());
        assert_eq!(ids.len(), 1);
        assert_eq!(
            rt.start_local_event(TaskId(1), ids[0], &local_ev),
            Step::Finished
        );
        assert_eq!(
            rt.take_commands(),
            vec![WindowCommand::SetTheme {
                palette: ThemePalette::by_name("rose-pine").unwrap(),
                scope: ThemeScope::Session,
            }]
        );

        // Server event: status.changed waiting on session 7 -> amber border.
        let status = WireAgentStatus {
            state: WireAgentState::Waiting,
            kind: None,
            progress: None,
            app: Some("claude-code".to_string()),
            title: None,
            message: "confirm".to_string(),
            id: None,
            updated_at_ms: 1,
            state_since_ms: 1,
            quiet_since_ms: None,
        };
        let srv_ev = WireEvent {
            seq: 1,
            timestamp_ms: 1,
            session: Some(SessionId(7)),
            session_name: Some("prod".to_string()),
            session_hidden: false,
            kind: WireEventKind::ProgramStatusChanged {
                tab: Some(TabId(2)),
                pane: PaneId(5),
                record_id: None,
                cleared: false,
                status: Some(Box::new(status.clone())),
                effective: Some(Box::new(status)),
            },
        };
        let srv_ids = rt.matching_server_handlers(srv_ev.kind.event_name());
        assert_eq!(srv_ids.len(), 1);
        assert_eq!(
            rt.start_server_event(TaskId(2), srv_ids[0], &srv_ev),
            Step::Finished
        );
        let cmds = rt.take_commands();
        assert!(matches!(cmds.as_slice(), [WindowCommand::SetChrome(_)]));

        // Unregistering removes the server filter.
        let _ = rt.take_handlers_changed();
        assert_eq!(
            rt.start(TaskId(3), "drop-status", &ActionContext::default()),
            Step::Finished
        );
        assert!(rt.take_handlers_changed());
        assert!(rt.server_event_filters().is_empty());

        // Unknown event filter fails cleanly.
        let bad = dir
            .load("require('iskra').on('bogus.event', function() end)\nreturn {}")
            .unwrap_err();
        assert!(
            bad.message.contains("unknown event filter"),
            "{}",
            bad.message
        );
    }

    #[test]
    fn run_script_drives_host_and_iterates_events() {
        use iskra_proto::{WireAgentState, WireEvent, WireEventKind};

        struct FakeHost {
            requests: Vec<WireRequest>,
            events: std::collections::VecDeque<WireEvent>,
        }
        impl ScriptHost for FakeHost {
            fn request(&mut self, request: WireRequest) -> Result<WireReply, String> {
                self.requests.push(request.clone());
                match request {
                    WireRequest::NewTab { .. } => Ok(WireReply::PaneCreated {
                        session: SessionId(1),
                        tab: TabId(10),
                        pane: PaneId(20),
                    }),
                    WireRequest::SplitPane { .. } => Ok(WireReply::PaneCreated {
                        session: SessionId(1),
                        tab: TabId(10),
                        pane: PaneId(21),
                    }),
                    _ => Ok(WireReply::Ok),
                }
            }
            fn prompt(&mut self, _: WireUiPromptKind) -> Result<WireUiPromptResult, String> {
                Ok(WireUiPromptResult::Cancelled {
                    reason: "unused".into(),
                })
            }
            fn wait(&mut self, _: WaitRequest) -> Result<WaitOutcome, String> {
                Ok(WaitOutcome::TimedOut)
            }
            fn open_events(&mut self, _: EventSub) -> Result<u64, String> {
                Ok(1)
            }
            fn next_event(&mut self, _: u64) -> Result<Option<iskra_proto::WireEvent>, String> {
                Ok(self.events.pop_front())
            }
            fn close_events(&mut self, _: u64) {}
            fn open(&mut self, _: OpenRequest) -> Result<OpenReport, String> {
                Err("unused".into())
            }
        }

        let dir = Dir::new("script");
        let mut host = FakeHost {
            requests: Vec::new(),
            events: std::collections::VecDeque::from([WireEvent {
                seq: 1,
                timestamp_ms: 10,
                session: Some(SessionId(1)),
                session_name: Some("dev".into()),
                session_hidden: false,
                kind: WireEventKind::PaneExited {
                    tab: Some(TabId(10)),
                    pane: PaneId(21),
                    floating: false,
                    exit_code: Some(0),
                    signal: None,
                },
            }]),
        };
        let src = br#"
local iskra = require("iskra")
assert(arg[1] == "feat/x")
assert(iskra.session == "dev")
local tab = iskra.new_tab({ name = arg[1] })
local p2 = tab.pane:split("horizontal", { env = { SIBLING = tab.pane.id } })
local w = iskra.wait({ panes = { p2 }, states = { "done" }, timeout = 1 })
assert(w.timed_out == true)
local seen = 0
for ev in iskra.events({ filter = { "pane.exited" } }) do
  assert(ev.type == "pane.exited" and ev.pane == 21 and ev.exit_code == 0)
  seen = seen + 1
end
assert(seen == 1)
"#;
        run_script(
            src,
            "ws.lua",
            &dir.0,
            &["feat/x".to_string()],
            ScriptEnv {
                session: Some("dev".to_string()),
                tab: None,
                pane: None,
            },
            &mut host,
        )
        .unwrap();
        assert_eq!(host.requests.len(), 2);
        assert!(matches!(
            &host.requests[0],
            WireRequest::NewTab {
                session: Some(s),
                name: Some(n),
                ..
            } if s == "dev" && n == "feat/x"
        ));

        // GUI-only APIs fail with a clear error in `iskra do`.
        let err = run_script(
            b"require('iskra').window.reset_chrome()",
            "bad.lua",
            &dir.0,
            &[],
            ScriptEnv::default(),
            &mut host,
        )
        .unwrap_err();
        assert!(err.contains("only available inside iskra-gui"), "{err}");
        let _ = WireAgentState::Done;
    }

    #[test]
    fn event_filter_lists_handler_cap_and_script_validation_guardrails() {
        let dir = Dir::new("guardrails");
        // Filter list in `iskra.on` matches every listed event.
        let path = dir.write(
            "config.lua",
            r#"
local iskra = require("iskra")
iskra.on({ "status.changed", "status.stalled", "window.focused" }, function(ev)
  iskra.window.toast(ev.type)
end)
return {}
"#,
        );
        let loaded = load_config_file(&path).unwrap();
        let rt = loaded.runtime.unwrap();
        assert_eq!(
            rt.server_event_filters(),
            vec!["status.changed".to_string(), "status.stalled".to_string()]
        );
        assert_eq!(rt.matching_server_handlers("status.changed").len(), 1);
        assert_eq!(rt.matching_server_handlers("status.stalled").len(), 1);
        assert_eq!(rt.matching_local_handlers("window.focused").len(), 1);
        assert!(rt.matching_local_handlers("window.reloaded").is_empty());

        // A reload is an event of the window, with nothing to ask the server for.
        let path = dir.write(
            "reloaded.lua",
            r#"
local iskra = require("iskra")
iskra.on({ "session.attached", "window.reloaded" }, function() end)
iskra.on("window.*", function() end)
return {}
"#,
        );
        let rt = load_config_file(&path).unwrap().runtime.unwrap();
        assert!(rt.server_event_filters().is_empty());
        assert_eq!(rt.matching_local_handlers("window.reloaded").len(), 2);
        assert_eq!(rt.matching_local_handlers("session.attached").len(), 1);

        // Registering past the handler cap errors cleanly instead of growing unboundedly.
        let too_many = dir.write(
            "many.lua",
            r#"
local iskra = require("iskra")
for _ = 1, 200 do
  iskra.on("pane.exited", function() end)
end
return {}
"#,
        );
        let err = load_config_file(&too_many).unwrap_err();
        assert!(err.message.contains("active event handlers"), "{err:?}");

        // Non-finite / huge timeouts never panic `Duration::from_secs_f64`; `stalled = true`
        // without `states` leaves `states` empty; `iskra.set_theme("nord")` defaults to global.
        struct InspectHost {
            last_wait: Option<WaitRequest>,
            last_req: Option<WireRequest>,
        }
        impl ScriptHost for InspectHost {
            fn request(&mut self, request: WireRequest) -> Result<WireReply, String> {
                self.last_req = Some(request);
                Ok(WireReply::Ok)
            }
            fn prompt(&mut self, _: WireUiPromptKind) -> Result<WireUiPromptResult, String> {
                Err("unexpected prompt".to_string())
            }
            fn wait(&mut self, wait: WaitRequest) -> Result<WaitOutcome, String> {
                self.last_wait = Some(wait);
                Ok(WaitOutcome::TimedOut)
            }
            fn open_events(&mut self, _: EventSub) -> Result<u64, String> {
                Ok(1)
            }
            fn next_event(&mut self, _: u64) -> Result<Option<iskra_proto::WireEvent>, String> {
                Ok(None)
            }
            fn close_events(&mut self, _: u64) {}
            fn open(&mut self, _: OpenRequest) -> Result<OpenReport, String> {
                Err("unused".into())
            }
        }
        let mut host = InspectHost {
            last_wait: None,
            last_req: None,
        };
        let err = run_script(
            b"require('iskra').wait({ panes = { 1 }, timeout = math.huge })",
            "inf.lua",
            &dir.0,
            &[],
            ScriptEnv::default(),
            &mut host,
        )
        .unwrap_err();
        assert!(err.contains("timeout"), "{err}");

        let err = run_script(
            b"require('iskra').wait({ panes = { 1 }, timeout = 1e30 })",
            "huge.lua",
            &dir.0,
            &[],
            ScriptEnv::default(),
            &mut host,
        )
        .unwrap_err();
        assert!(err.contains("finite number of seconds"), "{err}");

        let err = run_script(
            b"require('iskra').events({ timeout = 0 / 0 })",
            "nan.lua",
            &dir.0,
            &[],
            ScriptEnv::default(),
            &mut host,
        )
        .unwrap_err();
        assert!(err.contains("timeout"), "{err}");

        run_script(
            b"local iskra = require('iskra'); iskra.wait({ panes = 7, stalled = true }); iskra.set_theme('nord')",
            "ok.lua",
            &dir.0,
            &[],
            ScriptEnv {
                session: Some("dev".to_string()),
                tab: None,
                pane: None,
            },
            &mut host,
        )
        .unwrap();
        let w = host.last_wait.unwrap();
        assert!(w.stalled && w.states.is_empty(), "{w:?}");
        assert!(
            matches!(
                host.last_req,
                Some(WireRequest::SetTheme {
                    session: None,
                    theme: Some(_)
                })
            ),
            "{:?}",
            host.last_req
        );
    }

    #[test]
    fn config_toml_loads_as_before() {
        let dir = Dir::new("toml");
        let path = dir.write("config.toml", "[font]\nsize = 13\n");
        let loaded = load_config_file(&path).unwrap();
        assert_eq!(loaded.config.font.size, 13.0);
        assert_eq!(loaded.files, vec![path]);
        let missing = load_config_file(&dir.0.join("nothing.lua")).unwrap();
        assert_eq!(
            missing.config,
            Config::default(),
            "a missing file is the defaults"
        );
    }

    #[test]
    fn session_cwd_and_switch_session_work_in_lua() {
        let dir = Dir::new("session-cwd");
        let lua = r#"
local iskra = require("iskra")
iskra.action("go-project", function(ctx)
  assert(ctx.session.cwd == "/work/repo", "ctx.session.cwd=" .. tostring(ctx.session.cwd))
  local ov = iskra.overview()
  assert(ov[1].cwd == "/work/repo")
  iskra.set_session_cwd("/work/other")
  iskra.switch_session("other", { create = true, cwd = "/work/other" })
end)
iskra.on("session.attached", function(ev)
  if ev.cwd then
    iskra.window.toast("Root", ev.cwd)
  end
end)
return {}
"#;
        let mut run = Run::start(&dir, lua, "go-project");
        assert_eq!(run.request(), WireRequest::GetOverview);
        run.reply(WireReply::Overview(vec![iskra_proto::SessionOverview {
            id: SessionId(1),
            name: "main".to_string(),
            cwd: Some("/work/repo".to_string()),
            active_tab: TabId(2),
            focused_pane: PaneId(3),
            cols: 80,
            rows: 24,
            attached_clients: 1,
            hidden: false,
            last_used: false,
            tabs: Vec::new(),
            floating: None,
        }]));
        assert_eq!(
            run.request(),
            WireRequest::SetSessionCwd {
                session: None,
                cwd: iskra_proto::WireSessionCwd::Set("/work/other".to_string()),
            }
        );
        run.reply(WireReply::Ok);
        assert_eq!(run.step, Step::Finished);
        assert_eq!(
            run.runtime.take_commands(),
            vec![WindowCommand::SwitchSession {
                session: "other".to_string(),
                create: true,
                cwd: Some("/work/other".to_string()),
            }]
        );

        let attached = LocalEvent::SessionAttached {
            session: Some(1),
            session_name: "other".to_string(),
            cwd: Some("/work/other".to_string()),
        };
        let ids = run.runtime.matching_local_handlers(attached.event_name());
        assert_eq!(ids.len(), 1);
        assert_eq!(
            run.runtime.start_local_event(TaskId(2), ids[0], &attached),
            Step::Finished
        );
        assert_eq!(
            run.runtime.take_commands(),
            vec![WindowCommand::Toast {
                title: "Root".to_string(),
                body: "/work/other".to_string(),
                duration: Duration::from_secs(3),
            }]
        );
    }

    #[test]
    fn clearing_an_empty_list_of_state_keys_clears_none() {
        let dir = Dir::new("pane-clear-state");
        let lua = r#"
local iskra = require("iskra")
iskra.action("clear", function(ctx)
  local p = iskra.pane(7)
  p:clear_state({})
  p:clear_state()
end)
return {}
"#;
        let mut run = Run::start(&dir, lua, "clear");
        for replace in [false, true] {
            assert_eq!(
                run.request(),
                WireRequest::SetPaneState {
                    pane: PaneId(7),
                    entries: Vec::new(),
                    replace,
                }
            );
            run.reply(WireReply::Ok);
        }
    }

    #[test]
    fn pane_caps_state_and_rpc_round_trip_through_lua_actions() {
        let dir = Dir::new("pane-caps");
        let lua = r#"
local iskra = require("iskra")
iskra.action("drive-editor", function(ctx)
  local p = iskra.pane(7)
  p:set_state({ file = "/repo/src/lib.rs", cursor = { line = 12, col = 4 }, tags = { "rust", "core" } })
  local caps = p:caps()
  assert(caps.pane == 7)
  assert(caps.state.file == "/repo/src/lib.rs")
  assert(caps.state.cursor.line == 12)
  assert(caps.methods[1].name == "open")
  assert(caps.methods[1].description == "Open a file")
  assert(caps.methods[1].params_schema.path == "string")

  local file = p:state("file")
  assert(file == "/repo/src/lib.rs")
  local missing = p:state("absent")
  assert(missing == nil)
  local subset = p:state({ "file" })
  assert(subset.file == "/repo/src/lib.rs")

  local res = p:call("open", { path = "/repo/src/main.rs", line = 42 })
  assert(res.opened == true and res.line == 42)

  p:clear_state("file")
  p:clear_state()

  local ok, err = pcall(function()
    p:call("open", { path = "/missing" })
  end)
  assert(not ok and tostring(err):find("not_found", 1, true))
end)
return {}
"#;
        let mut run = Run::start(&dir, lua, "drive-editor");

        let WireRequest::SetPaneState {
            pane,
            entries,
            replace,
        } = run.request()
        else {
            panic!("expected SetPaneState, got {:?}", run.request());
        };
        assert_eq!(pane, PaneId(7));
        assert!(!replace);
        let map: std::collections::BTreeMap<String, Option<String>> = entries.into_iter().collect();
        assert_eq!(map.get("file"), Some(&Some("\"/repo/src/lib.rs\"".into())));
        assert_eq!(map.get("tags"), Some(&Some("[\"rust\",\"core\"]".into())));
        let cursor_json: serde_json::Value =
            serde_json::from_str(map["cursor"].as_deref().unwrap()).unwrap();
        assert_eq!(cursor_json["line"], 12);
        assert_eq!(cursor_json["col"], 4);
        run.reply(WireReply::Ok);

        assert_eq!(
            run.request(),
            WireRequest::GetPaneCaps {
                pane: PaneId(7),
                state_keys: Vec::new(),
            }
        );
        let sample_caps = iskra_proto::WirePaneCaps {
            pane: PaneId(7),
            state: vec![
                iskra_proto::WirePaneStateEntry {
                    key: "cursor".into(),
                    value_json: r#"{"line":12,"col":4}"#.into(),
                    updated_at_ms: 1,
                },
                iskra_proto::WirePaneStateEntry {
                    key: "file".into(),
                    value_json: r#""/repo/src/lib.rs""#.into(),
                    updated_at_ms: 1,
                },
            ],
            methods: vec![iskra_proto::WirePaneMethod {
                name: "open".into(),
                description: Some("Open a file".into()),
                params_schema: Some(r#"{"path":"string"}"#.into()),
            }],
        };
        run.reply(WireReply::PaneCaps(sample_caps.clone()));

        assert_eq!(
            run.request(),
            WireRequest::GetPaneCaps {
                pane: PaneId(7),
                state_keys: vec!["file".into()],
            }
        );
        run.reply(WireReply::PaneCaps(sample_caps.clone()));

        assert_eq!(
            run.request(),
            WireRequest::GetPaneCaps {
                pane: PaneId(7),
                state_keys: vec!["absent".into()],
            }
        );
        run.reply(WireReply::PaneCaps(iskra_proto::WirePaneCaps {
            pane: PaneId(7),
            state: Vec::new(),
            methods: Vec::new(),
        }));

        assert_eq!(
            run.request(),
            WireRequest::GetPaneCaps {
                pane: PaneId(7),
                state_keys: vec!["file".into()],
            }
        );
        run.reply(WireReply::PaneCaps(sample_caps));

        let WireRequest::CallPaneMethod {
            pane,
            method,
            params_json,
            timeout_ms,
        } = run.request()
        else {
            panic!("expected CallPaneMethod, got {:?}", run.request());
        };
        assert_eq!(pane, PaneId(7));
        assert_eq!(method, "open");
        assert_eq!(timeout_ms, Some(30_000));
        let params: serde_json::Value = serde_json::from_str(&params_json).unwrap();
        assert_eq!(params["path"], "/repo/src/main.rs");
        assert_eq!(params["line"], 42);
        run.reply(WireReply::PaneRpcResult(
            iskra_proto::WirePaneRpcResult::Ok {
                result_json: r#"{"opened":true,"line":42}"#.into(),
            },
        ));

        assert_eq!(
            run.request(),
            WireRequest::SetPaneState {
                pane: PaneId(7),
                entries: vec![("file".into(), None)],
                replace: false,
            }
        );
        run.reply(WireReply::Ok);

        assert_eq!(
            run.request(),
            WireRequest::SetPaneState {
                pane: PaneId(7),
                entries: Vec::new(),
                replace: true,
            }
        );
        run.reply(WireReply::Ok);

        assert!(matches!(
            run.request(),
            WireRequest::CallPaneMethod {
                pane: PaneId(7),
                ref method,
                ..
            } if method == "open"
        ));
        run.reply(WireReply::PaneRpcResult(
            iskra_proto::WirePaneRpcResult::Error {
                code: "not_found".into(),
                message: "file does not exist".into(),
            },
        ));
        assert_eq!(run.step, Step::Finished);
    }

    #[test]
    fn open_rules_read_the_same_from_lua_and_toml() {
        use iskra_config::open::{OpenAction, Placement};
        let dir = Dir::new("open-parity");
        let lua = dir
            .load(
                r#"return { open = {
  default_uri = { use = "yank" },
  rules = {
    { name = "csv", ext = { "csv", "tsv" }, run = { "vd", "{path}" }, ["in"] = "split_vertical", ratio = 0.6 },
    { name = "dirs", kind = "dir", source = { cwd = "/work/**", host = { "local", "prod-*" } }, run = "yazi", ["in"] = "popup" },
  },
} }"#,
            )
            .unwrap();
        assert!(lua.warnings.is_empty(), "{:?}", lua.warnings);
        let (toml, warnings) = Config::parse_toml(
            r#"
[open]
default_uri = { use = "yank" }

[[open.rules]]
name = "csv"
ext = ["csv", "tsv"]
run = ["vd", "{path}"]
in = "split_vertical"
ratio = 0.6

[[open.rules]]
name = "dirs"
kind = "dir"
source.cwd = "/work/**"
source.host = ["local", "prod-*"]
run = "yazi"
in = "popup"
"#,
        )
        .unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(lua.config.open, toml.open);
        assert_eq!(toml.open.rules[1].source.host, ["local", "prod-*"]);
        assert!(lua.runtime.is_none(), "plain rules keep no Lua state");
        assert_eq!(
            toml.open.rules[1].action,
            OpenAction::Run {
                argv: vec!["yazi".into()],
                placement: Placement {
                    target: Some(CommandTarget::Popup),
                    ..Placement::default()
                },
            }
        );
    }

    /// Drive an opener of `runtime` to its decision, answering each server request with
    /// `answer`.
    fn decide(
        runtime: &mut LuaRuntime,
        name: &str,
        target: &iskra_config::open::ResolvedTarget,
        mut answer: impl FnMut(WireRequest) -> WireReply,
    ) -> Step {
        let ctx = OpenerContext {
            action: ActionContext {
                pane: Some(PaneInfo {
                    id: 4,
                    cwd: Some("/w".into()),
                    ..PaneInfo::default()
                }),
                ..ActionContext::default()
            },
            focus: true,
            host: None,
            has_window: false,
        };
        let task = TaskId(9);
        let mut step = runtime.start_opener(task, name, target, &ctx);
        while let Step::Waiting(HostRequest::Server(request)) = step {
            step = runtime.resume(task, Resume::Reply(answer(request)));
        }
        step
    }

    #[test]
    fn openers_decline_answer_with_a_route_or_open_the_target_themselves() {
        use iskra_config::open::{Builtin, OpenAction, Placement, ResolvedTarget, TargetKind};
        let dir = Dir::new("openers");
        let loaded = dir
            .load(
                r#"
local iskra = require("iskra")
iskra.opener("smart-csv", {
  ext = { "csv" },
  run = function(target, ctx)
    if target.dir:find("/prod", 1, true) then
      return { run = { "vd", "--readonly", target.path }, ["in"] = "popup" }
    end
    if target.name == "skip.csv" then
      return false
    end
    return ctx.pane:split("horizontal", { cmd = { "vd", target.path }, focus = ctx.focus })
  end,
})
iskra.opener("editor-or-yank", function(target)
  if target.line > 0 then return { use = "editor" } end
  return { use = "yank" }
end)
return { open = { rules = {
  { name = "logs", ext = "log", lua = "editor-or-yank" },
} } }
"#,
            )
            .unwrap();
        assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
        // The matched opener comes first, as a rule of its own.
        let names: Vec<_> = loaded
            .config
            .open
            .rules
            .iter()
            .map(|r| (r.name.clone(), r.action.clone()))
            .collect();
        assert_eq!(
            names,
            [
                (
                    Some("smart-csv".to_string()),
                    OpenAction::Lua("smart-csv".into())
                ),
                (
                    Some("logs".to_string()),
                    OpenAction::Lua("editor-or-yank".into())
                ),
            ]
        );
        let mut runtime = loaded.runtime.expect("openers keep the Lua state");
        assert_eq!(runtime.openers(), ["smart-csv", "editor-or-yank"]);

        let prod = ResolvedTarget::path("a.csv", "/prod/a.csv", false, 0, 0);
        assert_eq!(
            decide(&mut runtime, "smart-csv", &prod, |r| panic!("{r:?}")),
            Step::Opened(OpenerOutcome::Route(OpenAction::Run {
                argv: vec!["vd".into(), "--readonly".into(), "/prod/a.csv".into()],
                placement: Placement {
                    target: Some(CommandTarget::Popup),
                    ..Placement::default()
                },
            }))
        );
        let skip = ResolvedTarget::path("skip.csv", "/w/skip.csv", false, 0, 0);
        assert_eq!(
            decide(&mut runtime, "smart-csv", &skip, |r| panic!("{r:?}")),
            Step::Opened(OpenerOutcome::Pass)
        );
        let mut asked = Vec::new();
        let here = ResolvedTarget::path("b.csv", "/w/b.csv", false, 0, 0);
        assert_eq!(here.kind, TargetKind::File);
        let step = decide(&mut runtime, "smart-csv", &here, |r| {
            asked.push(r);
            WireReply::PaneCreated {
                session: SessionId(1),
                tab: TabId(2),
                pane: PaneId(5),
            }
        });
        assert_eq!(step, Step::Opened(OpenerOutcome::Handled(Some(PaneId(5)))));
        assert!(matches!(
            asked.as_slice(),
            [WireRequest::SplitPane { pane: Some(PaneId(4)), command: Some(cmd), focus: true, .. }]
                if cmd == &["vd", "/w/b.csv"]
        ));
        let log = ResolvedTarget::path("x.log:3", "/w/x.log", false, 3, 0);
        assert_eq!(
            decide(&mut runtime, "editor-or-yank", &log, |r| panic!("{r:?}")),
            Step::Opened(OpenerOutcome::Route(OpenAction::builtin(Builtin::Editor)))
        );
    }

    #[test]
    fn openers_are_checked_where_they_are_registered() {
        let dir = Dir::new("bad-openers");
        for (lua, expected) in [
            (
                "require('iskra').opener('x', { ext = 'csv' })\nreturn {}",
                "`run` must be the function",
            ),
            (
                "require('iskra').opener('x', { ext = 'csv', colour = 1, run = print })\nreturn {}",
                "unknown field `colour`",
            ),
            (
                "require('iskra').opener('x', { kind = 'thing', run = print })\nreturn {}",
                "kind",
            ),
            (
                "local i = require('iskra')\ni.opener('x', print)\ni.opener('x', print)\nreturn {}",
                "registered twice",
            ),
        ] {
            let err = dir.load(lua).unwrap_err();
            assert!(err.message.contains(expected), "{lua}: {}", err.message);
        }
        // A rule naming an opener nobody registered is dropped with a warning.
        let loaded = dir
            .load("return { open = { rules = { { ext = 'csv', lua = 'nope' } } } }")
            .unwrap();
        assert!(loaded.config.open.rules.is_empty());
        assert!(
            loaded
                .warnings
                .iter()
                .any(|w| w.contains("no Lua opener is named `nope`")),
            "{:?}",
            loaded.warnings
        );
        // Placement keys on a `lua` rule warn instead of being silently ignored.
        let loaded = dir
            .load(
                "local i = require('iskra')\ni.opener('op', function() end)\n\
                 return { open = { rules = { { ext = 'csv', lua = 'op', ['in'] = 'popup' } } } }",
            )
            .unwrap();
        assert!(loaded.config.open.rules.is_empty());
        assert!(
            loaded
                .warnings
                .iter()
                .any(|w| w.contains("does not apply to a `lua` action")),
            "{:?}",
            loaded.warnings
        );
    }

    #[test]
    fn opener_route_table_rejects_unknown_keys() {
        let dir = Dir::new("opener-bad-route");
        let loaded = dir
            .load(
                r#"
local iskra = require("iskra")
iskra.opener("typo", function()
  return { run = { "vd" }, target = "popup" }
end)
iskra.opener("quiet", function() end)
return {}
"#,
            )
            .unwrap();
        let mut runtime = loaded.runtime.expect("runtime kept");
        let t = iskra_config::open::ResolvedTarget::path("a.csv", "/w/a.csv", false, 0, 0);
        let step = decide(&mut runtime, "typo", &t, |r| panic!("{r:?}"));
        assert!(
            matches!(&step, Step::Failed(msg) if msg.contains("unknown key `the opener's answer.target`")),
            "{step:?}"
        );
        let step = decide(&mut runtime, "quiet", &t, |r| panic!("{r:?}"));
        assert_eq!(step, Step::Opened(OpenerOutcome::Handled(None)));
    }

    #[test]
    fn iskra_open_asks_the_host_and_returns_what_opened() {
        let dir = Dir::new("iskra-open");
        let mut run = Run::start(
            &dir,
            r#"
local iskra = require("iskra")
iskra.action("open-report", function(ctx)
  local res = iskra.open("data/report.csv:3", { pane = ctx.pane, ["in"] = "popup", focus = false, rule = "csv" })
  ctx.pane:send(res.rule .. " " .. res.action .. " " .. tostring(res.pane))
end)
return {}
"#,
            "open-report",
        );
        assert_eq!(
            run.step,
            Step::Waiting(HostRequest::Open(OpenRequest {
                target: "data/report.csv:3".into(),
                pane: Some(PaneId(3)),
                line: None,
                col: None,
                placement: Some(CommandTarget::Popup),
                focus: Some(false),
                rule: Some("csv".into()),
            }))
        );
        run.step = run.runtime.resume(
            run.task,
            Resume::Opened(OpenReport {
                rule: Some("csv".into()),
                action: "run".into(),
                pane: Some(PaneId(12)),
            }),
        );
        assert!(matches!(
            run.request(),
            WireRequest::SendText { pane: PaneId(3), ref text, .. } if text == "csv run Pane(12)"
        ));
    }
}
