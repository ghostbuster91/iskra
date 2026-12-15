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
mod sandbox;

use std::fmt;
use std::path::{Path, PathBuf};

use iskra_config::{Config, ConfigFormat, shadowed_config_warning};

/// Most memory one evaluation of a config may hold.
pub const MEMORY_LIMIT_BYTES: usize = 16 * 1024 * 1024;
/// Most Lua VM instructions one evaluation of a config may run: well under a second, and far
/// more than any config needs.
pub const INSTRUCTION_BUDGET: u64 = 10_000_000;

/// A config that loaded, possibly with warnings about settings that were left at defaults.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedConfig {
    pub config: Config,
    pub warnings: Vec<String>,
    /// The files the config was read from, to watch for changes: the config file first, then
    /// every module it `require`d.
    pub files: Vec<PathBuf>,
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
    match evaluated.result {
        Ok((tree, mut warnings)) => {
            let (config, schema_warnings) = Config::from_table(&tree);
            warnings.extend(schema_warnings);
            Ok(LoadedConfig {
                config,
                warnings,
                files,
            })
        }
        Err(message) => {
            files.extend(evaluated.missing);
            Err(ConfigError { message, files })
        }
    }
}

/// The well-commented starter `config.lua` written by `iskra config init --lua`.
pub fn default_config_lua() -> &'static str {
    include_str!("../config.default.lua")
}

#[cfg(test)]
mod tests {
    use super::*;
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
}
