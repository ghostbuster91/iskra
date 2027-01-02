//! Shared static configuration loader, validation, themes, and keybinding specs for `iskra`.

// A panic in the daemon ends every session at once, so code it links never unwraps or panics
// (ADR-0017). Tests may; `clippy.toml` allows it there.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable,
    clippy::print_stderr
)]

pub mod agent_adapters;
pub mod agents;
#[cfg(test)]
mod architecture;
pub mod chords;
pub mod open;
pub mod project_trust;
pub mod theme;
pub mod theme_file;
pub mod toml;
pub mod value;

pub use chords::{KeyChord, LeaderKey, ModSpec, parse_key_chord};

pub use agents::{AgentsConfig, ApprovalKey, ApprovalKeys};
pub use value::{Table, Value};

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use iskra_proto::{
    Direction, SplitAxis, WireAgentState, WireGraphicsConfig, WireJumpStop, WireNewTabCwd, WireRgb,
    WireServerConfig, WireTheme,
};
pub use theme::{
    BUILTIN_THEME_NAMES, ChromeColors, ChromeOverrides, ThemePalette, format_hex_rgb, parse_hex_rgb,
};

pub const DEFAULT_FONT_SIZE_PT: f32 = 12.0;
pub const MIN_FONT_SIZE_PT: f32 = 6.0;
pub const MAX_FONT_SIZE_PT: f32 = 48.0;
pub const DEFAULT_LINE_HEIGHT: f32 = 1.25;
pub const DEFAULT_PADDING_LOGICAL: f32 = 6.0;
pub const DEFAULT_WINDOW_WIDTH: u32 = 1000;
pub const DEFAULT_WINDOW_HEIGHT: u32 = 680;
pub const DEFAULT_SCROLLBACK_LINES: usize = 100_000;
/// Upper bound for `terminal.scrollback_lines`.
pub const MAX_SCROLLBACK_LINES: usize = 10_000_000;
pub const DEFAULT_SIDEBAR_WIDTH_COLS: u16 = 28;
pub const MIN_SIDEBAR_WIDTH_COLS: u16 = 16;
pub const MAX_SIDEBAR_WIDTH_COLS: u16 = 60;
pub const DEFAULT_GRAPHICS_STORAGE_LIMIT_MB: u64 = 320;
/// Upper bound for `graphics.storage_limit_mb` (16 GiB).
pub const MAX_GRAPHICS_STORAGE_LIMIT_MB: u64 = 16 * 1024;

/// `[graphics]`: Kitty graphics protocol settings (applied by `iskra-server`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GraphicsConfig {
    pub enabled: bool,
    /// Per-pane image storage limit in MiB.
    pub storage_limit_mb: u64,
    pub allow_file: bool,
    pub allow_temp_file: bool,
    pub allow_shared_mem: bool,
}

impl Default for GraphicsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            storage_limit_mb: DEFAULT_GRAPHICS_STORAGE_LIMIT_MB,
            allow_file: true,
            allow_temp_file: true,
            allow_shared_mem: true,
        }
    }
}

/// Default for `[shader] animation_secs`.
pub const DEFAULT_SHADER_ANIMATION_SECS: f32 = 2.0;
/// Upper bound for `[shader] animation_secs`.
pub const MAX_SHADER_ANIMATION_SECS: f32 = 60.0;
/// `[shader] max_fps` when unset and `animation` is `"focused"` or `"always"`.
pub const DEFAULT_CONTINUOUS_SHADER_MAX_FPS: u32 = 60;
/// Upper bound for `[shader] max_fps`.
pub const MAX_SHADER_MAX_FPS: u32 = 1000;

/// `[shader] animation`: when the window draws frames nothing but the shader asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShaderAnimation {
    /// For `animation_secs` after the cursor moves or focus changes.
    #[default]
    Cursor,
    /// As `Cursor`, and all the time while the window has keyboard focus.
    Focused,
    /// All the time while the window is visible.
    Always,
}

impl ShaderAnimation {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "cursor" => Some(Self::Cursor),
            "focused" => Some(Self::Focused),
            "always" => Some(Self::Always),
            _ => None,
        }
    }
}

/// `[shader] scope`: what the shader sees as its screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ShaderScope {
    /// The focused pane, like one Ghostty split.
    #[default]
    Pane,
    /// The whole window, chrome included.
    Window,
}

impl ShaderScope {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "pane" => Some(Self::Pane),
            "window" => Some(Self::Window),
            _ => None,
        }
    }
}

/// `[shader]`: a Ghostty-compatible custom shader (ADR-0019).
#[derive(Debug, Clone, PartialEq)]
pub struct ShaderConfig {
    /// The GLSL file; `None` (or an empty string) turns the shader pass off.
    pub path: Option<String>,
    pub animation: ShaderAnimation,
    /// How long the window keeps drawing frames after the cursor moves or focus changes, so
    /// the shader's animation can play out.
    pub animation_secs: f32,
    pub scope: ShaderScope,
    /// Most frames per second drawn for the shader's animation alone; `Some(0)` follows the
    /// display, and `None` leaves it to the animation mode ([`Self::frame_rate_cap`]). Frames
    /// for input and terminal output are never held back.
    pub max_fps: Option<u32>,
}

impl Default for ShaderConfig {
    fn default() -> Self {
        Self {
            path: None,
            animation: ShaderAnimation::default(),
            animation_secs: DEFAULT_SHADER_ANIMATION_SECS,
            scope: ShaderScope::default(),
            max_fps: None,
        }
    }
}

impl ShaderConfig {
    /// The most animation frames per second, `0` for as many as the display shows. Unless
    /// `max_fps` says otherwise, the short animation after a cursor move follows the display,
    /// and a shader that draws all the time is held to
    /// [`DEFAULT_CONTINUOUS_SHADER_MAX_FPS`].
    pub fn frame_rate_cap(&self) -> u32 {
        self.max_fps.unwrap_or(match self.animation {
            ShaderAnimation::Cursor => 0,
            ShaderAnimation::Focused | ShaderAnimation::Always => DEFAULT_CONTINUOUS_SHADER_MAX_FPS,
        })
    }

    /// Where the shader file is: `~/` is the home directory, and a relative path starts at the
    /// directory of the config file that named it.
    pub fn resolved_path(&self, config_path: &Path, home: Option<&Path>) -> Option<PathBuf> {
        let path = self.path.as_deref()?;
        if let Some(rest) = path.strip_prefix("~/") {
            return home.map(|h| h.join(rest));
        }
        let path = Path::new(path);
        if path.is_absolute() {
            return Some(path.to_path_buf());
        }
        Some(match config_path.parent() {
            Some(dir) => dir.join(path),
            None => path.to_path_buf(),
        })
    }
}

impl GraphicsConfig {
    /// Effective storage limit in bytes (`0` when disabled).
    pub fn storage_limit_bytes(&self) -> u64 {
        if self.enabled {
            self.storage_limit_mb * 1024 * 1024
        } else {
            0
        }
    }

    pub fn to_wire(&self) -> WireGraphicsConfig {
        WireGraphicsConfig {
            enabled: self.enabled,
            storage_limit_mb: self.storage_limit_mb,
            allow_file: self.allow_file,
            allow_temp_file: self.allow_temp_file,
            allow_shared_mem: self.allow_shared_mem,
        }
    }

    /// The settings a client sent, held to the same limits as `[graphics]` in a file.
    pub fn from_wire(wire: &WireGraphicsConfig) -> Self {
        Self {
            enabled: wire.enabled,
            storage_limit_mb: wire.storage_limit_mb.min(MAX_GRAPHICS_STORAGE_LIMIT_MB),
            allow_file: wire.allow_file,
            allow_temp_file: wire.allow_temp_file,
            allow_shared_mem: wire.allow_shared_mem,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarConfig {
    pub enabled: bool,
    pub width_cols: u16,
}

impl Default for SidebarConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            width_cols: DEFAULT_SIDEBAR_WIDTH_COLS,
        }
    }
}

/// `[copy_mode]`: Copy Mode interaction settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CopyModeConfig {
    /// Exit Copy Mode after releasing a mouse drag selection that copies to the clipboard.
    /// Defaults to `false` (stay in Copy Mode).
    pub exit_on_mouse_copy: bool,
}

/// A modifier that, held, makes a click open what is under the pointer: a link
/// (`[mouse] link_modifier`) or a file path (`[mouse] path_modifier`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClickModifier {
    #[default]
    Ctrl,
    Alt,
    Shift,
    Super,
}

impl ClickModifier {
    /// The names a config can give it, in the order the warning for a wrong one lists them.
    pub const NAMES: [&'static str; 4] = ["ctrl", "alt", "shift", "super"];

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "ctrl" => Some(Self::Ctrl),
            "alt" => Some(Self::Alt),
            "shift" => Some(Self::Shift),
            "super" => Some(Self::Super),
            _ => None,
        }
    }

    /// The key as the GUI names it to the user, e.g. in `Ctrl+click`.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Ctrl => "Ctrl",
            Self::Alt => "Alt",
            Self::Shift => "Shift",
            Self::Super => "Super",
        }
    }
}

/// `[mouse]`: what the pointer does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MouseConfig {
    /// `"ctrl"` (default), `"alt"`, `"shift"` or `"super"`.
    pub link_modifier: ClickModifier,
    /// `"shift"` (default), one of the others, or `None` for `"none"`: a click never opens a
    /// file path.
    pub path_modifier: Option<ClickModifier>,
    /// Scrolling a pane with the wheel or a touchpad focuses it, as a click does.
    pub focus_on_scroll: bool,
}

impl Default for MouseConfig {
    fn default() -> Self {
        Self {
            link_modifier: ClickModifier::Ctrl,
            path_modifier: Some(ClickModifier::Shift),
            focus_on_scroll: true,
        }
    }
}

/// `[editor]`: what a click on a file path opens it with, and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorConfig {
    /// The program and its arguments, run with no shell in between. See [`Self::command_for`].
    pub argv: Vec<String>,
    pub target: CommandTarget,
}

impl Default for EditorConfig {
    fn default() -> Self {
        Self {
            argv: vec!["nvim".to_string()],
            target: CommandTarget::Popup,
        }
    }
}

impl EditorConfig {
    /// The argv that opens the file `path` at `line` and `col` (1-based, 0 when not known).
    /// `{path}`, `{line}` and `{col}` in the configured arguments are replaced. Without them the
    /// line goes in front of the path as `+<line>`, which vi and most other terminal editors
    /// take, and the path goes last.
    pub fn command_for(&self, path: &str, line: u32, col: u32) -> Vec<String> {
        let names = |placeholder: &str| self.argv.iter().any(|arg| arg.contains(placeholder));
        let (has_path, has_line) = (names("{path}"), names("{line}"));
        let mut argv: Vec<String> = self
            .argv
            .iter()
            .map(|arg| {
                // The path goes in last, so nothing inside it is taken for a placeholder.
                arg.replace("{line}", &line.max(1).to_string())
                    .replace("{col}", &col.max(1).to_string())
                    .replace("{path}", path)
            })
            .collect();
        if !has_path {
            if !has_line && line > 0 {
                argv.push(format!("+{line}"));
            }
            argv.push(path.to_string());
        }
        argv
    }
}

/// Which panes flash jump and hints label when started from a pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FlashScope {
    /// Only the focused pane.
    Pane,
    /// Every pane visible in the window.
    #[default]
    Window,
}

/// `[flash]`: flash jump labels and hints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FlashConfig {
    /// `"window"` (default) or `"pane"`.
    pub scope: FlashScope,
}

/// `[notifications]`: desktop notifications for agents while the window is unfocused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationsConfig {
    /// Notify when an agent enters one of `agent_states` while iskra is unfocused.
    pub agents: bool,
    /// Agent states that notify (`waiting`, `error`, `done`).
    pub agent_states: Vec<WireAgentState>,
    /// Key the "Approve" button sends to a `kind=permission` prompt, by OSC 7501 `app=`.
    /// `"*"` is the fallback for any app; `"none"` (or no entry and no `"*"`) means no button.
    pub approve_keys: BTreeMap<String, String>,
    /// Notify when a shell command that ran at least this long finishes out of view (OSC 133);
    /// `None` never does.
    pub command_finished_after: Option<Duration>,
}

/// Default `[notifications] command_finished_after`.
pub const DEFAULT_COMMAND_FINISHED_AFTER: Duration = Duration::from_secs(10);

impl Default for NotificationsConfig {
    fn default() -> Self {
        Self {
            agents: true,
            agent_states: vec![
                WireAgentState::Waiting,
                WireAgentState::Error,
                WireAgentState::Done,
            ],
            approve_keys: [("claude-code", "1"), ("codex", "y")]
                .into_iter()
                .map(|(a, k)| (a.to_string(), k.to_string()))
                .collect(),
            command_finished_after: Some(DEFAULT_COMMAND_FINISHED_AFTER),
        }
    }
}

