//! `iskra` CLI for inspecting and controlling `iskra-server` sessions, tabs, splits, and popups.

use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;

use iskra_config::{
    BUILTIN_THEME_NAMES, Config, ThemePalette, default_config_path, default_config_toml,
    format_hex_rgb,
};
use iskra_proto::framing::{read_frame_blocking, write_frame_blocking};
use iskra_proto::{
    ClientMsg, Direction, PROTOCOL_VERSION, PaneId, ServerMsg, SplitAxis, WireTheme,
    default_socket_path,
};

fn find_sibling_binary(name: &str) -> PathBuf {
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

fn rpc(socket: &Path, msg: ClientMsg) -> Result<ServerMsg, String> {
    let mut stream = UnixStream::connect(socket)
        .map_err(|e| format!("cannot connect to {}: {e}", socket.display()))?;
    write_frame_blocking(
        &mut stream,
        &ClientMsg::Hello {
            protocol_version: PROTOCOL_VERSION,
        },
    )
    .map_err(|e| e.to_string())?;
    match read_frame_blocking::<_, ServerMsg>(&mut stream).map_err(|e| e.to_string())? {
        Some(ServerMsg::Welcome { .. }) => {}
        Some(ServerMsg::Error { message }) => return Err(message),
        other => return Err(format!("unexpected handshake response: {other:?}")),
    }
    write_frame_blocking(&mut stream, &msg).map_err(|e| e.to_string())?;
    read_frame_blocking::<_, ServerMsg>(&mut stream)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "server closed connection".to_string())
}

fn env_session() -> Option<String> {
    std::env::var("ISKRA_SESSION")
        .ok()
        .filter(|s| !s.is_empty())
}

