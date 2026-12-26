//! `iskra` CLI for inspecting and controlling `iskra-server` sessions, tabs, splits, popups,
//! agent statuses, declarative layouts, and git worktrees (`iskra wt`).

mod agent;
mod daemons;
mod direnv;
mod editor;
mod handoff;
mod harness;
mod inbox;
mod json;
mod lua_do;
mod open;
mod pane;
mod projects;
mod remote;
mod skill;
mod stdio;
mod transfer;
mod turn;
mod wt;

use std::io::{BufRead, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use iskra_config::theme_file::{
    ThemeSource, format_ghostty_theme, load_theme_file, resolve_theme, theme_catalog,
    user_themes_dir,
};
use iskra_config::{
    Config, ConfigFormat, LayoutSpec, ThemePalette, default_config_dir, default_config_path,
    default_config_toml, format_hex_rgb, shadowed_config_warning, split_shell_words,
};
use iskra_proto::framing::{read_frame_blocking, write_frame_blocking};
use iskra_proto::peer::connect_own;
use iskra_proto::{
    ClientMsg, Direction, PROTOCOL_VERSION, PaneId, ServerMsg, SessionOverview, SplitAxis, TabId,
    WireAgentState, WireAgentStatus, WireBlockSource, WireBlockedKind, WireEvent, WireEventKind,
    WireHostOp, WirePickOption, WireTheme, WireTurnMeta, WireUiPromptKind, WireUiPromptResult,
    default_socket_path,
};

pub(crate) fn find_sibling_binary(name: &str) -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(name);
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from(name)
}

/// A comma-separated `--status` / `--until` list: agent states plus `stalled`.
fn parse_wait_states(spec: &str, flag: &str) -> (Vec<WireAgentState>, bool) {
    let mut states = Vec::new();
    let mut stalled = false;
    for tok in spec.split(',').map(str::trim).filter(|t| !t.is_empty()) {
        if tok.eq_ignore_ascii_case("stalled") {
            stalled = true;
        } else {
            states.push(
                WireAgentState::parse(tok)
                    .unwrap_or_else(|| fail(format!("invalid status `{tok}` in {flag}"))),
            );
        }
    }
    if states.is_empty() && !stalled {
        fail(format!("{flag} needs at least one status"));
    }
    (states, stalled)
}

pub(crate) fn connect_handshake(socket: &Path) -> Result<UnixStream, String> {
    let mut stream =
        connect_own(socket).map_err(|e| format!("cannot connect to {}: {e}", socket.display()))?;
    write_frame_blocking(
        &mut stream,
        &ClientMsg::Hello {
            protocol_version: PROTOCOL_VERSION,
        },
    )
    .map_err(|e| e.to_string())?;
    match read_frame_blocking::<_, ServerMsg>(&mut stream).map_err(|e| e.to_string())? {
        Some(ServerMsg::Welcome { .. }) => Ok(stream),
        Some(ServerMsg::Error { message }) => Err(message),
        other => Err(format!("unexpected handshake response: {other:?}")),
    }
}

/// The user's config, `config.lua` or `config.toml` ([`default_config_path`]).
pub(crate) fn load_user_config() -> Result<(Config, Vec<String>), String> {
    let path = default_config_path();
    iskra_lua::load_config_file(&path)
        .map(|loaded| (loaded.config, loaded.warnings))
        .map_err(|e| format!("{}: {}", path.display(), e.message))
}

/// The daemon never runs a `config.lua` (ADR-0022): after starting one, send it the settings.
pub(crate) fn send_lua_server_config(socket: &Path) {
    let path = default_config_path();
    if ConfigFormat::of(&path) != ConfigFormat::Lua {
        return;
    }
    let sent = iskra_lua::load_config_file(&path)
        .map_err(|e| format!("{}: {}", path.display(), e.message))
        .and_then(|loaded| {
            rpc(
                socket,
                ClientMsg::ApplyServerConfig {
                    config: loaded.config.server_settings().to_wire(),
                    announce: false,
                },
            )
        });
    if let Err(e) = sent {
        eprintln!("iskra: the new iskra-server keeps its default settings: {e}");
    }
}

/// Where `iskra config init` writes: `$ISKRA_CONFIG` in the format its extension names, else
/// `config.lua` (with `--lua`) or `config.toml` in the config directory.
fn config_init_path(lua: bool) -> Result<PathBuf, String> {
    if let Ok(path) = std::env::var("ISKRA_CONFIG")
        && !path.is_empty()
    {
        let path = PathBuf::from(path);
        if lua && ConfigFormat::of(&path) != ConfigFormat::Lua {
            return Err(format!(
                "--lua writes a .lua file, but $ISKRA_CONFIG names {}",
                path.display()
            ));
        }
        return Ok(path);
    }
    let dir = default_config_dir()
        .ok_or_else(|| "neither $XDG_CONFIG_HOME nor $HOME is set".to_string())?;
    Ok(dir.join(if lua { "config.lua" } else { "config.toml" }))
}

pub(crate) fn rpc(socket: &Path, msg: ClientMsg) -> Result<ServerMsg, String> {
    let mut stream = connect_handshake(socket)?;
    write_frame_blocking(&mut stream, &msg).map_err(|e| e.to_string())?;
    read_frame_blocking::<_, ServerMsg>(&mut stream)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "server closed connection".to_string())
}

fn rpc_with_timeout(
    socket: &Path,
    msg: ClientMsg,
    timeout: Option<Duration>,
) -> Result<ServerMsg, (i32, String)> {
    let mut stream = connect_handshake(socket).map_err(|e| (1, e))?;
    if let Some(dur) = timeout {
        stream
            .set_read_timeout(Some(dur))
            .map_err(|e| (1, e.to_string()))?;
    }
    write_frame_blocking(&mut stream, &msg).map_err(|e| (1, e.to_string()))?;
    match read_frame_blocking::<_, ServerMsg>(&mut stream) {
        Ok(Some(reply)) => Ok(reply),
        Ok(None) => Err((1, "server closed connection".to_string())),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            Err((124, "timeout".to_string()))
        }
        Err(e) => Err((1, e.to_string())),
    }
}

pub(crate) fn env_session() -> Option<String> {
    std::env::var("ISKRA_SESSION")
        .ok()
        .filter(|s| !s.is_empty())
}

pub(crate) fn env_pane() -> Option<PaneId> {
    std::env::var("ISKRA_PANE")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map(PaneId)
}

fn parse_direction(s: &str) -> Result<Direction, String> {
    match s {
        "left" | "l" => Ok(Direction::Left),
        "right" | "r" => Ok(Direction::Right),
        "up" | "u" => Ok(Direction::Up),
        "down" | "d" => Ok(Direction::Down),
        _ => Err(format!(
            "invalid direction `{s}` (expected left|right|up|down)"
        )),
    }
}

/// The target naming the focused pane, alone or as `session:@focused`.
const FOCUSED: &str = "@focused";

/// The session part of a `@focused` target (`None` in it when there is none), or `None` when
/// `target` names something else.
fn focused_target(target: &str) -> Option<Option<&str>> {
    let session = target.strip_suffix(FOCUSED)?;
    if session.is_empty() {
        return Some(None);
    }
    session.strip_suffix(':').map(Some)
}

/// The focused pane of `session`, or of the session the most recently used window shows when
/// `None`. An open popup is the focused pane. With no window open there is nothing to go by, and
/// guessing could type into the wrong pane, so that is an error.
fn focused_pane(
    overview: &[SessionOverview],
    session: Option<&str>,
) -> Result<PaneId, (i32, String)> {
    let found = match session {
        Some(name) => overview
            .iter()
            .find(|s| s.name == name)
            .ok_or_else(|| format!("session `{name}` not found")),
        None => overview.iter().find(|s| s.last_used).ok_or_else(|| {
            "no iskra window shows a session; name one as `session:@focused`".to_string()
        }),
    };
    found
        .map(|s| s.focused_pane)
        .map_err(|why| (5, format!("agent_not_found: {FOCUSED}: {why}")))
}

/// The pane an argument that takes one pane (`--pane`, `close-pane`, `swap`, `focus`) names: an
/// id or `@focused`. `None` for anything else; a tab name is not enough to pick a pane here.
fn pane_arg(socket: &Path, raw: &str) -> Result<Option<PaneId>, agent::CliError> {
    if let Ok(id) = raw.strip_prefix('%').unwrap_or(raw).parse::<u64>() {
        return Ok(Some(PaneId(id)));
    }
    if focused_target(raw).is_none() {
        return Ok(None);
    }
    let overview = agent::get_overview(socket)?;
    resolve_single_pane(&overview, raw)
        .map(Some)
        .map_err(|(code, message)| agent::CliError { code, message })
}

/// The value of a `--pane` option, see [`pane_arg`].
pub(crate) fn pane_option(socket: &Path, raw: &str) -> Result<PaneId, agent::CliError> {
    pane_arg(socket, raw)?
        .ok_or_else(|| format!("invalid pane `{raw}` (expected a pane id or {FOCUSED})").into())
}

/// Resolve a target string (`42`, `%42`, `@focused`, `session:@focused`, `session:tab`, or
/// `tab_name`) to one or more pane IDs. A bare `@focused` means the calling pane's session
/// (`$ISKRA_SESSION`) when there is one.
pub(crate) fn resolve_target_panes(
    overview: &[SessionOverview],
    target: &str,
) -> Result<Vec<PaneId>, (i32, String)> {
    let stripped = target.strip_prefix('%').unwrap_or(target);
    if let Ok(id) = stripped.parse::<u64>() {
        let pid = PaneId(id);
        let exists = overview.iter().any(|s| {
            s.tabs.iter().any(|t| t.panes.iter().any(|p| p.id == pid))
                || s.floating.as_ref().is_some_and(|p| p.id == pid)
        });
        if exists {
            return Ok(vec![pid]);
        }
        return Err((5, format!("agent_not_found: pane {id} not found")));
    }
    if let Some(session) = focused_target(target) {
        let own = env_session();
        return focused_pane(overview, session.or(own.as_deref())).map(|p| vec![p]);
    }

    let (req_sess, tab_name) = match target.split_once(':') {
        Some((s, t)) => (Some(s), t),
        None => (None, target),
    };

    let mut agent_panes = Vec::new();
    let mut active_panes = Vec::new();
    for s in overview {
        if let Some(rs) = req_sess
            && s.name != rs
        {
            continue;
        }
        for t in &s.tabs {
            if t.name == tab_name || t.index.to_string() == tab_name {
                for p in &t.panes {
                    if p.agent
                        .as_ref()
                        .is_some_and(|a| a.state != WireAgentState::Idle)
                    {
                        agent_panes.push(p.id);
                    }
                }
                active_panes.push(t.active_pane);
            }
        }
    }

    if !agent_panes.is_empty() {
        Ok(agent_panes)
    } else if !active_panes.is_empty() {
        Ok(active_panes)
    } else {
        Err((5, format!("agent_not_found: target `{target}` not found")))
    }
}

/// Resolve `target` to exactly one pane, returning exit code `4` (`ambiguous_target`) when
/// multiple panes match.
pub(crate) fn resolve_single_pane(
    overview: &[SessionOverview],
    target: &str,
) -> Result<PaneId, (i32, String)> {
    let panes = resolve_target_panes(overview, target)?;
    if panes.len() > 1 {
        let ids: Vec<String> = panes.iter().map(|p| p.0.to_string()).collect();
        return Err((
            4,
            format!(
                "ambiguous_target: `{target}` matches multiple panes ({}); pass a pane ID",
                ids.join(", ")
            ),
        ));
    }
    Ok(panes[0])
}

/// `text` followed by the Return key (CR). A line feed at its end is not one: a raw-mode program
/// takes that for `Ctrl+J`.
fn with_return(mut text: String) -> String {
    text.truncate(text.trim_end_matches(['\r', '\n']).len());
    text.push('\r');
    text
}

/// Translate tmux-style key names (`Enter`, `Tab`, `Esc`, `C-c`, `Up`, etc.) into terminal bytes.
pub(crate) fn encode_named_key(token: &str) -> Vec<u8> {
    match token {
        "Enter" | "Return" | "CR" => b"\r".to_vec(),
        "Tab" => b"\t".to_vec(),
        "BTab" | "S-Tab" => b"\x1b[Z".to_vec(),
        "Escape" | "Esc" => b"\x1b".to_vec(),
        "BSpace" | "Backspace" => vec![0x7f],
        "Space" => b" ".to_vec(),
        "Up" => b"\x1b[A".to_vec(),
        "Down" => b"\x1b[B".to_vec(),
        "Right" => b"\x1b[C".to_vec(),
        "Left" => b"\x1b[D".to_vec(),
        "Home" => b"\x1b[H".to_vec(),
        "End" => b"\x1b[F".to_vec(),
        "DC" | "Delete" => b"\x1b[3~".to_vec(),
        "PPage" | "PageUp" => b"\x1b[5~".to_vec(),
        "NPage" | "PageDown" => b"\x1b[6~".to_vec(),
        "IC" | "Insert" => b"\x1b[2~".to_vec(),
        "F1" => b"\x1bOP".to_vec(),
        "F2" => b"\x1bOQ".to_vec(),
        "F3" => b"\x1bOR".to_vec(),
        "F4" => b"\x1bOS".to_vec(),
        "F5" => b"\x1b[15~".to_vec(),
        "F6" => b"\x1b[17~".to_vec(),
        "F7" => b"\x1b[18~".to_vec(),
        "F8" => b"\x1b[19~".to_vec(),
        "F9" => b"\x1b[20~".to_vec(),
        "F10" => b"\x1b[21~".to_vec(),
        "F11" => b"\x1b[23~".to_vec(),
        "F12" => b"\x1b[24~".to_vec(),
        other => {
            if let Some(rest) = other
                .strip_prefix("C-")
                .or_else(|| other.strip_prefix("c-"))
                && rest.len() == 1
            {
                let b = rest.as_bytes()[0].to_ascii_lowercase();
                if b.is_ascii_lowercase() {
                    return vec![b - b'a' + 1];
                }
                if b == b'[' {
                    return vec![0x1b];
                }
                if b == b']' {
                    return vec![0x1d];
                }
            }
            if let Some(rest) = other
                .strip_prefix("M-")
                .or_else(|| other.strip_prefix("m-"))
                && !rest.is_empty()
            {
                let mut out = vec![0x1b];
                out.extend_from_slice(rest.as_bytes());
                return out;
            }
            other.as_bytes().to_vec()
        }
    }
}

/// What the layout's `<agent>` pane runs.
pub(crate) enum AgentLaunch<'a> {
    /// A fresh agent: `<agent>` expands to this command (shell words); `prompt` is appended.
    Fresh {
        agent: &'a str,
        prompt: Option<&'a str>,
    },
    /// A complete agent argv (e.g. an adapter's fork command). Extra words written after
    /// `<agent>` in the layout go right after the executable: `<agent> --x` + `[claude, --resume,
    /// ID]` → `claude --x --resume ID`.
    Argv(&'a [String]),
}

impl AgentLaunch<'_> {
    fn executable(&self) -> &str {
        match self {
            Self::Fresh { agent, .. } => agent,
            Self::Argv(argv) => argv.first().map(String::as_str).unwrap_or(""),
        }
    }
}