impl NotificationsConfig {
    /// Single character to send for "Approve" on `app`, if one is configured.
    pub fn approve_key(&self, app: Option<&str>) -> Option<char> {
        app.and_then(|a| {
            self.approve_keys
                .get(a)
                .or_else(|| self.approve_keys.get(agent_adapters::canonical_app(a)))
        })
        .or_else(|| self.approve_keys.get("*"))
        .filter(|k| k.as_str() != "none")
        .and_then(|k| {
            let mut chars = k.chars();
            chars.next().filter(|_| chars.next().is_none())
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MergeStrategy {
    Merge,
    #[default]
    Rebase,
    Squash,
}

impl MergeStrategy {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "merge" => Some(Self::Merge),
            "rebase" => Some(Self::Rebase),
            "squash" => Some(Self::Squash),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Rebase => "rebase",
            Self::Squash => "squash",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LayoutPaneSpec {
    /// Split axis relative to the target pane (`None` for the initial root pane).
    pub split: Option<SplitAxis>,
    /// Optional 0-based index of an earlier pane in the layout to split instead of the previous pane.
    pub target: Option<usize>,
    /// Fraction `[0.1..=0.9]` allocated to the existing pane (`0.5` = equal split).
    pub ratio: f32,
    /// Command string (`"<agent>"` resolves to the configured agent command).
    pub command: Option<String>,
    /// Focus this pane once the layout finishes spawning.
    pub focus: bool,
}

impl Default for LayoutPaneSpec {
    fn default() -> Self {
        Self {
            split: None,
            target: None,
            ratio: 0.5,
            command: None,
            focus: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct LayoutSpec {
    pub panes: Vec<LayoutPaneSpec>,
}

/// Where a `[commands.<name>]` entry, or `[editor]`, opens the pane that runs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CommandTarget {
    /// The floating popup, replacing one that is already open.
    #[default]
    Popup,
    /// A split of the focused pane.
    Split(SplitAxis),
    /// A new tab.
    Tab,
}

/// A command the user named under `[commands.<name>]`. A key runs it with the action
/// `"run:<name>"`, and the command palette lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedCommand {
    pub name: String,
    /// The program and its arguments, run as they are with no shell in between.
    pub argv: Vec<String>,
    pub target: CommandTarget,
}

/// An action a `config.lua` registered with `iskra.action(name, ...)`. Only its name and title
/// are config: the function it runs stays in the GUI's Lua state. A key runs it with the action
/// `"lua:<name>"`, and the command palette lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedLuaAction {
    pub name: String,
    /// Shown in the command palette instead of `Lua: <name>`.
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeConfig {
    /// Directory new worktrees go in, with `~`, `$VAR` and `{project}` still unexpanded. A
    /// relative path starts at the main checkout.
    pub dir: String,
    pub base_branch: Option<String>,
    pub default_agent: String,
    pub default_layout: Option<String>,
    pub merge_strategy: MergeStrategy,
    pub copy_files: Vec<String>,
    pub symlink_files: Vec<String>,
    pub post_create: Vec<String>,
}

impl Default for WorktreeConfig {
    fn default() -> Self {
        Self {
            dir: "../{project}__worktrees".to_string(),
            base_branch: None,
            default_agent: "claude".to_string(),
            default_layout: None,
            merge_strategy: MergeStrategy::Rebase,
            copy_files: Vec::new(),
            symlink_files: Vec::new(),
            post_create: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct FontConfig {
    pub family: Option<String>,
    pub size: f32,
    pub line_height: f32,
}

impl Default for FontConfig {
    fn default() -> Self {
        Self {
            family: None,
            size: DEFAULT_FONT_SIZE_PT,
            line_height: DEFAULT_LINE_HEIGHT,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct WindowConfig {
    /// Space around every pane's grid, in logical px (ADR-0013).
    pub padding: f32,
    pub width: u32,
    pub height: u32,
    /// Show the window title bar. Drawn by iskra itself when the compositor doesn't
    /// provide server-side decorations (GNOME); `false` also asks KDE & co. to drop theirs.
    pub titlebar: bool,
    /// Show when each shell command ran at the right edge of its pane, from the start. The
    /// `toggle_time_marks` action switches it in a window (ADR-0035).
    pub time_marks: bool,
    /// Draw a bar in the padding beside each shell command that failed (ADR-0035).
    pub failure_marks: bool,
}

impl Default for WindowConfig {
    fn default() -> Self {
        Self {
            padding: DEFAULT_PADDING_LOGICAL,
            width: DEFAULT_WINDOW_WIDTH,
            height: DEFAULT_WINDOW_HEIGHT,
            titlebar: true,
            time_marks: false,
            failure_marks: true,
        }
    }
}

/// When closing a pane or a tab from the window asks first (`[terminal] confirm_close`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ConfirmClose {
    /// Only when a program is running in it: a shell at its prompt closes at once.
    #[default]
    Running,
    Always,
    Never,
}

impl ConfirmClose {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "running" => Some(Self::Running),
            "always" => Some(Self::Always),
            "never" => Some(Self::Never),
            _ => None,
        }
    }
}

/// Where new tabs start when no explicit `cwd` is given (`[terminal] new_tab_cwd`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum NewTabCwd {
    /// Use the session's root directory when set, otherwise the focused pane's cwd, or the main
    /// checkout of its repository when that is in a linked git worktree.
    #[default]
    Session,
    /// Always inherit the focused pane's cwd (falling back to the session's root directory).
    Pane,
    /// Always start in `$HOME` (or the daemon's cwd if `$HOME` is unset).
    Home,
}

impl NewTabCwd {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "session" | "auto" => Some(Self::Session),
            "pane" => Some(Self::Pane),
            "home" => Some(Self::Home),
            _ => None,
        }
    }

    pub const fn to_wire(self) -> WireNewTabCwd {
        match self {
            Self::Session => WireNewTabCwd::Session,
            Self::Pane => WireNewTabCwd::Pane,
            Self::Home => WireNewTabCwd::Home,
        }
    }

    pub const fn from_wire(wire: WireNewTabCwd) -> Self {
        match wire {
            WireNewTabCwd::Session => Self::Session,
            WireNewTabCwd::Pane => Self::Pane,
            WireNewTabCwd::Home => Self::Home,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalConfig {
    pub scrollback_lines: usize,
    pub shell: Option<String>,
    /// Load iskra's shell integration (prompt marks, working directory) into the shells the daemon
    /// starts, where it knows how to: zsh (ADR-0034).
    pub shell_integration: bool,
    /// The daemon saves its sessions, and opens them again when it starts (ADR-0036).
    pub restore_sessions: bool,
    pub new_tab_cwd: NewTabCwd,
    /// Closing a tab renumbers the ones left to `1..=N`, so their numbers have no gaps. `false`
    /// leaves every tab the number it had.
    pub renumber_tabs: bool,
    pub confirm_close: ConfirmClose,
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            scrollback_lines: DEFAULT_SCROLLBACK_LINES,
            shell: None,
            shell_integration: true,
            restore_sessions: true,
            new_tab_cwd: NewTabCwd::Session,
            renumber_tabs: true,
            confirm_close: ConfirmClose::Running,
        }
    }
}

/// `[history]`: which shell commands the daemon records (ADR-0038).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryConfig {
    pub enabled: bool,
    /// Commands that are not recorded: patterns over the whole text, with `*` and `?`.
    pub ignore: Vec<String>,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            ignore: Vec::new(),
        }
    }
}

/// Which commands a search of the history looks at, from the fewest to the most.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryScope {
    /// The repository, or the directory outside of one.
    Project,
    Directory,
    Session,
    /// The machine the shell runs on.
    Host,
    /// Every host the window is connected to.
    AllHosts,
}

/// `[history] scope`, `widen_scope` and `[history.keys]`: how the window searches the history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistorySearchConfig {
    /// The one a search starts with.
    pub scope: HistoryScope,
    /// Go on to the scopes after it, up to [`HistoryScope::Host`], when it has no match.
    pub widen_scope: bool,
    pub keys: HistoryKeys,
}

/// The keys of a search. The others are those of every prompt. One has no key when the config
/// gave its defaults to others.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryKeys {
    /// To the next scope, and around to the first.
    pub scope: Vec<KeyChord>,
    /// The other way.
    pub prev_scope: Vec<KeyChord>,
    pub failed: Vec<KeyChord>,
    pub every_run: Vec<KeyChord>,
    pub split: Vec<KeyChord>,
    pub output: Vec<KeyChord>,
    pub copy: Vec<KeyChord>,
    pub delete: Vec<KeyChord>,
}

impl Default for HistorySearchConfig {
    fn default() -> Self {
        let chord = |ctrl: bool, shift: bool, key: &'static str| KeyChord {
            mods: ModSpec {
                ctrl,
                shift,
                ..ModSpec::default()
            },
            key,
        };
        let alt = |key: &'static str| {
            let mods = ModSpec {
                alt: true,
                ..ModSpec::default()
            };
            vec![KeyChord { mods, key }]
        };
        Self {
            scope: HistoryScope::Project,
            widen_scope: true,
            keys: HistoryKeys {
                scope: vec![chord(false, false, "tab"), chord(true, false, "r")],
                prev_scope: vec![chord(false, true, "tab"), chord(true, true, "r")],
                failed: alt("f"),
                every_run: alt("e"),
                split: alt("s"),
                output: alt("o"),
                copy: alt("c"),
                delete: alt("d"),
            },
        }
    }
}

/// `[projects]`: directory roots for the project session picker (`iskra projects` / `open_project`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectsConfig {
    /// Parent directories scanned for projects (`~` and `$VAR` expanded).
    pub dirs: Vec<String>,
    /// Maximum subdirectory depth under each root (`1..=4`, default `1`).
    pub depth: usize,
    /// When `true` (default), only directories containing a `.git/` directory are listed
    /// (excluding linked git worktrees whose `.git` is a file, and empty directories).
    pub git_only: bool,
    /// Where new projects created from the picker go (defaults to `dirs[0]`).
    pub default_dir: Option<String>,
}

impl Default for ProjectsConfig {
    fn default() -> Self {
        Self {
            dirs: Vec::new(),
            depth: 1,
            git_only: true,
            default_dir: None,
        }
    }
}

/// `[remote]`: other machines whose `iskra-server` this window shows beside its own (ADR-0029).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RemoteConfig {
    /// Hosts connected in the background at startup, each as `ssh` takes it (so
    /// `~/.ssh/config` applies), in the order given and without repeats.
    pub hosts: Vec<String>,
}