fn env_pane() -> Option<PaneId> {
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

fn usage() {
    eprintln!(
        "iskra (proto v{PROTOCOL_VERSION})\n\n\
         Usage:\n  \
           iskra attach [session]                   Open GUI attached to session (default: main)\n  \
           iskra ls                                 List active sessions\n  \
           iskra layout [session]                   Show tabs and pane rects for a session\n  \
           iskra new-tab [--name N] [--cwd D] [-- cmd...]   Create a new tab\n  \
           iskra select-tab <1..N>                  Switch to tab by 1-based slot\n  \
           iskra rename-tab <name>                  Rename active tab\n  \
           iskra split [-h|-v] [--ratio R] [--cwd D] [-- cmd...]  Split current pane\n  \
           iskra zoom                               Toggle zoom on active pane\n  \
           iskra focus <left|right|up|down>         Move pane focus directionally\n  \
           iskra resize <left|right|up|down> [0.05] Resize pane boundary\n  \
           iskra close-pane [pane_id]               Close pane\n  \
           iskra popup [--width W] [--height H] [-- cmd...] Open floating PTY popup\n  \
           iskra close-popup                        Close active floating popup\n  \
           iskra send <pane_id> <text>              Send raw text to pane\n  \
           iskra capture <pane_id>                  Capture plain text of pane viewport\n  \
           iskra theme <name|list>                  Switch active theme live or list built-in themes\n  \
           iskra reload-config                      Reload config on server and attached GUIs\n  \
           iskra config <path|init|validate|themes> Manage ~/.config/iskra/config.toml\n  \
           iskra kill-session <name|id>             Terminate a session\n  \
           iskra server [--socket PATH] [--config PATH]  Run iskra-server in foreground"
    );
}

fn fail(msg: impl std::fmt::Display) -> ! {
    eprintln!("error: {msg}");
    std::process::exit(1);
}

fn print_builtin_themes() {
    for name in BUILTIN_THEME_NAMES {
        if let Some(t) = ThemePalette::by_name(name) {
            let mode = if t.is_light() { "light" } else { "dark " };
            println!(
                "{:<18} {mode}  bg={}  fg={}",
                t.name,
                format_hex_rgb(t.background),
                format_hex_rgb(t.foreground)
            );
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let socket = default_socket_path();

    match args.first().map(String::as_str) {
        Some("ls") | Some("list-sessions") => match rpc(&socket, ClientMsg::ListSessions) {
            Ok(ServerMsg::Sessions(sessions)) => {
                if sessions.is_empty() {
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
        },
        Some("layout") => {
            let session = args.get(1).cloned().or_else(env_session);
            match rpc(&socket, ClientMsg::GetLayout { session }) {
                Ok(ServerMsg::LayoutUpdate(l)) => {
                    println!(
                        "session {} ({})  {}x{}  focused_pane={}",
                        l.session.0, l.session_name, l.total_cols, l.total_rows, l.focused_pane.0
                    );
                    for t in l.tabs {
                        let mark = if t.active { "*" } else { " " };
                        println!(
                            "  tab {mark} [{}] id={} name=\"{}\" panes={}",
                            t.index, t.id.0, t.name, t.pane_count
                        );
                    }
                    for p in l.panes {
                        let kind = if p.floating { "floating" } else { "tiled" };
                        let foc = if p.focused { "*" } else { " " };
                        println!(
                            "  pane {foc} id={} {kind} ({},{} {}x{}) \"{}\"",
                            p.pane.0, p.rect.x, p.rect.y, p.rect.cols, p.rect.rows, p.title
                        );
                    }
                }
                Ok(ServerMsg::Error { message }) => fail(message),
                Ok(other) => fail(format!("unexpected reply: {other:?}")),
                Err(e) => fail(e),
            }
        }
        Some("new-tab") => {
            let mut name = None;
            let mut cwd = None;
            let mut cmd: Option<Vec<String>> = None;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--name" => {
                        i += 1;
                        name = args.get(i).cloned();
                    }
                    "--cwd" => {
                        i += 1;
                        cwd = args.get(i).cloned();
                    }
                    "--" => {
                        cmd = Some(args[i + 1..].to_vec());
                        break;
                    }
                    _ => {}
                }
                i += 1;
            }
            match rpc(
                &socket,
                ClientMsg::NewTab {
                    session: env_session(),
                    name,
                    cwd,
                    command: cmd,
                    focus: true,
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
            let idx: usize = args
                .get(1)
                .and_then(|s| s.parse().ok())
                .unwrap_or_else(|| fail("usage: iskra select-tab <1..N>"));
            match rpc(
                &socket,
                ClientMsg::SelectTab {
                    session: env_session(),
                    index: idx,
                    create_if_missing: false,
                },
            ) {
                Ok(ServerMsg::Ok) | Ok(ServerMsg::PaneCreated { .. }) => {}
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
            let mut cmd: Option<Vec<String>> = None;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "-h" | "--horizontal" => axis = SplitAxis::Horizontal,
                    "-v" | "--vertical" => axis = SplitAxis::Vertical,
                    "--ratio" => {
                        i += 1;
                        if let Some(r) = args.get(i).and_then(|s| s.parse::<f32>().ok()) {
                            ratio = r;
                        }
                    }
                    "--cwd" => {
                        i += 1;
                        cwd = args.get(i).cloned();
                    }
                    "--" => {
                        cmd = Some(args[i + 1..].to_vec());
                        break;
                    }
                    _ => {}
                }
                i += 1;
            }
            match rpc(
                &socket,
                ClientMsg::SplitPane {
                    session: env_session(),
                    pane: env_pane(),
                    axis,
                    ratio,
                    cwd,
                    command: cmd,
                    focus: true,
                },
            ) {
                Ok(ServerMsg::PaneCreated { pane, .. }) => println!("{}", pane.0),
                Ok(ServerMsg::Error { message }) => fail(message),
                Ok(other) => fail(format!("unexpected reply: {other:?}")),
                Err(e) => fail(e),
            }
        }
        Some("focus") => {
            let dir_str = args
                .get(1)
                .unwrap_or_else(|| fail("usage: iskra focus <left|right|up|down>"));
            let dir = parse_direction(dir_str).unwrap_or_else(|e| fail(e));
            match rpc(
                &socket,
                ClientMsg::FocusDirection {
                    session: env_session(),
                    dir,
                },
            ) {
                Ok(ServerMsg::FocusMoved { moved, pane }) => {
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
        Some("resize") => {
            let dir_str = args
                .get(1)
                .unwrap_or_else(|| fail("usage: iskra resize <left|right|up|down> [delta]"));
            let dir = parse_direction(dir_str).unwrap_or_else(|e| fail(e));
            let delta = args
                .get(2)
                .and_then(|s| s.parse::<f32>().ok())
                .unwrap_or(0.05);
            match rpc(
                &socket,
                ClientMsg::ResizePane {
                    session: env_session(),
                    pane: env_pane(),
                    dir,
                    delta,
                },
            ) {
                Ok(ServerMsg::Ok) => {}
                Ok(ServerMsg::Error { message }) => fail(message),
                Ok(other) => fail(format!("unexpected reply: {other:?}")),
                Err(e) => fail(e),
            }
        }
        Some("close-pane") => {
            let pane = args
                .get(1)
                .and_then(|s| s.parse::<u64>().ok())
                .map(PaneId)
                .or_else(env_pane);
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
                        if let Some(w) = args.get(i).and_then(|s| s.parse::<u8>().ok()) {
                            width_pct = w;
                        }
                    }
                    "--height" => {
                        i += 1;
                        if let Some(h) = args.get(i).and_then(|s| s.parse::<u8>().ok()) {
                            height_pct = h;
                        }
                    }
                    "--cwd" => {
                        i += 1;
                        cwd = args.get(i).cloned();
                    }
                    "--" => {
                        cmd = Some(args[i + 1..].to_vec());
                        break;
                    }
                    _ => {}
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
            let pane_id: u64 = args
                .get(1)
                .and_then(|s| s.parse().ok())
                .unwrap_or_else(|| fail("usage: iskra send <pane_id> <text>"));
            let text = args
                .get(2)
                .cloned()
                .unwrap_or_else(|| fail("usage: iskra send <pane_id> <text>"));
            match rpc(
                &socket,
                ClientMsg::SendText {
                    pane: PaneId(pane_id),
                    text,
                },
            ) {
                Ok(ServerMsg::Ok) => {}
                Ok(ServerMsg::Error { message }) => fail(message),
                Ok(other) => fail(format!("unexpected reply: {other:?}")),
                Err(e) => fail(e),
            }
        }
        Some("capture") => {
            let pane_id: u64 = args
                .get(1)
                .and_then(|s| s.parse().ok())
                .unwrap_or_else(|| fail("usage: iskra capture <pane_id>"));
            match rpc(
                &socket,
                ClientMsg::CapturePane {
                    pane: PaneId(pane_id),
                },
            ) {
                Ok(ServerMsg::CapturedText { text, .. }) => println!("{text}"),
                Ok(ServerMsg::Error { message }) => fail(message),
                Ok(other) => fail(format!("unexpected reply: {other:?}")),
                Err(e) => fail(e),
            }
        }
        Some("theme") => {
            let target = args.get(1).map(String::as_str).unwrap_or("list");
            if target == "list" || target == "--list" {
                print_builtin_themes();
            } else {
                let palette = ThemePalette::by_name(target).unwrap_or_else(|| {
                    fail(format!(
                        "unknown theme `{target}` (available: {})",
                        BUILTIN_THEME_NAMES.join(", ")
                    ))
                });
                let wire = WireTheme {
                    foreground: palette.foreground,
                    background: palette.background,
                    cursor: palette.cursor,
                    ansi_16: palette.ansi_16,
                };
                match rpc(&socket, ClientMsg::SetTheme { theme: wire }) {
                    Ok(ServerMsg::Ok) => println!("theme={}", palette.name),
                    Ok(ServerMsg::Error { message }) => fail(message),
                    Ok(other) => fail(format!("unexpected reply: {other:?}")),
                    Err(e) => fail(e),
                }
            }
        }
        Some("reload-config") => match rpc(&socket, ClientMsg::ReloadConfig) {
            Ok(ServerMsg::Ok) => println!("config reloaded"),
            Ok(ServerMsg::Error { message }) => fail(message),
            Ok(other) => fail(format!("unexpected reply: {other:?}")),
            Err(e) => fail(e),
        },
        Some("config") => match args.get(1).map(String::as_str) {
            Some("path") => {
                println!("{}", default_config_path().display());
            }
            Some("themes") => {
                print_builtin_themes();
            }
            Some("init") => {
                let force = args.iter().skip(2).any(|a| a == "--force" || a == "-f");
                let path = default_config_path();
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
                if let Err(e) = std::fs::write(&path, default_config_toml()) {
                    fail(format!("failed to write {}: {e}", path.display()));
                }
                println!("wrote {}", path.display());
            }
            Some("validate") => {
                let path = args
                    .get(2)
                    .map(PathBuf::from)
                    .unwrap_or_else(default_config_path);
                match Config::load_from_path(&path) {
                    Ok((cfg, warnings)) => {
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
                            "ok: {}  theme={}  font=\"{family}\" {:.1}pt  leader={leader}  warnings={}",
                            path.display(),
                            cfg.theme.name,
                            cfg.font.size,
                            warnings.len()
                        );
                    }
                    Err(e) => fail(format!("{}: {e}", path.display())),
                }
            }
            _ => {
                fail("usage: iskra config <path|init [--force]|validate [path]|themes>");
            }
        },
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
            std::process::exit(status.code().unwrap_or(0));
        }
        Some("server") => {
            let srv = find_sibling_binary("iskra-server");
            let status = Command::new(&srv)
                .args(&args[1..])
                .status()
                .unwrap_or_else(|e| fail(format!("failed to launch {}: {e}", srv.display())));
            std::process::exit(status.code().unwrap_or(0));
        }
        _ => {
            usage();
        }
    }
}