fn resolve_pane_command(raw_cmd: Option<&str>, launch: &AgentLaunch) -> Option<Vec<String>> {
    let raw = raw_cmd?.trim();
    if raw.is_empty() {
        return None;
    }
    let is_agent = raw == "<agent>" || raw.starts_with("<agent> ");
    match launch {
        AgentLaunch::Argv(argv) if is_agent && !argv.is_empty() => {
            let extras = split_shell_words(&raw["<agent>".len()..]);
            let mut out = Vec::with_capacity(argv.len() + extras.len());
            out.push(argv[0].clone());
            out.extend(extras);
            out.extend(argv[1..].iter().cloned());
            Some(out)
        }
        _ => {
            let expanded = raw.replace("<agent>", launch.executable());
            let mut argv = split_shell_words(&expanded);
            if argv.is_empty() {
                return None;
            }
            if is_agent
                && let AgentLaunch::Fresh {
                    prompt: Some(p), ..
                } = launch
            {
                if p.starts_with('-') && !argv.iter().any(|a| a == "--") {
                    argv.push("--".to_string());
                }
                argv.push(p.to_string());
            }
            Some(argv)
        }
    }
}

/// Spawn a multi-pane tab matching `layout` on `iskra-server`, returning `(tab_id, focused_pane)`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_layout_tab(
    socket: &Path,
    session: Option<&str>,
    tab_name: &str,
    cwd: &str,
    layout: &LayoutSpec,
    launch: &AgentLaunch,
    focus_tab: bool,
) -> Result<(TabId, PaneId), String> {
    let first = layout.panes.first();
    let first_cmd = resolve_pane_command(first.and_then(|p| p.command.as_deref()), launch);

    let (tab_id, first_pane) = match rpc(
        socket,
        ClientMsg::NewTab {
            session: session.map(str::to_string),
            name: Some(tab_name.to_string()),
            cwd: Some(cwd.to_string()),
            command: first_cmd,
            focus: focus_tab,
        },
    )? {
        ServerMsg::PaneCreated { tab, pane, .. } => (tab, pane),
        ServerMsg::Error { message } => return Err(message),
        other => return Err(format!("unexpected reply: {other:?}")),
    };

    let mut panes = vec![first_pane];
    let mut wanted_focus = first.is_some_and(|p| p.focus).then_some(first_pane);

    for spec in layout.panes.iter().skip(1) {
        let axis = spec.split.unwrap_or(SplitAxis::Horizontal);
        let target_pane = spec
            .target
            .and_then(|idx| panes.get(idx).copied())
            .or_else(|| panes.last().copied())
            .unwrap_or(first_pane);
        let cmd = resolve_pane_command(spec.command.as_deref(), launch);
        match rpc(
            socket,
            ClientMsg::SplitPane {
                session: session.map(str::to_string),
                pane: Some(target_pane),
                axis,
                ratio: spec.ratio,
                cwd: Some(cwd.to_string()),
                command: cmd,
                focus: focus_tab && spec.focus,
            },
        )? {
            ServerMsg::PaneCreated { pane, .. } => {
                panes.push(pane);
                if spec.focus {
                    wanted_focus = Some(pane);
                }
            }
            ServerMsg::Error { message } => return Err(message),
            other => return Err(format!("unexpected reply: {other:?}")),
        }
    }

    let final_pane = wanted_focus.unwrap_or(first_pane);
    if focus_tab {
        let _ = rpc(socket, ClientMsg::FocusPane { pane: final_pane });
    }
    Ok((tab_id, final_pane))
}

/// Start of the AGE column: time in state, or since the last report for a stalled agent.
fn status_age_since(st: &WireAgentStatus) -> u64 {
    st.age_since_ms()
}

fn format_age_ms(since_ms: u64) -> String {
    if since_ms == 0 {
        return "-".to_string();
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let secs = now.saturating_sub(since_ms) / 1000;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h", secs / 3600)
    }
}

fn pane_cwd(overview: &[SessionOverview], pane: PaneId) -> Option<String> {
    overview
        .iter()
        .flat_map(|s| {
            s.tabs
                .iter()
                .flat_map(|t| t.panes.iter())
                .chain(s.floating.iter())
        })
        .find(|p| p.id == pane)
        .and_then(|p| p.cwd.clone())
}

/// The last OSC 133 output (`turn: false`) or completed agent turn (`turn: true`) of `pane`,
/// with the turn's metadata. Fails (exit 1) when there is none.
fn last_block(socket: &Path, pane: PaneId, turn: bool) -> (String, Option<WireTurnMeta>) {
    let source = if turn {
        WireBlockSource::Turn
    } else {
        WireBlockSource::Command
    };
    match rpc(
        socket,
        ClientMsg::QueryCommandOutput {
            pane,
            at_row: None,
            yank: true,
            source,
        },
    ) {
        Ok(ServerMsg::CommandOutputRange {
            text: Some(text),
            turn: meta,
            ..
        }) => (text, meta),
        Ok(ServerMsg::CommandOutputRange { text: None, .. }) if turn => fail_code(
            1,
            format!(
                "no agent turn recorded in pane {} (the agent needs OSC 7502 or `iskra set-turn` hooks)",
                pane.0
            ),
        ),
        Ok(ServerMsg::CommandOutputRange { text: None, .. }) => fail_code(
            1,
            format!("no OSC 133 command output found in pane {}", pane.0),
        ),
        Ok(ServerMsg::Error { message }) => fail(message),
        Ok(other) => fail(format!("unexpected reply: {other:?}")),
        Err(e) => fail(e),
    }
}

/// `iskra send <agent> --from-last-output|--from-last-turn SRC`: SRC's last OSC 133 output or
/// agent reply under a header line, or a context file reference when it exceeds
/// `[agents] send_inline_max_bytes`.
fn last_output_payload(
    socket: &Path,
    overview: &[SessionOverview],
    source: &str,
    target: PaneId,
    turn: bool,
) -> String {
    let src =
        resolve_single_pane(overview, source).unwrap_or_else(|(code, msg)| fail_code(code, msg));
    let (output, meta) = last_block(socket, src, turn);
    let kind = match &meta {
        Some(m) => iskra_config::agents::ContextKind::Reply {
            app: m.app.as_deref(),
        },
        None => iskra_config::agents::ContextKind::Output,
    };
    let (cfg, _) = load_user_config().unwrap_or_else(|e| fail(e));
    iskra_config::agents::build_context_payload(
        &cfg.agents,
        src.0,
        kind,
        pane_cwd(overview, src).as_deref(),
        pane_cwd(overview, target).as_deref(),
        &output,
    )
    .unwrap_or_else(|e| fail(e))
}

fn usage() {
    eprintln!("iskra (proto v{PROTOCOL_VERSION})\n\n{USAGE}");
}