/// Action name parsed from `[keys.direct]` or `[keys.leader_bindings]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigAction {
    None,
    ToggleOverlay,
    CopySelection,
    PasteClipboard,
    Detach,
    /// Scroll by this many lines; negative is up (`scroll_up`, `scroll_up:<lines>`).
    ScrollUp(isize),
    ScrollDown(isize),
    ScrollTop,
    ScrollBottom,
    /// To the previous (negative) or next prompt or failed command.
    JumpTo(WireJumpStop, isize),
    YankLastOutput,
    SelectLastOutput,
    /// List the focused pane's past commands, to copy the output of one.
    OutputHistory,
    NewTab,
    NextTab,
    PrevTab,
    SelectTab {
        index: usize,
        create_if_missing: bool,
    },
    StartRenameTab,
    Split(SplitAxis),
    ClosePane,
    ToggleZoom,
    FocusDir(Direction),
    LastPane,
    ResizeDir(Direction),
    TogglePopup,
    FontIncrease,
    FontDecrease,
    FontReset,
    ReloadConfig,
    EnterCopyMode,
    StartFlash,
    StartSearch,
    StartHints,
    /// Show or hide when each shell command ran (ADR-0035).
    ToggleTimeMarks,
    ToggleSidebar,
    CloseSidebar,
    FocusSidebar,
    NextAttention,
    /// Open the unified Inbox modal (attention queue, queued ask-human questions, agent mail).
    OpenInbox,
    /// Send the focused pane's last OSC 133 command output to an agent (Slice 7A.1).
    SendLastOutputToAgent,
    /// Send the notes taken on a pane's text (copy mode `c`) to its agent as one paste.
    SendReplyNotes,
    /// Review the pending notes and drop some.
    ReviewReplyNotes,
    /// Drop every pending note on the pane.
    ClearReplyNotes,
    /// Fork the focused pane's agent conversation into a split (Slice 8F).
    ForkAgent,
    /// Fork it into a new git worktree tab, asking for the branch name; a pane with no agent gets
    /// a fresh worktree and agent instead.
    ForkAgentWorktree,
    /// Open a new git worktree tab with a fresh agent, asking for the branch name, even when the
    /// pane has an agent that could be forked.
    NewWorktree,
    /// Open another agent beside it for a read-only review of its changes.
    ReviewAgentCross,
    /// Hand its task to another agent (picker for the target).
    HandoffAgent,
    /// Ask the focused worktree's agent to commit and merge it (`/iskra:merge`).
    FinishWorktree,
    SessionSwitcher,
    /// Open the project directory picker to switch to or create a project session.
    OpenProject,
    /// Ask for a host and show its sessions in this window too (ADR-0029).
    ConnectHost,
    /// Pick a connected host and stop showing it.
    DisconnectHost,
    /// Pin the focused pane's current directory as this session's root directory.
    SetSessionCwd,
    CommandPalette,
    /// List the toasts shown so far, to read or copy one that has gone.
    ToastHistory,
    CloseTab,
    SwapPane(Direction),
    /// Label every pane in the tab and swap the focused pane with the one picked.
    SwapPick,
    /// Rebalance all splits in the active tab to equal sizes.
    Equalize,
    /// Run a `[commands.<name>]` entry (`"run:<name>"`): its index in [`Config::commands`] of
    /// the config this binding was parsed with.
    RunCommand(usize),
    /// Run an action a `config.lua` registered with `iskra.action` (`"lua:<name>"`): its index
    /// in [`Config::lua_actions`] of the config this binding was parsed with.
    LuaAction(usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeysConfig {
    /// Leader/prefix key chord (`None` disables leader mode completely).
    pub leader: Option<KeyChord>,
    /// User overrides for direct (non-leader) bindings.
    pub direct: Vec<(KeyChord, ConfigAction)>,
    /// User overrides for post-leader bindings.
    pub leader_bindings: Vec<(LeaderKey, ConfigAction)>,
    /// Programs (foreground process names, e.g. `nvim`) that get the direct pane focus/resize
    /// keys (`Alt+Arrows`, `Ctrl+Arrows`) instead of iskra, like tmux's `is_vim` (ADR-0020).
    pub passthrough: Vec<String>,
}

impl Default for KeysConfig {
    fn default() -> Self {
        Self {
            leader: Some(KeyChord {
                mods: ModSpec {
                    ctrl: true,
                    alt: false,
                    shift: false,
                    logo: false,
                },
                key: "b",
            }),
            direct: Vec::new(),
            leader_bindings: Vec::new(),
            passthrough: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub font: FontConfig,
    pub window: WindowConfig,
    pub terminal: TerminalConfig,
    pub theme: ThemePalette,
    pub chrome_overrides: ChromeOverrides,
    pub keys: KeysConfig,
    pub sidebar: SidebarConfig,
    pub copy_mode: CopyModeConfig,
    pub mouse: MouseConfig,
    pub editor: EditorConfig,
    /// `[open]`: where `iskra open`, clicks, hints and `iskra.open` send a path or address.
    pub open: open::OpenConfig,
    pub flash: FlashConfig,
    pub notifications: NotificationsConfig,
    pub agents: AgentsConfig,
    pub graphics: GraphicsConfig,
    pub shader: ShaderConfig,
    pub worktree: WorktreeConfig,
    pub projects: ProjectsConfig,
    pub history: HistoryConfig,
    pub history_search: HistorySearchConfig,
    pub remote: RemoteConfig,
    pub layouts: BTreeMap<String, LayoutSpec>,
    /// `[commands.*]`, sorted by name.
    pub commands: Vec<NamedCommand>,
    /// The actions a `config.lua` registered, in the order it did; none for a `config.toml`.
    pub lua_actions: Vec<NamedLuaAction>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            font: FontConfig::default(),
            window: WindowConfig::default(),
            terminal: TerminalConfig::default(),
            theme: ThemePalette::kanagawa(),
            chrome_overrides: ChromeOverrides::default(),
            keys: KeysConfig::default(),
            sidebar: SidebarConfig::default(),
            copy_mode: CopyModeConfig::default(),
            mouse: MouseConfig::default(),
            editor: EditorConfig::default(),
            open: open::OpenConfig::default(),
            flash: FlashConfig::default(),
            notifications: NotificationsConfig::default(),
            agents: AgentsConfig::default(),
            graphics: GraphicsConfig::default(),
            shader: ShaderConfig::default(),
            worktree: WorktreeConfig::default(),
            projects: ProjectsConfig::default(),
            history: HistoryConfig::default(),
            history_search: HistorySearchConfig::default(),
            remote: RemoteConfig::default(),
            layouts: BTreeMap::new(),
            commands: Vec::new(),
            lua_actions: Vec::new(),
        }
    }
}

impl Config {
    pub fn chrome_colors(&self) -> ChromeColors {
        self.theme.derive_chrome(&self.chrome_overrides)
    }

    /// Resolved one-key approval/denial keys for an agent `app=`, shared by the Inbox modal and
    /// desktop notifications: explicit `[agents.approvals]` takes precedence, then explicit
    /// `[notifications.approve_keys]` overrides (including `"none"`), then built-in defaults
    /// (`claude-code`, `codex`, `opencode`, `kilo`, `qwen-code`), then `"*"` fallbacks.
    pub fn approval_keys(&self, app: Option<&str>) -> ApprovalKeys {
        let canon = app.map(agent_adapters::canonical_app);
        // 1. Explicit `[agents.approvals.<app>]`.
        if let Some(a) = app
            && let Some(&k) = self
                .agents
                .approvals
                .get(a)
                .or_else(|| canon.and_then(|c| self.agents.approvals.get(c)))
        {
            return k;
        }
        // 2. Explicit `[notifications.approve_keys.<app>]` override (differs from legacy default).
        let legacy_defaults = NotificationsConfig::default().approve_keys;
        if let Some(a) = app {
            let key_entry = self
                .notifications
                .approve_keys
                .get(a)
                .map(|v| (a, v))
                .or_else(|| {
                    canon.and_then(|c| self.notifications.approve_keys.get(c).map(|v| (c, v)))
                });
            if let Some((entry_key, val)) = key_entry {
                let is_override = legacy_defaults.get(entry_key) != Some(val);
                if is_override {
                    return ApprovalKeys {
                        approve: if val == "none" {
                            None
                        } else {
                            ApprovalKey::parse(val)
                        },
                        deny: None,
                    };
                }
            }
        }
        // 3. Built-in per-app defaults (`claude-code`, `codex`, `opencode`, `kilo`, `qwen-code`).
        if let Some(c) = canon
            && let Some(k) = agents::builtin_approval_keys(c)
        {
            return k;
        }
        // 4. Fallback `"*"` in `[agents.approvals]`, then `[notifications.approve_keys]`.
        if let Some(&k) = self.agents.approvals.get("*") {
            return k;
        }
        if let Some(val) = self.notifications.approve_keys.get("*") {
            return ApprovalKeys {
                approve: if val == "none" {
                    None
                } else {
                    ApprovalKey::parse(val)
                },
                deny: None,
            };
        }
        ApprovalKeys::default()
    }

    pub fn wire_theme(&self) -> WireTheme {
        self.theme.to_wire()
    }

    /// What the daemon takes from this config (see [`ServerSettings`]).
    pub fn server_settings(&self) -> ServerSettings {
        ServerSettings {
            theme: Some(self.wire_theme()),
            scrollback_lines: self.terminal.scrollback_lines,
            shell: self.terminal.shell.clone(),
            shell_integration: self.terminal.shell_integration,
            restore_sessions: self.terminal.restore_sessions,
            new_tab_cwd: self.terminal.new_tab_cwd,
            renumber_tabs: self.terminal.renumber_tabs,
            graphics: self.graphics,
            stall_after: self.agents.stall_after,
            history: self.history.clone(),
        }
    }

    /// Parse TOML text into a validated `Config` alongside any non-fatal warnings.
    pub fn parse_toml(input: &str) -> Result<(Self, Vec<String>), String> {
        Self::parse_toml_in(input, None)
    }

    fn parse_toml_in(
        input: &str,
        config_dir: Option<&Path>,
    ) -> Result<(Self, Vec<String>), String> {
        let root = toml::parse(input).map_err(|e| format!("TOML syntax error: {e}"))?;
        Ok(Self::from_table_in(&root, config_dir, Vec::new()))
    }

    /// Validate a config tree, whatever file format it was read from, into a `Config` alongside
    /// any non-fatal warnings. Settings that are wrong are left at their defaults.
    pub fn from_table(root: &Table) -> (Self, Vec<String>) {
        Self::from_table_in(root, None, Vec::new())
    }

    /// [`Self::from_table`] for a config file in `config_dir`, where the relative paths in it
    /// start. A `config.lua` may have registered `lua_actions`, which its key bindings may name
    /// (`"lua:<name>"`).
    pub fn from_table_in(
        root: &Table,
        config_dir: Option<&Path>,
        lua_actions: Vec<NamedLuaAction>,
    ) -> (Self, Vec<String>) {
        let mut cfg = Self {
            lua_actions,
            ..Self::default()
        };
        let mut warnings = Vec::new();

        // Bindings name these (`"run:<name>"`), so they are read before `[keys]`.
        if let Some(value) = root.get("commands") {
            match value.as_table() {
                Some(tbl) => parse_commands_section(tbl, &mut cfg.commands, &mut warnings),
                None => warnings.push("`commands` must be a table".to_string()),
            }
        }

        for (section, value) in root {
            match section.as_str() {
                "commands" => {}
                "font" => {
                    let Some(tbl) = value.as_table() else {
                        warnings.push("`font` must be a table".to_string());
                        continue;
                    };
                    parse_font_section(tbl, &mut cfg.font, &mut warnings);
                }
                "window" => {
                    let Some(tbl) = value.as_table() else {
                        warnings.push("`window` must be a table".to_string());
                        continue;
                    };
                    parse_window_section(tbl, &mut cfg.window, &mut warnings);
                }
                "terminal" => {
                    let Some(tbl) = value.as_table() else {
                        warnings.push("`terminal` must be a table".to_string());
                        continue;
                    };
                    parse_terminal_section(tbl, &mut cfg.terminal, &mut warnings);
                }
                "theme" => {
                    let Some(tbl) = value.as_table() else {
                        warnings.push("`theme` must be a table".to_string());
                        continue;
                    };
                    parse_theme_section(
                        tbl,
                        config_dir,
                        &mut cfg.theme,
                        &mut cfg.chrome_overrides,
                        &mut warnings,
                    );
                }
                "keys" => {
                    let Some(tbl) = value.as_table() else {
                        warnings.push("`keys` must be a table".to_string());
                        continue;
                    };
                    parse_keys_section(
                        tbl,
                        &mut cfg.keys,
                        &cfg.commands,
                        &cfg.lua_actions,
                        &mut warnings,
                    );
                }
                "sidebar" => {
                    let Some(tbl) = value.as_table() else {
                        warnings.push("`sidebar` must be a table".to_string());
                        continue;
                    };
                    parse_sidebar_section(tbl, &mut cfg.sidebar, &mut warnings);
                }
                "copy_mode" => {
                    let Some(tbl) = value.as_table() else {
                        warnings.push("`copy_mode` must be a table".to_string());
                        continue;
                    };
                    parse_copy_mode_section(tbl, &mut cfg.copy_mode, &mut warnings);
                }
                "mouse" => {
                    let Some(tbl) = value.as_table() else {
                        warnings.push("`mouse` must be a table".to_string());
                        continue;
                    };
                    parse_mouse_section(tbl, &mut cfg.mouse, &mut warnings);
                }
                "editor" => {
                    let Some(tbl) = value.as_table() else {
                        warnings.push("`editor` must be a table".to_string());
                        continue;
                    };
                    parse_editor_section(tbl, &mut cfg.editor, &mut warnings);
                }
                "open" => {
                    let Some(tbl) = value.as_table() else {
                        warnings.push("`open` must be a table".to_string());
                        continue;
                    };
                    open::parse_open_section(tbl, &mut cfg.open, &mut warnings);
                }
                "flash" => {
                    let Some(tbl) = value.as_table() else {
                        warnings.push("`flash` must be a table".to_string());
                        continue;
                    };
                    parse_flash_section(tbl, &mut cfg.flash, &mut warnings);
                }
                "notifications" => {
                    let Some(tbl) = value.as_table() else {
                        warnings.push("`notifications` must be a table".to_string());
                        continue;
                    };
                    parse_notifications_section(tbl, &mut cfg.notifications, &mut warnings);
                }
                "agents" => {
                    let Some(tbl) = value.as_table() else {
                        warnings.push("`agents` must be a table".to_string());
                        continue;
                    };
                    agents::parse_agents_section(tbl, &mut cfg.agents, &mut warnings);
                }
                "graphics" => {
                    let Some(tbl) = value.as_table() else {
                        warnings.push("`graphics` must be a table".to_string());
                        continue;
                    };
                    parse_graphics_section(tbl, &mut cfg.graphics, &mut warnings);
                }
                "shader" => {
                    let Some(tbl) = value.as_table() else {
                        warnings.push("`shader` must be a table".to_string());
                        continue;
                    };
                    parse_shader_section(tbl, &mut cfg.shader, &mut warnings);
                }
                "worktree" => {
                    let Some(tbl) = value.as_table() else {
                        warnings.push("`worktree` must be a table".to_string());
                        continue;
                    };
                    parse_worktree_section(tbl, &mut cfg.worktree, &mut warnings);
                }
                "projects" => {
                    let Some(tbl) = value.as_table() else {
                        warnings.push("`projects` must be a table".to_string());
                        continue;
                    };
                    parse_projects_section(tbl, &mut cfg.projects, &mut warnings);
                }
                "history" => {
                    let Some(tbl) = value.as_table() else {
                        warnings.push("`history` must be a table".to_string());
                        continue;
                    };
                    parse_history_section(
                        tbl,
                        &mut cfg.history,
                        &mut cfg.history_search,
                        &mut warnings,
                    );
                }
                "remote" => {
                    let Some(tbl) = value.as_table() else {
                        warnings.push("`remote` must be a table".to_string());
                        continue;
                    };
                    parse_remote_section(tbl, &mut cfg.remote, &mut warnings);
                }
                "layouts" => {
                    let Some(tbl) = value.as_table() else {
                        warnings.push("`layouts` must be a table".to_string());
                        continue;
                    };
                    parse_layouts_section(tbl, &mut cfg.layouts, &mut warnings);
                }
                other => {
                    warnings.push(format!("unknown top-level config section `{other}`"));
                }
            }
        }

        (cfg, warnings)
    }

    /// Load a `config.toml` from `path`. If the file does not exist, returns
    /// `(Config::default(), vec![])`. A `config.lua` is an error here: only clients run Lua
    /// (`iskra_lua::load_config_file` reads both formats).
    pub fn load_from_path(path: &Path) -> Result<(Self, Vec<String>), String> {
        if ConfigFormat::of(path) == ConfigFormat::Lua {
            return Err(format!(
                "{} is a Lua config, which iskra-gui and `iskra` evaluate; the daemon gets its \
                 settings from them",
                path.display()
            ));
        }
        match std::fs::read_to_string(path) {
            Ok(contents) => Self::parse_toml_in(&contents, path.parent()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok((Self::default(), Vec::new())),
            Err(e) => Err(format!("failed to read {}: {e}", path.display())),
        }
    }

    /// Merge a project-local `.iskra.toml` only after verifying it in the user's trust store
    /// (`iskra trust`). Missing files are ignored silently; present untrusted files return `Err`.
    pub fn apply_project_override_trusted(&mut self, path: &Path) -> Result<Vec<String>, String> {
        let Some(contents) = project_trust::read_trusted_project_config(path)? else {
            return Ok(Vec::new());
        };
        self.apply_project_override_str(&contents)
    }

    fn apply_project_override_str(&mut self, contents: &str) -> Result<Vec<String>, String> {
        let root = toml::parse(contents).map_err(|e| format!("TOML syntax error: {e}"))?;
        let mut warnings = Vec::new();
        if let Some(val) = root.get("worktree") {
            if let Some(tbl) = val.as_table() {
                parse_worktree_section(tbl, &mut self.worktree, &mut warnings);
            } else {
                warnings.push("`worktree` must be a table".to_string());
            }
        }
        if let Some(val) = root.get("layouts") {
            if let Some(tbl) = val.as_table() {
                parse_layouts_section(tbl, &mut self.layouts, &mut warnings);
            } else {
                warnings.push("`layouts` must be a table".to_string());
            }
        }
        Ok(warnings)
    }
}

/// What the daemon takes from a config: colors for terminal color queries, the scrollback limit,
/// the shell new panes run and whether it gets iskra's integration, whether sessions are restored,
/// where new tabs start, whether closing a tab renumbers the rest, Kitty graphics, the agent
/// stall timeout and which commands go into the history. A client that evaluated a
/// `config.lua` sends it as `ClientMsg::ApplyServerConfig`, so the daemon never runs Lua
/// (ADR-0022).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerSettings {
    /// `None` leaves the panes' colors as they are.
    pub theme: Option<WireTheme>,
    pub scrollback_lines: usize,
    pub shell: Option<String>,
    pub shell_integration: bool,
    pub restore_sessions: bool,
    pub new_tab_cwd: NewTabCwd,
    pub renumber_tabs: bool,
    pub graphics: GraphicsConfig,
    pub stall_after: Option<Duration>,
    pub history: HistoryConfig,
}

impl ServerSettings {
    pub fn to_wire(&self) -> WireServerConfig {
        WireServerConfig {
            theme: self.theme.clone(),
            scrollback_lines: self.scrollback_lines as u64,
            shell: self.shell.clone(),
            shell_integration: self.shell_integration,
            restore_sessions: self.restore_sessions,
            new_tab_cwd: self.new_tab_cwd.to_wire(),
            renumber_tabs: self.renumber_tabs,
            graphics: self.graphics.to_wire(),
            stall_after_ms: self
                .stall_after
                .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
            history_enabled: self.history.enabled,
            history_ignore: self.history.ignore.clone(),
        }
    }

    /// The settings a client sent, held to the limits a config file has.
    pub fn from_wire(wire: &WireServerConfig) -> Self {
        Self {
            theme: wire.theme.clone(),
            scrollback_lines: usize::try_from(wire.scrollback_lines)
                .unwrap_or(MAX_SCROLLBACK_LINES)
                .min(MAX_SCROLLBACK_LINES),
            shell: wire
                .shell
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            shell_integration: wire.shell_integration,
            restore_sessions: wire.restore_sessions,
            new_tab_cwd: NewTabCwd::from_wire(wire.new_tab_cwd),
            renumber_tabs: wire.renumber_tabs,
            graphics: GraphicsConfig::from_wire(&wire.graphics),
            stall_after: wire
                .stall_after_ms
                .filter(|&ms| ms > 0)
                .map(Duration::from_millis),
            history: HistoryConfig {
                enabled: wire.history_enabled,
                ignore: wire.history_ignore.clone(),
            },
        }
    }
}

/// The language a config file is written in, told by its extension: `.lua` is Lua, anything else
/// TOML.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigFormat {
    Toml,
    Lua,
}

impl ConfigFormat {
    pub fn of(path: &Path) -> Self {
        match path.extension() {
            Some(ext) if ext == "lua" => Self::Lua,
            _ => Self::Toml,
        }
    }
}

/// The directory the user's config lives in: `$XDG_CONFIG_HOME/iskra`, else
/// `$HOME/.config/iskra`.
pub fn default_config_dir() -> Option<PathBuf> {
    config_dir_from(&process_env)
}

fn process_env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