/// Top-level usage. `skill::tests` checks every `iskra` command in the agent skill against it.
pub(crate) const USAGE: &str = "Usage:\n  \
           iskra attach [session]                   Open GUI attached to session (default: main)\n  \
           iskra remote <host> [--session S] [--remote-bin PATH] [-- cmd...]  Attach the GUI (or run cmd) to iskra-server on <host> over ssh\n  \
           iskra remote <host> --detach | --close  Keep the ssh connection open for other shells (prints exports) / close it\n  \
           iskra remote <host> --batch ...         Never let ssh prompt; the connection ends a minute after its last user (used by the GUI)\n  \
           iskra connect-host <host>                Show <host>'s sessions in the open window too, over ssh (asks for a password here if it needs one)\n  \
           iskra disconnect-host <host>             Stop showing <host>'s sessions in the open window; they keep running\n  \
           iskra ensure-server                      Start iskra-server if needed; print its socket (used by `iskra remote`)\n  \
           iskra upload <host> <path>... [--to DIR | --stage] [--force] [--max-bytes N] [--remote-bin PATH] [--batch] [--json]  Copy files and directories to <host> (its home directory by default) and print their paths there\n  \
           iskra download <host> <path>... [--to DIR] [--force] [--remote-bin PATH] [--batch] [--json]  Copy files and directories from <host> into the current directory or DIR\n  \
           iskra transfer (receive | send) ...     The other end of upload and download, run on <host> by them\n  \
           iskra ls [--json]                        List active sessions\n  \
           iskra layout [session] [--json]          Show tabs and pane rects for a session\n  \
           iskra status [target...] [--json]        Show cross-session tabs, panes, and agent statuses\n  \
           iskra set-status <state> [--pane ID] [--id PATH] [--kind K] [--progress 0..100] [--app A] [--title T] [--message M]  Report or clear OSC 7501 status (working|blocked|waiting|done|error|idle|clear)\n  \
           iskra set-agent-session [--pane ID] (--app A --id ID [--transcript P] [--cwd D] | --from-claude-hook | --clear)  Report the agent conversation a pane runs\n  \
           iskra set-turn [--pane ID] (--begin [--app A] [--prompt T] | --end [--app A] (--text T | --stdin) | --abort | --from-claude-hook)  Report an agent turn (OSC 7502 side channel)\n  \
           iskra open <target>... [--pane ID] [--cwd D] [--line N] [--col N] [--right|--down|--tab|--popup] [--ratio R] [--width W] [--height H] [-b] [--rule NAME] [--dry-run] [--json]  Open a file, directory or address as [open] rules say
  \
           iskra open --list [--json]               List the [open] rules and defaults
  \
           iskra editor reveal (<path>[:line] [--line N] [--end-line M] [--flash] [--no-flash] [--force] [--pane ID] [--json] | --from-claude-hook [--pane ID] [--no-flash])  Reveal a file/range in a same-tab Neovim (follow mode)\n  \
           iskra fork [pane] [--right|--down|--tab|--popup] [-p TEXT] [-b] [--json]  Fork a pane's agent conversation into a new pane\n  \
           iskra fork [pane] --wt [BRANCH | --ask] [--or-new | --new] [--layout L] [--no-carry] [-p TEXT] [-b] [--json]  Fork it into a new git worktree tab (--or-new: fresh worktree + agent if the pane has none; --new: always fresh)\n  \
           iskra review [pane] [--agent APP] [--scope worktree|staged|branch] [--right|--down|--tab|--popup] [-b] [--json]  Read-only review by another agent\n  \
           iskra handoff [pane] [--to-agent APP | --to-pane P [--submit] | --wt [BRANCH]] [-p TASK] [--turns N] [--no-git] [-b] [--json]  Hand the task to another agent with a brief\n  \
           iskra attention [--json]                 List agents needing you: waiting, then error, stalled, then done (longest first)\n  \
           iskra inbox [--json]                     List everything waiting for you: attention agents, queued questions, and active mail\n  \
           iskra ask-human <question> [--option TEXT]... [--title T] [--app A] [--pane ID] [--allow-custom] [--timeout SEC] [--json]  Queue a question in the Inbox and wait for a verified human answer\n  \
           iskra mail <send|ask|reply|list|read|dismiss> ...  Server-side agent mailbox (safe delivery; queues while target pane is waiting)\n  \
           iskra pane <state|set-state|clear-state|caps|call|serve> ...  Structured pane JSON state and proxied RPC methods for agents\n  \
           iskra wait <target...> [--status S] [--stalled] [--any] [--timeout SEC]  Event-driven wait on agent status\n  \
           iskra wait <target> --screen-contains TEXT [--stable MS] [--timeout SEC]  Wait for screen content (polls)\n  \
           iskra events [--json] [--session S] [--filter TYPE[,TYPE...]] [--count N] [--timeout SEC] [--list-types]  Stream real-time server events\n  \
           iskra input [--title T] [--placeholder P] [--value V] [--confirm C] [--password] [--session S] [--timeout SEC] [--json]  Prompt for text in GUI\n  \
           iskra pick [--title T] [--placeholder P] [--query Q] [--multi] [--allow-custom] [-d DELIM] [--session S] [--timeout SEC] [--json] [ITEM...]  Fuzzy picker in GUI\n  \
           iskra ui <input|pick> ...                Alias for `iskra input` / `iskra pick`\n  \
           iskra new-session <name> [--size COLSxROWS] [--cwd D] [--hidden] [--json] [-- cmd...]  Create a client-less session (pinned size with --size)\n  \
           iskra set-session-cwd [dir] [--session S] [--clear]  Pin or clear a session's root directory\n  \
           iskra projects <list|open|mkdir> ...     List configured git projects and open/create project sessions\n  \
           iskra resize-session <session> <COLSxROWS>  Resize a session without a window (pinned ones too)\n  \
           iskra new-tab [--session S] [--name N] [--cwd D] [-b] [-- cmd...]   Create a new tab\n  \
           iskra select-tab <slot|name> [--session S]  Switch to tab by 1-based slot or name\n  \
           iskra rename-tab <name>                  Rename active tab\n  \
           iskra close-tab [tab_id|name] [--session S] Close a tab and all its panes\n  \
           iskra move-tab <new_slot> [--tab ID]     Move tab to a different slot\n  \
           iskra split [-h|-v] [--ratio R] [--pane ID] [--cwd D] [-b] [-- cmd...]  Split pane\n  \
           iskra swap <left|right|up|down|pane_id>  Swap active pane with a neighbor or any pane in its tab\n  \
           iskra equalize                           Give all panes in the active tab equal space\n  \
           iskra zoom                               Toggle zoom on active pane\n  \
           iskra focus <left|right|up|down|pane_id> Move focus directionally or to pane ID\n  \
           iskra resize <left|right|up|down> [0.05] Resize pane boundary\n  \
           iskra close-pane [pane_id]               Close pane\n  \
           iskra popup [--width W] [--height H] [--cwd D] [-- cmd...] Open floating PTY popup\n  \
           iskra close-popup                        Close active floating popup\n  \
           iskra send <target> [<text> | -f FILE | --from-last-output PANE | --from-last-turn PANE] [--bracketed] [--enter] [--require-agent] [--force] [--wait] [--until S] [--timeout SEC]\n  \
           iskra send-keys <target> <key>...        Send named keys (Enter, C-c, Esc, Up, ...) or text\n  \
           iskra capture <target> [-n LINES | --last-output | --last-turn [--json]]  Capture viewport, scrollback tail, last OSC 133 output or last agent reply\n  \
           iskra turns <target> [--json]             List the agent replies a pane keeps, newest first (--json adds each reply's text)\n  \
           iskra layout-apply <name> [--session S] [--name TAB] [--cwd D] [--agent A] [-p TEXT] [-b]\n  \
           iskra wt <add|list|open|close|remove|merge|finish|path> ...  Native git worktree manager\n  \
           iskra skill print                        Print the agent skill (SKILL.md), e.g. for agents without the plugin\n  \
           iskra theme <name|reset|list> [--session S]  Switch active theme live (globally or per session), reset session override, or list themes\n  \
           iskra theme import <file> [--name N] [--force]  Add a Ghostty / iTerm2 (.itermcolors) theme\n  \
           iskra do (<script.lua> | -e <code>) [-- <args...>]  Run a Lua script against the live daemon\n  \
           iskra reload-config                      Reload config on server and attached GUIs\n  \
           iskra config <path|init [--lua]|validate|themes> Manage ~/.config/iskra/config.toml or config.lua\n  \
           iskra trust [path]                       Trust a project-local .iskra.toml (by SHA-256 digest)\n  \
           iskra untrust [path]                     Revoke trust for a project-local .iskra.toml\n  \
           iskra kill-session <name|id>             Terminate a session\n  \
           iskra daemons [--json]                   List every iskra-server, including ones an upgrade left on an older protocol\n  \
           iskra daemons stop (<vN|old> [--yes] | --list-targets)  Stop an older daemon and end its sessions (asks first), or list what it accepts\n  \
           iskra daemons prune                      Remove socket files of daemons that are gone\n  \
           iskra stdio [--socket PATH] [--no-spawn] Bridge stdin/stdout to the local iskra-server socket\n  \
           iskra server [--socket PATH] [--config PATH]  Run iskra-server in foreground\n  \
           iskra --version                          Print the release, commit and protocol version (also iskra-gui, iskra-server)\n\n\
           A <target> is a pane id (42 or %42), @focused, a tab name or slot, or session:tab.\n\
           @focused is the focused pane of this pane's session, or outside iskra of the window used last;\n\
           session:@focused is that session's. It also works wherever a pane id does (--pane, focus, swap, close-pane).";

fn format_event_human(ev: &WireEvent) -> String {
    let sess = ev.session_name.as_deref().unwrap_or("-");
    let detail = match &ev.kind {
        WireEventKind::SessionCreated { cwd } => cwd
            .as_deref()
            .map(|c| format!("cwd=\"{c}\""))
            .unwrap_or_default(),
        WireEventKind::SessionClosed | WireEventKind::ConfigReloaded => String::new(),
        WireEventKind::ClientAttached { attached_clients }
        | WireEventKind::ClientDetached { attached_clients } => {
            format!("clients={attached_clients}")
        }
        WireEventKind::TabCreated {
            tab,
            slot,
            name,
            pane,
        } => format!("tab={} slot={slot} pane={} name=\"{name}\"", tab.0, pane.0),
        WireEventKind::TabClosed { tab, slot, name }
        | WireEventKind::TabSelected { tab, slot, name } => {
            format!("tab={} slot={slot} name=\"{name}\"", tab.0)
        }
        WireEventKind::TabRenamed {
            tab,
            slot,
            name,
            custom,
        } => format!("tab={} slot={slot} custom={custom} name=\"{name}\"", tab.0),
        WireEventKind::TabMoved {
            tab,
            old_slot,
            new_slot,
        } => format!("tab={} {old_slot}->{new_slot}", tab.0),
        WireEventKind::PaneCreated {
            tab,
            pane,
            floating,
            cwd,
        } => {
            let tab_s = tab.map(|t| format!(" tab={}", t.0)).unwrap_or_default();
            let fl_s = if *floating { " floating" } else { "" };
            let cwd_s = cwd
                .as_deref()
                .map(|c| format!(" cwd=\"{c}\""))
                .unwrap_or_default();
            format!("pane={}{tab_s}{fl_s}{cwd_s}", pane.0)
        }
        WireEventKind::PaneExited {
            tab,
            pane,
            floating,
            exit_code,
            signal,
        } => {
            let tab_s = tab.map(|t| format!(" tab={}", t.0)).unwrap_or_default();
            let fl_s = if *floating { " floating" } else { "" };
            let code_s = exit_code
                .map(|c| format!(" exit={c}"))
                .or_else(|| signal.map(|s| format!(" signal={s}")))
                .unwrap_or_default();
            format!("pane={}{tab_s}{fl_s}{code_s}", pane.0)
        }
        WireEventKind::PaneFocused {
            tab,
            pane,
            previous_pane,
            floating,
        } => {
            let tab_s = tab.map(|t| format!(" tab={}", t.0)).unwrap_or_default();
            let prev_s = previous_pane
                .map(|p| format!(" prev={}", p.0))
                .unwrap_or_default();
            let fl_s = if *floating { " floating" } else { "" };
            format!("pane={}{tab_s}{prev_s}{fl_s}", pane.0)
        }
        WireEventKind::LayoutChanged {
            tab,
            zoomed,
            pane_count,
        } => format!("tab={} panes={pane_count} zoomed={zoomed}", tab.0),
        WireEventKind::PaneTitleChanged { pane, title, .. } => {
            format!("pane={} title=\"{title}\"", pane.0)
        }
        WireEventKind::PanePwdChanged { pane, cwd, .. } => {
            format!("pane={} cwd=\"{}\"", pane.0, cwd.as_deref().unwrap_or(""))
        }
        WireEventKind::PaneBell { pane, .. } => format!("pane={}", pane.0),
        WireEventKind::PaneNotification {
            pane, title, body, ..
        } => format!("pane={} title=\"{title}\" body=\"{body}\"", pane.0),
        WireEventKind::PaneProgress {
            pane,
            state,
            progress,
            ..
        } => match progress {
            Some(p) => format!("pane={} state={} progress={p}%", pane.0, state.as_str()),
            None => format!("pane={} state={}", pane.0, state.as_str()),
        },
        WireEventKind::PaneCommandFinished {
            pane, exit_code, ..
        } => match exit_code {
            Some(code) => format!("pane={} exit={code}", pane.0),
            None => format!("pane={}", pane.0),
        },
        WireEventKind::ProgramStatusChanged {
            pane,
            record_id,
            cleared,
            status,
            effective,
            ..
        } => {
            let id_s = record_id
                .as_deref()
                .map(|id| format!(" id={id}"))
                .unwrap_or_default();
            if *cleared {
                let eff_s = effective
                    .as_ref()
                    .map(|e| e.state.as_str())
                    .unwrap_or("idle");
                format!("pane={}{id_s} cleared effective={eff_s}", pane.0)
            } else if let Some(st) = status {
                let kind_s = st
                    .kind
                    .map(|k| format!(" kind={}", k.as_str()))
                    .unwrap_or_default();
                let pct_s = st
                    .progress
                    .map(|p| format!(" progress={p}%"))
                    .unwrap_or_default();
                let msg_s = if st.message.is_empty() {
                    String::new()
                } else {
                    format!(" msg=\"{}\"", st.message)
                };
                format!(
                    "pane={}{id_s} state={}{kind_s}{pct_s}{msg_s}",
                    pane.0,
                    st.state.as_str()
                )
            } else if let Some(eff) = effective {
                format!("pane={}{id_s} effective={}", pane.0, eff.display_state())
            } else {
                format!("pane={}{id_s}", pane.0)
            }
        }
        WireEventKind::ProgramStatusStalled { pane, status, .. } => format!(
            "pane={} stalled app={} quiet_since={}",
            pane.0,
            status.app.as_deref().unwrap_or("-"),
            status.quiet_since_ms.unwrap_or(0)
        ),
        WireEventKind::AgentSessionChanged { pane, session, .. } => match session {
            Some(s) => format!("pane={} app={} id={}", pane.0, s.app, s.id),
            None => format!("pane={} cleared", pane.0),
        },
        WireEventKind::AgentTurnFinished { pane, turn, .. } => format!(
            "pane={} app={} bytes={} lines={}{}",
            pane.0,
            turn.app.as_deref().unwrap_or("-"),
            turn.bytes,
            turn.lines,
            if turn.truncated { " truncated" } else { "" }
        ),
        WireEventKind::HumanQuestionAdded {
            pane,
            id,
            title,
            question,
        } => {
            let pane_s = pane.map(|p| format!(" pane={}", p.0)).unwrap_or_default();
            let head = title.as_deref().unwrap_or(question);
            format!("id={}{pane_s} question=\"{head}\"", id.0)
        }
        WireEventKind::HumanQuestionResolved {
            pane,
            id,
            answered,
            verified,
        } => {
            let pane_s = pane.map(|p| format!(" pane={}", p.0)).unwrap_or_default();
            format!(
                "id={}{pane_s} answered={answered} verified={verified}",
                id.0
            )
        }
        WireEventKind::MailSent {
            id,
            kind,
            from_pane,
            to_pane,
            from_human,
            delivery,
        } => {
            let from_s = from_pane
                .map(|p| format!(" from={}", p.0))
                .unwrap_or_default();
            let to_s = to_pane.map(|p| format!(" to={}", p.0)).unwrap_or_default();
            let hum_s = if *from_human { " verified" } else { "" };
            format!(
                "id={} kind={}{from_s}{to_s}{hum_s} delivery={}",
                id.0,
                kind.as_str(),
                delivery.as_str()
            )
        }
        WireEventKind::MailDelivered { id, to_pane } => {
            format!("id={} to={}", id.0, to_pane.0)
        }
        WireEventKind::MailUpdated {
            id,
            read,
            dismissed,
        } => format!("id={} read={read} dismissed={dismissed}", id.0),
        WireEventKind::PaneStateChanged {
            pane,
            changed,
            removed,
            ..
        } => {
            let mut parts = vec![format!("pane={}", pane.0)];
            if !changed.is_empty() {
                parts.push(format!("changed={}", changed.join(",")));
            }
            if !removed.is_empty() {
                parts.push(format!("removed={}", removed.join(",")));
            }
            parts.join(" ")
        }
        WireEventKind::PaneCapabilitiesChanged { pane, methods, .. } => {
            format!("pane={} methods={}", pane.0, methods.join(","))
        }
    };
    if detail.is_empty() {
        format!("{}\t{:<20}\t{sess}", ev.seq, ev.kind.event_name())
    } else {
        format!("{}\t{:<20}\t{sess}\t{detail}", ev.seq, ev.kind.event_name())
    }
}

pub(crate) fn fail(msg: impl std::fmt::Display) -> ! {
    fail_code(1, msg)
}

fn fail_code(code: i32, msg: impl std::fmt::Display) -> ! {
    eprintln!("error: {msg}");
    std::process::exit(code);
}

fn print_themes() {
    for entry in theme_catalog() {
        let source = entry.source.label();
        match entry.source {
            ThemeSource::Builtin => {
                if let Some(t) = ThemePalette::by_name(&entry.name) {
                    let mode = if t.is_light() { "light" } else { "dark " };
                    println!(
                        "{:<28} {source:<8}  {mode}  bg={}  fg={}",
                        entry.name,
                        format_hex_rgb(t.background),
                        format_hex_rgb(t.foreground)
                    );
                }
            }
            ThemeSource::User | ThemeSource::Ghostty => {
                // Don't eagerly read and parse every theme file on disk just to list names.
                let loc = entry
                    .path
                    .as_deref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                println!("{:<28} {source:<8}  {loc}", entry.name);
            }
        }
    }
}

/// `iskra theme import <file> [--name NAME] [--force]`: validate a Ghostty or iTerm2 theme and
/// store it in the user theme directory (as a Ghostty theme file).
fn import_theme(args: &[String]) {
    let mut file: Option<&str> = None;
    let mut name: Option<&str> = None;
    let mut force = false;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--name" => {
                name = Some(
                    it.next()
                        .map(String::as_str)
                        .unwrap_or_else(|| fail("--name needs a value")),
                );
            }
            "--force" | "-f" => force = true,
            other if file.is_none() && !other.starts_with('-') => file = Some(other),
            other => fail(format!("unexpected argument `{other}`")),
        }
    }
    let Some(file) = file else {
        fail("usage: iskra theme import <file> [--name NAME] [--force]");
    };
    let mut theme = load_theme_file(Path::new(file)).unwrap_or_else(|e| fail(e));
    if let Some(name) = name {
        theme.name = name.to_string();
    }
    let name = theme.name.trim().to_string();
    if name.is_empty() || name.starts_with('.') || name.contains(['/', '\\', '\0']) {
        fail(format!(
            "invalid theme name `{name}` (pick one with --name)"
        ));
    }
    if ThemePalette::by_name(&name).is_some() {
        fail(format!(
            "`{name}` is a built-in theme name and would be shadowed (pick another with --name)"
        ));
    }
    let dir = user_themes_dir().unwrap_or_else(|| fail("cannot locate config dir ($HOME unset)"));
    let path = dir.join(&name);
    if path.exists() && !force {
        fail(format!(
            "{} already exists (pass --force to overwrite)",
            path.display()
        ));
    }
    if let Err(e) = std::fs::create_dir_all(&dir) {
        fail(format!("failed to create {}: {e}", dir.display()));
    }
    if let Err(e) = std::fs::write(&path, format_ghostty_theme(&theme)) {
        fail(format!("failed to write {}: {e}", path.display()));
    }
    println!("imported `{name}` -> {}", path.display());
    println!("switch now: iskra theme \"{name}\"   or set in config: [theme] name = \"{name}\"");
}

fn get_overview_or_fail(socket: &Path) -> Vec<SessionOverview> {
    match rpc(socket, ClientMsg::GetOverview) {
        Ok(ServerMsg::OverviewUpdate(ov)) => ov,
        Ok(ServerMsg::Error { message }) => fail(message),
        Ok(other) => fail(format!("unexpected reply: {other:?}")),
        Err(e) => fail(e),
    }
}

fn parse_pick_option(raw: &str, delimiter: Option<&str>) -> WirePickOption {
    if let Some(delim) = delimiter
        && !delim.is_empty()
    {
        let parts: Vec<&str> = raw.splitn(3, delim).collect();
        return match parts.as_slice() {
            [value, label, detail] => WirePickOption {
                value: (*value).to_string(),
                label: (*label).to_string(),
                detail: (!detail.is_empty()).then(|| (*detail).to_string()),
            },
            [label, detail] => WirePickOption {
                value: (*label).to_string(),
                label: (*label).to_string(),
                detail: (!detail.is_empty()).then(|| (*detail).to_string()),
            },
            _ => WirePickOption {
                value: raw.to_string(),
                label: raw.to_string(),
                detail: None,
            },
        };
    }
    WirePickOption {
        value: raw.to_string(),
        label: raw.to_string(),
        detail: None,
    }
}

fn run_ui_input(socket: &Path, args: &[String]) {
    let mut title = "Input".to_string();
    let mut placeholder: Option<String> = None;
    let mut initial_value = String::new();
    let mut confirm_label: Option<String> = None;
    let mut password = false;
    let mut session: Option<String> = None;
    let mut timeout_secs: Option<u64> = None;
    let mut as_json = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--title" | "-T" => {
                i += 1;
                title = args
                    .get(i)
                    .cloned()
                    .unwrap_or_else(|| fail("missing value after --title"));
            }
            "--placeholder" | "-p" => {
                i += 1;
                placeholder = Some(
                    args.get(i)
                        .cloned()
                        .unwrap_or_else(|| fail("missing value after --placeholder")),
                );
            }
            "--value" | "-v" => {
                i += 1;
                initial_value = args
                    .get(i)
                    .cloned()
                    .unwrap_or_else(|| fail("missing value after --value"));
            }
            "--confirm" => {
                i += 1;
                confirm_label = Some(
                    args.get(i)
                        .cloned()
                        .unwrap_or_else(|| fail("missing value after --confirm")),
                );
            }
            "--password" => password = true,
            "--session" | "-s" => {
                i += 1;
                session = Some(
                    args.get(i)
                        .cloned()
                        .unwrap_or_else(|| fail("missing value after --session")),
                );
            }
            "--timeout" | "-t" => {
                i += 1;
                timeout_secs = Some(
                    args.get(i)
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or_else(|| fail("invalid integer for --timeout")),
                );
            }
            "--json" => as_json = true,
            other => fail(format!("unknown argument `{other}` for `iskra input`")),
        }
        i += 1;
    }

    let prompt = WireUiPromptKind::Input {
        title,
        placeholder,
        initial_value,
        confirm_label,
        password,
        required: false,
    };
    match rpc_with_timeout(
        socket,
        ClientMsg::RequestUiPrompt {
            session: session.or_else(env_session),
            prompt,
        },
        timeout_secs.map(Duration::from_secs),
    ) {
        Ok(ServerMsg::UiPromptResponse { result, .. }) => {
            if as_json {
                println!("{}", json::ui_prompt_result(&result, true));
                match result {
                    WireUiPromptResult::Submitted { .. } => {}
                    WireUiPromptResult::Cancelled { .. } => std::process::exit(1),
                }
            } else {
                match result {
                    WireUiPromptResult::Submitted { values, .. } => {
                        if let Some(val) = values.first() {
                            println!("{val}");
                        }
                    }
                    WireUiPromptResult::Cancelled { .. } => std::process::exit(1),
                }
            }
        }
        Ok(ServerMsg::Error { message }) => fail_code(2, message),
        Ok(other) => fail_code(2, format!("unexpected reply: {other:?}")),
        Err((code, msg)) => fail_code(code, msg),
    }
}

fn run_ui_pick(socket: &Path, args: &[String]) {
    let mut title = "Pick".to_string();
    let mut placeholder: Option<String> = None;
    let mut initial_query = String::new();
    let mut multi = false;
    let mut allow_custom = false;
    let mut delimiter: Option<String> = None;
    let mut session: Option<String> = None;
    let mut timeout_secs: Option<u64> = None;
    let mut as_json = false;
    let mut raw_items: Vec<String> = Vec::new();
    let mut positional_only = false;

    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if positional_only {
            raw_items.push(args[i].clone());
            i += 1;
            continue;
        }
        match arg {
            "--" => positional_only = true,
            "--title" | "-T" => {
                i += 1;
                title = args
                    .get(i)
                    .cloned()
                    .unwrap_or_else(|| fail("missing value after --title"));
            }
            "--placeholder" | "-p" => {
                i += 1;
                placeholder = Some(
                    args.get(i)
                        .cloned()
                        .unwrap_or_else(|| fail("missing value after --placeholder")),
                );
            }
            "--query" | "-q" => {
                i += 1;
                initial_query = args
                    .get(i)
                    .cloned()
                    .unwrap_or_else(|| fail("missing value after --query"));
            }
            "--multi" | "-m" => multi = true,
            "--allow-custom" => allow_custom = true,
            "--delimiter" | "-d" => {
                i += 1;
                delimiter = Some(
                    args.get(i)
                        .cloned()
                        .unwrap_or_else(|| fail("missing value after --delimiter")),
                );
            }
            "--session" | "-s" => {
                i += 1;
                session = Some(
                    args.get(i)
                        .cloned()
                        .unwrap_or_else(|| fail("missing value after --session")),
                );
            }
            "--timeout" | "-t" => {
                i += 1;
                timeout_secs = Some(
                    args.get(i)
                        .and_then(|s| s.parse::<u64>().ok())
                        .unwrap_or_else(|| fail("invalid integer for --timeout")),
                );
            }
            "--json" => as_json = true,
            "-" => raw_items.push("-".to_string()),
            other if !other.starts_with('-') => raw_items.push(other.to_string()),
            other => fail(format!("unknown flag `{other}` for `iskra pick`")),
        }
        i += 1;
    }

    let read_stdin = raw_items.is_empty() || (raw_items.len() == 1 && raw_items[0] == "-");
    if read_stdin {
        raw_items.clear();
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            match line {
                Ok(l) => {
                    let clean = l.trim_end_matches('\r');
                    if !clean.is_empty() {
                        raw_items.push(clean.to_string());
                    }
                }
                Err(e) => fail_code(2, format!("failed reading stdin: {e}")),
            }
        }
    }

    let options: Vec<WirePickOption> = raw_items
        .iter()
        .map(|raw| parse_pick_option(raw, delimiter.as_deref()))
        .collect();
    if options.is_empty() && !allow_custom {
        fail_code(
            2,
            "no options provided (pass items as arguments or pipe newline-delimited lines on stdin)",
        );
    }

    let prompt = WireUiPromptKind::Pick {
        title,
        placeholder,
        initial_query,
        options,
        allow_custom,
        multi,
    };
    match rpc_with_timeout(
        socket,
        ClientMsg::RequestUiPrompt {
            session: session.or_else(env_session),
            prompt,
        },
        timeout_secs.map(Duration::from_secs),
    ) {
        Ok(ServerMsg::UiPromptResponse { result, .. }) => {
            if as_json {
                println!("{}", json::ui_prompt_result(&result, false));
                match result {
                    WireUiPromptResult::Submitted { .. } => {}
                    WireUiPromptResult::Cancelled { .. } => std::process::exit(1),
                }
            } else {
                match result {
                    WireUiPromptResult::Submitted { values, .. } => {
                        for v in values {
                            println!("{v}");
                        }
                    }
                    WireUiPromptResult::Cancelled { .. } => std::process::exit(1),
                }
            }
        }
        Ok(ServerMsg::Error { message }) => fail_code(2, message),
        Ok(other) => fail_code(2, format!("unexpected reply: {other:?}")),
        Err((code, msg)) => fail_code(code, msg),
    }
}