fn config_dir_from(env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    env("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| env("HOME").map(|h| PathBuf::from(h).join(".config")))
        .map(|config| config.join("iskra"))
}

/// Resolve the default config file path: `$ISKRA_CONFIG`, else `config.lua` in
/// [`default_config_dir`] when there is one, else `config.toml` there. Returns `None` if none of
/// `ISKRA_CONFIG`, `XDG_CONFIG_HOME` and `HOME` is set, so callers never accidentally load an
/// untrusted `./iskra.toml` from CWD.
pub fn try_default_config_path() -> Option<PathBuf> {
    config_path_from(&process_env, &|p| p.is_file())
}

fn config_path_from(
    env: &dyn Fn(&str) -> Option<String>,
    is_file: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if let Some(path) = env("ISKRA_CONFIG") {
        return Some(PathBuf::from(path));
    }
    Some(config_path_in(&config_dir_from(env)?, is_file))
}

fn config_path_in(dir: &Path, is_file: &dyn Fn(&Path) -> bool) -> PathBuf {
    let [lua, toml] = config_files_in(dir);
    if is_file(&lua) { lua } else { toml }
}

/// The files a config directory can have the config in, the one that wins first.
pub fn config_files_in(dir: &Path) -> [PathBuf; 2] {
    ["config.lua", "config.toml"].map(|file| dir.join(file))
}

/// The config of the directory `dir` right now: a program that runs for long asks again when it
/// reloads, because the user may have moved from one format to the other.
pub fn current_config_in(dir: &Path) -> PathBuf {
    config_path_in(dir, &|p| p.is_file())
}

/// Where [`default_config_path`] looks for the config, or `None` when `$ISKRA_CONFIG` names the
/// file.
pub fn searched_config_dir() -> Option<PathBuf> {
    if process_env("ISKRA_CONFIG").is_some() {
        return None;
    }
    default_config_dir()
}

/// A warning for a `config.lua` that hides a `config.toml` beside it, which is then never read.
pub fn shadowed_config_warning(path: &Path) -> Option<String> {
    if path.file_name()? != "config.lua" || !path.is_file() {
        return None;
    }
    let toml = path.with_file_name("config.toml");
    toml.is_file().then(|| {
        format!(
            "{} is ignored: {} takes its place (remove one of them)",
            toml.display(),
            path.display()
        )
    })
}

/// Resolve the default config file path, or a non-existent path under `/dev/null` when
/// `ISKRA_CONFIG`, `XDG_CONFIG_HOME`, and `HOME` are all unset (never falls back to CWD).
pub fn default_config_path() -> PathBuf {
    try_default_config_path().unwrap_or_else(|| PathBuf::from("/dev/null/iskra/config.toml"))
}

/// Lines a bare `scroll_up` / `scroll_down` moves.
pub const DEFAULT_SCROLL_LINES: isize = 10;

/// The `<lines>` of `scroll_up:<lines>` / `scroll_down:<lines>`.
fn parse_scroll_lines(lines: &str, spec: &str) -> Result<isize, String> {
    match lines.trim().parse::<isize>() {
        Ok(n) if (1..=MAX_SCROLL_LINES).contains(&n) => Ok(n),
        _ => Err(format!(
            "scroll amount in `{spec}` must be a number of lines from 1 to {MAX_SCROLL_LINES}"
        )),
    }
}

/// The most lines one `scroll_up:<lines>` / `scroll_down:<lines>` may move.
const MAX_SCROLL_LINES: isize = 100_000;

pub fn parse_action(spec: &str) -> Result<ConfigAction, String> {
    let norm = spec.trim().to_ascii_lowercase().replace('-', "_");
    if let Some(rest) = norm.strip_prefix("select_tab_or_create_") {
        let idx: usize = rest
            .parse()
            .map_err(|_| format!("invalid tab index in action `{spec}`"))?;
        if (1..=10).contains(&idx) {
            return Ok(ConfigAction::SelectTab {
                index: idx,
                create_if_missing: true,
            });
        }
        return Err(format!("tab index out of range 1..=10 in `{spec}`"));
    }
    if let Some(rest) = norm.strip_prefix("select_tab_") {
        let idx: usize = rest
            .parse()
            .map_err(|_| format!("invalid tab index in action `{spec}`"))?;
        if (1..=10).contains(&idx) {
            return Ok(ConfigAction::SelectTab {
                index: idx,
                create_if_missing: false,
            });
        }
        return Err(format!("tab index out of range 1..=10 in `{spec}`"));
    }
    if let Some(lines) = norm.strip_prefix("scroll_up:") {
        return Ok(ConfigAction::ScrollUp(-parse_scroll_lines(lines, spec)?));
    }
    if let Some(lines) = norm.strip_prefix("scroll_down:") {
        return Ok(ConfigAction::ScrollDown(parse_scroll_lines(lines, spec)?));
    }
    match norm.as_str() {
        "none" | "unbind" | "disabled" => Ok(ConfigAction::None),
        "toggle_overlay" | "overlay" => Ok(ConfigAction::ToggleOverlay),
        "copy_selection" | "copy" => Ok(ConfigAction::CopySelection),
        "paste_clipboard" | "paste" => Ok(ConfigAction::PasteClipboard),
        "detach" => Ok(ConfigAction::Detach),
        "scroll_up" => Ok(ConfigAction::ScrollUp(-DEFAULT_SCROLL_LINES)),
        "scroll_down" => Ok(ConfigAction::ScrollDown(DEFAULT_SCROLL_LINES)),
        "scroll_top" | "scroll_to_top" => Ok(ConfigAction::ScrollTop),
        "scroll_bottom" | "scroll_to_bottom" => Ok(ConfigAction::ScrollBottom),
        "prompt_prev" | "jump_prompt_prev" => Ok(ConfigAction::JumpTo(WireJumpStop::Prompt, -1)),
        "prompt_next" | "jump_prompt_next" => Ok(ConfigAction::JumpTo(WireJumpStop::Prompt, 1)),
        "failed_command_prev" => Ok(ConfigAction::JumpTo(WireJumpStop::FailedCommand, -1)),
        "failed_command_next" => Ok(ConfigAction::JumpTo(WireJumpStop::FailedCommand, 1)),
        "yank_last_output" | "copy_last_output" => Ok(ConfigAction::YankLastOutput),
        "select_last_output" => Ok(ConfigAction::SelectLastOutput),
        "output_history" | "command_outputs" => Ok(ConfigAction::OutputHistory),
        "new_tab" => Ok(ConfigAction::NewTab),
        "next_tab" => Ok(ConfigAction::NextTab),
        "prev_tab" => Ok(ConfigAction::PrevTab),
        "rename_tab" | "start_rename_tab" => Ok(ConfigAction::StartRenameTab),
        "split_horizontal" | "split_h" => Ok(ConfigAction::Split(SplitAxis::Horizontal)),
        "split_vertical" | "split_v" => Ok(ConfigAction::Split(SplitAxis::Vertical)),
        "close_pane" => Ok(ConfigAction::ClosePane),
        "toggle_zoom" | "zoom" => Ok(ConfigAction::ToggleZoom),
        "focus_left" => Ok(ConfigAction::FocusDir(Direction::Left)),
        "focus_right" => Ok(ConfigAction::FocusDir(Direction::Right)),
        "focus_up" => Ok(ConfigAction::FocusDir(Direction::Up)),
        "focus_down" => Ok(ConfigAction::FocusDir(Direction::Down)),
        "last_pane" => Ok(ConfigAction::LastPane),
        "resize_left" => Ok(ConfigAction::ResizeDir(Direction::Left)),
        "resize_right" => Ok(ConfigAction::ResizeDir(Direction::Right)),
        "resize_up" => Ok(ConfigAction::ResizeDir(Direction::Up)),
        "resize_down" => Ok(ConfigAction::ResizeDir(Direction::Down)),
        "toggle_popup" | "popup" => Ok(ConfigAction::TogglePopup),
        "font_increase" | "increase_font_size" => Ok(ConfigAction::FontIncrease),
        "font_decrease" | "decrease_font_size" => Ok(ConfigAction::FontDecrease),
        "font_reset" | "reset_font_size" => Ok(ConfigAction::FontReset),
        "reload_config" | "reload" => Ok(ConfigAction::ReloadConfig),
        "enter_copy_mode" | "copy_mode" => Ok(ConfigAction::EnterCopyMode),
        "flash_jump" | "flash" | "start_flash" => Ok(ConfigAction::StartFlash),
        "search_scrollback" | "search" | "start_search" => Ok(ConfigAction::StartSearch),
        "hints" | "start_hints" | "regex_hints" => Ok(ConfigAction::StartHints),
        "toggle_time_marks" => Ok(ConfigAction::ToggleTimeMarks),
        "toggle_sidebar" => Ok(ConfigAction::ToggleSidebar),
        "close_sidebar" => Ok(ConfigAction::CloseSidebar),
        "focus_sidebar" => Ok(ConfigAction::FocusSidebar),
        "next_attention" | "attention" | "next_agent" => Ok(ConfigAction::NextAttention),
        "open_inbox" | "inbox" => Ok(ConfigAction::OpenInbox),
        "send_last_output" | "send_last_output_to_agent" => Ok(ConfigAction::SendLastOutputToAgent),
        "send_notes" | "send_reply_notes" => Ok(ConfigAction::SendReplyNotes),
        "review_notes" | "review_reply_notes" => Ok(ConfigAction::ReviewReplyNotes),
        "clear_notes" | "clear_reply_notes" => Ok(ConfigAction::ClearReplyNotes),
        "fork_agent" => Ok(ConfigAction::ForkAgent),
        "fork_agent_worktree" => Ok(ConfigAction::ForkAgentWorktree),
        "new_worktree" => Ok(ConfigAction::NewWorktree),
        "review_agent_cross" | "cross_review" => Ok(ConfigAction::ReviewAgentCross),
        "handoff_agent" | "handoff" => Ok(ConfigAction::HandoffAgent),
        "finish_worktree" | "merge_worktree" => Ok(ConfigAction::FinishWorktree),
        "open_project" | "projects" | "project_picker" => Ok(ConfigAction::OpenProject),
        "connect_host" => Ok(ConfigAction::ConnectHost),
        "disconnect_host" => Ok(ConfigAction::DisconnectHost),
        "set_session_cwd" | "pin_session_cwd" => Ok(ConfigAction::SetSessionCwd),
        "session_switcher" | "switcher" | "choose_tree" => Ok(ConfigAction::SessionSwitcher),
        "command_palette" | "palette" | "commands" => Ok(ConfigAction::CommandPalette),
        "toast_history" | "notification_history" | "toasts" => Ok(ConfigAction::ToastHistory),
        "close_tab" => Ok(ConfigAction::CloseTab),
        "swap_left" => Ok(ConfigAction::SwapPane(Direction::Left)),
        "swap_right" => Ok(ConfigAction::SwapPane(Direction::Right)),
        "swap_up" => Ok(ConfigAction::SwapPane(Direction::Up)),
        "swap_down" => Ok(ConfigAction::SwapPane(Direction::Down)),
        "swap_pick" | "swap_pane" | "pick_swap" => Ok(ConfigAction::SwapPick),
        "equalize" | "equalize_panes" | "even" => Ok(ConfigAction::Equalize),
        _ => Err(format!("unknown action `{spec}`")),
    }
}

fn parse_font_section(
    tbl: &BTreeMap<String, toml::Value>,
    out: &mut FontConfig,
    warnings: &mut Vec<String>,
) {
    for (k, v) in tbl {
        match k.as_str() {
            "family" => match v.as_str() {
                Some(s) => {
                    let t = s.trim();
                    out.family = if t.is_empty() {
                        None
                    } else {
                        Some(t.to_string())
                    };
                }
                None => warnings.push("`font.family` must be a string".to_string()),
            },
            "size" => match v.as_f64() {
                Some(sz) if sz.is_finite() => {
                    out.size = (sz as f32).clamp(MIN_FONT_SIZE_PT, MAX_FONT_SIZE_PT);
                }
                _ => warnings.push("`font.size` must be a number".to_string()),
            },
            "line_height" => match v.as_f64() {
                Some(lh) if lh.is_finite() => {
                    out.line_height = (lh as f32).clamp(0.9, 2.5);
                }
                _ => warnings.push("`font.line_height` must be a number".to_string()),
            },
            other => warnings.push(format!("unknown key `font.{other}`")),
        }
    }
}

fn parse_window_section(
    tbl: &BTreeMap<String, toml::Value>,
    out: &mut WindowConfig,
    warnings: &mut Vec<String>,
) {
    for (k, v) in tbl {
        match k.as_str() {
            "padding" => match v.as_f64() {
                Some(p) if p.is_finite() => out.padding = (p as f32).clamp(0.0, 64.0),
                _ => warnings.push("`window.padding` must be a number".to_string()),
            },
            "width" => match v.as_i64() {
                Some(w) if w >= 240 => out.width = w.min(8192) as u32,
                _ => warnings.push("`window.width` must be an integer >= 240".to_string()),
            },
            "height" => match v.as_i64() {
                Some(h) if h >= 160 => out.height = h.min(8192) as u32,
                _ => warnings.push("`window.height` must be an integer >= 160".to_string()),
            },
            "titlebar" => match v.as_bool() {
                Some(b) => out.titlebar = b,
                None => warnings.push("`window.titlebar` must be a boolean".to_string()),
            },
            "time_marks" => match v.as_bool() {
                Some(b) => out.time_marks = b,
                None => warnings.push("`window.time_marks` must be a boolean".to_string()),
            },
            "failure_marks" => match v.as_bool() {
                Some(b) => out.failure_marks = b,
                None => warnings.push("`window.failure_marks` must be a boolean".to_string()),
            },
            other => warnings.push(format!("unknown key `window.{other}`")),
        }
    }
}

fn parse_terminal_section(
    tbl: &BTreeMap<String, toml::Value>,
    out: &mut TerminalConfig,
    warnings: &mut Vec<String>,
) {
    for (k, v) in tbl {
        match k.as_str() {
            "scrollback_lines" => match v.as_i64() {
                Some(n) if n >= 0 => {
                    out.scrollback_lines = usize::try_from(n)
                        .unwrap_or(MAX_SCROLLBACK_LINES)
                        .min(MAX_SCROLLBACK_LINES);
                }
                _ => warnings
                    .push("`terminal.scrollback_lines` must be a non-negative integer".to_string()),
            },
            "shell" => match v.as_str() {
                Some(s) => {
                    let t = s.trim();
                    out.shell = if t.is_empty() {
                        None
                    } else {
                        Some(t.to_string())
                    };
                }
                None => warnings.push("`terminal.shell` must be a string".to_string()),
            },
            "shell_integration" => match v.as_bool() {
                Some(b) => out.shell_integration = b,
                None => warnings.push("`terminal.shell_integration` must be a boolean".to_string()),
            },
            "restore_sessions" => match v.as_bool() {
                Some(b) => out.restore_sessions = b,
                None => warnings.push("`terminal.restore_sessions` must be a boolean".to_string()),
            },
            "new_tab_cwd" => match v.as_str().and_then(NewTabCwd::parse) {
                Some(mode) => out.new_tab_cwd = mode,
                None => warnings.push(
                    "`terminal.new_tab_cwd` must be \"session\", \"pane\", or \"home\"".to_string(),
                ),
            },
            "renumber_tabs" => match v.as_bool() {
                Some(b) => out.renumber_tabs = b,
                None => warnings.push("`terminal.renumber_tabs` must be a boolean".to_string()),
            },
            "confirm_close" => match v.as_str().and_then(ConfirmClose::parse) {
                Some(mode) => out.confirm_close = mode,
                None => warnings.push(
                    "`terminal.confirm_close` must be \"running\", \"always\", or \"never\""
                        .to_string(),
                ),
            },
            other => warnings.push(format!("unknown key `terminal.{other}`")),
        }
    }
}

fn parse_rgb_value(key: &str, v: &toml::Value, warnings: &mut Vec<String>) -> Option<WireRgb> {
    match v.as_str() {
        Some(s) => match parse_hex_rgb(s) {
            Ok(rgb) => Some(rgb),
            Err(e) => {
                warnings.push(format!("`{key}`: {e}"));
                None
            }
        },
        None => {
            warnings.push(format!("`{key}` must be a `#RRGGBB` string"));
            None
        }
    }
}

fn parse_theme_section(
    tbl: &BTreeMap<String, toml::Value>,
    config_dir: Option<&Path>,
    out: &mut ThemePalette,
    chrome: &mut ChromeOverrides,
    warnings: &mut Vec<String>,
) {
    // Apply the base theme (`name`, then `file`) first so explicit color overrides take
    // precedence regardless of key order.
    if let Some(name_val) = tbl.get("name") {
        match name_val.as_str() {
            Some(name) => match theme_file::resolve_theme(name) {
                Ok(preset) => *out = preset,
                Err(e) => warnings.push(format!("`theme.name`: {e}")),
            },
            None => warnings.push("`theme.name` must be a string".to_string()),
        }
    }
    if let Some(file_val) = tbl.get("file") {
        if tbl.contains_key("name") {
            warnings.push("`theme.file` overrides `theme.name`; set only one".to_string());
        }
        match file_val.as_str() {
            Some(raw) => {
                let loaded =
                    agents::expand_path(raw, &|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
                        .map(|p| config_dir.unwrap_or(Path::new("")).join(p))
                        .and_then(|p| theme_file::load_theme_file(&p));
                match loaded {
                    Ok(theme) => *out = theme,
                    Err(e) => warnings.push(format!("`theme.file`: {e}")),
                }
            }
            None => warnings.push("`theme.file` must be a string path".to_string()),
        }
    }

    for (k, v) in tbl {
        match k.as_str() {
            "name" | "file" => {}
            "foreground" => {
                if let Some(c) = parse_rgb_value("theme.foreground", v, warnings) {
                    out.foreground = c;
                }
            }
            "background" => {
                if let Some(c) = parse_rgb_value("theme.background", v, warnings) {
                    out.background = c;
                }
            }
            "cursor" => {
                if let Some(c) = parse_rgb_value("theme.cursor", v, warnings) {
                    out.cursor = c;
                }
            }
            "palette" => {
                match v.as_array() {
                    Some(arr) => {
                        if arr.len() > 16 {
                            warnings.push("`theme.palette` supports up to 16 ANSI entries; extra entries ignored".to_string());
                        }
                        for (idx, item) in arr.iter().take(16).enumerate() {
                            if let Some(c) =
                                parse_rgb_value(&format!("theme.palette[{idx}]"), item, warnings)
                            {
                                out.ansi_16[idx] = c;
                            }
                        }
                    }
                    None => warnings
                        .push("`theme.palette` must be an array of `#RRGGBB` strings".to_string()),
                }
            }
            "chrome" => match v.as_table() {
                Some(ctbl) => parse_chrome_section(ctbl, chrome, warnings),
                None => warnings.push("`theme.chrome` must be a table".to_string()),
            },
            other => {
                if let Some(idx_str) = other.strip_prefix("color")
                    && let Ok(idx) = idx_str.parse::<usize>()
                    && idx < 16
                {
                    if let Some(c) = parse_rgb_value(&format!("theme.{other}"), v, warnings) {
                        out.ansi_16[idx] = c;
                    }
                } else {
                    warnings.push(format!("unknown key `theme.{other}`"));
                }
            }
        }
    }
}

fn parse_chrome_section(
    tbl: &BTreeMap<String, toml::Value>,
    out: &mut ChromeOverrides,
    warnings: &mut Vec<String>,
) {
    for (k, v) in tbl {
        match k.as_str() {
            "tab_bar_bg" => {
                out.tab_bar_bg = parse_rgb_value("theme.chrome.tab_bar_bg", v, warnings)
            }
            "tab_bar_border" => {
                out.tab_bar_border = parse_rgb_value("theme.chrome.tab_bar_border", v, warnings);
            }
            "active_border" => {
                out.active_border = parse_rgb_value("theme.chrome.active_border", v, warnings);
            }
            "inactive_border" => {
                out.inactive_border = parse_rgb_value("theme.chrome.inactive_border", v, warnings);
            }
            "accent" => out.accent = parse_rgb_value("theme.chrome.accent", v, warnings),
            "leader_bg" => out.leader_bg = parse_rgb_value("theme.chrome.leader_bg", v, warnings),
            "selection_bg" => {
                out.selection_bg = parse_rgb_value("theme.chrome.selection_bg", v, warnings);
            }
            "inactive_dim_alpha" => match v.as_f64() {
                Some(a) if a.is_finite() => {
                    out.inactive_dim_alpha = Some((a as f32).clamp(0.0, 0.65))
                }
                _ => {
                    warnings.push("`theme.chrome.inactive_dim_alpha` must be a number".to_string())
                }
            },
            other => warnings.push(format!("unknown key `theme.chrome.{other}`")),
        }
    }
}

/// A binding's action: a built-in action name, `run:<name>` for a `[commands.<name>]` entry, or
/// `lua:<name>` for an action a `config.lua` registered.
fn parse_binding_action(
    spec: &str,
    commands: &[NamedCommand],
    lua_actions: &[NamedLuaAction],
) -> Result<ConfigAction, String> {
    let spec = spec.trim();
    if let Some(name) = spec.strip_prefix("run:") {
        let name = name.trim();
        return commands
            .iter()
            .position(|c| c.name == name)
            .map(ConfigAction::RunCommand)
            .ok_or_else(|| {
                format!("unknown command `{name}`; define it under `[commands.{name}]`")
            });
    }
    if let Some(name) = spec.strip_prefix("lua:") {
        let name = name.trim();
        return lua_actions
            .iter()
            .position(|a| a.name == name)
            .map(ConfigAction::LuaAction)
            .ok_or_else(|| {
                format!(
                    "unknown Lua action `{name}`; register it in config.lua with \
                     `iskra.action(\"{name}\", ...)`"
                )
            });
    }
    parse_action(spec)
}

fn parse_keys_section(
    tbl: &BTreeMap<String, toml::Value>,
    out: &mut KeysConfig,
    commands: &[NamedCommand],
    lua_actions: &[NamedLuaAction],
    warnings: &mut Vec<String>,
) {
    for (k, v) in tbl {
        match k.as_str() {
            "leader" => match v.as_str() {
                Some(s) => {
                    let norm = s.trim().to_ascii_lowercase();
                    if norm.is_empty() || norm == "none" || norm == "disabled" {
                        out.leader = None;
                    } else {
                        match parse_key_chord(s) {
                            Ok(chord) => out.leader = Some(chord),
                            Err(e) => warnings.push(format!("`keys.leader`: {e}")),
                        }
                    }
                }
                None => {
                    warnings.push("`keys.leader` must be a string (e.g. \"ctrl+b\")".to_string())
                }
            },
            "direct" => match v.as_table() {
                Some(dtbl) => {
                    for (bind_str, act_val) in dtbl {
                        let Some(act_str) = act_val.as_str() else {
                            warnings.push(format!(
                                "`keys.direct.\"{bind_str}\"` must be a string action"
                            ));
                            continue;
                        };
                        match (
                            parse_key_chord(bind_str),
                            parse_binding_action(act_str, commands, lua_actions),
                        ) {
                            (Ok(chord), Ok(act)) => out.direct.push((chord, act)),
                            (Err(e), _) => warnings.push(format!("`keys.direct`: {e}")),
                            (_, Err(e)) => {
                                warnings.push(format!("`keys.direct.\"{bind_str}\"`: {e}"))
                            }
                        }
                    }
                }
                None => warnings.push("`keys.direct` must be a table".to_string()),
            },
            "leader_bindings" => match v.as_table() {
                Some(ltbl) => {
                    for (bind_str, act_val) in ltbl {
                        let Some(act_str) = act_val.as_str() else {
                            warnings.push(format!(
                                "`keys.leader_bindings.\"{bind_str}\"` must be a string action"
                            ));
                            continue;
                        };
                        match (
                            LeaderKey::parse(bind_str),
                            parse_binding_action(act_str, commands, lua_actions),
                        ) {
                            (Ok(key), Ok(act)) => out.leader_bindings.push((key, act)),
                            (Err(e), _) => warnings.push(format!("`keys.leader_bindings`: {e}")),
                            (_, Err(e)) => {
                                warnings
                                    .push(format!("`keys.leader_bindings.\"{bind_str}\"`: {e}"));
                            }
                        }
                    }
                }
                None => warnings.push("`keys.leader_bindings` must be a table".to_string()),
            },
            "passthrough" => {
                if let Some(programs) = parse_string_array("keys.passthrough", v, warnings) {
                    out.passthrough = programs
                        .into_iter()
                        .map(|p| p.trim().to_string())
                        .filter(|p| !p.is_empty())
                        .collect();
                }
            }
            other => warnings.push(format!("unknown key `keys.{other}`")),
        }
    }
}

fn parse_string_array(
    key: &str,
    v: &toml::Value,
    warnings: &mut Vec<String>,
) -> Option<Vec<String>> {
    let Some(arr) = v.as_array() else {
        warnings.push(format!("`{key}` must be an array of strings"));
        return None;
    };
    let mut out = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        match item.as_str() {
            Some(s) => out.push(s.to_string()),
            None => warnings.push(format!("`{key}[{idx}]` must be a string")),
        }
    }
    Some(out)
}

fn parse_sidebar_section(
    tbl: &BTreeMap<String, toml::Value>,
    out: &mut SidebarConfig,
    warnings: &mut Vec<String>,
) {
    for (k, v) in tbl {
        match k.as_str() {
            "enabled" => match v.as_bool() {
                Some(b) => out.enabled = b,
                None => warnings.push("`sidebar.enabled` must be a boolean".to_string()),
            },
            "width_cols" => match v.as_i64() {
                Some(w) if w >= i64::from(MIN_SIDEBAR_WIDTH_COLS) => {
                    out.width_cols = w.min(i64::from(MAX_SIDEBAR_WIDTH_COLS)) as u16
                }
                _ => warnings.push("`sidebar.width_cols` must be an integer >= 16".to_string()),
            },
            other => warnings.push(format!("unknown key `sidebar.{other}`")),
        }
    }
}

fn parse_copy_mode_section(
    tbl: &BTreeMap<String, toml::Value>,
    out: &mut CopyModeConfig,
    warnings: &mut Vec<String>,
) {
    for (k, v) in tbl {
        match k.as_str() {
            "exit_on_mouse_copy" => match v.as_bool() {
                Some(b) => out.exit_on_mouse_copy = b,
                None => {
                    warnings.push("`copy_mode.exit_on_mouse_copy` must be a boolean".to_string())
                }
            },
            other => warnings.push(format!("unknown key `copy_mode.{other}`")),
        }
    }
}

fn parse_mouse_section(
    tbl: &BTreeMap<String, toml::Value>,
    out: &mut MouseConfig,
    warnings: &mut Vec<String>,
) {
    for (k, v) in tbl {
        match k.as_str() {
            "link_modifier" => match v.as_str().and_then(ClickModifier::parse) {
                Some(modifier) => out.link_modifier = modifier,
                None => warnings.push(format!(
                    "`mouse.link_modifier` must be one of: {}",
                    ClickModifier::NAMES.join(", ")
                )),
            },
            "path_modifier" => match v.as_str() {
                Some("none") => out.path_modifier = None,
                name => match name.and_then(ClickModifier::parse) {
                    Some(modifier) => out.path_modifier = Some(modifier),
                    None => warnings.push(format!(
                        "`mouse.path_modifier` must be one of: {}, none",
                        ClickModifier::NAMES.join(", ")
                    )),
                },
            },
            "focus_on_scroll" => match v.as_bool() {
                Some(b) => out.focus_on_scroll = b,
                None => warnings.push("`mouse.focus_on_scroll` must be a boolean".to_string()),
            },
            other => warnings.push(format!("unknown key `mouse.{other}`")),
        }
    }
}

fn parse_editor_section(
    tbl: &BTreeMap<String, toml::Value>,
    out: &mut EditorConfig,
    warnings: &mut Vec<String>,
) {
    for (k, v) in tbl {
        match k.as_str() {
            "run" => {
                let argv = parse_command_line("editor.run", v, warnings);
                if argv.first().is_none_or(|prog| prog.is_empty()) {
                    warnings.push("`editor` needs a non-empty `run`".to_string());
                } else {
                    out.argv = argv;
                }
            }
            "in" => {
                if let Some(target) = parse_command_target("editor.in", v, warnings) {
                    out.target = target;
                }
            }
            other => warnings.push(format!("unknown key `editor.{other}`")),
        }
    }
}

fn parse_flash_section(
    tbl: &BTreeMap<String, toml::Value>,
    out: &mut FlashConfig,
    warnings: &mut Vec<String>,
) {
    for (k, v) in tbl {
        match k.as_str() {
            "scope" => match v.as_str() {
                Some("pane") => out.scope = FlashScope::Pane,
                Some("window") => out.scope = FlashScope::Window,
                _ => warnings.push("`flash.scope` must be \"pane\" or \"window\"".to_string()),
            },
            other => warnings.push(format!("unknown key `flash.{other}`")),
        }
    }
}

fn parse_notifications_section(
    tbl: &BTreeMap<String, toml::Value>,
    out: &mut NotificationsConfig,
    warnings: &mut Vec<String>,
) {
    for (k, v) in tbl {
        match k.as_str() {
            "agents" => match v.as_bool() {
                Some(b) => out.agents = b,
                None => warnings.push("`notifications.agents` must be a boolean".to_string()),
            },
            "agent_states" => match v.as_array() {
                Some(items) => {
                    let mut states = Vec::new();
                    for item in items {
                        match item.as_str().and_then(WireAgentState::parse) {
                            Some(
                                st @ (WireAgentState::Waiting
                                | WireAgentState::Error
                                | WireAgentState::Done),
                            ) => {
                                if !states.contains(&st) {
                                    states.push(st);
                                }
                            }
                            _ => warnings.push(format!(
                                "`notifications.agent_states` entry {item:?} must be one of waiting, error, done"
                            )),
                        }
                    }
                    out.agent_states = states;
                }
                None => warnings
                    .push("`notifications.agent_states` must be an array of strings".to_string()),
            },
            "approve_keys" => match v.as_table() {
                Some(keys) => {
                    for (app, key) in keys {
                        match key.as_str() {
                            Some(k) if k == "none" || k.chars().count() == 1 => {
                                let canon = agent_adapters::canonical_app(app);
                                out.approve_keys.insert(canon.to_string(), k.to_string());
                            }
                            _ => warnings.push(format!(
                                "`notifications.approve_keys.{app}` must be a single character or \"none\""
                            )),
                        }
                    }
                }
                None => warnings.push("`notifications.approve_keys` must be a table".to_string()),
            },
            "command_finished_after" => match agents::parse_duration_or_off(v) {
                Some(d) => out.command_finished_after = d,
                None => warnings.push(
                    "`notifications.command_finished_after` must be a duration like \"10s\", \"2m\", or \"off\""
                        .to_string(),
                ),
            },
            other => warnings.push(format!("unknown key `notifications.{other}`")),
        }
    }
}

fn parse_graphics_section(
    tbl: &BTreeMap<String, toml::Value>,
    out: &mut GraphicsConfig,
    warnings: &mut Vec<String>,
) {
    for (k, v) in tbl {
        let flag = match k.as_str() {
            "enabled" => Some(&mut out.enabled),
            "allow_file" => Some(&mut out.allow_file),
            "allow_temp_file" => Some(&mut out.allow_temp_file),
            "allow_shared_mem" => Some(&mut out.allow_shared_mem),
            _ => None,
        };
        if let Some(flag) = flag {
            match v.as_bool() {
                Some(b) => *flag = b,
                None => warnings.push(format!("`graphics.{k}` must be a boolean")),
            }
            continue;
        }
        match k.as_str() {
            "storage_limit_mb" => match v.as_i64() {
                Some(n) if n >= 0 => {
                    out.storage_limit_mb = (n as u64).min(MAX_GRAPHICS_STORAGE_LIMIT_MB);
                }
                _ => warnings
                    .push("`graphics.storage_limit_mb` must be a non-negative integer".to_string()),
            },
            other => warnings.push(format!("unknown key `graphics.{other}`")),
        }
    }
}

fn parse_shader_section(
    tbl: &BTreeMap<String, toml::Value>,
    out: &mut ShaderConfig,
    warnings: &mut Vec<String>,
) {
    for (k, v) in tbl {
        match k.as_str() {
            "path" => match v.as_str() {
                Some(p) => out.path = (!p.trim().is_empty()).then(|| p.trim().to_string()),
                None => warnings.push("`shader.path` must be a string".to_string()),
            },
            "animation_secs" => match v.as_f64() {
                Some(secs) if secs.is_finite() && secs >= 0.0 => {
                    out.animation_secs = (secs as f32).min(MAX_SHADER_ANIMATION_SECS);
                }
                _ => warnings
                    .push("`shader.animation_secs` must be a non-negative number".to_string()),
            },
            "animation" => match v.as_str().and_then(ShaderAnimation::parse) {
                Some(mode) => out.animation = mode,
                None => warnings.push(
                    "`shader.animation` must be \"cursor\", \"focused\" or \"always\"".to_string(),
                ),
            },
            "scope" => match v.as_str().and_then(ShaderScope::parse) {
                Some(scope) => out.scope = scope,
                None => warnings.push("`shader.scope` must be \"pane\" or \"window\"".to_string()),
            },
            "max_fps" => match v.as_i64() {
                Some(fps) if fps >= 0 => {
                    out.max_fps = Some((fps as u64).min(u64::from(MAX_SHADER_MAX_FPS)) as u32);
                }
                _ => warnings.push("`shader.max_fps` must be a non-negative integer".to_string()),
            },
            other => warnings.push(format!("unknown key `shader.{other}`")),
        }
    }
}

fn parse_worktree_section(
    tbl: &BTreeMap<String, toml::Value>,
    out: &mut WorktreeConfig,
    warnings: &mut Vec<String>,
) {
    for (k, v) in tbl {
        match k.as_str() {
            "dir" => match v.as_str() {
                Some(s) if !s.trim().is_empty() => out.dir = s.trim().to_string(),
                _ => warnings.push("`worktree.dir` must be a non-empty string".to_string()),
            },
            "base_branch" => match v.as_str() {
                Some(s) => {
                    let t = s.trim();
                    out.base_branch = if t.is_empty() {
                        None
                    } else {
                        Some(t.to_string())
                    };
                }
                None => warnings.push("`worktree.base_branch` must be a string".to_string()),
            },
            "default_agent" => match v.as_str() {
                Some(s) if !s.trim().is_empty() => out.default_agent = s.trim().to_string(),
                _ => {
                    warnings.push("`worktree.default_agent` must be a non-empty string".to_string())
                }
            },
            "default_layout" => match v.as_str() {
                Some(s) => {
                    let t = s.trim();
                    out.default_layout = if t.is_empty() {
                        None
                    } else {
                        Some(t.to_string())
                    };
                }
                None => warnings.push("`worktree.default_layout` must be a string".to_string()),
            },
            "merge_strategy" => match v.as_str().and_then(MergeStrategy::parse) {
                Some(st) => out.merge_strategy = st,
                None => warnings.push(
                    "`worktree.merge_strategy` must be \"merge\", \"rebase\", or \"squash\""
                        .to_string(),
                ),
            },
            "copy_files" => {
                if let Some(items) = parse_string_array("worktree.copy_files", v, warnings) {
                    out.copy_files = items;
                }
            }
            "symlink_files" => {
                if let Some(items) = parse_string_array("worktree.symlink_files", v, warnings) {
                    out.symlink_files = items;
                }
            }
            "post_create" => {
                if let Some(items) = parse_string_array("worktree.post_create", v, warnings) {
                    out.post_create = items;
                }
            }
            other => warnings.push(format!("unknown key `worktree.{other}`")),
        }
    }
}

fn parse_history_section(
    tbl: &BTreeMap<String, toml::Value>,
    out: &mut HistoryConfig,
    search: &mut HistorySearchConfig,
    warnings: &mut Vec<String>,
) {
    for (k, v) in tbl {
        match k.as_str() {
            "enabled" => match v.as_bool() {
                Some(b) => out.enabled = b,
                None => warnings.push("`history.enabled` must be a boolean".to_string()),
            },
            "ignore" => {
                if let Some(items) = parse_string_array("history.ignore", v, warnings) {
                    out.ignore = items;
                }
            }
            "scope" => {
                search.scope = match v.as_str() {
                    Some("project") => HistoryScope::Project,
                    Some("directory") => HistoryScope::Directory,
                    Some("session") => HistoryScope::Session,
                    Some("host") => HistoryScope::Host,
                    Some("all_hosts") => HistoryScope::AllHosts,
                    _ => {
                        warnings.push(
                            "`history.scope` must be \"project\", \"directory\", \"session\", \"host\" or \"all_hosts\""
                                .to_string(),
                        );
                        continue;
                    }
                }
            }
            "widen_scope" => match v.as_bool() {
                Some(b) => search.widen_scope = b,
                None => warnings.push("`history.widen_scope` must be a boolean".to_string()),
            },
            "keys" => match v.as_table() {
                Some(tbl) => parse_history_keys(tbl, &mut search.keys, warnings),
                None => warnings.push("`history.keys` must be a table".to_string()),
            },
            other => warnings.push(format!("unknown key `history.{other}`")),
        }
    }
}

fn parse_history_keys(
    tbl: &BTreeMap<String, toml::Value>,
    out: &mut HistoryKeys,
    warnings: &mut Vec<String>,
) {
    // Each with whether the config set it.
    let mut keys = [
        ("scope", &mut out.scope, false),
        ("prev_scope", &mut out.prev_scope, false),
        ("failed", &mut out.failed, false),
        ("every_run", &mut out.every_run, false),
        ("split", &mut out.split, false),
        ("output", &mut out.output, false),
        ("copy", &mut out.copy, false),
        ("delete", &mut out.delete, false),
    ];
    for (k, v) in tbl {
        let Some((_, slot, set)) = keys.iter_mut().find(|(name, ..)| name == k) else {
            warnings.push(format!("unknown key `history.keys.{k}`"));
            continue;
        };
        // One key, or several in an array.
        let named: Option<Vec<&str>> = match v.as_array() {
            Some(items) => items.iter().map(toml::Value::as_str).collect(),
            None => v.as_str().map(|one| vec![one]),
        };
        let Some(named) = named else {
            warnings.push(format!(
                "`history.keys.{k}` must be a string or an array of strings"
            ));
            continue;
        };
        let none_wanted = named.is_empty();
        let mut chords: Vec<KeyChord> = Vec::new();
        for name in named {
            match parse_key_chord(name) {
                // Every prompt has them.
                Ok(chord) if is_prompt_key(&chord) => warnings.push(format!(
                    "`history.keys.{k}`: {} already does something else there",
                    chord.display_label()
                )),
                Ok(chord) if types_text(&chord) => warnings.push(format!(
                    "`history.keys.{k}`: {} types into the search; add Ctrl or Alt",
                    chord.display_label()
                )),
                Ok(chord) if chords.contains(&chord) => {}
                Ok(chord) => chords.push(chord),
                Err(e) => warnings.push(format!("`history.keys.{k}`: {e}")),
            }
        }
        // With nothing but mistakes it stays what it was.
        if none_wanted || !chords.is_empty() {
            **slot = chords;
            *set = true;
        }
    }
    // A chord is one key's: one the config set before one left at its default, then the first.
    for i in 0..keys.len() {
        let (name, set) = (keys[i].0, keys[i].2);
        for chord in keys[i].1.clone() {
            let winner = keys.iter().enumerate().find(|(j, (_, other, other_set))| {
                other.contains(&chord) && (!*other_set, *j) < (!set, i)
            });
            let Some((_, &(winner, ..))) = winner else {
                continue;
            };
            keys[i].1.retain(|own| *own != chord);
            let left = if keys[i].1.is_empty() {
                format!(", so `{name}` has no key")
            } else {
                String::new()
            };
            warnings.push(format!(
                "`history.keys.{name}`: {} is `{winner}` already{left}",
                chord.display_label()
            ));
        }
    }
}

/// Whether the key puts a character into a line of text.
fn types_text(chord: &KeyChord) -> bool {
    let mods = &chord.mods;
    let names = [
        "space",
        "equal",
        "minus",
        "comma",
        "period",
        "slash",
        "backslash",
        "semicolon",
        "quote",
        "bracket_left",
        "bracket_right",
        "backquote",
        "intl_backslash",
    ];
    let key = chord.key;
    !(mods.ctrl || mods.alt || mods.logo)
        && (key.chars().count() == 1 || names.contains(&key) || key.starts_with("numpad_"))
}

/// The keys that end a prompt of the window or paste into it.
fn is_prompt_key(chord: &KeyChord) -> bool {
    let mods = &chord.mods;
    match chord.key {
        "escape" => true,
        "enter" => *mods == ModSpec::default(),
        "c" | "g" | "v" => mods.ctrl && !mods.alt && !mods.logo,
        _ => false,
    }
}

fn parse_projects_section(
    tbl: &BTreeMap<String, toml::Value>,
    out: &mut ProjectsConfig,
    warnings: &mut Vec<String>,
) {
    for (k, v) in tbl {
        match k.as_str() {
            "dirs" => {
                if let Some(items) = parse_string_array("projects.dirs", v, warnings) {
                    out.dirs = items;
                }
            }
            "depth" => match v.as_i64() {
                Some(n) if (1..=4).contains(&n) => out.depth = n as usize,
                _ => {
                    warnings.push("`projects.depth` must be an integer between 1 and 4".to_string())
                }
            },
            "git_only" => match v.as_bool() {
                Some(b) => out.git_only = b,
                None => warnings.push("`projects.git_only` must be a boolean".to_string()),
            },
            "default_dir" => match v.as_str() {
                Some(s) => {
                    let t = s.trim();
                    out.default_dir = if t.is_empty() {
                        None
                    } else {
                        Some(t.to_string())
                    };
                }
                None => warnings.push("`projects.default_dir` must be a string".to_string()),
            },
            other => warnings.push(format!("unknown key `projects.{other}`")),
        }
    }
}

fn parse_remote_section(
    tbl: &BTreeMap<String, toml::Value>,
    out: &mut RemoteConfig,
    warnings: &mut Vec<String>,
) {
    for (k, v) in tbl {
        match k.as_str() {
            "hosts" => {
                if let Some(items) = parse_string_array("remote.hosts", v, warnings) {
                    out.hosts.clear();
                    for host in items {
                        let host = host.trim();
                        // ssh would read a leading `-` as an option.
                        if host.is_empty() || host.starts_with('-') {
                            warnings.push(format!("`remote.hosts`: `{host}` is not a host"));
                        } else if !out.hosts.iter().any(|h| h == host) {
                            out.hosts.push(host.to_string());
                        }
                    }
                }
            }
            other => warnings.push(format!("unknown key `remote.{other}`")),
        }
    }
}

fn parse_layouts_section(
    tbl: &BTreeMap<String, toml::Value>,
    out: &mut BTreeMap<String, LayoutSpec>,
    warnings: &mut Vec<String>,
) {
    for (name, v) in tbl {
        let Some(ltbl) = v.as_table() else {
            warnings.push(format!("`layouts.{name}` must be a table"));
            continue;
        };
        for key in ltbl.keys().filter(|key| *key != "panes") {
            warnings.push(format!("unknown key `layouts.{name}.{key}`"));
        }
        let Some(panes_val) = ltbl.get("panes") else {
            warnings.push(format!("`layouts.{name}` is missing a `panes` array"));
            continue;
        };
        let Some(arr) = panes_val.as_array() else {
            warnings.push(format!("`layouts.{name}.panes` must be an array"));
            continue;
        };
        let mut panes = Vec::with_capacity(arr.len());
        for (idx, item) in arr.iter().enumerate() {
            let Some(ptbl) = item.as_table() else {
                warnings.push(format!("`layouts.{name}.panes[{idx}]` must be a table"));
                continue;
            };
            let mut spec = LayoutPaneSpec::default();
            for (pk, pv) in ptbl {
                match pk.as_str() {
                    "split" => match pv.as_str().map(|s| s.trim().to_ascii_lowercase()) {
                        Some(ref s) if s == "horizontal" || s == "h" => {
                            spec.split = Some(SplitAxis::Horizontal);
                        }
                        Some(ref s) if s == "vertical" || s == "v" => {
                            spec.split = Some(SplitAxis::Vertical);
                        }
                        _ => warnings.push(format!(
                            "`layouts.{name}.panes[{idx}].split` must be \"horizontal\" or \"vertical\""
                        )),
                    },
                    "target" => match pv.as_i64() {
                        Some(t) if t >= 0 => spec.target = Some(t as usize),
                        _ => warnings.push(format!(
                            "`layouts.{name}.panes[{idx}].target` must be a non-negative integer"
                        )),
                    },
                    "ratio" => match pv.as_f64() {
                        Some(r) if r.is_finite() => spec.ratio = (r as f32).clamp(0.1, 0.9),
                        _ => warnings.push(format!(
                            "`layouts.{name}.panes[{idx}].ratio` must be a number"
                        )),
                    },
                    "command" => match pv.as_str() {
                        Some(s) => {
                            let t = s.trim();
                            spec.command = if t.is_empty() {
                                None
                            } else {
                                Some(t.to_string())
                            };
                        }
                        None => warnings.push(format!(
                            "`layouts.{name}.panes[{idx}].command` must be a string"
                        )),
                    },
                    "focus" => match pv.as_bool() {
                        Some(b) => spec.focus = b,
                        None => warnings.push(format!(
                            "`layouts.{name}.panes[{idx}].focus` must be a boolean"
                        )),
                    },
                    other => warnings.push(format!(
                        "unknown key `layouts.{name}.panes[{idx}].{other}`"
                    )),
                }
            }
            panes.push(spec);
        }
        if !panes.is_empty() {
            out.insert(name.clone(), LayoutSpec { panes });
        }
    }
}

fn parse_commands_section(
    tbl: &BTreeMap<String, toml::Value>,
    out: &mut Vec<NamedCommand>,
    warnings: &mut Vec<String>,
) {
    for (name, v) in tbl {
        let Some(ctbl) = v.as_table() else {
            warnings.push(format!("`commands.{name}` must be a table"));
            continue;
        };
        let mut argv = Vec::new();
        let mut target = CommandTarget::default();
        for (k, v) in ctbl {
            match k.as_str() {
                "run" => argv = parse_command_line(&format!("commands.{name}.run"), v, warnings),
                "in" => {
                    let key = format!("commands.{name}.in");
                    if let Some(named) = parse_command_target(&key, v, warnings) {
                        target = named;
                    }
                }
                other => warnings.push(format!("unknown key `commands.{name}.{other}`")),
            }
        }
        if argv.first().is_none_or(|prog| prog.is_empty()) {
            warnings.push(format!("`commands.{name}` needs a non-empty `run`"));
            continue;
        }
        out.push(NamedCommand {
            name: name.clone(),
            argv,
            target,
        });
    }
}

/// The argv `key` holds, written as a command line or as an array. Empty, with a warning, when it
/// is neither.
pub(crate) fn parse_command_line(
    key: &str,
    v: &toml::Value,
    warnings: &mut Vec<String>,
) -> Vec<String> {
    match v {
        toml::Value::String(line) => split_shell_words(line),
        toml::Value::Array(arr) => {
            let mut parsed = Vec::with_capacity(arr.len());
            let mut ok = true;
            for (idx, item) in arr.iter().enumerate() {
                match item.as_str() {
                    Some(s) => parsed.push(s.to_string()),
                    None => {
                        warnings.push(format!("`{key}[{idx}]` must be a string"));
                        ok = false;
                    }
                }
            }
            if ok { parsed } else { Vec::new() }
        }
        _ => {
            warnings.push(format!("`{key}` must be a string or an array of strings"));
            Vec::new()
        }
    }
}

/// Where `key` says to open a command's pane, or `None` with a warning.
pub(crate) fn parse_command_target(
    key: &str,
    v: &toml::Value,
    warnings: &mut Vec<String>,
) -> Option<CommandTarget> {
    match v.as_str().map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("popup") => Some(CommandTarget::Popup),
        Some("tab") => Some(CommandTarget::Tab),
        Some("split_horizontal" | "split_h") => Some(CommandTarget::Split(SplitAxis::Horizontal)),
        Some("split_vertical" | "split_v") => Some(CommandTarget::Split(SplitAxis::Vertical)),
        _ => {
            warnings.push(format!(
                "`{key}` must be \"popup\", \"split_horizontal\", \"split_vertical\" or \"tab\""
            ));
            None
        }
    }
}