fn main() {
    if iskra_version::requested() {
        println!("{}", iskra_version::line("iskra", PROTOCOL_VERSION));
        return;
    }

    let args: Vec<String> = std::env::args().skip(1).collect();
    let socket = default_socket_path();

    match args.first().map(String::as_str) {
        Some("ls") | Some("list-sessions") => {
            let as_json = args.iter().skip(1).any(|a| a == "--json");
            if !as_json {
                daemons::print_others_note(&socket);
            }
            match rpc(&socket, ClientMsg::ListSessions) {
                Ok(ServerMsg::Sessions(sessions)) => {
                    if as_json {
                        println!("{}", json::sessions(&sessions));
                    } else if sessions.is_empty() {
                        println!("No active sessions.");
                    } else {
                        for s in sessions {
                            let title = if s.title.is_empty() {
                                String::new()
                            } else {
                                format!("  \"{}\"", s.title)
                            };
                            println!(
                                "{}\t{}\t{} tab(s)\t{} pane(s)\t{}x{}\t{} client(s){title}",
                                s.id.0,
                                s.name,
                                s.tab_count,
                                s.pane_count,
                                s.cols,
                                s.rows,
                                s.attached_clients
                            );
                        }
                    }
                }
                Ok(ServerMsg::Error { message }) => fail(message),
                Ok(other) => fail(format!("unexpected reply: {other:?}")),
                Err(e) => fail(e),
            }
        }
        Some("layout") => {
            let mut as_json = false;
            let mut session = None;
            for a in args.iter().skip(1) {
                if a == "--json" {
                    as_json = true;
                } else if !a.starts_with('-') && session.is_none() {
                    session = Some(a.clone());
                }
            }
            let session = session.or_else(env_session);
            match rpc(&socket, ClientMsg::GetLayout { session }) {
                Ok(ServerMsg::LayoutUpdate(l)) => {
                    if as_json {
                        println!("{}", json::layout(&l));
                    } else {
                        let (total_cols, total_rows) = l.viewport.grid(l.viewport.bounds());
                        println!(
                            "session {} ({})  {}x{}  focused_pane={}",
                            l.session.0, l.session_name, total_cols, total_rows, l.focused_pane.0
                        );
                        for t in l.tabs {
                            let mark = if t.active { "*" } else { " " };
                            let ag = t
                                .agent
                                .as_ref()
                                .map(|a| format!("  [{}]", a.display_state()))
                                .unwrap_or_default();
                            println!(
                                "  tab {mark} [{}] id={} name=\"{}\" panes={}{ag}",
                                t.index, t.id.0, t.name, t.pane_count
                            );
                        }
                        for p in l.panes {
                            let kind = if p.floating { "floating" } else { "tiled" };
                            let foc = if p.focused { "*" } else { " " };
                            let proc_str = p
                                .process
                                .as_deref()
                                .map(|pr| format!(" proc={pr}"))
                                .unwrap_or_default();
                            let ag_str = p
                                .agent
                                .as_ref()
                                .map(|a| format!(" agent={}", a.display_state()))
                                .unwrap_or_default();
                            println!(
                                "  pane {foc} id={} {kind} {}x{} at {},{}px{proc_str}{ag_str} \"{}\"",
                                p.pane.0, p.cols, p.rows, p.area.x, p.area.y, p.title
                            );
                        }
                    }
                }
                Ok(ServerMsg::Error { message }) => fail(message),
                Ok(other) => fail(format!("unexpected reply: {other:?}")),
                Err(e) => fail(e),
            }
        }
        Some("attention") => {
            let as_json = args.iter().skip(1).any(|a| a == "--json");
            match rpc(&socket, ClientMsg::QueryAttention) {
                Ok(ServerMsg::AttentionQueue(items)) => {
                    if as_json {
                        println!("{}", json::attention(&items));
                    } else if items.is_empty() {
                        println!("No agents need attention.");
                    } else {
                        println!(
                            "{:<14} {:<18} {:<6} {:<18} {:<6} MESSAGE",
                            "SESSION", "TAB", "PANE", "STATUS", "FOR"
                        );
                        for it in &items {
                            let st = &it.status;
                            let state = match st.kind {
                                Some(k) => format!("{}({})", st.state.as_str(), k.as_str()),
                                None => st.display_state().to_string(),
                            };
                            let msg = match (st.title.as_deref(), st.message.as_str()) {
                                (Some(ti), m) if !ti.is_empty() && !m.is_empty() => {
                                    format!("{ti}: {m}")
                                }
                                (Some(ti), _) if !ti.is_empty() => ti.to_string(),
                                (_, m) => m.to_string(),
                            };
                            println!(
                                "{:<14} {:<18} {:<6} {:<18} {:<6} {}",
                                it.session_name,
                                format!("{}:{}", it.tab_slot, it.tab_name),
                                it.pane.0,
                                state,
                                format_age_ms(status_age_since(st)),
                                msg
                            );
                        }
                    }
                }
                Ok(ServerMsg::Error { message }) => fail(message),
                Ok(other) => fail(format!("unexpected reply: {other:?}")),
                Err(e) => fail(e),
            }
        }
        Some("status") => {
            let mut as_json = false;
            let mut filters: Vec<String> = Vec::new();
            for a in args.iter().skip(1) {
                if a == "--json" {
                    as_json = true;
                } else if !a.starts_with('-') {
                    filters.push(a.clone());
                }
            }
            if !as_json {
                daemons::print_others_note(&socket);
            }
            let overview = get_overview_or_fail(&socket);
            let filtered: Vec<SessionOverview> = if filters.is_empty() {
                overview
            } else {
                let mut target_panes = Vec::new();
                for f in &filters {
                    if let Ok(pids) = resolve_target_panes(&overview, f) {
                        target_panes.extend(pids);
                    }
                }
                overview
                    .into_iter()
                    .filter_map(|mut s| {
                        s.tabs.retain_mut(|t| {
                            t.panes.retain(|p| target_panes.contains(&p.id));
                            !t.panes.is_empty()
                        });
                        if let Some(ref fp) = s.floating
                            && !target_panes.contains(&fp.id)
                        {
                            s.floating = None;
                        }
                        if s.tabs.is_empty() && s.floating.is_none() {
                            None
                        } else {
                            Some(s)
                        }
                    })
                    .collect()
            };
            if as_json {
                println!("{}", json::overview(&filtered));
            } else if filtered.is_empty() {
                println!("No matching panes.");
            } else {
                println!(
                    "{:<14} {:<18} {:<6} {:<18} {:<12} {:<6} MESSAGE / CWD",
                    "SESSION", "TAB", "PANE", "STATUS", "PROCESS", "AGE"
                );
                let print_pane =
                    |sess_name: &str, tab_label: String, p: &iskra_proto::PaneOverview| {
                        let (st_str, age, msg) = match &p.agent {
                            Some(a) => {
                                let mut st = a.display_state().to_string();
                                if let Some(k) = a.kind {
                                    st.push('(');
                                    st.push_str(k.as_str());
                                    st.push(')');
                                }
                                if let Some(pct) = a.progress {
                                    st.push_str(&format!(" {pct}%"));
                                }
                                let text = match (a.title.as_deref(), a.message.as_str()) {
                                    (Some(ti), m) if !ti.is_empty() && !m.is_empty() => {
                                        format!("{ti}: {m}")
                                    }
                                    (Some(ti), _) if !ti.is_empty() => ti.to_string(),
                                    (_, m) if !m.is_empty() => m.to_string(),
                                    _ => p.cwd.as_deref().unwrap_or("").to_string(),
                                };
                                (st, format_age_ms(status_age_since(a)), text)
                            }
                            None => (
                                "idle".to_string(),
                                "-".to_string(),
                                p.cwd.as_deref().unwrap_or("").to_string(),
                            ),
                        };
                        let proc_str = p
                            .agent
                            .as_ref()
                            .and_then(|a| a.app.as_deref())
                            .or(p.process.as_deref())
                            .unwrap_or("-");
                        println!(
                            "{:<14} {:<18} {:<6} {:<18} {:<12} {:<6} {}",
                            sess_name, tab_label, p.id.0, st_str, proc_str, age, msg
                        );
                        if p.statuses.len() > 1 {
                            for sub in &p.statuses {
                                let mut sst = sub.state.as_str().to_string();
                                if let Some(k) = sub.kind {
                                    sst.push('(');
                                    sst.push_str(k.as_str());
                                    sst.push(')');
                                }
                                if let Some(pct) = sub.progress {
                                    sst.push_str(&format!(" {pct}%"));
                                }
                                let sub_id = sub.id.as_deref().unwrap_or("<root>");
                                let sub_text = match (sub.title.as_deref(), sub.message.as_str()) {
                                    (Some(ti), m) if !ti.is_empty() && !m.is_empty() => {
                                        format!("{ti}: {m}")
                                    }
                                    (Some(ti), _) if !ti.is_empty() => ti.to_string(),
                                    (_, m) => m.to_string(),
                                };
                                println!(
                                    "  └─ {:<35} {:<18} {:<12} {:<6} {}",
                                    sub_id,
                                    sst,
                                    sub.app.as_deref().unwrap_or("-"),
                                    format_age_ms(sub.state_since_ms),
                                    sub_text
                                );
                            }
                        }
                    };
                for s in &filtered {
                    for t in &s.tabs {
                        for p in &t.panes {
                            print_pane(&s.name, format!("{}:{}", t.index, t.name), p);
                        }
                    }
                    if let Some(ref fp) = s.floating {
                        print_pane(&s.name, "[popup]".to_string(), fp);
                    }
                }
            }
        }
        Some("set-status") => {
            let mut state_arg: Option<String> = None;
            let mut pane: Option<PaneId> = None;
            let mut record_id: Option<String> = None;
            let mut kind: Option<WireBlockedKind> = None;
            let mut progress: Option<u8> = None;
            let mut app: Option<String> = None;
            let mut title: Option<String> = None;
            let mut message = String::new();
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--pane" | "-p" => {
                        i += 1;
                        let raw = args
                            .get(i)
                            .unwrap_or_else(|| fail("missing value after --pane"));
                        pane = Some(
                            pane_option(&socket, raw)
                                .unwrap_or_else(|e| fail_code(e.code, e.message)),
                        );
                    }
                    "--id" => {
                        i += 1;
                        let val = args
                            .get(i)
                            .unwrap_or_else(|| fail("missing value after --id"));
                        record_id = Some(val.clone());
                    }
                    "--kind" | "-k" => {
                        i += 1;
                        let raw = args
                            .get(i)
                            .unwrap_or_else(|| fail("missing value after --kind"));
                        kind = Some(WireBlockedKind::parse(raw).unwrap_or_else(|| {
                            fail(format!(
                                "invalid blocked kind `{raw}` (expected permission|question|auth)"
                            ))
                        }));
                    }
                    "--progress" => {
                        i += 1;
                        let raw = args
                            .get(i)
                            .unwrap_or_else(|| fail("missing value after --progress"));
                        let pct: u8 = raw.parse().unwrap_or_else(|_| {
                            fail(format!(
                                "invalid progress `{raw}` (expected integer 0..=100)"
                            ))
                        });
                        if pct > 100 {
                            fail(format!("invalid progress `{pct}` (expected 0..=100)"));
                        }
                        progress = Some(pct);
                    }
                    "--app" | "-a" => {
                        i += 1;
                        let val = args
                            .get(i)
                            .unwrap_or_else(|| fail("missing value after --app"));
                        app = Some(val.clone());
                    }
                    "--title" | "-t" => {
                        i += 1;
                        let val = args
                            .get(i)
                            .unwrap_or_else(|| fail("missing value after --title"));
                        title = Some(val.clone());
                    }
                    "--message" | "-m" => {
                        i += 1;
                        let val = args
                            .get(i)
                            .unwrap_or_else(|| fail("missing value after --message"));
                        message = val.clone();
                    }
                    other if !other.starts_with('-') && state_arg.is_none() => {
                        state_arg = Some(other.to_string());
                    }
                    other => fail(format!("unknown argument `{other}` for `iskra set-status`")),
                }
                i += 1;
            }
            let state_str = state_arg.unwrap_or_else(|| {
                fail("usage: iskra set-status <working|blocked|waiting|done|error|idle|clear> [--pane ID] [--id PATH] [--kind permission|question|auth] [--progress 0..100] [--app A] [--title T] [--message M]")
            });
            let state = if state_str.eq_ignore_ascii_case("clear") {
                None
            } else {
                Some(WireAgentState::parse(&state_str).unwrap_or_else(|| {
                    fail(format!(
                        "invalid agent state `{state_str}` (expected working|blocked|waiting|done|error|idle|clear)"
                    ))
                }))
            };
            let pane = pane.or_else(env_pane).unwrap_or_else(|| {
                fail("no pane specified (pass --pane ID or run inside an iskra pane with $ISKRA_PANE)")
            });
            match rpc(
                &socket,
                ClientMsg::SetAgentStatus {
                    pane,
                    id: record_id,
                    state,
                    kind,
                    progress,
                    app,
                    title,
                    message,
                },
            ) {
                Ok(ServerMsg::Ok) => {}
                Ok(ServerMsg::Error { message }) => fail(message),
                Ok(other) => fail(format!("unexpected reply: {other:?}")),
                Err(e) => fail(e),
            }
        }
        Some("wait") => {
            let mut targets_raw: Vec<String> = Vec::new();
            let mut states = vec![
                WireAgentState::Done,
                WireAgentState::Waiting,
                WireAgentState::Error,
            ];
            let mut stalled = false;
            let mut any = false;
            let mut timeout_secs: Option<u64> = None;
            let mut screen_contains: Option<String> = None;
            let mut stable_ms: Option<u64> = None;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--screen-contains" => {
                        i += 1;
                        screen_contains = Some(
                            args.get(i)
                                .cloned()
                                .unwrap_or_else(|| fail("missing value after --screen-contains")),
                        );
                    }
                    "--stable" => {
                        i += 1;
                        stable_ms = Some(
                            args.get(i)
                                .and_then(|s| s.parse::<u64>().ok())
                                .unwrap_or_else(|| fail("invalid integer (ms) for --stable")),
                        );
                    }
                    "--status" | "-s" => {
                        i += 1;
                        let spec = args
                            .get(i)
                            .unwrap_or_else(|| fail("missing value after --status"));
                        let (parsed, with_stall) = parse_wait_states(spec, "--status");
                        states = parsed;
                        stalled |= with_stall;
                    }
                    "--stalled" => stalled = true,
                    "--any" => any = true,
                    "--timeout" | "-t" => {
                        i += 1;
                        timeout_secs = Some(
                            args.get(i)
                                .and_then(|s| s.parse::<u64>().ok())
                                .unwrap_or_else(|| fail("invalid integer for --timeout")),
                        );
                    }
                    other if !other.starts_with('-') => targets_raw.push(other.to_string()),
                    other => fail(format!("unknown flag `{other}` for `iskra wait`")),
                }
                i += 1;
            }
            if targets_raw.is_empty() {
                fail(
                    "usage: iskra wait <target...> [--status done|waiting|working|error|stalled] [--stalled] [--any] [--timeout SEC]\n       iskra wait <target> --screen-contains TEXT [--stable MS] [--timeout SEC]",
                );
            }
            if screen_contains.is_some() || stable_ms.is_some() {
                if targets_raw.len() > 1 {
                    fail("`iskra wait --screen-contains` / `--stable` accepts a single target");
                }
                let overview = get_overview_or_fail(&socket);
                let pane = resolve_single_pane(&overview, &targets_raw[0])
                    .unwrap_or_else(|(code, msg)| fail_code(code, msg));
                harness::wait_screen(
                    &socket,
                    pane,
                    harness::ScreenWait::new(screen_contains, stable_ms.map(Duration::from_millis)),
                    timeout_secs.map(Duration::from_secs),
                );
                return;
            }
            let overview = get_overview_or_fail(&socket);
            let mut targets = Vec::new();
            for raw in &targets_raw {
                match resolve_target_panes(&overview, raw) {
                    Ok(pids) => {
                        for p in pids {
                            if !targets.contains(&p) {
                                targets.push(p);
                            }
                        }
                    }
                    Err((code, msg)) => fail_code(code, msg),
                }
            }
            match rpc_with_timeout(
                &socket,
                ClientMsg::WaitForStatus {
                    targets,
                    states,
                    stalled,
                    any,
                    newer_than_ms: None,
                },
                timeout_secs.map(Duration::from_secs),
            ) {
                Ok(ServerMsg::WaitResult { matched, gone }) => {
                    for (pid, st) in &matched {
                        if st.message.is_empty() {
                            println!("pane={}\t{}", pid.0, st.display_state());
                        } else {
                            println!("pane={}\t{}\t{}", pid.0, st.display_state(), st.message);
                        }
                    }
                    if !gone.is_empty() && matched.is_empty() {
                        let ids: Vec<String> = gone.iter().map(|p| p.0.to_string()).collect();
                        fail_code(7, format!("agent_gone: pane(s) exited: {}", ids.join(",")));
                    }
                }
                Ok(ServerMsg::Error { message }) => fail(message),
                Ok(other) => fail(format!("unexpected reply: {other:?}")),
                Err((code, msg)) => fail_code(code, msg),
            }
        }
        Some("events") => {
            let mut as_json = false;
            let mut session: Option<String> = None;
            let mut filters: Vec<String> = Vec::new();
            let mut count: Option<usize> = None;
            let mut timeout_secs: Option<u64> = None;
            let mut list_types = false;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--json" => as_json = true,
                    "--list-types" => list_types = true,
                    "--session" | "-s" => {
                        i += 1;
                        session = Some(
                            args.get(i)
                                .cloned()
                                .unwrap_or_else(|| fail("missing value after --session")),
                        );
                    }
                    "--filter" | "-f" => {
                        i += 1;
                        let spec = args
                            .get(i)
                            .unwrap_or_else(|| fail("missing value after --filter"));
                        for tok in spec.split(',') {
                            let trimmed = tok.trim();
                            if !trimmed.is_empty() {
                                if WireEventKind::normalize_filter(trimmed).is_none() {
                                    fail(format!(
                                        "unknown event filter `{trimmed}` (run `iskra events --list-types` to see valid types)"
                                    ));
                                }
                                filters.push(trimmed.to_string());
                            }
                        }
                    }
                    "--count" | "-n" => {
                        i += 1;
                        count = Some(
                            args.get(i)
                                .and_then(|s| s.parse::<usize>().ok())
                                .unwrap_or_else(|| fail("invalid integer for --count")),
                        );
                    }
                    "--timeout" | "-t" => {
                        i += 1;
                        timeout_secs = Some(
                            args.get(i)
                                .and_then(|s| s.parse::<u64>().ok())
                                .unwrap_or_else(|| fail("invalid integer for --timeout")),
                        );
                    }
                    other => fail(format!("unknown flag `{other}` for `iskra events`")),
                }
                i += 1;
            }
            if list_types {
                if as_json {
                    println!(
                        "{}",
                        serde_json::json!({
                            "events": WireEventKind::ALL_NAMES,
                            "categories": WireEventKind::ALL_CATEGORIES,
                        })
                    );
                } else {
                    for name in WireEventKind::ALL_NAMES {
                        println!("{name}");
                    }
                }
                return;
            }
            let mut stream = connect_handshake(&socket).unwrap_or_else(|e| fail(e));
            write_frame_blocking(
                &mut stream,
                &ClientMsg::SubscribeEvents {
                    enabled: true,
                    session,
                    filters,
                },
            )
            .unwrap_or_else(|e| fail(e));
            match read_frame_blocking::<_, ServerMsg>(&mut stream).unwrap_or_else(|e| fail(e)) {
                Some(ServerMsg::Ok) => {}
                Some(ServerMsg::Error { message }) => fail(message),
                other => fail(format!("unexpected subscribe reply: {other:?}")),
            }
            if count == Some(0) {
                return;
            }
            let deadline = timeout_secs.map(|s| Instant::now() + Duration::from_secs(s));
            let stdout = std::io::stdout();
            let mut out = stdout.lock();
            let mut received = 0usize;
            loop {
                if let Some(dl) = deadline {
                    let now = Instant::now();
                    if now >= dl {
                        fail_code(124, "timeout");
                    }
                    let _ = stream.set_read_timeout(Some(dl.duration_since(now)));
                }
                match read_frame_blocking::<_, ServerMsg>(&mut stream) {
                    Ok(Some(ServerMsg::Event(ev))) => {
                        let line = if as_json {
                            json::event(&ev)
                        } else {
                            format_event_human(&ev)
                        };
                        if let Err(e) = writeln!(out, "{line}").and_then(|()| out.flush()) {
                            if e.kind() == std::io::ErrorKind::BrokenPipe {
                                break;
                            }
                            fail(e);
                        }
                        received += 1;
                        if count.is_some_and(|limit| received >= limit) {
                            break;
                        }
                    }
                    Ok(Some(ServerMsg::Error { message })) => fail(message),
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        fail_code(124, "timeout");
                    }
                    Err(e) => fail(e),
                }
            }
        }
        Some("inbox") => inbox::run_inbox(&socket, &args[1..]),
        Some("ask-human") => inbox::run_ask_human(&socket, &args[1..]),
        Some("mail") => inbox::run_mail(&socket, &args[1..]),
        Some("pane") => pane::run_pane(&socket, &args[1..]),
        Some("input") => run_ui_input(&socket, &args[1..]),
        Some("pick") => run_ui_pick(&socket, &args[1..]),
        Some("ui") => match args.get(1).map(String::as_str) {
            Some("input") => run_ui_input(&socket, &args[2..]),
            Some("pick") => run_ui_pick(&socket, &args[2..]),
            _ => fail("usage: iskra ui <input|pick> [options]"),
        },
        Some("new-tab") => {
            let mut session = None;
            let mut name = None;
            let mut cwd = None;
            let mut focus = true;
            let mut cmd: Option<Vec<String>> = None;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--session" | "-s" => {
                        i += 1;
                        session = Some(
                            args.get(i)
                                .cloned()
                                .unwrap_or_else(|| fail("missing value after -s/--session")),
                        );
                    }
                    "--name" => {
                        i += 1;
                        name = Some(
                            args.get(i)
                                .cloned()
                                .unwrap_or_else(|| fail("missing value after --name")),
                        );
                    }
                    "--cwd" => {
                        i += 1;
                        cwd = Some(
                            args.get(i)
                                .cloned()
                                .unwrap_or_else(|| fail("missing value after --cwd")),
                        );
                    }
                    "-b" | "--background" => focus = false,
                    "--" => {
                        cmd = Some(args[i + 1..].to_vec());
                        break;
                    }
                    other => fail(format!("unknown argument `{other}` for `iskra new-tab`")),
                }
                i += 1;
            }
            match rpc(
                &socket,
                ClientMsg::NewTab {
                    session: session.or_else(env_session),
                    name,
                    cwd,
                    command: cmd,
                    focus,
                },
            ) {
                Ok(ServerMsg::PaneCreated { tab, pane, .. }) => {
                    println!("tab={} pane={}", tab.0, pane.0);
                }
                Ok(ServerMsg::Error { message }) => fail(message),
                Ok(other) => fail(format!("unexpected reply: {other:?}")),
                Err(e) => fail(e),
            }
        }
        Some("select-tab") => {
            let mut session = None;
            let mut target = None;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--session" | "-s" => {
                        i += 1;
                        session = Some(
                            args.get(i)
                                .cloned()
                                .unwrap_or_else(|| fail("missing value after -s/--session")),
                        );
                    }
                    other if !other.starts_with('-') && target.is_none() => {
                        target = Some(other.to_string());
                    }
                    other => fail(format!("unknown argument `{other}` for `iskra select-tab`")),
                }
                i += 1;
            }
            let target = target.unwrap_or_else(|| fail("usage: iskra select-tab <slot|name>"));
            let sess = session.or_else(env_session);
            if let Ok(idx) = target.parse::<usize>() {
                match rpc(
                    &socket,
                    ClientMsg::SelectTab {
                        session: sess,
                        index: idx,
                        create_if_missing: false,
                    },
                ) {
                    Ok(ServerMsg::Ok) | Ok(ServerMsg::PaneCreated { .. }) => {}
                    Ok(ServerMsg::Error { message }) => fail(message),
                    Ok(other) => fail(format!("unexpected reply: {other:?}")),
                    Err(e) => fail(e),
                }
            } else {
                let overview = get_overview_or_fail(&socket);
                let found = overview.iter().find_map(|s| {
                    if let Some(ref rs) = sess
                        && s.name != *rs
                    {
                        return None;
                    }
                    s.tabs
                        .iter()
                        .find(|t| t.name == target)
                        .map(|t| (s.name.clone(), t.id))
                });
                let Some((sname, tid)) = found else {
                    fail(format!("tab `{target}` not found"));
                };
                match rpc(
                    &socket,
                    ClientMsg::SelectTabById {
                        session: Some(sname),
                        tab: tid,
                    },
                ) {
                    Ok(ServerMsg::Ok) => {}
                    Ok(ServerMsg::Error { message }) => fail(message),
                    Ok(other) => fail(format!("unexpected reply: {other:?}")),
                    Err(e) => fail(e),
                }
            }
        }
        Some("close-tab") => {
            let mut session = None;
            let mut target: Option<String> = None;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--session" | "-s" => {
                        i += 1;
                        session = Some(
                            args.get(i)
                                .cloned()
                                .unwrap_or_else(|| fail("missing value after -s/--session")),
                        );
                    }
                    other if !other.starts_with('-') && target.is_none() => {
                        target = Some(other.to_string());
                    }
                    other => fail(format!("unknown argument `{other}` for `iskra close-tab`")),
                }
                i += 1;
            }
            let sess = session.or_else(env_session);
            let tab = if let Some(ref t) = target {
                if let Ok(id) = t.parse::<u64>() {
                    Some(TabId(id))
                } else {
                    let overview = get_overview_or_fail(&socket);
                    let found = overview.iter().find_map(|s| {
                        if let Some(ref rs) = sess
                            && s.name != *rs
                        {
                            return None;
                        }
                        s.tabs.iter().find(|tab| tab.name == *t).map(|tab| tab.id)
                    });
                    Some(found.unwrap_or_else(|| fail(format!("tab `{t}` not found"))))
                }
            } else {
                None
            };
            match rpc(&socket, ClientMsg::CloseTab { session: sess, tab }) {
                Ok(ServerMsg::Ok) => {}
                Ok(ServerMsg::Error { message }) => fail(message),
                Ok(other) => fail(format!("unexpected reply: {other:?}")),
                Err(e) => fail(e),
            }
        }
        Some("move-tab") => {
            let mut new_slot: Option<usize> = None;
            let mut tab_id: Option<TabId> = None;
            let mut session = None;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--tab" => {
                        i += 1;
                        tab_id = Some(
                            args.get(i)
                                .and_then(|s| s.parse::<u64>().ok())
                                .map(TabId)
                                .unwrap_or_else(|| fail("invalid tab id after --tab")),
                        );
                    }
                    "--session" | "-s" => {
                        i += 1;
                        session = Some(
                            args.get(i)
                                .cloned()
                                .unwrap_or_else(|| fail("missing value after -s/--session")),
                        );
                    }
                    other if !other.starts_with('-') && new_slot.is_none() => {
                        new_slot = Some(
                            other
                                .parse::<usize>()
                                .unwrap_or_else(|_| fail(format!("invalid slot `{other}`"))),
                        );
                    }
                    other => fail(format!("unknown argument `{other}` for `iskra move-tab`")),
                }
                i += 1;
            }
            let new_slot =
                new_slot.unwrap_or_else(|| fail("usage: iskra move-tab <new_slot> [--tab ID]"));
            let sess = session.or_else(env_session);
            let tab = tab_id.unwrap_or_else(|| {
                match rpc(
                    &socket,
                    ClientMsg::GetLayout {
                        session: sess.clone(),
                    },
                ) {
                    Ok(ServerMsg::LayoutUpdate(l)) => l.active_tab,
                    Ok(ServerMsg::Error { message }) => fail(message),
                    Ok(other) => fail(format!("unexpected reply: {other:?}")),
                    Err(e) => fail(e),
                }
            });
            match rpc(
                &socket,
                ClientMsg::MoveTab {
                    session: sess,
                    tab,
                    new_slot,
                },
            ) {
                Ok(ServerMsg::Ok) => {}
                Ok(ServerMsg::Error { message }) => fail(message),
                Ok(other) => fail(format!("unexpected reply: {other:?}")),
                Err(e) => fail(e),
            }
        }
        Some("rename-tab") => {
            let name = args
                .get(1)
                .cloned()
                .unwrap_or_else(|| fail("usage: iskra rename-tab <name>"));
            let layout = match rpc(
                &socket,
                ClientMsg::GetLayout {
                    session: env_session(),
                },
            ) {
                Ok(ServerMsg::LayoutUpdate(l)) => l,
                Ok(ServerMsg::Error { message }) => fail(message),
                Ok(other) => fail(format!("unexpected reply: {other:?}")),
                Err(e) => fail(e),
            };
            match rpc(
                &socket,
                ClientMsg::RenameTab {
                    tab: layout.active_tab,
                    name,
                },
            ) {
                Ok(ServerMsg::Ok) => {}
                Ok(ServerMsg::Error { message }) => fail(message),
                Ok(other) => fail(format!("unexpected reply: {other:?}")),
                Err(e) => fail(e),
            }
        }
        Some("zoom") => match rpc(
            &socket,
            ClientMsg::ToggleZoom {
                session: env_session(),
            },
        ) {
            Ok(ServerMsg::Ok) => {}
            Ok(ServerMsg::Error { message }) => fail(message),
            Ok(other) => fail(format!("unexpected reply: {other:?}")),
            Err(e) => fail(e),
        },
        Some("split") => {
            let mut axis = SplitAxis::Horizontal;
            let mut ratio = 0.5f32;
            let mut cwd = None;
            let mut session = None;
            let mut pane = None;
            let mut focus = true;
            let mut cmd: Option<Vec<String>> = None;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "-h" | "--horizontal" => axis = SplitAxis::Horizontal,
                    "-v" | "--vertical" => axis = SplitAxis::Vertical,
                    "--ratio" => {
                        i += 1;
                        ratio = args
                            .get(i)
                            .and_then(|s| s.parse::<f32>().ok())
                            .filter(|r| r.is_finite())
                            .unwrap_or_else(|| fail("invalid ratio after --ratio"));
                    }
                    "--session" | "-s" => {
                        i += 1;
                        session = Some(
                            args.get(i)
                                .cloned()
                                .unwrap_or_else(|| fail("missing value after -s/--session")),
                        );
                    }
                    "--pane" | "-p" => {
                        i += 1;
                        let raw = args
                            .get(i)
                            .unwrap_or_else(|| fail("missing value after -p/--pane"));
                        pane = Some(
                            pane_option(&socket, raw)
                                .unwrap_or_else(|e| fail_code(e.code, e.message)),
                        );
                    }
                    "--cwd" => {
                        i += 1;
                        cwd = Some(
                            args.get(i)
                                .cloned()
                                .unwrap_or_else(|| fail("missing value after --cwd")),
                        );
                    }
                    "-b" | "--background" => focus = false,
                    "--" => {
                        cmd = Some(args[i + 1..].to_vec());
                        break;
                    }
                    other => fail(format!("unknown argument `{other}` for `iskra split`")),
                }
                i += 1;
            }
            match rpc(
                &socket,
                ClientMsg::SplitPane {
                    session: session.or_else(env_session),
                    pane: pane.or_else(env_pane),
                    axis,
                    ratio,
                    cwd,
                    command: cmd,
                    focus,
                },
            ) {
                Ok(ServerMsg::PaneCreated { pane, .. }) => println!("{}", pane.0),
                Ok(ServerMsg::Error { message }) => fail(message),
                Ok(other) => fail(format!("unexpected reply: {other:?}")),
                Err(e) => fail(e),
            }
        }
        Some("swap") => {
            let target = args
                .get(1)
                .unwrap_or_else(|| fail("usage: iskra swap <left|right|up|down|pane_id>"));
            let other = pane_arg(&socket, target).unwrap_or_else(|e| fail_code(e.code, e.message));
            let msg = if let Some(other) = other {
                let source = env_pane().unwrap_or_else(|| {
                    match rpc(
                        &socket,
                        ClientMsg::GetLayout {
                            session: env_session(),
                        },
                    ) {
                        Ok(ServerMsg::LayoutUpdate(l)) => l.focused_pane,
                        Ok(ServerMsg::Error { message }) => fail(message),
                        Ok(other) => fail(format!("unexpected reply: {other:?}")),
                        Err(e) => fail(e),
                    }
                });
                ClientMsg::SwapPanes {
                    a: source,
                    b: other,
                }
            } else {
                ClientMsg::SwapPane {
                    session: env_session(),
                    pane: env_pane(),
                    dir: parse_direction(target).unwrap_or_else(|e| fail(e)),
                }
            };
            match rpc(&socket, msg) {
                Ok(ServerMsg::Ok) => {}
                Ok(ServerMsg::Error { message }) => fail(message),
                Ok(other) => fail(format!("unexpected reply: {other:?}")),
                Err(e) => fail(e),
            }
        }
        Some("equalize") => {
            match rpc(
                &socket,
                ClientMsg::EqualizePanes {
                    session: env_session(),
                    tab: None,
                },
            ) {
                Ok(ServerMsg::Ok) => {}
                Ok(ServerMsg::Error { message }) => fail(message),
                Ok(other) => fail(format!("unexpected reply: {other:?}")),
                Err(e) => fail(e),
            }
        }
        Some("focus") => {
            let target = args
                .get(1)
                .unwrap_or_else(|| fail("usage: iskra focus <left|right|up|down|pane_id>"));
            let pane = pane_arg(&socket, target).unwrap_or_else(|e| fail_code(e.code, e.message));
            if let Some(pane) = pane {
                match rpc(&socket, ClientMsg::FocusPane { pane }) {
                    Ok(ServerMsg::FocusMoved { moved, pane, .. }) => {
                        println!("moved={moved} pane={}", pane.0);
                    }
                    Ok(ServerMsg::Error { message }) => fail(message),
                    Ok(other) => fail(format!("unexpected reply: {other:?}")),
                    Err(e) => fail(e),
                }
            } else {
                let dir = parse_direction(target).unwrap_or_else(|e| fail(e));
                match rpc(
                    &socket,
                    ClientMsg::FocusDirection {
                        session: env_session(),
                        dir,
                        passthrough: None,
                    },
                ) {
                    Ok(ServerMsg::FocusMoved { moved, pane, .. }) => {
                        println!("moved={moved} pane={}", pane.0);
                        if !moved {
                            std::process::exit(1);
                        }
                    }
                    Ok(ServerMsg::Error { message }) => fail(message),
                    Ok(other) => fail(format!("unexpected reply: {other:?}")),
                    Err(e) => fail(e),
                }
            }
        }
        Some("resize") => {
            let dir_str = args
                .get(1)
                .unwrap_or_else(|| fail("usage: iskra resize <left|right|up|down> [delta]"));
            let dir = parse_direction(dir_str).unwrap_or_else(|e| fail(e));
            let delta = match args.get(2) {
                Some(raw) => raw
                    .parse::<f32>()
                    .ok()
                    .filter(|v| v.is_finite())
                    .unwrap_or_else(|| {
                        fail(format!(
                            "invalid resize delta `{raw}` (expected a finite number)"
                        ))
                    }),
                None => 0.05,
            };
            match rpc(
                &socket,
                ClientMsg::ResizePane {
                    session: env_session(),
                    pane: env_pane(),
                    dir,
                    delta,
                    passthrough: None,
                },
            ) {
                Ok(ServerMsg::Ok) => {}
                Ok(ServerMsg::Error { message }) => fail(message),
                Ok(other) => fail(format!("unexpected reply: {other:?}")),
                Err(e) => fail(e),
            }
        }
        Some("close-pane") => {
            if args.len() > 2 {
                fail(format!(
                    "unexpected argument `{}` for `iskra close-pane`",
                    args[2]
                ));
            }
            let pane = match args.get(1) {
                Some(raw) => {
                    Some(pane_option(&socket, raw).unwrap_or_else(|e| fail_code(e.code, e.message)))
                }
                None => env_pane(),
            };
            match rpc(
                &socket,
                ClientMsg::ClosePane {
                    session: env_session(),
                    pane,
                },
            ) {
                Ok(ServerMsg::Ok) => {}
                Ok(ServerMsg::Error { message }) => fail(message),
                Ok(other) => fail(format!("unexpected reply: {other:?}")),
                Err(e) => fail(e),
            }
        }
        Some("popup") => {
            let mut width_pct = 85u8;
            let mut height_pct = 80u8;
            let mut cwd = None;
            let mut cmd: Option<Vec<String>> = None;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--width" => {
                        i += 1;
                        width_pct = args
                            .get(i)
                            .and_then(|s| s.parse::<u8>().ok())
                            .unwrap_or_else(|| fail("invalid percentage after --width"));
                    }
                    "--height" => {
                        i += 1;
                        height_pct = args
                            .get(i)
                            .and_then(|s| s.parse::<u8>().ok())
                            .unwrap_or_else(|| fail("invalid percentage after --height"));
                    }
                    "--cwd" => {
                        i += 1;
                        cwd = Some(
                            args.get(i)
                                .cloned()
                                .unwrap_or_else(|| fail("missing value after --cwd")),
                        );
                    }
                    "--" => {
                        cmd = Some(args[i + 1..].to_vec());
                        break;
                    }
                    other => fail(format!("unknown argument `{other}` for `iskra popup`")),
                }
                i += 1;
            }
            match rpc(
                &socket,
                ClientMsg::OpenPopup {
                    session: env_session(),
                    width_pct,
                    height_pct,
                    cwd,
                    command: cmd,
                },
            ) {
                Ok(ServerMsg::PaneCreated { pane, .. }) => println!("{}", pane.0),
                Ok(ServerMsg::Error { message }) => fail(message),
                Ok(other) => fail(format!("unexpected reply: {other:?}")),
                Err(e) => fail(e),
            }
        }
        Some("close-popup") => match rpc(
            &socket,
            ClientMsg::ClosePopup {
                session: env_session(),
            },
        ) {
            Ok(ServerMsg::Ok) => {}
            Ok(ServerMsg::Error { message }) => fail(message),
            Ok(other) => fail(format!("unexpected reply: {other:?}")),
            Err(e) => fail(e),
        },
        Some("send") => {
            let mut target: Option<String> = None;
            let mut text: Option<String> = None;
            let mut append_enter = false;
            let mut force = false;
            let mut explicit_bracketed = false;
            let mut require_agent = false;
            let mut wait_after = false;
            let mut until_states = vec![
                WireAgentState::Done,
                WireAgentState::Waiting,
                WireAgentState::Error,
            ];
            let mut until_stalled = false;
            let mut timeout_secs: Option<u64> = None;
            let mut from_last_output: Option<String> = None;
            let mut from_last_turn = false;
            let mut positional_only = false;

            let mut i = 1;
            while i < args.len() {
                if positional_only {
                    let arg = &args[i];
                    if target.is_none() {
                        target = Some(arg.clone());
                    } else if text.is_none() {
                        text = Some(arg.clone());
                    } else {
                        fail(format!("unexpected argument `{arg}` for `iskra send`"));
                    }
                    i += 1;
                    continue;
                }
                match args[i].as_str() {
                    "--" => positional_only = true,
                    flag @ ("--from-last-output" | "--from-last-turn") => {
                        i += 1;
                        if from_last_output.is_some() {
                            fail("--from-last-output and --from-last-turn are exclusive");
                        }
                        from_last_turn = flag == "--from-last-turn";
                        from_last_output =
                            Some(args.get(i).cloned().unwrap_or_else(|| {
                                fail(format!("missing source pane after {flag}"))
                            }));
                    }
                    "-f" | "--file" => {
                        i += 1;
                        let path = args
                            .get(i)
                            .unwrap_or_else(|| fail("missing file path after -f/--file"));
                        text = Some(
                            std::fs::read_to_string(path)
                                .unwrap_or_else(|e| fail(format!("failed to read {path}: {e}"))),
                        );
                    }
                    "--bracketed" | "--paste" => explicit_bracketed = true,
                    "--enter" => append_enter = true,
                    "--force" => force = true,
                    "--require-agent" => require_agent = true,
                    "--wait" => wait_after = true,
                    "--until" => {
                        i += 1;
                        let spec = args
                            .get(i)
                            .unwrap_or_else(|| fail("missing state after --until"));
                        (until_states, until_stalled) = parse_wait_states(spec, "--until");
                    }
                    "--timeout" | "-t" => {
                        i += 1;
                        timeout_secs = Some(
                            args.get(i)
                                .and_then(|s| s.parse::<u64>().ok())
                                .unwrap_or_else(|| fail("invalid integer for --timeout")),
                        );
                    }
                    other if !other.starts_with('-') => {
                        if target.is_none() {
                            target = Some(other.to_string());
                        } else if text.is_none() {
                            text = Some(other.to_string());
                        } else {
                            fail(format!("unexpected argument `{other}` for `iskra send`"));
                        }
                    }
                    other => fail(format!("unknown flag `{other}` for `iskra send`")),
                }
                i += 1;
            }
            const SEND_USAGE: &str = "usage: iskra send <target> [<text> | -f FILE | --from-last-output PANE | --from-last-turn PANE] [--bracketed] [--enter] [--require-agent] [--force] [--wait]";
            let target = target.unwrap_or_else(|| fail(SEND_USAGE));
            if from_last_output.is_some() && text.is_some() {
                fail("--from-last-output / --from-last-turn can't be combined with text or -f");
            }
            let overview = get_overview_or_fail(&socket);
            let pane = resolve_single_pane(&overview, &target)
                .unwrap_or_else(|(code, msg)| fail_code(code, msg));
            let last_report_ms = overview
                .iter()
                .flat_map(|s| s.tabs.iter().flat_map(|t| &t.panes).chain(&s.floating))
                .find(|p| p.id == pane)
                .and_then(|p| p.agent.as_ref())
                .map_or(0, |st| st.updated_at_ms);
            let bracketed = from_last_output.is_some() || explicit_bracketed;
            let mut payload = match from_last_output.as_deref() {
                Some(src) => last_output_payload(&socket, &overview, src, pane, from_last_turn),
                None => {
                    let raw = text.unwrap_or_else(|| fail(SEND_USAGE));
                    if explicit_bracketed {
                        iskra_config::agents::sanitize_paste_text(&raw)
                    } else {
                        raw
                    }
                }
            };
            if append_enter && !bracketed {
                payload = with_return(payload);
            }
            let send_once = |text: String, bracketed: bool, require_bracketed: bool| match rpc(
                &socket,
                ClientMsg::SendText {
                    pane,
                    text,
                    refuse_if_waiting: !force,
                    bracketed,
                    require_bracketed,
                    require_agent,
                },
            ) {
                Ok(ServerMsg::Ok) => {}
                Ok(ServerMsg::SendRefused { reason, .. }) => {
                    let detail = if reason == "bracketed_paste_disabled" {
                        format!(
                            "{reason}: pane {} does not have bracketed paste (DEC 2004) enabled (pass --force to override)",
                            pane.0
                        )
                    } else if reason == "no_agent" {
                        format!("{reason}: no agent runs in pane {}", pane.0)
                    } else {
                        format!(
                            "{reason}: pane {} is waiting for input (pass --force to override)",
                            pane.0
                        )
                    };
                    fail_code(3, detail);
                }
                Ok(ServerMsg::Error { message }) => fail(message),
                Ok(other) => fail(format!("unexpected reply: {other:?}")),
                Err(e) => fail(e),
            };
            send_once(payload, bracketed, bracketed && !force);
            // Submit a bracketed paste with a separate unbracketed Return so bracketed-paste-aware
            // TUIs treat it as Enter rather than pasting a literal CR.
            if bracketed && append_enter {
                send_once("\r".to_string(), false, false);
            }
            if wait_after {
                match rpc_with_timeout(
                    &socket,
                    ClientMsg::WaitForStatus {
                        targets: vec![pane],
                        states: until_states,
                        stalled: until_stalled,
                        any: false,
                        // The state it was in before the text was sent is not the answer to it.
                        newer_than_ms: Some(last_report_ms),
                    },
                    timeout_secs.map(Duration::from_secs),
                ) {
                    Ok(ServerMsg::WaitResult { matched, gone }) => {
                        for (pid, st) in &matched {
                            println!("pane={}\t{}", pid.0, st.display_state());
                        }
                        if !gone.is_empty() && matched.is_empty() {
                            fail_code(7, format!("agent_gone: pane {} exited", pane.0));
                        }
                    }
                    Ok(ServerMsg::Error { message }) => fail(message),
                    Ok(other) => fail(format!("unexpected reply: {other:?}")),
                    Err((code, msg)) => fail_code(code, msg),
                }
            }
        }
        Some("new-session") => harness::run_new_session(&socket, &args[1..]),
        Some("resize-session") => harness::run_resize_session(&socket, &args[1..]),
        Some("send-keys") => {
            let target = args
                .get(1)
                .cloned()
                .unwrap_or_else(|| fail("usage: iskra send-keys <target> <key>..."));
            if args.len() < 3 {
                fail("usage: iskra send-keys <target> <key>...");
            }
            let overview = get_overview_or_fail(&socket);
            let pane = resolve_single_pane(&overview, &target)
                .unwrap_or_else(|(code, msg)| fail_code(code, msg));
            let mut raw = Vec::new();
            for tok in &args[2..] {
                raw.extend_from_slice(&encode_named_key(tok));
            }
            let text = String::from_utf8_lossy(&raw).into_owned();
            match rpc(
                &socket,
                ClientMsg::SendText {
                    pane,
                    text,
                    refuse_if_waiting: false,
                    bracketed: false,
                    require_bracketed: false,
                    require_agent: false,
                },
            ) {
                Ok(ServerMsg::Ok) => {}
                Ok(ServerMsg::Error { message }) => fail(message),
                Ok(other) => fail(format!("unexpected reply: {other:?}")),
                Err(e) => fail(e),
            }
        }
        Some("capture") => {
            let mut target: Option<String> = None;
            let mut lines: Option<usize> = None;
            let mut last_output = false;
            let mut last_turn = false;
            let mut as_json = false;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "-n" | "--lines" => {
                        i += 1;
                        lines = Some(
                            args.get(i)
                                .and_then(|s| s.parse::<usize>().ok())
                                .unwrap_or_else(|| fail("invalid integer for -n/--lines")),
                        );
                    }
                    "--last-output" => {
                        last_output = true;
                    }
                    "--last-turn" => last_turn = true,
                    "--json" => as_json = true,
                    other if !other.starts_with('-') && target.is_none() => {
                        target = Some(other.to_string());
                    }
                    other => fail(format!("unknown flag `{other}` for `iskra capture`")),
                }
                i += 1;
            }
            const CAPTURE_USAGE: &str =
                "usage: iskra capture <target> [-n LINES | --last-output | --last-turn [--json]]";
            let target = target.unwrap_or_else(|| fail(CAPTURE_USAGE));
            if (last_output && last_turn) || (as_json && !last_turn) {
                fail(CAPTURE_USAGE);
            }
            let overview = get_overview_or_fail(&socket);
            let pane = resolve_single_pane(&overview, &target)
                .unwrap_or_else(|(code, msg)| fail_code(code, msg));
            if last_turn {
                let (text, meta) = last_block(&socket, pane, true);
                if as_json {
                    println!("{}", json::turn(pane, meta.as_ref(), &text));
                } else {
                    // Byte-for-byte: the reply as the agent reported it.
                    print!("{text}");
                    if !text.ends_with('\n') {
                        println!();
                    }
                }
            } else if last_output {
                let (text, _) = last_block(&socket, pane, false);
                println!("{text}");
            } else {
                match rpc(&socket, ClientMsg::CapturePane { pane, lines }) {
                    Ok(ServerMsg::CapturedText { text, .. }) => println!("{text}"),
                    Ok(ServerMsg::Error { message }) => fail(message),
                    Ok(other) => fail(format!("unexpected reply: {other:?}")),
                    Err(e) => fail(e),
                }
            }
        }
        Some("layout-apply") => {
            let mut layout_name: Option<String> = None;
            let mut session = None;
            let mut tab_name = None;
            let mut cwd = None;
            let mut agent = None;
            let mut prompt = None;
            let mut focus = true;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--session" | "-s" => {
                        i += 1;
                        session = Some(
                            args.get(i)
                                .cloned()
                                .unwrap_or_else(|| fail("missing value after -s/--session")),
                        );
                    }
                    "--name" => {
                        i += 1;
                        tab_name = Some(
                            args.get(i)
                                .cloned()
                                .unwrap_or_else(|| fail("missing value after --name")),
                        );
                    }
                    "--cwd" => {
                        i += 1;
                        cwd = Some(
                            args.get(i)
                                .cloned()
                                .unwrap_or_else(|| fail("missing value after --cwd")),
                        );
                    }
                    "--agent" | "-a" => {
                        i += 1;
                        agent = Some(
                            args.get(i)
                                .cloned()
                                .unwrap_or_else(|| fail("missing value after -a/--agent")),
                        );
                    }
                    "-p" | "--prompt" => {
                        i += 1;
                        prompt = Some(
                            args.get(i)
                                .cloned()
                                .unwrap_or_else(|| fail("missing text after -p/--prompt")),
                        );
                    }
                    "-b" | "--background" => focus = false,
                    "--" => {
                        i += 1;
                        if i < args.len() && layout_name.is_none() {
                            layout_name = Some(args[i].clone());
                            i += 1;
                        }
                        if i < args.len() {
                            fail(format!(
                                "unexpected argument `{}` for `iskra layout-apply`",
                                args[i]
                            ));
                        }
                        break;
                    }
                    other if !other.starts_with('-') && layout_name.is_none() => {
                        layout_name = Some(other.to_string());
                    }
                    other => fail(format!("unknown flag `{other}` for `iskra layout-apply`")),
                }
                i += 1;
            }
            let layout_name =
                layout_name.unwrap_or_else(|| fail("usage: iskra layout-apply <name> [options]"));
            let cur_dir = cwd.unwrap_or_else(|| {
                std::env::current_dir()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| ".".to_string())
            });
            let (mut cfg, _) = load_user_config().unwrap_or_else(|e| fail(e));
            cfg.apply_project_override_trusted(&PathBuf::from(&cur_dir).join(".iskra.toml"))
                .unwrap_or_else(|e| fail(e));
            let layout = cfg.layouts.get(&layout_name).cloned().unwrap_or_else(|| {
                fail(format!(
                    "layout `{layout_name}` not found in config or .iskra.toml"
                ))
            });
            let eff_agent = agent.unwrap_or_else(|| cfg.worktree.default_agent.clone());
            let tname = tab_name.unwrap_or_else(|| layout_name.clone());
            match spawn_layout_tab(
                &socket,
                session.or_else(env_session).as_deref(),
                &tname,
                &cur_dir,
                &layout,
                &AgentLaunch::Fresh {
                    agent: &eff_agent,
                    prompt: prompt.as_deref(),
                },
                focus,
            ) {
                Ok((tab, pane)) => println!("tab={} pane={}", tab.0, pane.0),
                Err(e) => fail(e),
            }
        }
        Some("set-turn") => {
            if let Err(e) = turn::run_set_turn(&socket, &args[1..]) {
                fail_code(e.code, e.message);
            }
        }
        Some("turns") => {
            if let Err(e) = turn::run_turns(&socket, &args[1..]) {
                fail_code(e.code, e.message);
            }
        }
        Some("editor") => {
            if let Err(e) = editor::run_editor(&socket, &args[1..]) {
                fail_code(e.code, e.message);
            }
        }
        Some("set-agent-session") => {
            if let Err(e) = agent::run_set_agent_session(&socket, &args[1..]) {
                fail_code(e.code, e.message);
            }
        }
        Some("fork") => {
            if let Err(e) = agent::run_fork(&socket, &args[1..]) {
                fail_code(e.code, e.message);
            }
        }
        Some("review") => {
            if let Err(e) = agent::run_review(&socket, &args[1..]) {
                fail_code(e.code, e.message);
            }
        }
        Some("handoff") => {
            if let Err(e) = handoff::run_handoff(&socket, &args[1..]) {
                fail_code(e.code, e.message);
            }
        }
        Some("wt") | Some("worktree") => {
            if let Err(e) = wt::run_wt(&socket, &args[1..]) {
                fail_code(e.code, e.message);
            }
        }
        Some("skill") => skill::run(&args[1..]).unwrap_or_else(|e| fail(e)),
        Some("do") => lua_do::run(&socket, &args[1..]).unwrap_or_else(|e| fail(e)),
        Some("open") => open::run(&socket, &args[1..]),
        Some("projects") => projects::run(&socket, &args[1..]).unwrap_or_else(|e| fail(e)),
        Some("set-session-cwd") => {
            const SET_CWD_USAGE: &str =
                "usage: iskra set-session-cwd [dir] [--session S] [--clear]";
            let mut session = env_session();
            let mut clear = false;
            let mut dir_arg: Option<String> = None;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "-h" | "--help" => {
                        println!("{SET_CWD_USAGE}");
                        return;
                    }
                    "--session" | "-s" => {
                        session = Some(
                            args.get(i + 1)
                                .cloned()
                                .unwrap_or_else(|| fail("missing value for --session")),
                        );
                        i += 2;
                    }
                    "--clear" => {
                        clear = true;
                        i += 1;
                    }
                    other if !other.starts_with('-') && dir_arg.is_none() => {
                        dir_arg = Some(other.to_string());
                        i += 1;
                    }
                    other => fail(format!("unknown argument `{other}`\n{SET_CWD_USAGE}")),
                }
            }
            let cwd = if clear {
                iskra_proto::WireSessionCwd::Clear
            } else if let Some(d) = dir_arg {
                let expanded = iskra_config::agents::expand_path(&d, &|k| std::env::var(k).ok())
                    .unwrap_or_else(|e| fail(e));
                let p = PathBuf::from(&expanded);
                let raw = if p.is_absolute() {
                    p
                } else {
                    std::env::current_dir()
                        .unwrap_or_else(|e| fail(format!("cannot determine cwd: {e}")))
                        .join(p)
                };
                let abs = std::fs::canonicalize(&raw).unwrap_or(raw);
                iskra_proto::WireSessionCwd::Set(abs.to_string_lossy().into_owned())
            } else if let Some(pane) = env_pane() {
                iskra_proto::WireSessionCwd::FromPane(Some(pane))
            } else {
                let raw = std::env::current_dir()
                    .unwrap_or_else(|e| fail(format!("cannot determine cwd: {e}")));
                let abs = std::fs::canonicalize(&raw).unwrap_or(raw);
                iskra_proto::WireSessionCwd::Set(abs.to_string_lossy().into_owned())
            };
            match rpc(&socket, ClientMsg::SetSessionCwd { session, cwd }) {
                Ok(ServerMsg::Ok) => {}
                Ok(ServerMsg::Error { message }) => fail(message),
                Ok(other) => fail(format!("unexpected response: {other:?}")),
                Err(e) => fail(e),
            }
        }
        Some("theme") => {
            const THEME_USAGE: &str = "usage: iskra theme (<name>|reset|list) [--session S] | iskra theme import <file> [--name N] [--force]";
            let mut target: Option<&str> = None;
            let mut session: Option<String> = None;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "-h" | "--help" => {
                        println!("{THEME_USAGE}");
                        return;
                    }
                    "--session" | "-s" => {
                        session = Some(
                            args.get(i + 1)
                                .cloned()
                                .unwrap_or_else(|| fail("missing value for --session")),
                        );
                        i += 2;
                    }
                    "import" if target.is_none() => {
                        import_theme(&args[i + 1..]);
                        return;
                    }
                    other if target.is_none() => {
                        target = Some(other);
                        i += 1;
                    }
                    other => fail(format!(
                        "unexpected argument `{other}` for `iskra theme`\n{THEME_USAGE}"
                    )),
                }
            }
            let target = match target {
                Some(t) => t,
                None if session.is_some() => {
                    fail(format!("missing theme name (or `reset`)\n{THEME_USAGE}"))
                }
                None => "list",
            };
            if target == "list" || target == "--list" {
                print_themes();
            } else if target == "reset" {
                match rpc(
                    &socket,
                    ClientMsg::SetTheme {
                        session: session.clone(),
                        theme: None,
                    },
                ) {
                    Ok(ServerMsg::Ok) => {
                        if let Some(s) = session {
                            println!("theme=default session={s}");
                        } else {
                            println!("theme=default");
                        }
                    }
                    Ok(ServerMsg::Error { message }) => fail(message),
                    Ok(other) => fail(format!("unexpected reply: {other:?}")),
                    Err(e) => fail(e),
                }
            } else {
                let palette = resolve_theme(target).unwrap_or_else(|e| fail(e));
                let wire = WireTheme {
                    foreground: palette.foreground,
                    background: palette.background,
                    cursor: palette.cursor,
                    ansi_16: palette.ansi_16,
                };
                match rpc(
                    &socket,
                    ClientMsg::SetTheme {
                        session: session.clone(),
                        theme: Some(wire),
                    },
                ) {
                    Ok(ServerMsg::Ok) => {
                        if let Some(s) = session {
                            println!("theme={} session={s}", palette.name);
                        } else {
                            println!("theme={}", palette.name);
                        }
                    }
                    Ok(ServerMsg::Error { message }) => fail(message),
                    Ok(other) => fail(format!("unexpected reply: {other:?}")),
                    Err(e) => fail(e),
                }
            }
        }
        Some("trust") => {
            let target = resolve_project_config_arg(args.get(1).map(String::as_str));
            match iskra_config::project_trust::trust_project_config(&target) {
                Ok(canon) => println!("trusted {}", canon.display()),
                Err(e) => fail(e),
            }
        }
        Some("untrust") => {
            let target = resolve_project_config_arg(args.get(1).map(String::as_str));
            match iskra_config::project_trust::untrust_project_config(&target) {
                Ok(true) => println!("untrusted {}", target.display()),
                Ok(false) => println!("not trusted: {}", target.display()),
                Err(e) => fail(e),
            }
        }
        Some("reload-config") => {
            let path = default_config_path();
            // The daemon reads a config.toml itself; a config.lua is evaluated here and its
            // settings sent, with the GUIs told to reload theirs (ADR-0022).
            let msg = if ConfigFormat::of(&path) == ConfigFormat::Lua {
                let loaded = iskra_lua::load_config_file(&path)
                    .unwrap_or_else(|e| fail(format!("{}: {}", path.display(), e.message)));
                for w in &loaded.warnings {
                    eprintln!("warning: {w}");
                }
                ClientMsg::ApplyServerConfig {
                    config: loaded.config.server_settings().to_wire(),
                    announce: true,
                }
            } else {
                ClientMsg::ReloadConfig
            };
            match rpc(&socket, msg) {
                Ok(ServerMsg::Ok) => println!("config reloaded"),
                Ok(ServerMsg::Error { message }) => fail(message),
                Ok(other) => fail(format!("unexpected reply: {other:?}")),
                Err(e) => fail(e),
            }
        }
        Some("config") => match args.get(1).map(String::as_str) {
            Some("path") => {
                println!("{}", default_config_path().display());
            }
            Some("themes") => {
                print_themes();
            }
            Some("init") => {
                let flags = &args[2..];
                let force = flags.iter().any(|a| a == "--force" || a == "-f");
                let lua = flags.iter().any(|a| a == "--lua");
                let path = config_init_path(lua).unwrap_or_else(|e| fail(e));
                if path.exists() && !force {
                    fail(format!(
                        "{} already exists (pass --force to overwrite)",
                        path.display()
                    ));
                }
                if let Some(parent) = path.parent()
                    && let Err(e) = std::fs::create_dir_all(parent)
                {
                    fail(format!("failed to create {}: {e}", parent.display()));
                }
                let contents = match ConfigFormat::of(&path) {
                    ConfigFormat::Lua => iskra_lua::default_config_lua().to_string(),
                    ConfigFormat::Toml => default_config_toml(),
                };
                if let Err(e) = std::fs::write(&path, contents) {
                    fail(format!("failed to write {}: {e}", path.display()));
                }
                println!("wrote {}", path.display());
                let is_default_name = path
                    .file_name()
                    .is_some_and(|n| n == "config.lua" || n == "config.toml");
                if is_default_name && std::env::var("ISKRA_CONFIG").map_or(true, |v| v.is_empty()) {
                    let lua_path = path.with_file_name("config.lua");
                    if let Some(warning) = shadowed_config_warning(&lua_path) {
                        eprintln!("note: {warning}");
                    }
                }
            }
            Some("validate") => {
                let path = args
                    .get(2)
                    .map(PathBuf::from)
                    .unwrap_or_else(default_config_path);
                match iskra_lua::load_config_file(&path) {
                    Ok(iskra_lua::LoadedConfig {
                        config: cfg,
                        warnings,
                        ..
                    }) => {
                        for w in &warnings {
                            eprintln!("warning: {w}");
                        }
                        let family = cfg.font.family.as_deref().unwrap_or("auto");
                        let leader = cfg
                            .keys
                            .leader
                            .as_ref()
                            .map(|c| c.display_label())
                            .unwrap_or_else(|| "disabled".to_string());
                        println!(
                            "ok: {}  theme={}  font=\"{family}\" {:.1}pt  leader={leader}  layouts={}  warnings={}",
                            path.display(),
                            cfg.theme.name,
                            cfg.font.size,
                            cfg.layouts.len(),
                            warnings.len()
                        );
                    }
                    Err(e) => fail(format!("{}: {e}", path.display())),
                }
            }
            _ => {
                fail("usage: iskra config <path|init [--lua] [--force]|validate [path]|themes>");
            }
        },
        Some("daemons") => daemons::run(&args[1..], &socket),
        Some("kill-session") => {
            let target = args
                .get(1)
                .cloned()
                .unwrap_or_else(|| fail("usage: iskra kill-session <name|id>"));
            match rpc(&socket, ClientMsg::KillSession { target }) {
                Ok(ServerMsg::Ok) => {}
                Ok(ServerMsg::Error { message }) => fail(message),
                Ok(other) => fail(format!("unexpected reply: {other:?}")),
                Err(e) => fail(e),
            }
        }
        Some("attach") => {
            let session = args.get(1).map(String::as_str).unwrap_or("main");
            let gui = find_sibling_binary("iskra-gui");
            let status = Command::new(&gui)
                .args(["--session", session])
                .status()
                .unwrap_or_else(|e| fail(format!("failed to launch {}: {e}", gui.display())));
            std::process::exit(status.code().unwrap_or(1));
        }
        Some("remote") => remote::main(&args[1..]),
        Some("connect-host") => remote::host_main(WireHostOp::Connect, &socket, &args[1..]),
        Some("disconnect-host") => remote::host_main(WireHostOp::Disconnect, &socket, &args[1..]),
        Some("ensure-server") => remote::ensure_server_main(),
        Some("upload") => transfer::upload_main(&args[1..]),
        Some("download") => transfer::download_main(&args[1..]),
        Some("transfer") => transfer::transfer_main(&args[1..]),
        Some("stdio") => {
            if let Err(e) = stdio::run_stdio(&socket, &args[1..]) {
                fail(e);
            }
        }
        Some("server") => {
            let srv = find_sibling_binary("iskra-server");
            let status = Command::new(&srv)
                .args(&args[1..])
                .status()
                .unwrap_or_else(|e| fail(format!("failed to launch {}: {e}", srv.display())));
            std::process::exit(status.code().unwrap_or(1));
        }
        None | Some("-h" | "--help" | "help") => {
            usage();
        }
        Some(other) => {
            fail(format!(
                "unknown command `{other}` (run `iskra --help` for usage)"
            ));
        }
    }
}