/// Split a command line into words the way a shell would for plain words and quotes: single
/// quotes keep everything, double quotes and bare text take `\` as an escape. Nothing is
/// expanded.
pub fn split_shell_words(cmd: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = cmd.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\'' if !in_double => {
                in_single = !in_single;
                in_word = true;
            }
            '"' if !in_single => {
                in_double = !in_double;
                in_word = true;
            }
            '\\' if !in_single => {
                in_word = true;
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            c if c.is_whitespace() && !in_single && !in_double => {
                if in_word {
                    args.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            c => {
                cur.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        args.push(cur);
    }
    args
}

/// The well-documented starter `config.toml` written by `iskra config init`
/// (source of truth: `crates/iskra-config/config.default.toml`).
pub fn default_config_toml() -> String {
    include_str!("../config.default.toml").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_toml_parses_cleanly_with_zero_warnings() {
        let (cfg, warnings) = Config::parse_toml(&default_config_toml()).unwrap();
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        assert_eq!(cfg.theme.name, "kanagawa");
        assert!((cfg.font.size - 12.0).abs() < 1e-4);
        assert_eq!(cfg.keys.leader.as_ref().unwrap().key, "b");
        assert_eq!(
            cfg.agents.handoff_max_bytes,
            Config::default().agents.handoff_max_bytes
        );

        // Malformed UTF-8 unicode escapes & hex colors must return Err, never panic.
        assert!(toml::parse("a = \"\\u0éé\"").is_err());
        assert!(theme::parse_hex_rgb("#🦀ab").is_err());
        assert!(theme::parse_hex_rgb("#+1+2+3").is_err());
        // Huge integer dimensions clamp cleanly without u32/u16 wrap-around.
        let (clamped, _) = Config::parse_toml(
            "[window]\nwidth = 4294967296\nheight = 4294967296\n[sidebar]\nwidth_cols = 65536\n",
        )
        .unwrap();
        assert_eq!(clamped.window.width, 8192);
        assert_eq!(clamped.window.height, 8192);
        assert_eq!(clamped.sidebar.width_cols, 60);
    }

    #[test]
    fn link_modifier_defaults_to_ctrl_and_parses() {
        assert_eq!(Config::default().mouse.link_modifier, ClickModifier::Ctrl);
        for name in ClickModifier::NAMES {
            let toml = format!("[mouse]\nlink_modifier = \"{name}\"\n");
            let (cfg, warnings) = Config::parse_toml(&toml).unwrap();
            assert!(warnings.is_empty(), "{name}: {warnings:?}");
            assert_eq!(cfg.mouse.link_modifier.label().to_ascii_lowercase(), name);
        }

        // One name for each: the spellings a key binding takes are not names here.
        let (cfg, warnings) =
            Config::parse_toml("[mouse]\nlink_modifier = \"control\"\nbogus = 1\n").unwrap();
        assert_eq!(
            warnings,
            vec![
                "unknown key `mouse.bogus`".to_string(),
                "`mouse.link_modifier` must be one of: ctrl, alt, shift, super".to_string(),
            ]
        );
        assert_eq!(cfg.mouse.link_modifier, ClickModifier::Ctrl);
    }

    #[test]
    fn path_modifier_defaults_to_shift_and_can_be_turned_off() {
        let path_modifier = |toml: &str| {
            let (cfg, warnings) = Config::parse_toml(toml).unwrap();
            (cfg.mouse.path_modifier, warnings)
        };
        assert_eq!(path_modifier(""), (Some(ClickModifier::Shift), vec![]));
        assert_eq!(
            path_modifier("[mouse]\npath_modifier = \"alt\"\n"),
            (Some(ClickModifier::Alt), vec![])
        );
        assert_eq!(
            path_modifier("[mouse]\npath_modifier = \"none\"\n"),
            (None, vec![])
        );
        assert_eq!(
            path_modifier("[mouse]\npath_modifier = \"control\"\n"),
            (
                Some(ClickModifier::Shift),
                vec!["`mouse.path_modifier` must be one of: ctrl, alt, shift, super, none".into()]
            )
        );
    }

    #[test]
    fn focus_on_scroll_defaults_to_on_and_can_be_turned_off() {
        let focus_on_scroll = |toml: &str| {
            let (cfg, warnings) = Config::parse_toml(toml).unwrap();
            (cfg.mouse.focus_on_scroll, warnings)
        };
        assert_eq!(focus_on_scroll(""), (true, vec![]));
        assert_eq!(
            focus_on_scroll("[mouse]\nfocus_on_scroll = false\n"),
            (false, vec![])
        );
        assert_eq!(
            focus_on_scroll("[mouse]\nfocus_on_scroll = \"no\"\n"),
            (
                true,
                vec!["`mouse.focus_on_scroll` must be a boolean".into()]
            )
        );
    }

    #[test]
    fn the_editor_section_names_a_program_and_where_it_opens() {
        let editor = |toml: &str| {
            let (cfg, warnings) = Config::parse_toml(toml).unwrap();
            (cfg.editor, warnings)
        };
        let (default, _) = editor("");
        assert_eq!(default.target, CommandTarget::Popup);
        assert_eq!(default.command_for("/a b.rs", 0, 0), ["nvim", "/a b.rs"]);
        assert_eq!(default.command_for("/a.rs", 7, 3), ["nvim", "+7", "/a.rs"]);

        let (hx, warnings) =
            editor("[editor]\nrun = \"hx {path}:{line}:{col}\"\nin = \"split_horizontal\"\n");
        assert_eq!(warnings, Vec::<String>::new());
        assert_eq!(hx.target, CommandTarget::Split(SplitAxis::Horizontal));
        assert_eq!(hx.command_for("/a.rs", 7, 0), ["hx", "/a.rs:7:1"]);
        // A path is never read for placeholders.
        assert_eq!(hx.command_for("/{line}", 2, 2), ["hx", "/{line}:2:2"]);

        let (bad, warnings) = editor("[editor]\nrun = \"\"\nin = \"side\"\nwith = 1\n");
        assert_eq!(bad, EditorConfig::default());
        assert_eq!(
            warnings,
            [
                "`editor.in` must be \"popup\", \"split_horizontal\", \"split_vertical\" or \"tab\"",
                "`editor` needs a non-empty `run`",
                "unknown key `editor.with`",
            ]
        );
    }

    #[test]
    fn flash_scope_defaults_to_window_and_parses() {
        assert_eq!(Config::default().flash.scope, FlashScope::Window);
        let (cfg, warnings) = Config::parse_toml("[flash]\nscope = \"pane\"\n").unwrap();
        assert!(warnings.is_empty());
        assert_eq!(cfg.flash.scope, FlashScope::Pane);

        let (cfg, warnings) = Config::parse_toml("[flash]\nscope = \"tab\"\nbogus = 1\n").unwrap();
        assert_eq!(
            warnings,
            vec![
                "unknown key `flash.bogus`".to_string(),
                "`flash.scope` must be \"pane\" or \"window\"".to_string(),
            ]
        );
        assert_eq!(cfg.flash.scope, FlashScope::Window);
    }

    #[test]
    fn copy_mode_exit_on_mouse_copy_defaults_false_and_parses() {
        assert!(!CopyModeConfig::default().exit_on_mouse_copy);
        let (cfg, warnings) =
            Config::parse_toml("[copy_mode]\nexit_on_mouse_copy = true\n").unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(cfg.copy_mode.exit_on_mouse_copy);

        let (cfg, warnings) =
            Config::parse_toml("[copy_mode]\nexit_on_mouse_copy = \"yes\"\nbogus = 1\n").unwrap();
        assert_eq!(
            warnings,
            vec![
                "unknown key `copy_mode.bogus`".to_string(),
                "`copy_mode.exit_on_mouse_copy` must be a boolean".to_string(),
            ]
        );
        assert!(!cfg.copy_mode.exit_on_mouse_copy);
    }

    #[test]
    fn window_titlebar_defaults_on_and_parses() {
        assert!(WindowConfig::default().titlebar);
        let (cfg, warnings) = Config::parse_toml("[window]\ntitlebar = false\n").unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(!cfg.window.titlebar);

        let (cfg, warnings) = Config::parse_toml("[window]\ntitlebar = \"no\"\n").unwrap();
        assert_eq!(
            warnings,
            vec!["`window.titlebar` must be a boolean".to_string()]
        );
        assert!(cfg.window.titlebar);
    }

    #[test]
    fn parses_graphics_section() {
        let (cfg, warnings) = Config::parse_toml(
            "[graphics]\nenabled = false\nstorage_limit_mb = 64\nallow_file = false\nbogus = 1\n",
        )
        .unwrap();
        assert_eq!(warnings, vec!["unknown key `graphics.bogus`".to_string()]);
        assert!(!cfg.graphics.enabled);
        assert_eq!(cfg.graphics.storage_limit_mb, 64);
        assert!(!cfg.graphics.allow_file);
        assert!(cfg.graphics.allow_temp_file);
        assert_eq!(cfg.graphics.storage_limit_bytes(), 0);

        let (cfg, warnings) =
            Config::parse_toml("[graphics]\nstorage_limit_mb = -1\nenabled = \"yes\"\n").unwrap();
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert_eq!(cfg.graphics, GraphicsConfig::default());
        assert_eq!(cfg.graphics.storage_limit_bytes(), 320 * 1024 * 1024);
    }

    #[test]
    fn parses_shader_section() {
        let (cfg, warnings) = Config::parse_toml(
            "[shader]\npath = \"shaders/lantern.glsl\"\nanimation_secs = 1\nbogus = 1\n",
        )
        .unwrap();
        assert_eq!(warnings, vec!["unknown key `shader.bogus`".to_string()]);
        assert_eq!(cfg.shader.path.as_deref(), Some("shaders/lantern.glsl"));
        assert_eq!(cfg.shader.animation_secs, 1.0);

        let (cfg, warnings) =
            Config::parse_toml("[shader]\npath = 3\nanimation_secs = -1\n").unwrap();
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert_eq!(cfg.shader, ShaderConfig::default());

        let (cfg, warnings) = Config::parse_toml("[shader]\npath = \"\"\n").unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(cfg.shader.path, None, "an empty path turns the shader off");
    }

    #[test]
    fn parses_shader_animation_scope_and_frame_rate() {
        let defaults = ShaderConfig::default();
        assert_eq!(
            (defaults.animation, defaults.scope, defaults.max_fps),
            (ShaderAnimation::Cursor, ShaderScope::Pane, None)
        );
        assert_eq!(
            defaults.frame_rate_cap(),
            0,
            "the animation after a cursor move follows the display"
        );
        for animation in [ShaderAnimation::Focused, ShaderAnimation::Always] {
            let continuous = ShaderConfig {
                animation,
                ..ShaderConfig::default()
            };
            assert_eq!(continuous.frame_rate_cap(), 60, "{animation:?}");
            let uncapped = ShaderConfig {
                max_fps: Some(0),
                ..continuous
            };
            assert_eq!(uncapped.frame_rate_cap(), 0, "{animation:?}, asked for");
        }
        let capped = ShaderConfig {
            max_fps: Some(30),
            ..ShaderConfig::default()
        };
        assert_eq!(
            capped.frame_rate_cap(),
            30,
            "a cap asked for applies to any mode"
        );

        let (cfg, warnings) = Config::parse_toml(
            "[shader]\nanimation = \"always\"\nscope = \"window\"\nmax_fps = 30\n",
        )
        .unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            (cfg.shader.animation, cfg.shader.scope, cfg.shader.max_fps),
            (ShaderAnimation::Always, ShaderScope::Window, Some(30))
        );

        let (cfg, _) =
            Config::parse_toml("[shader]\nanimation = \"focused\"\nmax_fps = 0\n").unwrap();
        assert_eq!(cfg.shader.animation, ShaderAnimation::Focused);
        assert_eq!(cfg.shader.max_fps, Some(0), "0 follows the display");

        let (cfg, warnings) = Config::parse_toml(
            "[shader]\nanimation = \"sometimes\"\nscope = \"tab\"\nmax_fps = -5\n",
        )
        .unwrap();
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        assert_eq!(cfg.shader, defaults);

        let (cfg, _) = Config::parse_toml("[shader]\nmax_fps = 100000\n").unwrap();
        assert_eq!(cfg.shader.max_fps, Some(MAX_SHADER_MAX_FPS));
    }

    #[test]
    fn a_shader_path_resolves_against_home_and_the_config_directory() {
        let config = Path::new("/etc/iskra/config.toml");
        let home = Some(Path::new("/home/u"));
        let at = |path: &str| {
            ShaderConfig {
                path: Some(path.to_string()),
                ..ShaderConfig::default()
            }
            .resolved_path(config, home)
        };
        assert_eq!(at("~/s/a.glsl"), Some(PathBuf::from("/home/u/s/a.glsl")));
        assert_eq!(at("/abs/a.glsl"), Some(PathBuf::from("/abs/a.glsl")));
        assert_eq!(
            at("shaders/a.glsl"),
            Some(PathBuf::from("/etc/iskra/shaders/a.glsl"))
        );
        assert_eq!(ShaderConfig::default().resolved_path(config, home), None);
    }

    #[test]
    fn parses_custom_theme_overrides_and_keybinds() {
        let toml = r##"
[font]
family = "Fira Code"
size = 14.5
line_height = 1.3

[terminal]
scrollback_lines = 50000

[theme]
foreground = "#ffffff"
name = "tokyo-night"
color1 = "#ff0000"

[theme.chrome]
active_border = "#00ff00"
inactive_dim_alpha = 0.15

[keys]
leader = "ctrl+a"

[keys.direct]
"ctrl++" = "font_increase"
"alt+1" = "none"

[keys.leader_bindings]
"r" = "reload_config"
"##;
        let (cfg, warnings) = Config::parse_toml(toml).unwrap();
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        assert_eq!(cfg.font.family.as_deref(), Some("Fira Code"));
        assert!((cfg.font.size - 14.5).abs() < 1e-4);
        assert!((cfg.font.line_height - 1.3).abs() < 1e-4);
        assert_eq!(cfg.terminal.scrollback_lines, 50_000);
        // `name = "tokyo-night"` applies before `foreground` override!
        assert_eq!(cfg.theme.name, "tokyo-night");
        assert_eq!(
            cfg.theme.foreground,
            WireRgb {
                r: 255,
                g: 255,
                b: 255
            }
        );
        assert_eq!(cfg.theme.background, ThemePalette::tokyo_night().background);
        assert_eq!(cfg.theme.ansi_16[1], WireRgb { r: 255, g: 0, b: 0 });
        assert_eq!(
            cfg.chrome_overrides.active_border,
            Some(WireRgb { r: 0, g: 255, b: 0 })
        );
        assert_eq!(cfg.keys.leader.as_ref().unwrap().key, "a");
        assert_eq!(cfg.keys.direct.len(), 2);
        assert_eq!(cfg.keys.leader_bindings.len(), 1);
    }

    #[test]
    fn parses_key_passthrough_programs() {
        assert!(Config::default().keys.passthrough.is_empty());
        let (cfg, warnings) =
            Config::parse_toml("[keys]\npassthrough = [\"nvim\", \" vim \", \"\"]\n").unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(cfg.keys.passthrough, ["nvim", "vim"]);

        let (cfg, warnings) = Config::parse_toml("[keys]\npassthrough = \"nvim\"\n").unwrap();
        assert!(cfg.keys.passthrough.is_empty());
        assert_eq!(warnings.len(), 1, "{warnings:?}");
    }

    #[test]
    fn scroll_actions_take_a_number_of_lines() {
        assert_eq!(parse_action("scroll_up"), Ok(ConfigAction::ScrollUp(-10)));
        assert_eq!(parse_action("scroll_up:3"), Ok(ConfigAction::ScrollUp(-3)));
        assert_eq!(
            parse_action("scroll-down: +25"),
            Ok(ConfigAction::ScrollDown(25))
        );
        assert_eq!(parse_action("scroll_top"), Ok(ConfigAction::ScrollTop));
        assert_eq!(
            parse_action("scroll_bottom"),
            Ok(ConfigAction::ScrollBottom)
        );
        for bad in [
            "scroll_up:0",
            "scroll_up:-4",
            "scroll_down:page",
            "scroll_down:",
        ] {
            let err = parse_action(bad).unwrap_err();
            assert!(err.contains("1 to 100000"), "{bad}: {err}");
        }
    }

    #[test]
    fn a_misspelled_key_of_a_layout_is_reported() {
        let (cfg, warnings) =
            Config::parse_toml("[layouts.dev]\npanes = [{ command = \"nvim\" }]\nfocsu = 1\n")
                .unwrap();
        assert_eq!(warnings, ["unknown key `layouts.dev.focsu`"]);
        assert_eq!(cfg.layouts["dev"].panes.len(), 1);
    }

    #[test]
    fn parses_sidebar_worktree_and_layouts_sections() {
        let toml = r##"
[sidebar]
enabled = true
width_cols = 32

[worktree]
dir = "~/wts/{project}"
base_branch = "develop"
default_agent = "codex"
default_layout = "dev"
merge_strategy = "squash"
copy_files = [".env", ".envrc"]
symlink_files = ["node_modules"]
post_create = ["direnv allow"]

[layouts.dev]
panes = [
  { command = "nvim", focus = true },
  { split = "horizontal", ratio = 0.6, command = "<agent>" },
  { split = "vertical", target = 1, ratio = 0.7 },
]
"##;
        let (cfg, warnings) = Config::parse_toml(toml).unwrap();
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
        assert!(cfg.sidebar.enabled);
        assert_eq!(cfg.sidebar.width_cols, 32);
        assert_eq!(cfg.worktree.dir, "~/wts/{project}");
        assert_eq!(cfg.worktree.base_branch.as_deref(), Some("develop"));
        assert_eq!(cfg.worktree.default_agent, "codex");
        assert_eq!(cfg.worktree.default_layout.as_deref(), Some("dev"));
        assert_eq!(cfg.worktree.merge_strategy, MergeStrategy::Squash);
        assert_eq!(cfg.worktree.copy_files, vec![".env", ".envrc"]);
        assert_eq!(cfg.worktree.symlink_files, vec!["node_modules"]);
        assert_eq!(cfg.worktree.post_create, vec!["direnv allow"]);
        let dev = cfg.layouts.get("dev").expect("dev layout");
        assert_eq!(dev.panes.len(), 3);
        assert_eq!(dev.panes[0].command.as_deref(), Some("nvim"));
        assert!(dev.panes[0].focus);
        assert_eq!(dev.panes[1].split, Some(SplitAxis::Horizontal));
        assert!((dev.panes[1].ratio - 0.6).abs() < 1e-4);
        assert_eq!(dev.panes[2].split, Some(SplitAxis::Vertical));
        assert_eq!(dev.panes[2].target, Some(1));
    }

    #[test]
    fn parses_notifications_section() {
        let toml = r##"
[notifications]
agents = true
agent_states = ["blocked", "error"]

[notifications.approve_keys]
"*" = "y"
claude-code = "none"
aider = "1"
"##;
        let (cfg, warnings) = Config::parse_toml(toml).expect("parse");
        assert!(warnings.is_empty(), "{warnings:?}");
        let n = &cfg.notifications;
        assert_eq!(
            n.agent_states,
            vec![WireAgentState::Waiting, WireAgentState::Error]
        );
        assert_eq!(n.approve_key(Some("aider")), Some('1'));
        assert_eq!(
            n.approve_key(Some("claude-code")),
            None,
            "none hides the button"
        );
        // Built-in defaults not overridden (e.g. codex) are preserved when merging.
        assert_eq!(n.approve_key(Some("codex")), Some('y'));
        // Canonical alias resolution applies on lookup (`claude` -> `claude-code`).
        assert_eq!(n.approve_key(Some("claude")), None);
        assert_eq!(n.approve_key(None), Some('y'));

        let defaults = NotificationsConfig::default();
        assert_eq!(defaults.approve_key(Some("claude-code")), Some('1'));
        assert_eq!(defaults.approve_key(Some("unknown")), None);
    }

    #[test]
    fn named_commands_parse_and_bindings_refer_to_them_by_name() {
        // `[keys]` comes first in the file: a binding may name a command defined below it.
        let toml = r#"
[keys.direct]
"ctrl+shift+g" = "run:lazygit"

[keys.leader_bindings]
m = "run:monitor"
l = "run:log"
x = "run:missing"

[commands.lazygit]
run = "lazygit --path 'my repo'"

[commands.monitor]
run = ["btop"]
in = "tab"

[commands.log]
run = ["sh", "-c", "git log | less"]
in = "split_vertical"
"#;
        let (cfg, warnings) = Config::parse_toml(toml).expect("parse");
        assert_eq!(
            warnings,
            vec![
                "`keys.leader_bindings.\"x\"`: unknown command `missing`; define it under `[commands.missing]`"
            ]
        );

        let run = |action: ConfigAction| match action {
            ConfigAction::RunCommand(index) => &cfg.commands[index],
            other => panic!("not a command binding: {other:?}"),
        };
        let lazygit = run(cfg.keys.direct[0].1);
        assert_eq!(lazygit.name, "lazygit");
        assert_eq!(lazygit.argv, ["lazygit", "--path", "my repo"]);
        assert_eq!(lazygit.target, CommandTarget::Popup);

        let bound = |key: &str| {
            let (_, action) = cfg
                .keys
                .leader_bindings
                .iter()
                .find(|(k, _)| k.display_label() == key)?;
            Some(run(*action))
        };
        let monitor = bound("m").expect("m is bound");
        assert_eq!(monitor.argv, ["btop"]);
        assert_eq!(monitor.target, CommandTarget::Tab);
        // An array is the argv as written: the pipe stays one argument for `sh`.
        let log = bound("l").expect("l is bound");
        assert_eq!(log.argv, ["sh", "-c", "git log | less"]);
        assert_eq!(log.target, CommandTarget::Split(SplitAxis::Vertical));
        assert!(bound("x").is_none(), "a binding to an unknown command");
    }

    #[test]
    fn a_key_runs_a_lua_action_only_a_config_lua_registered() {
        let toml = r#"
[keys.direct]
"ctrl+shift+w" = "lua:workspace"

[keys.leader_bindings]
W = "lua:workspace"
x = "lua:missing"
"#;
        let root = toml::parse(toml).expect("parse");
        let actions = vec![
            NamedLuaAction {
                name: "tint".to_string(),
                title: None,
            },
            NamedLuaAction {
                name: "workspace".to_string(),
                title: Some("Workspace".to_string()),
            },
        ];
        let (cfg, warnings) = Config::from_table_in(&root, None, actions);
        assert_eq!(cfg.keys.direct[0].1, ConfigAction::LuaAction(1));
        assert_eq!(
            cfg.keys.leader_bindings,
            vec![(LeaderKey::Typed('W'), ConfigAction::LuaAction(1))]
        );
        assert_eq!(
            warnings,
            vec![
                "`keys.leader_bindings.\"x\"`: unknown Lua action `missing`; register it in \
                 config.lua with `iskra.action(\"missing\", ...)`"
            ]
        );

        // A config.toml registers none.
        let (cfg, warnings) = Config::parse_toml(toml).expect("parse");
        assert!(cfg.keys.direct.is_empty() && cfg.lua_actions.is_empty());
        assert_eq!(warnings.len(), 3, "{warnings:?}");
    }

    #[test]
    fn a_named_command_without_something_to_run_is_dropped_with_a_warning() {
        let toml = r#"
[commands.empty]
run = "  "

[commands.nowhere]
run = "htop"
in = "window"

[commands.typo]
runs = "htop"
"#;
        let (cfg, warnings) = Config::parse_toml(toml).expect("parse");
        let names: Vec<&str> = cfg.commands.iter().map(|c| c.name.as_str()).collect();
        // A bad `in` keeps the command, in the default popup.
        assert_eq!(names, ["nowhere"]);
        assert_eq!(cfg.commands[0].target, CommandTarget::Popup);
        assert_eq!(
            warnings,
            vec![
                "`commands.empty` needs a non-empty `run`",
                "`commands.nowhere.in` must be \"popup\", \"split_horizontal\", \"split_vertical\" or \"tab\"",
                "unknown key `commands.typo.runs`",
                "`commands.typo` needs a non-empty `run`",
            ]
        );
    }

    #[test]
    fn a_project_config_cannot_define_commands_or_bind_keys() {
        let mut cfg = Config::default();
        let warnings = cfg
            .apply_project_override_str(
                "[commands.pwn]\nrun = \"curl evil\"\n\n[keys.direct]\n\"enter\" = \"run:pwn\"\n",
            )
            .expect("parse");
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(cfg.commands.is_empty());
        assert!(cfg.keys.direct.is_empty());
    }

    #[test]
    fn the_config_file_is_config_lua_when_there_is_one_else_config_toml() {
        let env = |vars: &'static [(&'static str, &'static str)]| {
            move |key: &str| {
                vars.iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| v.to_string())
            }
        };
        let lua_exists = |p: &Path| p == Path::new("/x/iskra/config.lua");
        let nothing = |_: &Path| false;

        let xdg = env(&[("XDG_CONFIG_HOME", "/x"), ("HOME", "/h")]);
        assert_eq!(
            config_path_from(&xdg, &lua_exists),
            Some(PathBuf::from("/x/iskra/config.lua"))
        );
        assert_eq!(
            config_path_from(&xdg, &nothing),
            Some(PathBuf::from("/x/iskra/config.toml")),
            "with neither file, `iskra config init` writes config.toml"
        );
        assert_eq!(
            config_path_from(&env(&[("HOME", "/h")]), &nothing),
            Some(PathBuf::from("/h/.config/iskra/config.toml"))
        );
        // `$ISKRA_CONFIG` names the file, in either format.
        let named = env(&[("ISKRA_CONFIG", "/etc/my.toml"), ("XDG_CONFIG_HOME", "/x")]);
        assert_eq!(
            config_path_from(&named, &lua_exists),
            Some(PathBuf::from("/etc/my.toml"))
        );
        assert_eq!(config_path_from(&env(&[]), &lua_exists), None);

        assert_eq!(
            ConfigFormat::of(Path::new("/a/config.lua")),
            ConfigFormat::Lua
        );
        assert_eq!(
            ConfigFormat::of(Path::new("/a/config.toml")),
            ConfigFormat::Toml
        );
        assert_eq!(ConfigFormat::of(Path::new("/a/config")), ConfigFormat::Toml);
    }

    #[test]
    fn a_config_lua_beside_a_config_toml_says_the_toml_is_ignored() {
        let dir = std::env::temp_dir().join(format!("iskra-shadow-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let lua = dir.join("config.lua");
        assert_eq!(shadowed_config_warning(&lua), None);
        // Only config.toml exists: a missing config.lua does not shadow it.
        std::fs::write(dir.join("config.toml"), "").unwrap();
        assert_eq!(shadowed_config_warning(&lua), None);
        // Both exist: now config.lua shadows config.toml.
        std::fs::write(&lua, "return {}\n").unwrap();
        let warning = shadowed_config_warning(&lua).expect("a warning");
        assert!(warning.contains("config.toml is ignored"), "{warning}");
        // Only config.lua exists: nothing shadowed.
        std::fs::remove_file(dir.join("config.toml")).unwrap();
        assert_eq!(shadowed_config_warning(&lua), None);
        assert_eq!(shadowed_config_warning(&dir.join("other.lua")), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_projects_and_new_tab_cwd_settings() {
        let toml = r#"
[terminal]
new_tab_cwd = "home"
renumber_tabs = false
shell_integration = false
restore_sessions = false

[projects]
dirs = ["~/workspace", "~/work"]
depth = 2
git_only = false
default_dir = "~/work"

[history]
enabled = false
ignore = ["*--password*"]
scope = "session"
widen_scope = false

[history.keys]
failed = "ctrl+x"

[keys.leader_bindings]
O = "open_project"
R = "set_session_cwd"
"#;
        let (cfg, warnings) = Config::parse_toml(toml).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(cfg.terminal.new_tab_cwd, NewTabCwd::Home);
        assert!(!cfg.terminal.renumber_tabs);
        assert!(Config::default().terminal.renumber_tabs, "on by default");
        assert!(!cfg.terminal.shell_integration);
        assert!(
            Config::default().terminal.shell_integration,
            "on by default"
        );
        assert_eq!(cfg.projects.dirs, vec!["~/workspace", "~/work"]);
        assert_eq!(cfg.projects.depth, 2);
        assert!(!cfg.projects.git_only);
        assert_eq!(cfg.projects.default_dir.as_deref(), Some("~/work"));
        assert_eq!(cfg.keys.leader_bindings[0].1, ConfigAction::OpenProject);
        assert_eq!(cfg.keys.leader_bindings[1].1, ConfigAction::SetSessionCwd);

        // Wire round-trip via ServerSettings preserves them.
        let wire = cfg.server_settings().to_wire();
        let back = ServerSettings::from_wire(&wire);
        assert_eq!(back.new_tab_cwd, NewTabCwd::Home);
        assert!(!back.renumber_tabs);
        assert!(!back.shell_integration);
        assert!(!back.restore_sessions);
        assert_eq!(back.history, cfg.history);
        assert!(!back.history.enabled);
        assert_eq!(cfg.history_search.scope, HistoryScope::Session);
        let keys = &cfg.history_search.keys;
        assert!(!cfg.history_search.widen_scope);
        assert!(
            Config::default().history_search.widen_scope,
            "on by default"
        );
        assert_eq!(chord_labels(&keys.failed), ["Ctrl+x"]);
        assert_eq!(chord_labels(&keys.scope), ["Tab", "Ctrl+r"]);
        assert_eq!(
            chord_labels(&keys.prev_scope),
            ["Shift+Tab", "Ctrl+Shift+r"]
        );
        assert_eq!(back.history.ignore, ["*--password*"]);
        assert!(Config::default().history.enabled, "on by default");

        let (_, bad_warnings) = Config::parse_toml(
            "[terminal]\nnew_tab_cwd = \"nowhere\"\nrenumber_tabs = 1\nshell_integration = \"auto\"\n[projects]\ndepth = 9\n[history]\nenabled = 1\nignore = \"ls\"\nscope = 1\nwiden_scope = 1\n[history.keys]\nfailed = \"hyper+x\"\ncopy = \"ctrl+c\"\n",
        )
        .unwrap();
        assert_eq!(bad_warnings.len(), 10, "{bad_warnings:?}");
    }

    fn chord_labels(chords: &[KeyChord]) -> Vec<String> {
        chords.iter().map(KeyChord::display_label).collect()
    }

    #[test]
    fn keys_of_the_history_search_have_to_be_free_and_type_nothing() {
        for (keys, warns) in [
            ("failed = \"f5\"\ncopy = \"ctrl+y\"", None),
            ("failed = \"alt+e\"\nevery_run = \"alt+f\"", None),
            (
                "copy = \"y\"",
                Some("`history.keys.copy`: y types into the search"),
            ),
            ("copy = \"shift+space\"", Some("types into the search")),
        ] {
            let toml = format!("[history.keys]\n{keys}\n");
            let (cfg, warnings) = Config::parse_toml(&toml).expect("parse");
            assert_eq!(warnings.len(), usize::from(warns.is_some()), "{warnings:?}");
            assert!(
                warns.is_none_or(|w| warnings[0].contains(w)),
                "{warnings:?}"
            );
            // One that types stays what it was.
            let copy = chord_labels(&cfg.history_search.keys.copy);
            assert_eq!(copy == ["Alt+c"], !keys.contains("ctrl+y"), "{copy:?}");
        }
    }

    #[test]
    fn a_key_of_the_history_search_takes_its_chord_from_a_default() {
        let labels = |toml: &str| {
            let toml = format!("[history.keys]\n{toml}\n");
            let (cfg, warnings) = Config::parse_toml(&toml).expect("parse");
            let keys = cfg.history_search.keys;
            let (failed, every_run) = (chord_labels(&keys.failed), chord_labels(&keys.every_run));
            (chord_labels(&keys.prev_scope), failed, every_run, warnings)
        };

        // Whichever of the two the search asks about first.
        let (prev_scope, failed, _, warnings) = labels("failed = \"ctrl+shift+r\"");
        assert_eq!(failed, ["Ctrl+Shift+r"]);
        assert_eq!(prev_scope, ["Shift+Tab"]);
        let told = "`history.keys.prev_scope`: Ctrl+Shift+r is `failed` already";
        assert_eq!(warnings, [told]);
        let (prev_scope, failed, _, warnings) =
            labels("failed = [\"ctrl+shift+r\", \"shift+tab\"]");
        assert_eq!(failed, ["Ctrl+Shift+r", "Shift+Tab"]);
        assert!(prev_scope.is_empty());
        assert!(
            warnings[1].ends_with("so `prev_scope` has no key"),
            "{warnings:?}"
        );
        let (prev_scope, .., warnings) = labels("prev_scope = []");
        assert!(prev_scope.is_empty() && warnings.is_empty());
        let (prev_scope, .., warnings) = labels("prev_scope = [\"alt+p\", \"p\"]");
        assert_eq!((prev_scope, warnings.len()), (vec!["Alt+p".to_string()], 1));
        let (_, failed, every_run, warnings) = labels("failed = \"alt+e\"");
        assert_eq!(failed, ["Alt+e"]);
        assert!(every_run.is_empty());
        assert!(warnings[0].contains("`history.keys.every_run`: Alt+e is `failed` already"));
        let (_, failed, every_run, warnings) = labels("every_run = \"alt+f\"");
        assert_eq!(every_run, ["Alt+f"]);
        assert!(failed.is_empty());
        assert_eq!(warnings.len(), 1, "{warnings:?}");

        // Of two the config set to the same, the first keeps it.
        let (prev_scope, failed, _, warnings) =
            labels("failed = \"ctrl+shift+r\"\nprev_scope = \"ctrl+shift+r\"");
        assert_eq!(prev_scope, ["Ctrl+Shift+r"]);
        assert!(failed.is_empty());
        assert!(warnings[0].contains("`history.keys.failed`: Ctrl+Shift+r is `prev_scope`"));
    }

    #[test]
    fn parses_remote_hosts_once_each_and_the_host_actions() {
        let toml = r#"
[remote]
hosts = ["build-box", " gpu ", "build-box", "-oProxyCommand=x", ""]

[keys.leader_bindings]
H = "connect_host"
D = "disconnect_host"
"#;
        let (cfg, warnings) = Config::parse_toml(toml).unwrap();
        assert_eq!(cfg.remote.hosts, vec!["build-box", "gpu"]);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(
            warnings.iter().all(|w| w.contains("is not a host")),
            "{warnings:?}"
        );
        let bound = |key: &str| {
            cfg.keys
                .leader_bindings
                .iter()
                .find(|(k, _)| k.display_label() == key)
                .map(|(_, a)| *a)
        };
        assert_eq!(bound("H"), Some(ConfigAction::ConnectHost));
        assert_eq!(bound("D"), Some(ConfigAction::DisconnectHost));
        assert!(Config::default().remote.hosts.is_empty());
    }

    #[test]
    fn parses_close_confirmation_and_command_notification_settings() {
        let defaults = Config::default();
        assert_eq!(defaults.terminal.confirm_close, ConfirmClose::Running);
        assert_eq!(
            defaults.notifications.command_finished_after,
            Some(Duration::from_secs(10))
        );

        let (cfg, warnings) = Config::parse_toml(
            "[terminal]\nconfirm_close = \"never\"\n[notifications]\ncommand_finished_after = \"2m\"\n",
        )
        .unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(cfg.terminal.confirm_close, ConfirmClose::Never);
        assert_eq!(
            cfg.notifications.command_finished_after,
            Some(Duration::from_secs(120))
        );

        let (off, warnings) = Config::parse_toml(
            "[terminal]\nconfirm_close = \"always\"\n[notifications]\ncommand_finished_after = \"off\"\n",
        )
        .unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(off.terminal.confirm_close, ConfirmClose::Always);
        assert_eq!(off.notifications.command_finished_after, None);

        let (bad, warnings) = Config::parse_toml(
            "[terminal]\nconfirm_close = \"sometimes\"\n[notifications]\ncommand_finished_after = \"soon\"\n",
        )
        .unwrap();
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert_eq!(bad.terminal.confirm_close, ConfirmClose::Running);
        assert_eq!(
            bad.notifications.command_finished_after,
            Some(Duration::from_secs(10))
        );
    }

    #[test]
    fn the_daemon_cannot_load_a_lua_config() {
        let err = Config::load_from_path(Path::new("/nonexistent/config.lua")).unwrap_err();
        assert!(err.contains("Lua config"), "{err}");
    }

    #[test]
    fn server_settings_cross_the_wire_unchanged_and_within_limits() {
        let (cfg, warnings) = Config::parse_toml(
            "[theme]\nname = \"nord\"\n[terminal]\nscrollback_lines = 500\nshell = \"/bin/zsh\"\n\
             [graphics]\nallow_file = false\n[agents]\nstall_after = \"90s\"\n",
        )
        .unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let settings = cfg.server_settings();
        assert_eq!(settings.theme, Some(cfg.wire_theme()));
        assert_eq!(ServerSettings::from_wire(&settings.to_wire()), settings);

        let mut wire = settings.to_wire();
        wire.scrollback_lines = u64::MAX;
        wire.graphics.storage_limit_mb = u64::MAX;
        wire.shell = Some("  ".to_string());
        wire.stall_after_ms = Some(0);
        wire.theme = None;
        let clamped = ServerSettings::from_wire(&wire);
        assert_eq!(clamped.scrollback_lines, MAX_SCROLLBACK_LINES);
        assert_eq!(
            clamped.graphics.storage_limit_mb,
            MAX_GRAPHICS_STORAGE_LIMIT_MB
        );
        assert_eq!(clamped.shell, None);
        assert_eq!(clamped.stall_after, None, "0 turns stall detection off");
        assert_eq!(clamped.theme, None);
    }

    #[test]
    fn splits_shell_words_with_quotes() {
        assert_eq!(
            split_shell_words("claude --model 'sonnet 4' \"--flag=a b\""),
            vec!["claude", "--model", "sonnet 4", "--flag=a b"]
        );
        assert_eq!(
            split_shell_words("git commit -m \"\" ''"),
            vec!["git", "commit", "-m", "", ""]
        );
    }

    #[test]
    fn agents_approvals_defaults_overrides_and_legacy_fallback() {
        let cfg = Config::default();
        assert_eq!(
            cfg.approval_keys(Some("claude-code")),
            ApprovalKeys {
                approve: Some(ApprovalKey::Char('1')),
                deny: Some(ApprovalKey::Char('3')),
            }
        );
        assert_eq!(
            cfg.approval_keys(Some("opencode")),
            ApprovalKeys {
                approve: Some(ApprovalKey::Char('a')),
                deny: Some(ApprovalKey::Char('d')),
            }
        );
        assert_eq!(
            cfg.approval_keys(Some("kilo")),
            ApprovalKeys {
                approve: Some(ApprovalKey::Char('y')),
                deny: Some(ApprovalKey::Char('n')),
            }
        );
        assert_eq!(
            cfg.approval_keys(Some("qwen")),
            ApprovalKeys {
                approve: Some(ApprovalKey::Char('1')),
                deny: Some(ApprovalKey::Char('3')),
            }
        );
        assert_eq!(cfg.approval_keys(Some("unknown")), ApprovalKeys::default());

        // Legacy `[notifications.approve_keys]` override still works (including `"none"`).
        let (cfg, warnings) = Config::parse_toml(
            "[notifications.approve_keys]\nclaude-code = \"none\"\ncustom = \"y\"\n",
        )
        .unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(cfg.approval_keys(Some("claude")), ApprovalKeys::default());
        assert_eq!(
            cfg.approval_keys(Some("custom")).approve,
            Some(ApprovalKey::Char('y'))
        );

        // `[agents.approvals]` takes precedence and supports string, table, named keys, and `*`.
        let (cfg, warnings) = Config::parse_toml(
            "[agents.approvals]\n\
             claude = { approve = \"2\", deny = \"esc\" }\n\
             opencode = \"enter\"\n\
             kilo = \"none\"\n\
             \"*\" = { approve = \"y\", deny = \"n\" }\n\
             [keys.leader_bindings]\n\
             I = \"open_inbox\"\n",
        )
        .unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(
            cfg.approval_keys(Some("claude-code")),
            ApprovalKeys {
                approve: Some(ApprovalKey::Char('2')),
                deny: Some(ApprovalKey::Escape),
            }
        );
        assert_eq!(
            cfg.approval_keys(Some("opencode")),
            ApprovalKeys {
                approve: Some(ApprovalKey::Enter),
                deny: None,
            }
        );
        assert_eq!(cfg.approval_keys(Some("kilo")), ApprovalKeys::default());
        assert_eq!(
            cfg.approval_keys(Some("unknown")),
            ApprovalKeys {
                approve: Some(ApprovalKey::Char('y')),
                deny: Some(ApprovalKey::Char('n')),
            }
        );
        assert_eq!(parse_action("open_inbox"), Ok(ConfigAction::OpenInbox));
        assert_eq!(parse_action("inbox"), Ok(ConfigAction::OpenInbox));
    }
}