fn resolve_project_config_arg(arg: Option<&str>) -> PathBuf {
    let p = match arg {
        Some(raw) => PathBuf::from(raw),
        None => std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(".iskra.toml"),
    };
    if p.is_dir() { p.join(".iskra.toml") } else { p }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enter_is_one_return_whatever_the_text_ends_in() {
        assert_eq!(with_return("run it".to_string()), "run it\r");
        // A file written by an editor or a heredoc.
        assert_eq!(with_return("a\nb\n".to_string()), "a\nb\r");
        assert_eq!(with_return("a\r\n".to_string()), "a\r");
        assert_eq!(with_return(String::new()), "\r");
    }

    #[test]
    fn encodes_named_keys_and_ctrl_chords() {
        assert_eq!(encode_named_key("Enter"), b"\r");
        assert_eq!(encode_named_key("Escape"), b"\x1b");
        assert_eq!(encode_named_key("C-c"), vec![0x03]);
        assert_eq!(encode_named_key("C-d"), vec![0x04]);
        assert_eq!(encode_named_key("Up"), b"\x1b[A");
        assert_eq!(encode_named_key("hello"), b"hello");
    }

    #[test]
    fn resolves_agent_pane_commands() {
        let fresh = AgentLaunch::Fresh {
            agent: "claude --model x",
            prompt: Some("do it"),
        };
        assert_eq!(
            resolve_pane_command(Some("<agent>"), &fresh).unwrap(),
            vec!["claude", "--model", "x", "do it"]
        );
        assert_eq!(
            resolve_pane_command(Some("nvim ."), &fresh).unwrap(),
            vec!["nvim", "."]
        );
        assert_eq!(resolve_pane_command(Some("  "), &fresh), None);
        let argv: Vec<String> = ["claude", "--resume", "ID", "--fork-session", "go"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let fork = AgentLaunch::Argv(&argv);
        assert_eq!(resolve_pane_command(Some("<agent>"), &fork).unwrap(), argv);
        assert_eq!(
            resolve_pane_command(Some("<agent> --verbose 'a b'"), &fork).unwrap(),
            vec![
                "claude",
                "--verbose",
                "a b",
                "--resume",
                "ID",
                "--fork-session",
                "go"
            ]
        );
        assert_eq!(
            resolve_pane_command(Some("echo <agent>"), &fork).unwrap(),
            vec!["echo", "claude"]
        );
        let dash_prompt = AgentLaunch::Fresh {
            agent: "claude",
            prompt: Some("--dangerously-skip-permissions"),
        };
        assert_eq!(
            resolve_pane_command(Some("<agent>"), &dash_prompt).unwrap(),
            vec!["claude", "--", "--dangerously-skip-permissions"]
        );
    }

    #[test]
    fn parses_pick_options_with_optional_delimiter() {
        assert_eq!(
            parse_pick_option("main", None),
            WirePickOption {
                value: "main".to_string(),
                label: "main".to_string(),
                detail: None,
            }
        );
        assert_eq!(
            parse_pick_option("feat/auth\t2m ago", Some("\t")),
            WirePickOption {
                value: "feat/auth".to_string(),
                label: "feat/auth".to_string(),
                detail: Some("2m ago".to_string()),
            }
        );
        assert_eq!(
            parse_pick_option("42\tauth-wt\tworking", Some("\t")),
            WirePickOption {
                value: "42".to_string(),
                label: "auth-wt".to_string(),
                detail: Some("working".to_string()),
            }
        );
        assert_eq!(
            parse_pick_option("42\tauth-wt\t", Some("\t")),
            WirePickOption {
                value: "42".to_string(),
                label: "auth-wt".to_string(),
                detail: None,
            }
        );
    }

    #[test]
    fn resolve_single_pane_rejects_ambiguous_target_with_code_4() {
        use iskra_proto::{PaneOverview, SessionId, TabOverview};

        let mk_pane = |id: u64| PaneOverview {
            id: PaneId(id),
            title: String::new(),
            cwd: None,
            process: None,
            focused: true,
            floating: false,
            agent: None,
            statuses: Vec::new(),
            agent_session: None,
            state_keys: Vec::new(),
            rpc_methods: Vec::new(),
        };
        let overview = vec![SessionOverview {
            id: SessionId(1),
            name: "main".to_string(),
            cwd: None,
            active_tab: TabId(1),
            focused_pane: PaneId(10),
            cols: 80,
            rows: 24,
            attached_clients: 1,
            hidden: false,
            last_used: true,
            tabs: vec![
                TabOverview {
                    id: TabId(1),
                    index: 1,
                    name: "work".to_string(),
                    active: true,
                    zoomed: false,
                    active_pane: PaneId(10),
                    agent: None,
                    panes: vec![mk_pane(10)],
                },
                TabOverview {
                    id: TabId(2),
                    index: 2,
                    name: "work".to_string(),
                    active: false,
                    zoomed: false,
                    active_pane: PaneId(20),
                    agent: None,
                    panes: vec![mk_pane(20)],
                },
            ],
            floating: None,
        }];
        let err = resolve_single_pane(&overview, "work").unwrap_err();
        assert_eq!(err.0, 4);
        assert!(err.1.contains("ambiguous_target"));
        assert_eq!(resolve_single_pane(&overview, "%20"), Ok(PaneId(20)));

        // `@focused`: the named session's focused pane, else that of the window used last.
        assert_eq!(
            resolve_single_pane(&overview, "main:@focused"),
            Ok(PaneId(10))
        );
        assert_eq!(focused_pane(&overview, None), Ok(PaneId(10)));
        assert_eq!(
            resolve_single_pane(&overview, "gone:@focused").map_err(|e| e.0),
            Err(5)
        );
        let mut unseen = overview;
        unseen[0].last_used = false;
        assert_eq!(focused_pane(&unseen, None).map_err(|e| e.0), Err(5));
    }
}
